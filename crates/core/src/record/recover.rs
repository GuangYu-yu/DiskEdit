//! 记录恢复分类：完整记录给出回滚、续跑或清理结论，其余状态交人工。
//!
//! 目标身份、长度代次、载荷 CRC 与帧序列全部核对后才允许自动动作。恢复器不看
//! 时钟、不读目标，结果只由记录字节与当前指纹决定。

use super::codec::{decode_body, push_frame, validate_preimage_order};
use super::frame::{Frame, FrameError, FrameKind};
use super::header::{HEADER_LEN, HeaderError, RecordHeader};
use super::length_generation;
use super::{BODY_LEN, MAX_PAYLOAD_BYTES};
use crate::fingerprint::Fingerprint;

/// 恢复结论。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Disposition {
    /// 目标上没有本实现的记录。
    Absent,
    /// 已提交记录可以在不回写目标的情况下删除；`permit` 是这项判断的凭据。
    Discard { permit: CleanupPermit },
    /// 完整记录要求写回原像。
    Restore { frames: Vec<Frame> },
    /// 最后一帧已完整落盘但事务未收尾，从该处继续。
    Resume { frames: Vec<Frame> },
    /// 记录不是本实现写下的，拒绝且不读后续帧。
    Foreign { magic: [u8; 4] },
    /// 结构损坏或证据冲突，需要人工。
    Manual { why: ManualReason },
}

/// 恢复记录的唯一分类：由 [`recover`] 结论派生，供回滚、回放、释放与展示共同消费。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RecoveryClass {
    /// 已提交终态：可凭 [`CleanupPermit`] 直接删除记录文件。
    CommittedCleanup,
    /// 非本实现 magic 的外来格式：不读取其帧，由 `release` 免 waiver 归档。
    Foreign,
    /// 携带表区可回滚原像的记录。
    TablePreimages {
        /// 是否含不可逆步骤（数据区或内容步）。
        irreversible: bool,
    },
    /// 带非不可逆可续跑 `RelocationSpec` 意图且尚无表区原像的搬移数据阶段记录。
    RelocationResume {
        /// 是否已有可解码的 24 字节游标进度帧（与搬移会话接手所读的游标同一判据）。
        has_cursor: bool,
    },
    /// 无表区可回滚原像、也不是可续跑搬移意图的其他未终结帧序列。
    NoPreimages {
        /// 是否含不可逆步骤。
        irreversible: bool,
    },
    /// 需人工处理的结论，或空文件。
    Manual,
}

/// 由 [`recover`] 的处置结论推出恢复类别。
pub fn recovery_class(disposition: &Disposition) -> RecoveryClass {
    match disposition {
        Disposition::Discard { .. } => RecoveryClass::CommittedCleanup,
        Disposition::Foreign { .. } => RecoveryClass::Foreign,
        Disposition::Absent | Disposition::Manual { .. } => RecoveryClass::Manual,
        Disposition::Restore { frames } | Disposition::Resume { frames } => {
            let irreversible = frames.iter().any(|frame| frame.irreversible);
            if frames.iter().any(Frame::is_restorable_preimage) {
                RecoveryClass::TablePreimages { irreversible }
            } else if super::resumable_relocation_chunk(frames).is_some() {
                RecoveryClass::RelocationResume {
                    has_cursor: super::last_relocation_cursor(frames).is_some(),
                }
            } else {
                RecoveryClass::NoPreimages { irreversible }
            }
        }
    }
}

/// 可以在不回写目标的情况下删除记录的凭据。
///
/// 字段私有，只有 [`recover`] 看到完整提交终态时才能构造。调用方拿不到构造入口，
/// 就无法把未收尾记录当成可直接删除的记录。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CleanupPermit(());

