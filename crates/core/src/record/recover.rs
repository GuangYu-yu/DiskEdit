//! 纯前缀恢复：任意完整帧前缀都给出确定结论。
//!
//! 写目标字节前，该步的原像帧必须已完整落盘并携带 CRC；因此序列在第一个
//! 不完整或 CRC 不符的帧之前停止是安全的：该帧对应的写入尚未发生。
//! 恢复器不看时钟、不读目标，结果只由记录字节与当前指纹决定。
//!
//! 已知残区：长度字段被向上改大与尾部撕裂在字节上不可区分，后者一律按截断
//! 处理；中段 CRC 损坏有帧边界依据，转人工。

use super::codec::decode_body;
use super::frame::{Frame, FrameError, FrameKind};
use super::header::{HEADER_LEN, HeaderError, RecordHeader};
use super::length_generation;
use super::{BODY_LEN, MAX_PAYLOAD_BYTES};
use crate::fingerprint::Fingerprint;

/// 恢复结论。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RecoveryPlan {
    /// 目标上没有本实现的记录。
    Absent,
    /// 记录完整且事务已提交；只需清理记录。
    Committed,
    /// 完整前缀要求写回原像。
    RollBack { frames: Vec<Frame>, end: PrefixEnd },
    /// 最后一个完整帧已落盘但事务未收尾，从该处继续。
    Replay { frames: Vec<Frame>, end: PrefixEnd },
    /// 记录不是本实现写下的，拒绝且不读后续帧。
    Foreign { magic: [u8; 4] },
    /// 结构损坏或证据冲突，需要人工。
    NeedsManual { why: ManualReason },
}

/// 完整帧序列之后的字节结局。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PrefixEnd {
    /// 文件恰好结束在最后一个完整帧；若头部声明的初始前缀短于文件，
    /// 其余部分是逐帧追加区。
    Complete,
    /// 末尾是未写完的一帧，且该帧位于头部认证的初始载荷之外。
    /// 它可能掩盖已发生的数据写，不能与"尚未登记任何写"混为一谈。
    TornAppend,
    /// 头部声明的初始载荷本身没有写全。没有任何已认证的完整帧时，
    /// 尚无目标写入；若已有完整帧，则残缺部分同样位于初始登记区。
    TornInitialPayload,
}

impl RecoveryPlan {
    /// 记录是否完全没有"目标写可能已经发生"的证据。
    ///
    /// 只有空帧序列，或初始登记区在唯一普通意图之后、原像帧之前截断时成立。
    /// 完整记录里只剩一个意图并不在此列：数据搬移会先写目标、后追加进度，
    /// 因此这种记录不能被当成"写前中断"清理。追加区残尾同样可能掩盖写后进度。
    pub fn has_no_write_evidence(&self) -> bool {
        let (frames, end) = match self {
            Self::RollBack { frames, end } | Self::Replay { frames, end } => (frames, *end),
            Self::Absent | Self::Committed | Self::Foreign { .. } | Self::NeedsManual { .. } => {
                return false;
            }
        };
        match frames.as_slice() {
            [] => !matches!(end, PrefixEnd::TornAppend),
            [frame] => {
                frame.kind == FrameKind::Intent
                    && !frame.completed
                    && !frame.irreversible
                    && end == PrefixEnd::TornInitialPayload
            }
            _ => false,
        }
    }
}

/// 记录不能被归入四种结论之一的原因。
///
/// 用枚举而不是文案：调用方要按原因分流（例如"记录属于别的目标"不能被放弃），
/// 按文案分流的分支会在文案改写时悄悄失效。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ManualReason {
    /// 头 CRC 与计算值不符。
    HeaderCrc,
    /// 字节数不足一个头。
    ShortHeader { needed: usize, actual: usize },
    /// 头声明的载荷长度超过实现上限。
    PayloadTooLarge(u32),
    /// 载荷固定前缀的 CRC 不符。
    BodyCrc,
    /// 载荷 CRC 与头声明不符。
    PayloadCrc,
    /// 记录自称属于别的目标。
    DifferentTarget,
    /// 记录声明的长度代次与当前目标不符，或为零。
    GenerationMismatch,
    /// 帧前缀自身不自洽。
    Frames(String),
}