/// 记录不能被自动归入某个处置结论的原因。
///
/// 用枚举而不是文案：调用方要按原因分流（例如"记录属于别的目标"不能被放弃），
/// 按文案分流的分支会在文案改写时悄悄失效。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ManualReason {
    /// 头 CRC 与计算值不符。
    HeaderCrc,
    /// 字节数不足一个头。
    ShortHeader { needed: usize, actual: usize },
    /// 载荷固定前缀没有完整落盘。
    ShortBody { needed: usize, actual: usize },
    /// 头声明的载荷长度超过实现上限。
    PayloadTooLarge(u32),
    /// 载荷固定前缀的 CRC 不符。
    BodyCrc,
    /// 载荷 CRC 与头声明不符。
    PayloadCrc,
    /// 头部声明的载荷比固定前缀还短：头部本身可疑。
    MalformedLength { declared: usize },
    /// 头部声明的载荷比实际字节更长：载荷未完整落盘。
    ShortPayload { declared: usize, actual: usize },
    /// 记录含有头部声明长度之外的尾随字节。
    TrailingBytes { declared: usize, actual: usize },
    /// 记录自称属于别的目标。
    DifferentTarget,
    /// 记录声明的长度代次与当前目标不符，或为零。
    GenerationMismatch,
    /// 记录可完整解码，却没有携带任何帧：只有登记头与记录体。
    ///
    /// 与 [`Self::Frames`] 分开列出：这条形态证明记录里没有任何操作证据，
    /// 调用方要按命令分流（`release` 可直接放弃，undo/replay 仍拒绝）。
    NoIntentFrame,
    /// 多个可回滚原像代次重叠，无法证明唯一应用顺序。
    OverlappingPreimages,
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
            Self::ShortBody { needed, actual } => write!(
                f,
                "record fixed body is incomplete: need {needed} bytes, got {actual}"
            ),
            Self::PayloadTooLarge(len) => write!(f, "declared payload length {len} is too large"),
            Self::BodyCrc => f.write_str("record fixed body CRC mismatch"),
            Self::PayloadCrc => f.write_str("record payload CRC mismatch"),
            Self::MalformedLength { declared } => write!(
                f,
                "record declares a payload of {declared} bytes, shorter than its fixed prefix"
            ),
            Self::ShortPayload { declared, actual } => write!(
                f,
                "record is shorter than its declared payload: declared {declared} bytes, got {actual}"
            ),
            Self::TrailingBytes { declared, actual } => write!(
                f,
                "record has bytes beyond its declared payload: declared {declared} bytes, got {actual}"
            ),
            Self::DifferentTarget => f.write_str("record targets a different device"),
            Self::GenerationMismatch => {
                f.write_str("record's length generation does not match the target")
            }
            Self::NoIntentFrame => f.write_str("the record contains no intent frame"),
            Self::OverlappingPreimages => {
                f.write_str("the record's preimage generations overlap without a provable order")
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
pub fn recover(bytes: &[u8], expected: RecoveryExpectation) -> Disposition {
    if bytes.is_empty() {
        return Disposition::Absent;
    }
    let header = match RecordHeader::parse(bytes) {
        Ok(header) => header,
        Err(HeaderError::ForeignFormat { magic }) => return Disposition::Foreign { magic },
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
        let len = u32::try_from(available.len()).unwrap_or(MAX_PAYLOAD_BYTES);
        return needs_manual(ManualReason::PayloadTooLarge(len));
    }
    if available.len() < BODY_LEN {
        return needs_manual(ManualReason::ShortBody {
            needed: BODY_LEN,
            actual: available.len(),
        });
    }
    if declared < BODY_LEN {
        return needs_manual(ManualReason::MalformedLength { declared });
    }
    let body = match decode_body(&available[..BODY_LEN]) {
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
    // 声明载荷必须与实际文件载荷逐字节等长：缺失部分或声明之外的尾随字节都可能
    // 包含未认证的写入证据，整条交人工。
    if available.len() < declared {
        return needs_manual(ManualReason::ShortPayload {
            declared,
            actual: available.len(),
        });
    }
    if available.len() > declared {
        return needs_manual(ManualReason::TrailingBytes {
            declared,
            actual: available.len(),
        });
    }
    if crate::table::crc32(&available[..declared]) != header.payload_crc {
        return needs_manual(ManualReason::PayloadCrc);
    }
    let frames = match parse_frames(available) {
        Ok(value) => value,
        Err(why) => return needs_manual(ManualReason::Frames(why)),
    };
    if validate_preimage_order(&frames).is_err() {
        return needs_manual(ManualReason::OverlappingPreimages);
    }
    match frames.last() {
        Some(frame) if frame.kind == FrameKind::Committed => Disposition::Discard {
            permit: CleanupPermit(()),
        },
        Some(frame) if frame.kind == FrameKind::Aborted => Disposition::Restore { frames },
        Some(frame) if frame.completed => Disposition::Resume { frames },
        Some(_) => Disposition::Restore { frames },
        // 有 body、无帧：记录可完整解码但不含任何操作证据。用专条原因与坏帧
        // 区分——release 据此直接放行，undo/replay 仍按 Manual 拒绝。
        None => Disposition::Manual {
            why: ManualReason::NoIntentFrame,
        },
    }
}

/// 严格解析声明载荷内的全部帧；不完整帧、坏 CRC 或非法帧序列使整条记录转人工。
fn parse_frames(payload: &[u8]) -> Result<Vec<Frame>, String> {
    let mut frames: Vec<Frame> = Vec::new();
    let mut offset = BODY_LEN;
    while offset < payload.len() {
        let (frame, used) = Frame::parse(&payload[offset..]).map_err(|error| match &error {
            FrameError::CrcMismatch { .. } => format!("frame at offset {offset} has a bad CRC"),
            FrameError::UnknownKind(byte) => {
                format!("unknown frame kind {byte} with a valid frame CRC")
            }
            FrameError::ReservedFlags(flags) => {
                format!("frame flags {flags:#04x} set reserved bits")
            }
            FrameError::Incomplete
            | FrameError::TooManyRegions
            | FrameError::IntentTooLong
            | FrameError::PreimageLengthMismatch
            | FrameError::PostimageLengthMismatch
            | FrameError::PreimageTooLarge
            | FrameError::ZeroLengthPreimage
            | FrameError::RegionOverlap
            | FrameError::RegionGeometry { .. }
            | FrameError::RegionDigestMismatch => error.to_string(),
        })?;
        push_frame(&mut frames, frame).map_err(|error| error.to_string())?;
        offset += used;
    }
    Ok(frames)
}

fn needs_manual(why: ManualReason) -> Disposition {
    Disposition::Manual { why }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::record::RecordBody;
    use crate::record::frame::Preimage;
    use crate::record::seal;
    use crate::record::{encode, length_generation};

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
        let data = vec![seq as u8; 1024];
        Frame {
            seq,
            kind,
            completed,
            irreversible: false,
            intent: b"step".to_vec(),
            regions: vec![Preimage {
                offset: 2048 + u64::from(seq) * 1024,
                len: 1024,
                digest: seal::content_digest16(&data),
                data,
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

    fn wrap_payload(payload: &[u8]) -> Vec<u8> {
        let header = crate::record::RecordHeader::of_payload(payload).expect("头可编码");
        let mut bytes = header.to_bytes().to_vec();
        bytes.extend_from_slice(payload);
        bytes
    }

    fn bytes_with_raw_frames(frames: &[Frame]) -> Vec<u8> {
        let mut payload = Vec::new();
        crate::record::codec::encode_body(&body(), &mut payload);
        for frame in frames {
            payload.extend_from_slice(&appended(frame));
        }
        wrap_payload(&payload)
    }

    #[test]
    fn a_generation_that_is_zero_or_differs_from_the_target_is_not_replayed() {
        // 零代次是没有长度证据的保留值，非零但不等于当前目标重算值的代次同样不成立：
        // 两者都按需要人工处理拒绝，而不是照常回滚或重放。
        let bytes = encode(&body_with_generation(0), &all_frames()).expect("编码应成立");
        assert!(matches!(
            recover(&bytes, expectation(TARGET)),
            Disposition::Manual {
                why: ManualReason::GenerationMismatch
            }
        ));
        let bytes = encode(&body_with_generation(3), &all_frames()).expect("编码应成立");
        assert!(matches!(
            recover(&bytes, expectation(TARGET)),
            Disposition::Manual {
                why: ManualReason::GenerationMismatch
            }
        ));
    }

    #[test]
    fn empty_bytes_is_absent() {
        assert_eq!(recover(&[], expectation(TARGET)), Disposition::Absent);
    }

    #[test]
    fn committed_record_needs_only_cleanup() {
        let bytes = bytes_with(&all_frames());
        assert_eq!(
            recover(&bytes, expectation(TARGET)),
            Disposition::Discard {
                permit: CleanupPermit(()),
            }
        );
        let decoded = crate::record::decode(&bytes).expect("记录可解码");
        let expected = body();
        assert!(decoded.body.target.matches(expected.target));
        assert_eq!(decoded.body.length_generation, expected.length_generation);
        assert_eq!(decoded.body.plan_digest, expected.plan_digest);
    }

    #[test]
    fn a_record_ending_in_a_completed_frame_is_resumed() {
        let all = all_frames();
        let bytes = bytes_with(&all[..2]);
        match recover(&bytes, expectation(TARGET)) {
            Disposition::Resume { frames, .. } => assert_eq!(frames, all[..2].to_vec()),
            Disposition::Absent
            | Disposition::Discard { .. }
            | Disposition::Restore { .. }
            | Disposition::Foreign { .. }
            | Disposition::Manual { .. } => panic!("expected replay"),
        }
    }

    #[test]
    fn a_record_ending_in_an_uncompleted_preimage_is_restored() {
        let all = all_frames();
        let bytes = bytes_with(&all[..1]);
        match recover(&bytes, expectation(TARGET)) {
            Disposition::Restore { frames, .. } => assert_eq!(frames, all[..1].to_vec()),
            Disposition::Absent
            | Disposition::Discard { .. }
            | Disposition::Resume { .. }
            | Disposition::Foreign { .. }
            | Disposition::Manual { .. } => panic!("expected rollback"),
        }
    }

    #[test]
    fn truncation_never_issues_a_cleanup_permit() {
        let bytes = bytes_with(&all_frames());
        for cut in 0..bytes.len() {
            let first = recover(&bytes[..cut], expectation(TARGET));
            let second = recover(&bytes[..cut], expectation(TARGET));
            assert_eq!(first, second, "cut {cut} must be deterministic");
            if cut >= HEADER_LEN {
                assert!(
                    matches!(first, Disposition::Manual { .. }),
                    "cut {cut} is incomplete and must not be cleaned, replayed, or rolled back automatically: {first:?}"
                );
            }
        }
        assert!(matches!(
            recover(&bytes, expectation(TARGET)),
            Disposition::Discard { .. }
        ));
    }

    #[test]
    fn a_file_truncated_after_a_completed_frame_still_needs_manual() {
        let all = all_frames();
        let mut bytes = bytes_with(&all[..2]);
        bytes.pop();
        assert!(matches!(
            recover(&bytes, expectation(TARGET)),
            Disposition::Manual {
                why: ManualReason::ShortPayload { .. }
            }
        ));
    }

    /// 阶段身份写在意图帧里：记录可以先由不可逆阶段建立，再补一条非不可逆意图。
    fn staged_frames() -> Vec<Frame> {
        vec![
            Frame {
                seq: 0,
                kind: FrameKind::Intent,
                completed: false,
                irreversible: true,
                intent: b"filesystem".to_vec(),
                regions: Vec::new(),
            },
            Frame {
                seq: 1,
                kind: FrameKind::Intent,
                completed: false,
                irreversible: false,
                intent: b"write-table".to_vec(),
                regions: Vec::new(),
            },
            Frame {
                seq: 2,
                kind: FrameKind::Preimage,
                completed: true,
                irreversible: false,
                intent: Vec::new(),
                regions: vec![Preimage {
                    offset: 6144,
                    len: 1024,
                    digest: seal::content_digest16(&[0x22; 1024]),
                    data: vec![0x22; 1024],
                    after: Vec::new(),
                }],
            },
            Frame {
                seq: 3,
                kind: FrameKind::Progress,
                completed: true,
                irreversible: false,
                intent: Vec::new(),
                regions: Vec::new(),
            },
        ]
    }

    #[test]
    fn a_second_intent_frame_does_not_stop_the_record_from_being_parsed() {
        // 首帧是不可逆意图、第二帧才是表写意图：这类记录的帧序列照常解析，
        // 末帧完成且非终态时从最后一帧续跑。
        let frames = staged_frames();
        let bytes = bytes_with(&frames);
        match recover(&bytes, expectation(TARGET)) {
            Disposition::Resume { frames: decoded } => assert_eq!(decoded, frames),
            Disposition::Absent
            | Disposition::Discard { .. }
            | Disposition::Restore { .. }
            | Disposition::Foreign { .. }
            | Disposition::Manual { .. } => panic!("expected replay of the staged record"),
        }
    }

    #[test]
    fn a_short_body_prefix_and_a_short_declared_payload_are_distinguished() {
        let bytes = bytes_with(&all_frames());
        let body_cut = HEADER_LEN + BODY_LEN - 1;
        assert!(matches!(
            recover(&bytes[..body_cut], expectation(TARGET)),
            Disposition::Manual {
                why: ManualReason::ShortBody { .. }
            }
        ));
        let payload_cut = HEADER_LEN + BODY_LEN + 1;
        assert!(matches!(
            recover(&bytes[..payload_cut], expectation(TARGET)),
            Disposition::Manual {
                why: ManualReason::ShortPayload { .. }
            }
        ));
    }

    #[test]
    fn a_partial_initial_frame_needs_manual_recovery() {
        let all = all_frames();
        let mut bytes = bytes_with(&all[..1]);
        bytes.truncate(bytes.len() - 1);
        let plan = recover(&bytes, expectation(TARGET));
        assert!(
            matches!(plan, Disposition::Manual { .. }),
            "初始登记残缺时不能证明后续没有写入：{plan:?}"
        );
    }

    #[test]
    fn a_corrupt_middle_frame_needs_manual_even_when_later_frames_are_intact() {
        let all = all_frames();
        let mut payload = Vec::new();
        crate::record::codec::encode_body(&body(), &mut payload);
        let mut first = appended(&all[0]);
        payload.append(&mut first);
        let mut middle = appended(&all[1]);
        let last = middle.len() - 1;
        middle[last] ^= 0xFF;
        payload.append(&mut middle);
        payload.extend_from_slice(&appended(&all[2]));
        let bytes = wrap_payload(&payload);
        let plan = recover(&bytes, expectation(TARGET));
        assert!(
            matches!(
                plan,
                Disposition::Manual {
                    why: ManualReason::Frames(_)
                }
            ),
            "中段损坏必须交人工，实际：{plan:?}"
        );
    }

    #[test]
    fn a_corrupt_last_frame_needs_manual_recovery() {
        let mut bytes = bytes_with(&all_frames());
        let last = bytes.len() - 1;
        bytes[last] ^= 0xFF;
        let plan = recover(&bytes, expectation(TARGET));
        assert!(
            matches!(
                plan,
                Disposition::Manual {
                    why: ManualReason::PayloadCrc
                }
            ),
            "{plan:?}"
        );
    }

    #[test]
    fn the_target_and_generation_checks_apply_to_every_state() {
        // 各类记录的目标指纹与长度代次核对独立生效，终态也不例外。
        let cases: Vec<(Vec<Frame>, Disposition)> = vec![
            (
                Vec::new(),
                Disposition::Manual {
                    why: ManualReason::NoIntentFrame,
                },
            ),
            (
                vec![frame(0, FrameKind::Preimage, false)],
                Disposition::Restore {
                    frames: vec![frame(0, FrameKind::Preimage, false)],
                },
            ),
            (
                vec![frame(0, FrameKind::Progress, true)],
                Disposition::Resume {
                    frames: vec![frame(0, FrameKind::Progress, true)],
                },
            ),
            (
                all_frames(),
                Disposition::Discard {
                    permit: CleanupPermit(()),
                },
            ),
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
                    Disposition::Manual { .. }
                ),
                "目标指纹不符时必须拒绝"
            );
            let generation = encode(&body_with_generation(3), &frames).expect("编码应成立");
            assert!(
                matches!(
                    recover(&generation, expectation(TARGET)),
                    Disposition::Manual { .. }
                ),
                "长度代次不符时必须拒绝"
            );
        }
    }

    #[test]
    fn foreign_magic_is_reported_without_reading_frames() {
        let mut bytes = bytes_with(&all_frames());
        bytes[..4].copy_from_slice(b"XREC");
        assert_eq!(
            recover(&bytes, expectation(TARGET)),
            Disposition::Foreign { magic: *b"XREC" },
            "非本格式标识的记录按外来格式报告，且不读后续帧"
        );
    }

    #[test]
    fn another_target_is_needs_manual() {
        let bytes = bytes_with(&all_frames());
        let other = Fingerprint::strong([0x99; 32]);
        assert!(matches!(
            recover(&bytes, expectation(other)),
            Disposition::Manual { .. }
        ));
    }

    #[test]
    fn a_sequence_gap_is_needs_manual() {
        let bytes = bytes_with_raw_frames(&[frame(1, FrameKind::Preimage, false)]);
        assert!(matches!(
            recover(&bytes, expectation(TARGET)),
            Disposition::Manual {
                why: ManualReason::Frames(_)
            }
        ));
    }

    #[test]
    fn frames_after_terminal_are_needs_manual() {
        let mut all = all_frames();
        all.push(frame(3, FrameKind::Progress, true));
        let bytes = bytes_with_raw_frames(&all);
        assert!(matches!(
            recover(&bytes, expectation(TARGET)),
            Disposition::Manual {
                why: ManualReason::Frames(_)
            }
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
            Disposition::Discard { .. }
        ));
    }

    #[test]
    fn attested_and_declared_domains_do_not_match() {
        let declared = Fingerprint::declared("export-a");
        // 记录是设备事实，期望是声明名：域不同，拒绝。
        let bytes = encode(&body(), &all_frames()).expect("编码应成立");
        assert!(matches!(
            recover(&bytes, expectation(declared)),
            Disposition::Manual {
                why: ManualReason::DifferentTarget
            }
        ));
        // 记录是声明名，期望是设备事实：同样拒绝。
        let mut body = body();
        body.target = declared;
        let bytes = encode(&body, &all_frames()).expect("编码应成立");
        assert!(matches!(
            recover(&bytes, expectation(TARGET)),
            Disposition::Manual {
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
            Disposition::Manual {
                why: ManualReason::DifferentTarget
            }
        ));
    }

    /// 把一帧编码成单帧字节序列。
    fn appended(frame: &Frame) -> Vec<u8> {
        let mut bytes = Vec::new();
        frame.encode_into(&mut bytes).expect("编码应成立");
        bytes
    }

    #[test]
    fn corrupting_the_declared_payload_fails_the_payload_crc() {
        // 声明载荷整体受载荷 CRC 保护：任何一个载荷字节被改，恢复器在
        // 解析帧之前就判为需要人工。
        let mut bytes = bytes_with(&all_frames());
        bytes[HEADER_LEN + BODY_LEN + 8] ^= 0xFF;
        assert!(matches!(
            recover(&bytes, expectation(TARGET)),
            Disposition::Manual {
                why: ManualReason::PayloadCrc
            }
        ));
    }

    #[test]
    fn an_undeclared_partial_frame_needs_manual_recovery() {
        let all = all_frames();
        let mut bytes = bytes_with(&all[..2]);
        let mut tail = appended(&all[2]);
        tail.truncate(tail.len() - 1);
        bytes.extend_from_slice(&tail);
        let plan = recover(&bytes, expectation(TARGET));
        assert!(
            matches!(
                plan,
                Disposition::Manual {
                    why: ManualReason::TrailingBytes { .. }
                }
            ),
            "{plan:?}"
        );
    }

    #[test]
    fn a_corrupt_frame_length_inside_the_declared_payload_needs_manual_recovery() {
        let mut payload = Vec::new();
        crate::record::codec::encode_body(&body(), &mut payload);
        payload.extend_from_slice(&appended(&frame(0, FrameKind::Preimage, true)));
        let mut progress = appended(&frame(1, FrameKind::Progress, true));
        progress[6..8].copy_from_slice(&[0xFF, 0xFF]);
        payload.extend_from_slice(&progress);
        payload.extend_from_slice(&appended(&frame(2, FrameKind::Committed, true)));
        let bytes = wrap_payload(&payload);
        let plan = recover(&bytes, expectation(TARGET));
        assert!(
            matches!(
                plan,
                Disposition::Manual {
                    why: ManualReason::Frames(_)
                }
            ),
            "{plan:?}"
        );
    }

    /// 可续跑搬移意图的几何快照；首帧 Intent 携带它。
    fn resumable_spec() -> Vec<u8> {
        crate::record::RelocationSpec {
            resumable: true,
            source_lba: 2048,
            sectors: 1024,
            dest_lba: 8192,
            chunk: 64 * 512,
            sector_size: 512,
            disk_len: TOTAL,
        }
        .encode()
    }

    /// 意图帧；`intent` 决定记录的类型。
    fn intent_frame(intent: Vec<u8>) -> Frame {
        Frame {
            seq: 0,
            kind: FrameKind::Intent,
            completed: false,
            irreversible: false,
            intent,
            regions: Vec::new(),
        }
    }

    /// 进度帧；序号沿用 `seq`。
    fn progress_frame(seq: u32) -> Frame {
        Frame {
            seq,
            kind: FrameKind::Progress,
            completed: true,
            irreversible: true,
            intent: vec![0xAB; 24],
            regions: Vec::new(),
        }
    }

    #[test]
    fn any_bytes_after_the_declared_payload_need_manual_even_for_relocation() {
        let intent = intent_frame(resumable_spec());
        let progress = progress_frame(1);
        let mut torn = bytes_with(&[intent.clone(), progress.clone()]);
        let mut partial = appended(&progress_frame(2));
        partial.truncate(partial.len() - 1);
        torn.extend_from_slice(&partial);
        assert!(
            matches!(
                recover(&torn, expectation(TARGET)),
                Disposition::Manual { .. }
            ),
            "声明长度后的残片不得续跑"
        );

        let mut complete = bytes_with(&[intent, progress]);
        complete.extend_from_slice(&appended(&progress_frame(2)));
        assert!(
            matches!(
                recover(&complete, expectation(TARGET)),
                Disposition::Manual { .. }
            ),
            "声明长度后的完整帧同样超出载荷声明"
        );

        let mut truncated = bytes_with(&[intent_frame(resumable_spec()), progress_frame(1)]);
        truncated.pop();
        assert!(matches!(
            recover(&truncated, expectation(TARGET)),
            Disposition::Manual { .. }
        ));
    }

    #[test]
    fn foreign_magic_is_foreign_before_header_crc_checks() {
        let mut bytes = bytes_with(&all_frames());
        bytes[..4].copy_from_slice(b"ZZZZ");
        assert_eq!(
            recover(&bytes, expectation(TARGET)),
            Disposition::Foreign { magic: *b"ZZZZ" }
        );
    }

    fn with_magic(mut bytes: Vec<u8>, magic: &[u8; 4]) -> Vec<u8> {
        bytes[..4].copy_from_slice(magic);
        let crc = crate::table::crc32(&bytes[..12]);
        bytes[12..16].copy_from_slice(&crc.to_le_bytes());
        bytes
    }

    #[test]
    fn drec_magic_with_payload_length_mismatch_is_manual_never_foreign_or_resumed() {
        let frames = [intent_frame(resumable_spec()), progress_frame(1)];
        let intact = with_magic(bytes_with(&frames), b"DREC");
        let declared = intact.len() - HEADER_LEN;
        assert!(crate::record::decode(&intact).is_ok());
        assert!(matches!(
            recover(&intact, expectation(TARGET)),
            Disposition::Resume { .. }
        ));

        let mut trailing = intact.clone();
        trailing.extend_from_slice(&appended(&progress_frame(2)));
        assert!(matches!(
            crate::record::decode(&trailing),
            Err(crate::record::RecordError::PayloadLengthMismatch { .. })
        ));
        assert_eq!(
            recover(&trailing, expectation(TARGET)),
            Disposition::Manual {
                why: ManualReason::TrailingBytes {
                    declared,
                    actual: trailing.len() - HEADER_LEN,
                }
            }
        );

        let mut short = intact;
        short.pop();
        assert!(matches!(
            crate::record::decode(&short),
            Err(crate::record::RecordError::PayloadLengthMismatch { .. })
        ));
        assert_eq!(
            recover(&short, expectation(TARGET)),
            Disposition::Manual {
                why: ManualReason::ShortPayload {
                    declared,
                    actual: short.len() - HEADER_LEN,
                }
            }
        );
    }

    #[test]
    fn recovery_class_separates_cursor_relocation_table_preimages_and_terminal_states() {
        let mut progress = progress_frame(1);
        progress.intent = super::super::encode_relocation_cursor(1, [0xAB; 16]);
        let cursor_bytes = bytes_with(&[intent_frame(resumable_spec()), progress]);
        let cursor_disposition = recover(&cursor_bytes, expectation(TARGET));
        assert_eq!(
            recovery_class(&cursor_disposition),
            crate::record::RecoveryClass::RelocationResume { has_cursor: true }
        );

        let intent_only = bytes_with(&[intent_frame(resumable_spec())]);
        assert_eq!(
            recovery_class(&recover(&intent_only, expectation(TARGET))),
            crate::record::RecoveryClass::RelocationResume { has_cursor: false }
        );

        let mut table = frame(2, FrameKind::Preimage, true);
        table.regions[0].after = vec![0x77; 1024];
        let with_table = bytes_with(&[
            intent_frame(resumable_spec()),
            {
                let mut p = progress_frame(1);
                p.intent = super::super::encode_relocation_cursor(1, [0xAB; 16]);
                p
            },
            table,
        ]);
        assert_eq!(
            recovery_class(&recover(&with_table, expectation(TARGET))),
            crate::record::RecoveryClass::TablePreimages { irreversible: true },
            "一旦登记表原像就不属于数据阶段游标续跑类"
        );

        let committed = bytes_with(&all_frames());
        assert_eq!(
            recovery_class(&recover(&committed, expectation(TARGET))),
            crate::record::RecoveryClass::CommittedCleanup
        );
        assert_eq!(
            recovery_class(&Disposition::Foreign { magic: *b"ZZZZ" }),
            crate::record::RecoveryClass::Foreign
        );
    }

    #[test]
    fn short_non_drec_prefixes_recover_as_foreign_while_drec_prefixes_stay_manual() {
        for len in [4usize, 15] {
            assert_eq!(
                recover(&vec![b'Z'; len], expectation(TARGET)),
                Disposition::Foreign { magic: *b"ZZZZ" }
            );
        }
        for len in 1..4 {
            assert!(matches!(
                recover(&vec![b'D'; len], expectation(TARGET)),
                Disposition::Manual {
                    why: ManualReason::ShortHeader { actual, .. }
                } if actual == len
            ));
        }
        let drec_partial = &b"DREC00000000"[..10];
        assert!(matches!(
            recover(drec_partial, expectation(TARGET)),
            Disposition::Manual {
                why: ManualReason::ShortHeader { actual: 10, .. }
            }
        ));
    }
}