impl std::fmt::Display for ManualReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::HeaderCrc => f.write_str("record header CRC mismatch"),
            Self::ShortHeader { needed, actual } => write!(
                f,
                "record is shorter than its header: need {needed} bytes, got {actual}"
            ),
            Self::PayloadTooLarge(len) => write!(f, "declared payload length {len} is too large"),
            Self::BodyCrc => f.write_str("record payload prefix CRC mismatch"),
            Self::PayloadCrc => f.write_str("record payload CRC mismatch"),
            Self::DifferentTarget => f.write_str("record targets a different device"),
            Self::GenerationMismatch => {
                f.write_str("record's length generation does not match the target")
            }
            Self::Frames(why) => f.write_str(why),
        }
    }
}

/// 恢复期对当前目标的期望：身份指纹与总字节数。
///
/// 两项都必须在场：只凭身份无法证明记录里的字节偏移仍落在目标内，因此不提供
/// 只有身份的构造入口。
#[derive(Clone, Copy, Debug)]
pub struct RecoveryExpectation {
    identity: Fingerprint,
    /// 目标总字节数。
    total_bytes: u64,
}

impl RecoveryExpectation {
    pub const fn new(identity: Fingerprint, total_bytes: u64) -> Self {
        Self {
            identity,
            total_bytes,
        }
    }
}

/// 由记录字节与当前目标推出恢复结论。
pub fn recover(bytes: &[u8], expected: RecoveryExpectation) -> RecoveryPlan {
    if bytes.is_empty() {
        return RecoveryPlan::Absent;
    }
    let header = match RecordHeader::parse(bytes) {
        Ok(header) => header,
        Err(HeaderError::ForeignFormat { magic }) => return RecoveryPlan::Foreign { magic },
        Err(HeaderError::HeaderCrcMismatch) => return needs_manual(ManualReason::HeaderCrc),
        Err(HeaderError::TooShort { needed, actual }) => {
            return needs_manual(ManualReason::ShortHeader { needed, actual });
        }
        Err(HeaderError::PayloadTooLarge(len)) => {
            return needs_manual(ManualReason::PayloadTooLarge(len));
        }
    };
    let available = &bytes[HEADER_LEN..];
    let declared = header.payload_len as usize;
    if available.len() > MAX_PAYLOAD_BYTES as usize {
        return needs_manual(ManualReason::PayloadTooLarge(
            u32::try_from(available.len()).unwrap_or(u32::MAX),
        ));
    }
    if available.len() < BODY_LEN {
        // 初始登记连记录体都未写全：没有任何完整帧或目标写入证据。
        return RecoveryPlan::RollBack {
            frames: Vec::new(),
            end: PrefixEnd::TornInitialPayload,
        };
    }
    // 前缀之后允许追加帧；头部 CRC 只认证到它声明的长度为止。前缀未写全时
    // 无法核对 CRC，按截断前缀继续解析到已有帧为止。
    let prefix_end = declared.min(available.len());
    let body = match decode_body(&available[..prefix_end]) {
        Ok(body) => body,
        Err(_) => return needs_manual(ManualReason::BodyCrc),
    };
    if !body.target.matches(expected.identity) {
        return needs_manual(ManualReason::DifferentTarget);
    }
    // 身份与长度在同一条恢复路径上核对：长度代次为零、或与当前目标总字节数重算
    // 出的代次不等，都不能按记录里的偏移回放。
    let current = length_generation(expected.total_bytes);
    if body.length_generation == 0 || current != body.length_generation {
        return needs_manual(ManualReason::GenerationMismatch);
    }
    if available.len() >= declared
        && crate::table::crc32(&available[..declared]) != header.payload_crc
    {
        return needs_manual(ManualReason::PayloadCrc);
    }
    let (frames, incomplete_at) = match parse_frames(available) {
        Ok(parsed) => parsed,
        Err(why) => return needs_manual(ManualReason::Frames(why)),
    };
    let end = if available.len() < declared {
        // 即使恰好停在两帧边界、解析器没有看到残片，头部声明的初始载荷也未写全。
        PrefixEnd::TornInitialPayload
    } else {
        match incomplete_at {
            None => PrefixEnd::Complete,
            Some(offset) if offset >= declared => PrefixEnd::TornAppend,
            Some(_) => PrefixEnd::TornInitialPayload,
        }
    };
    match frames.last() {
        None => RecoveryPlan::RollBack { frames, end },
        Some(frame) if frame.kind == FrameKind::Committed => RecoveryPlan::Committed,
        Some(frame) if frame.kind == FrameKind::Aborted => RecoveryPlan::RollBack { frames, end },
        Some(frame) if frame.completed => RecoveryPlan::Replay { frames, end },
        Some(_) => RecoveryPlan::RollBack { frames, end },
    }
}

/// 返回完整帧前缀，以及首个不完整帧（或尾部坏帧）的起始偏移。
fn parse_frames(payload: &[u8]) -> Result<(Vec<Frame>, Option<usize>), String> {
    let mut frames: Vec<Frame> = Vec::new();
    let mut offset = BODY_LEN;
    while offset < payload.len() {
        match Frame::parse(&payload[offset..]) {
            Ok((frame, used)) => {
                let expected = u32::try_from(frames.len()).unwrap_or(u32::MAX);
                if frame.seq != expected {
                    return Err(format!(
                        "frame sequence gap: expected {expected}, found {}",
                        frame.seq
                    ));
                }
                if frames.last().is_some_and(|prev| prev.kind.is_terminal()) {
                    return Err("frames follow a terminal frame".to_owned());
                }
                frames.push(frame);
                offset += used;
            }
            // 三分处理：
            // 1. `Incomplete`：长度字段超出可用字节。它既可能是尾部撕裂，也可能是
            //    前缀帧的长度字段被改大——两者在字节上不可区分，按下述已知残区处理；
            // 2. 帧边界已算出且 CRC 损坏只落在最后一帧：与截断同义，停在最后一个
            //    完整帧；
            // 3. CRC 损坏之后仍有字节：中段帧坏了，其后可能还有完整帧，转人工。
            //
            // 已知残区（DS-1 residual）：前缀帧的长度字段被向上改大时，`Frame::parse`
            // 返回 `Incomplete`，本函数按尾部截断停下，其后的完整帧会被丢弃，恢复
            // 结论可能退回 `RollBack`。没有独立帧边界就无法与真实的尾部撕裂区分；
            // 该形态由 `a_corrupt_*_prefix_frame_is_a_known_residual` 钉住，不按
            // closed 表述。
            Err(FrameError::Incomplete) => return Ok((frames, Some(offset))),
            // 帧边界已由 parse 算出：损坏只落在最后一帧时与截断同义，停在最后一个
            // 完整帧（同时记下停止偏移，供上层区分初始载荷残尾与追加区残尾）；
            // 损坏之后还有字节说明中段帧坏了，其后可能仍有完整帧，不能静默丢帧后
            // 照常回放。
            Err(FrameError::CrcMismatch { used, .. }) => {
                if offset + used == payload.len() {
                    return Ok((frames, Some(offset)));
                }
                return Err(format!(
                    "frame at offset {offset} has a bad CRC but {} byte(s) follow it",
                    payload.len() - (offset + used)
                ));
            }
            Err(FrameError::UnknownKind(byte)) => {
                return Err(format!("unknown frame kind {byte} with a valid frame CRC"));
            }
            Err(FrameError::ReservedFlags(flags)) => {
                return Err(format!("frame flags {flags:#04x} set reserved bits"));
            }
            Err(other) => return Err(other.to_string()),
        }
    }
    Ok((frames, None))
}

fn needs_manual(why: ManualReason) -> RecoveryPlan {
    RecoveryPlan::NeedsManual { why }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::record::RecordBody;
    use crate::record::frame::Preimage;
    use crate::record::seal;
    use crate::record::{encode, frame, length_generation};

    const TARGET: Fingerprint = Fingerprint::strong([0x42; 32]);
    /// 恢复期看到的目标总字节数。
    const TOTAL: u64 = 1 << 20;

    fn expectation(identity: Fingerprint) -> RecoveryExpectation {
        RecoveryExpectation::new(identity, TOTAL)
    }

    fn body() -> RecordBody {
        RecordBody {
            target: TARGET,
            length_generation: length_generation(TOTAL),
            plan_digest: [0x11; 32],
        }
    }

    fn body_with_generation(generation: u64) -> RecordBody {
        RecordBody {
            length_generation: generation,
            ..body()
        }
    }

    fn frame(seq: u32, kind: FrameKind, completed: bool) -> Frame {
        Frame {
            seq,
            kind,
            completed,
            irreversible: false,
            intent: b"step".to_vec(),
            regions: vec![Preimage {
                offset: 2048,
                len: 1024,
                digest: seal::content_digest16(&[]),
                data: Vec::new(),
                after: Vec::new(),
            }],
        }
    }

    fn all_frames() -> Vec<Frame> {
        vec![
            frame(0, FrameKind::Preimage, false),
            frame(1, FrameKind::Progress, true),
            frame(2, FrameKind::Committed, true),
        ]
    }

    fn bytes_with(frames: &[Frame]) -> Vec<u8> {
        encode(&body(), frames).expect("编码应成立")
    }

    #[test]
    fn a_generation_that_is_zero_or_differs_from_the_target_is_not_replayed() {
        // 零代次是没有长度证据的保留值，非零但不等于当前目标重算值的代次同样不成立：
        // 两者都按需要人工处理拒绝，而不是照常回滚或重放。
        let bytes = encode(&body_with_generation(0), &all_frames()).expect("编码应成立");
        assert!(matches!(
            recover(&bytes, expectation(TARGET)),
            RecoveryPlan::NeedsManual {
                why: ManualReason::GenerationMismatch
            }
        ));
        let bytes = encode(&body_with_generation(3), &all_frames()).expect("编码应成立");
        assert!(matches!(
            recover(&bytes, expectation(TARGET)),
            RecoveryPlan::NeedsManual {
                why: ManualReason::GenerationMismatch
            }
        ));
    }

    #[test]
    fn empty_bytes_is_absent() {
        assert_eq!(recover(&[], expectation(TARGET)), RecoveryPlan::Absent);
    }

    #[test]
    fn committed_record_needs_only_cleanup() {
        let bytes = bytes_with(&all_frames());
        assert_eq!(
            recover(&bytes, expectation(TARGET)),
            RecoveryPlan::Committed
        );
        let decoded = crate::record::decode(&bytes).expect("记录可解码");
        let expected = body();
        assert!(decoded.body.target.matches(expected.target));
        assert_eq!(decoded.body.length_generation, expected.length_generation);
        assert_eq!(decoded.body.plan_digest, expected.plan_digest);
    }

    #[test]
    fn prefix_ending_in_a_completed_frame_is_replayed() {
        let all = all_frames();
        let bytes = bytes_with(&all[..2]);
        match recover(&bytes, expectation(TARGET)) {
            RecoveryPlan::Replay { frames, .. } => assert_eq!(frames, all[..2].to_vec()),
            RecoveryPlan::Absent
            | RecoveryPlan::Committed
            | RecoveryPlan::RollBack { .. }
            | RecoveryPlan::Foreign { .. }
            | RecoveryPlan::NeedsManual { .. } => panic!("expected replay"),
        }
    }

    #[test]
    fn prefix_ending_in_an_incomplete_frame_rolls_back() {
        let all = all_frames();
        let bytes = bytes_with(&all[..1]);
        match recover(&bytes, expectation(TARGET)) {
            RecoveryPlan::RollBack { frames, .. } => assert_eq!(frames, all[..1].to_vec()),
            RecoveryPlan::Absent
            | RecoveryPlan::Committed
            | RecoveryPlan::Replay { .. }
            | RecoveryPlan::Foreign { .. }
            | RecoveryPlan::NeedsManual { .. } => panic!("expected rollback"),
        }
    }

    #[test]
    fn truncation_at_any_byte_has_a_deterministic_plan() {
        let bytes = bytes_with(&all_frames());
        for cut in 0..=bytes.len() {
            let first = recover(&bytes[..cut], expectation(TARGET));
            let second = recover(&bytes[..cut], expectation(TARGET));
            assert_eq!(first, second, "cut {cut} must be deterministic");
            if cut >= HEADER_LEN {
                assert!(
                    !matches!(first, RecoveryPlan::NeedsManual { .. }),
                    "cut {cut} is a record prefix and must not need manual repair: {first:?}"
                );
            }
        }
    }

    #[test]
    fn appended_frames_after_the_prefix_take_part_in_the_conclusion() {
        // 头部只认证前缀；前缀之后追加的帧只要完整，就参与最后结论。
        let all = all_frames();
        let mut bytes = bytes_with(&all[..1]);
        let mut appended = Vec::new();
        frame::Frame::encode_into(&all[1], &mut appended).expect("编码应成立");
        bytes.extend_from_slice(&appended);
        let plan = recover(&bytes, expectation(TARGET));
        let RecoveryPlan::Replay { frames, .. } = plan else {
            panic!("expected replay, got {plan:?}");
        };
        assert_eq!(frames, all[..2].to_vec());
    }

    #[test]
    fn a_partial_appended_frame_marks_a_torn_append() {
        // 追加区写到一半被打断：恢复停在上一条完整帧，并把"追加区残缺"作为
        // 独立事实交给上层——它可能掩盖已发生的数据写。
        let all = all_frames();
        let mut bytes = bytes_with(&all[..1]);
        let mut tail = Vec::new();
        frame::Frame::encode_into(&all[2], &mut tail).expect("编码应成立");
        bytes.extend_from_slice(&tail[..tail.len() - 1]);
        let plan = recover(&bytes, expectation(TARGET));
        assert!(!plan.has_no_write_evidence());
        let RecoveryPlan::RollBack { frames, end } = plan else {
            panic!("expected rollback, got {plan:?}");
        };
        assert_eq!(frames, all[..1].to_vec());
        assert_eq!(end, PrefixEnd::TornAppend);
    }

    #[test]
    fn a_partial_initial_frame_is_not_a_torn_append() {
        let all = all_frames();
        let mut bytes = bytes_with(&all[..1]);
        bytes.truncate(bytes.len() - 1);
        let plan = recover(&bytes, expectation(TARGET));
        assert!(plan.has_no_write_evidence());
        let RecoveryPlan::RollBack { frames, end } = plan else {
            panic!("expected rollback, got {plan:?}");
        };
        assert!(frames.is_empty());
        assert_eq!(end, PrefixEnd::TornInitialPayload);
    }

    #[test]
    fn a_corrupt_appended_frame_with_complete_frames_after_it_needs_manual() {
        // 前缀之后的追加帧中段损坏，其后仍有完整帧：不能当前缀回放/回滚，否则
        // 后续步骤的写入会失去依据。恢复必须交人工处理并保留记录。
        let all = all_frames();
        let mut bytes = bytes_with(&all[..1]);
        let mut first = Vec::new();
        frame::Frame::encode_into(&all[1], &mut first).expect("编码应成立");
        let mut second = Vec::new();
        frame::Frame::encode_into(&all[2], &mut second).expect("编码应成立");
        let corrupt_at = bytes.len() + 8;
        bytes.extend_from_slice(&first);
        bytes.extend_from_slice(&second);
        bytes[corrupt_at] ^= 0xFF;
        let plan = recover(&bytes, expectation(TARGET));
        assert!(
            matches!(
                plan,
                RecoveryPlan::NeedsManual {
                    why: ManualReason::Frames(_)
                }
            ),
            "中段损坏必须交人工，实际：{plan:?}"
        );
    }

    #[test]
    fn a_corrupt_tail_frame_is_ignored_like_a_truncated_one() {
        // 损坏落在最后一帧（后面没有字节）时仍按截断处理：停在前一条完整帧。
        let all = all_frames();
        let mut bytes = bytes_with(&all[..1]);
        let mut tail = Vec::new();
        frame::Frame::encode_into(&all[2], &mut tail).expect("编码应成立");
        let start = bytes.len();
        bytes.extend_from_slice(&tail);
        bytes[start + 8] ^= 0xFF;
        let plan = recover(&bytes, expectation(TARGET));
        let RecoveryPlan::RollBack { frames, .. } = plan else {
            panic!("expected rollback, got {plan:?}");
        };
        assert_eq!(frames, all[..1].to_vec());
    }

    #[test]
    fn the_target_and_generation_checks_apply_to_every_state() {
        // 四态各自成立时，目标指纹与长度代次的核对仍然独立生效：它们不是
        // "看到终态就跳过"的旁路。
        let cases: Vec<(Vec<Frame>, RecoveryPlan)> = vec![
            (
                Vec::new(),
                RecoveryPlan::RollBack {
                    frames: Vec::new(),
                    end: PrefixEnd::Complete,
                },
            ),
            (
                vec![frame(0, FrameKind::Preimage, false)],
                RecoveryPlan::RollBack {
                    frames: vec![frame(0, FrameKind::Preimage, false)],
                    end: PrefixEnd::Complete,
                },
            ),
            (
                vec![frame(0, FrameKind::Progress, true)],
                RecoveryPlan::Replay {
                    frames: vec![frame(0, FrameKind::Progress, true)],
                    end: PrefixEnd::Complete,
                },
            ),
            (all_frames(), RecoveryPlan::Committed),
        ];
        let other = Fingerprint::strong([0x99; 32]);
        for (frames, expected) in cases {
            let bytes = bytes_with(&frames);
            assert_eq!(
                recover(&bytes, expectation(TARGET)),
                expected,
                "四态必须分开"
            );
            assert!(
                matches!(
                    recover(&bytes, expectation(other)),
                    RecoveryPlan::NeedsManual { .. }
                ),
                "目标指纹不符时必须拒绝"
            );
            let generation = encode(&body_with_generation(3), &frames).expect("编码应成立");
            assert!(
                matches!(
                    recover(&generation, expectation(TARGET)),
                    RecoveryPlan::NeedsManual { .. }
                ),
                "长度代次不符时必须拒绝"
            );
        }
    }

    #[test]
    fn foreign_magic_is_reported_without_reading_frames() {
        let mut bytes = bytes_with(&all_frames());
        bytes[0] = b'Z';
        assert_eq!(
            recover(&bytes, expectation(TARGET)),
            RecoveryPlan::Foreign { magic: *b"ZREC" },
            "首个字节被改写的记录按外来格式报告，且不读后续帧"
        );
    }

    #[test]
    fn another_target_is_needs_manual() {
        let bytes = bytes_with(&all_frames());
        let other = Fingerprint::strong([0x99; 32]);
        assert!(matches!(
            recover(&bytes, expectation(other)),
            RecoveryPlan::NeedsManual { .. }
        ));
    }

    #[test]
    fn a_sequence_gap_is_needs_manual() {
        let gap = vec![frame(1, FrameKind::Preimage, false)];
        let bytes = bytes_with(&gap);
        assert!(matches!(
            recover(&bytes, expectation(TARGET)),
            RecoveryPlan::NeedsManual { .. }
        ));
    }

    #[test]
    fn frames_after_terminal_are_needs_manual() {
        let mut all = all_frames();
        all.push(frame(3, FrameKind::Progress, true));
        let bytes = bytes_with(&all);
        assert!(matches!(
            recover(&bytes, expectation(TARGET)),
            RecoveryPlan::NeedsManual { .. }
        ));
    }

    #[test]
    fn a_declared_record_is_accepted_under_the_same_declared_name() {
        // 同一声明名下的记录可以恢复：声明身份不是设备事实，但同名匹配是文档承诺的
        // `--alias` 能力，不能整类拒掉。
        let mut body = body();
        body.target = Fingerprint::declared("export-a");
        let expectation = RecoveryExpectation::new(Fingerprint::declared("export-a"), TOTAL);
        let bytes = encode(&body, &all_frames()).expect("编码应成立");
        assert!(matches!(
            recover(&bytes, expectation),
            RecoveryPlan::Committed
        ));
    }

    #[test]
    fn attested_and_declared_domains_do_not_match() {
        let declared = Fingerprint::declared("export-a");
        // 记录是设备事实，期望是声明名：域不同，拒绝。
        let bytes = encode(&body(), &all_frames()).expect("编码应成立");
        assert!(matches!(
            recover(&bytes, expectation(declared)),
            RecoveryPlan::NeedsManual {
                why: ManualReason::DifferentTarget
            }
        ));
        // 记录是声明名，期望是设备事实：同样拒绝。
        let mut body = body();
        body.target = declared;
        let bytes = encode(&body, &all_frames()).expect("编码应成立");
        assert!(matches!(
            recover(&bytes, expectation(TARGET)),
            RecoveryPlan::NeedsManual {
                why: ManualReason::DifferentTarget
            }
        ));
    }

    #[test]
    fn an_unusable_fingerprint_is_not_a_carrier_match() {
        let mut body = body();
        body.target = Fingerprint::unusable([0x77; 32]);
        let bytes = encode(&body, &all_frames()).expect("编码应成立");
        assert!(matches!(
            recover(&bytes, expectation(TARGET)),
            RecoveryPlan::NeedsManual {
                why: ManualReason::DifferentTarget
            }
        ));
    }

    /// 一帧的原始字节，供前缀破坏测试定位字段。
    fn payload_of_all_frames() -> Vec<u8> {
        let bytes = encode(&body(), &all_frames()).expect("编码应成立");
        bytes[HEADER_LEN..].to_vec()
    }

    /// 把第一个帧（后面还有完整帧）的某个长度字段向上改大。
    fn corrupt_first_frame(payload: &mut [u8], offset: usize, value: &[u8]) {
        let at = BODY_LEN + offset;
        payload[at..at + value.len()].copy_from_slice(value);
    }

    // 已知残区（DS-1 residual）：这些长度字段上翻与“尾部撕裂”在字节上不可区分，
    // `Frame::parse` 返回 `Incomplete`，`parse_frames` 按截断停下，后续完整帧被
    // 丢弃。测试钉住的是现状，不是正确结论；修复需要独立帧边界，届时这些用例
    // 应改为断言 `NeedsManual`。
    #[test]
    fn a_corrupt_region_count_prefix_frame_is_a_known_residual() {
        let mut payload = payload_of_all_frames();
        corrupt_first_frame(&mut payload, 6, &[0xFF, 0xFF]);
        let (frames, _) = parse_frames(&payload).expect("Incomplete 仍按尾部截断处理");
        assert!(
            frames.is_empty(),
            "已知残区：首个长度字段损坏时后面的完整帧被丢弃"
        );
    }

    #[test]
    fn a_corrupt_data_len_prefix_frame_is_a_known_residual() {
        let mut payload = payload_of_all_frames();
        corrupt_first_frame(&mut payload, 40, &[0xFF, 0xFF, 0xFF, 0xFF]);
        let (frames, _) = parse_frames(&payload).expect("Incomplete 仍按尾部截断处理");
        assert!(
            frames.is_empty(),
            "已知残区：区域 data_len 上翻后后面的完整帧被丢弃"
        );
    }

    #[test]
    fn a_corrupt_intent_len_prefix_frame_is_a_known_residual() {
        let mut payload = payload_of_all_frames();
        corrupt_first_frame(&mut payload, 48, &[0xFF, 0xFF]);
        let (frames, _) = parse_frames(&payload).expect("Incomplete 仍按尾部截断处理");
        assert!(
            frames.is_empty(),
            "已知残区：意图长度上翻后后面的完整帧被丢弃"
        );
    }
}
