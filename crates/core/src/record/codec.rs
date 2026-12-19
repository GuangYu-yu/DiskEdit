//! 记录的整体编解码：头、载荷与帧序列。
//!
//! 当前写者经头部声明的长度与 CRC 覆盖 [`encode`] 写入的全部帧，并整文件替换
//! 记录。头长度只覆盖初始前缀的记录按声明前缀及其后的完整帧解析：声明长度之后的
//! 完整帧由 [`Frame::parse`] 逐帧校验自己的 CRC，损坏帧不会被当成完整帧接受。
//! `decode` 要求记录完整，末尾不足一帧的残片报
//! [`RecordError::IncompleteTail`]；`decode_prefix` 解码到最后一个完整帧并报告其后的
//! 残尾字节数。残尾是否可续由恢复层按记录类型判定，见 [`mod@super::recover`]。

use super::frame::{Frame, FrameError, trailing_is_single_truncated_frame};
use super::header::{HEADER_LEN, HeaderError, RecordHeader};
use super::{BODY_LEN, MAX_PAYLOAD_BYTES, RecordBody};
use crate::fingerprint::Fingerprint;
use crate::region::Region;
use crate::table::crc32;

/// 一份完整解码的记录。
#[derive(Clone, Debug)]
pub struct DecodedRecord {
    pub body: RecordBody,
    pub frames: Vec<Frame>,
}

/// 严格前缀的解码结果：完整帧之后还可以有未成帧的残尾。
#[derive(Clone, Debug)]
pub struct DecodedPrefix {
    pub body: RecordBody,
    pub frames: Vec<Frame>,
    /// 最后一个完整帧之后的字节数；为零表示记录完整。
    pub trailing: usize,
    /// 残尾恰好是一个合法帧被物理 EOF 截断的前缀，且不藏有完整帧；完整记录为假。
    pub tail_is_single_truncated_frame: bool,
}

/// 记录编解码失败的原因。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RecordError {
    /// 字节数不足。
    TooShort { needed: usize, actual: usize },
    /// 标识不是本实现的格式。
    ForeignFormat { magic: [u8; 4] },
    /// 头 CRC 与计算值不符。
    HeaderCrcMismatch,
    /// 载荷 CRC 与计算值不符。
    PayloadCrcMismatch,
    /// 载荷声明长度超过实现上限。
    PayloadTooLarge(u32),
    /// 载荷前缀自身的 CRC 不符。
    BodyCrcMismatch,
    /// 指纹来源标记含有未定义位。
    ReservedFingerprintFlags(u8),
    /// 头部声明的载荷前缀没有完整落盘。
    IncompletePrefix,
    /// 最后一个完整帧之后还有不足一帧的残片。
    IncompleteTail,
    /// 帧 CRC 不符。
    FrameCrcMismatch { seq: u32 },
    /// 帧序号不连续。
    FrameSequence { expected: u32, actual: u32 },
    /// 帧类型不属于本实现。
    UnknownFrameKind(u8),
    /// 帧标记位含有未定义位。
    ReservedFrameFlags(u8),
    /// 终态帧之后仍有帧。
    FramesAfterTerminal,
    /// 帧数超出 `u32` 序号空间。
    TooManyFrames,
    /// 意图长度超出 `u16`。
    IntentTooLong,
    /// 区间数超出 `u16`。
    TooManyRegions,
    /// 原像长度与区间长度不一致。
    PreimageLengthMismatch,
    /// 写后字节与原像不等长。
    PostimageLengthMismatch,
    /// 原像字节数超出 `u32`。
    PreimageTooLarge,
    /// 区间几何倒置或溢出地址空间。
    RegionGeometry { offset: u64, len: u64 },
    /// 可回滚原像帧声明了零长度区间。
    ZeroLengthPreimage,
    /// 同一帧内的区间互相重叠。
    RegionOverlap,
    /// 多个可回滚原像代次的区间重叠，无法证明唯一应用顺序。
    OverlappingPreimages,
    /// 区间摘要与原像字节重算结果不符。
    RegionDigestMismatch,
}

impl std::fmt::Display for RecordError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::TooShort { needed, actual } => {
                write!(f, "record is too short: need {needed} bytes, have {actual}")
            }
            Self::ForeignFormat { magic } => write!(f, "record magic {magic:02x?} is not ours"),
            Self::HeaderCrcMismatch => f.write_str("record header CRC does not match"),
            Self::PayloadCrcMismatch => f.write_str("record payload CRC does not match"),
            Self::PayloadTooLarge(len) => {
                write!(f, "record payload length {len} exceeds the limit")
            }
            Self::BodyCrcMismatch => f.write_str("record body CRC does not match"),
            Self::ReservedFingerprintFlags(flags) => write!(
                f,
                "record fingerprint flags {flags:#04x} carry undefined bits"
            ),
            Self::IncompletePrefix => {
                f.write_str("record is shorter than its declared payload prefix")
            }
            Self::IncompleteTail => f.write_str("record has an incomplete tail"),
            Self::FrameCrcMismatch { seq } => write!(f, "record frame {seq} CRC does not match"),
            Self::FrameSequence { expected, actual } => {
                write!(
                    f,
                    "record frame {actual} appears where {expected} was expected"
                )
            }
            Self::UnknownFrameKind(kind) => write!(f, "record frame kind {kind} is not known"),
            Self::ReservedFrameFlags(flags) => {
                write!(f, "record frame flags {flags:#04x} carry undefined bits")
            }
            Self::FramesAfterTerminal => f.write_str("record continues after a terminal frame"),
            Self::TooManyFrames => {
                f.write_str("record has more frames than the sequence can address")
            }
            Self::IntentTooLong => f.write_str("record intent text is too long"),
            Self::TooManyRegions => f.write_str("record frame declares too many regions"),
            Self::PreimageLengthMismatch => {
                f.write_str("record preimage length does not match its region")
            }
            Self::PostimageLengthMismatch => {
                f.write_str("record postimage length does not match its preimage")
            }
            Self::PreimageTooLarge => f.write_str("record preimage exceeds the size limit"),
            Self::RegionGeometry { offset, len } => write!(
                f,
                "record region [{offset}, +{len}) is inverted or overflows the address space"
            ),
            Self::ZeroLengthPreimage => {
                f.write_str("record restorable preimage covers an empty region")
            }
            Self::RegionOverlap => f.write_str("record frame regions overlap within one frame"),
            Self::OverlappingPreimages => {
                f.write_str("record preimage generations overlap and have no provable order")
            }
            Self::RegionDigestMismatch => {
                f.write_str("record region digest does not match its preimage bytes")
            }
        }
    }
}

impl From<HeaderError> for RecordError {
    fn from(error: HeaderError) -> Self {
        match error {
            HeaderError::TooShort { needed, actual } => Self::TooShort { needed, actual },
            HeaderError::ForeignFormat { magic } => Self::ForeignFormat { magic },
            HeaderError::HeaderCrcMismatch => Self::HeaderCrcMismatch,
            HeaderError::PayloadTooLarge(len) => Self::PayloadTooLarge(len),
        }
    }
}

impl From<FrameError> for RecordError {
    fn from(error: FrameError) -> Self {
        match error {
            FrameError::Incomplete => Self::IncompleteTail,
            FrameError::CrcMismatch { seq, .. } => Self::FrameCrcMismatch { seq },
            FrameError::UnknownKind(byte) => Self::UnknownFrameKind(byte),
            FrameError::ReservedFlags(flags) => Self::ReservedFrameFlags(flags),
            FrameError::TooManyRegions => Self::TooManyRegions,
            FrameError::IntentTooLong => Self::IntentTooLong,
            FrameError::PreimageLengthMismatch => Self::PreimageLengthMismatch,
            FrameError::PostimageLengthMismatch => Self::PostimageLengthMismatch,
            FrameError::PreimageTooLarge => Self::PreimageTooLarge,
            FrameError::RegionGeometry { offset, len } => Self::RegionGeometry { offset, len },
            FrameError::ZeroLengthPreimage => Self::ZeroLengthPreimage,
            FrameError::RegionOverlap => Self::RegionOverlap,
            FrameError::RegionDigestMismatch => Self::RegionDigestMismatch,
        }
    }
}

/// 编码一份完整记录。载荷超过上限、帧序列不合法或帧字段越界时返回错误。
pub fn encode(body: &RecordBody, frames: &[Frame]) -> Result<Vec<u8>, RecordError> {
    validate_sequence(frames)?;
    validate_preimage_order(frames)?;
    let mut payload = Vec::new();
    encode_body(body, &mut payload);
    for frame in frames {
        frame.encode_into(&mut payload)?;
    }
    let header =
        RecordHeader::of_payload(&payload).ok_or(RecordError::PayloadTooLarge(u32::MAX))?;
    let mut out = Vec::with_capacity(HEADER_LEN + payload.len());
    out.extend_from_slice(&header.to_bytes());
    out.extend_from_slice(&payload);
    Ok(out)
}

/// 编码单帧，供构造头长度只覆盖初始前缀的记录样本与帧级测试；帧字段越界时返回错误。
pub fn encode_frame(frame: &Frame) -> Result<Vec<u8>, RecordError> {
    let mut out = Vec::new();
    frame.encode_into(&mut out)?;
    Ok(out)
}

/// 解码一份记录：前缀 CRC 成立后，按帧线性解析到文件末尾。
///
/// 任何不完整的输入都报错，包括声明前缀不足、末尾不足一帧的残片，以及完整帧的
/// CRC、序号或终态之后的帧有问题；解码不会停在最后一个完整帧处给出"前缀可用"
/// 的结论。
pub fn decode(bytes: &[u8]) -> Result<DecodedRecord, RecordError> {
    let decoded = decode_prefix(bytes)?;
    if decoded.trailing > 0 {
        return Err(RecordError::IncompleteTail);
    }
    Ok(DecodedRecord {
        body: decoded.body,
        frames: decoded.frames,
    })
}

/// 解码到最后一个完整帧，并报告其后的残尾字节数。
///
/// 头长度只覆盖初始前缀的记录也按实际字节逐帧解析；每个完整帧的 CRC 与序号都要
/// 成立。末尾不足一帧的残片只计为 `trailing`，不当作错误。
pub fn decode_prefix(bytes: &[u8]) -> Result<DecodedPrefix, RecordError> {
    let header = RecordHeader::parse(bytes)?;
    let available = &bytes[HEADER_LEN..];
    let declared = header.payload_len as usize;
    if available.len() < declared {
        return Err(RecordError::IncompletePrefix);
    }
    if available.len() > MAX_PAYLOAD_BYTES as usize {
        let declared = u32::try_from(available.len())
            .map_err(|_| RecordError::PayloadTooLarge(MAX_PAYLOAD_BYTES))?;
        return Err(RecordError::PayloadTooLarge(declared));
    }
    if crc32(&available[..declared]) != header.payload_crc {
        return Err(RecordError::PayloadCrcMismatch);
    }
    let body = decode_body(&available[..declared])?;
    let mut frames = Vec::new();
    let mut offset = BODY_LEN;
    while offset < available.len() {
        match Frame::parse(&available[offset..]) {
            Ok((frame, used)) => {
                push_frame(&mut frames, frame)?;
                offset += used;
            }
            Err(FrameError::Incomplete) => break,
            Err(error) => return Err(error.into()),
        }
    }
    validate_preimage_order(&frames)?;
    let trailing = available.len() - offset;
    Ok(DecodedPrefix {
        body,
        frames,
        trailing,
        tail_is_single_truncated_frame: trailing > 0
            && trailing_is_single_truncated_frame(&available[offset..]),
    })
}

// accepted-residual: D-CRC — 记录三段校验用 CRC32，只检偶然位翻转、不抗刻意改写后重算。
/// 写出载荷固定前缀。
pub fn encode_body(body: &RecordBody, out: &mut Vec<u8>) {
    let start = out.len();
    out.extend_from_slice(&body.target.bytes());
    out.push(body.target.source_flags());
    out.extend_from_slice(&body.length_generation.to_le_bytes());
    out.extend_from_slice(&body.plan_digest);
    let crc = crc32(&out[start..]);
    out.extend_from_slice(&crc.to_le_bytes());
}

/// 解析载荷固定前缀并校验其 CRC。
pub fn decode_body(payload: &[u8]) -> Result<RecordBody, RecordError> {
    if payload.len() < BODY_LEN {
        return Err(RecordError::TooShort {
            needed: BODY_LEN,
            actual: payload.len(),
        });
    }
    let crc_at = BODY_LEN - 4;
    let stored = u32::from_le_bytes([
        payload[crc_at],
        payload[crc_at + 1],
        payload[crc_at + 2],
        payload[crc_at + 3],
    ]);
    if crc32(&payload[..crc_at]) != stored {
        return Err(RecordError::BodyCrcMismatch);
    }
    let mut fingerprint = [0u8; 32];
    fingerprint.copy_from_slice(&payload[..32]);
    let mut plan_digest = [0u8; 32];
    plan_digest.copy_from_slice(&payload[41..73]);
    let target = Fingerprint::from_persisted(fingerprint, payload[32])
        .ok_or(RecordError::ReservedFingerprintFlags(payload[32]))?;
    Ok(RecordBody {
        target,
        length_generation: u64::from_le_bytes([
            payload[33],
            payload[34],
            payload[35],
            payload[36],
            payload[37],
            payload[38],
            payload[39],
            payload[40],
        ]),
        plan_digest,
    })
}

/// 校验下一帧能否接入现有序列；序号从 0 起连续，终态帧之后不得再有帧。
fn check_next(frames: &[Frame], frame: &Frame) -> Result<(), RecordError> {
    let expected = u32::try_from(frames.len()).map_err(|_| RecordError::TooManyFrames)?;
    if frame.seq != expected {
        return Err(RecordError::FrameSequence {
            expected,
            actual: frame.seq,
        });
    }
    if frames
        .last()
        .is_some_and(|previous| previous.kind.is_terminal())
    {
        return Err(RecordError::FramesAfterTerminal);
    }
    Ok(())
}

/// 把一帧接入序列并完成连续性与终态检查。
pub fn push_frame(frames: &mut Vec<Frame>, frame: Frame) -> Result<(), RecordError> {
    check_next(frames, &frame)?;
    frames.push(frame);
    Ok(())
}

/// 多个可回滚原像代次之间不得有区间重叠。
///
/// 可回滚原像只有按帧序应用才有确定结果；重叠代次无法证明唯一顺序，记录按需要
/// 人工检查处理，不静默选择某一代。编码、解码与恢复共用这一条判据。
pub(crate) fn validate_preimage_order(frames: &[Frame]) -> Result<(), RecordError> {
    let mut spans: Vec<Region> = Vec::new();
    for frame in frames.iter().filter(|frame| frame.is_restorable_preimage()) {
        for preimage in &frame.regions {
            let span = Region::sized(preimage.offset, preimage.len).map_err(|_| {
                RecordError::RegionGeometry {
                    offset: preimage.offset,
                    len: preimage.len,
                }
            })?;
            if spans.iter().any(|other| other.overlaps(span)) {
                return Err(RecordError::OverlappingPreimages);
            }
            spans.push(span);
        }
    }
    Ok(())
}

/// 校验完整帧序列；编码前逐帧经过与解码相同的判据。
fn validate_sequence(frames: &[Frame]) -> Result<(), RecordError> {
    for (index, frame) in frames.iter().enumerate() {
        check_next(&frames[..index], frame)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fingerprint::Strength;
    use crate::record::frame::{FrameKind, Preimage};
    use crate::record::seal;

    fn body() -> RecordBody {
        RecordBody {
            target: Fingerprint::strong([0x42; 32]),
            length_generation: 0,
            plan_digest: [0x7e; 32],
        }
    }

    fn frame(seq: u32) -> Frame {
        let data = vec![seq as u8; 512];
        Frame {
            seq,
            kind: if seq == 2 {
                FrameKind::Committed
            } else {
                FrameKind::Preimage
            },
            completed: seq < 2,
            irreversible: false,
            intent: b"step".to_vec(),
            regions: vec![Preimage {
                offset: 1024 + u64::from(seq) * 512,
                len: 512,
                digest: seal::content_digest16(&data),
                data,
                after: Vec::new(),
            }],
        }
    }

    #[test]
    fn round_trip_is_exact() {
        let expected = body();
        let frames = vec![frame(0), frame(1), frame(2)];
        let bytes = encode(&expected, &frames).expect("编码应成立");
        let decoded = decode(&bytes).expect("解码应成立");
        assert!(decoded.body.target.matches(expected.target));
        assert_eq!(decoded.body.length_generation, expected.length_generation);
        assert_eq!(decoded.body.plan_digest, expected.plan_digest);
        assert_eq!(decoded.frames, frames);
    }

    #[test]
    fn the_identity_source_survives_the_record() {
        let mut named = body();
        named.target = Fingerprint::declared("export-a");
        let bytes = encode(&named, &[]).expect("编码应成立");
        let decoded = decode(&bytes).expect("解码应成立");
        assert!(decoded.body.target.matches(named.target));
        assert!(decoded.body.target.is_declared(), "声明来源必须落盘并读回");

        let mut unusable = body();
        unusable.target = Fingerprint::unusable([0x42; 32]);
        let bytes = encode(&unusable, &[]).expect("编码应成立");
        let decoded = decode(&bytes).expect("解码应成立");
        assert_eq!(decoded.body.target.strength(), Strength::Unusable);
    }

    #[test]
    fn foreign_format_is_rejected() {
        let mut bytes = encode(&body(), &[]).expect("编码应成立");
        bytes[3] = b'X';
        assert!(matches!(
            decode(&bytes),
            Err(RecordError::ForeignFormat { .. })
        ));
    }

    #[test]
    fn payload_crc_detects_payload_change() {
        let mut bytes = encode(&body(), &[frame(0)]).expect("编码应成立");
        let last = bytes.len() - 1;
        bytes[last] ^= 0xff;
        assert!(matches!(
            decode(&bytes),
            Err(RecordError::PayloadCrcMismatch)
        ));
    }

    #[test]
    fn body_crc_is_independent_of_the_whole_payload_crc() {
        let mut payload = Vec::new();
        encode_body(&body(), &mut payload);
        payload[0] ^= 0xff;
        assert!(matches!(
            decode_body(&payload),
            Err(RecordError::BodyCrcMismatch)
        ));
    }

    #[test]
    fn encode_rejects_invalid_frame_sequences() {
        assert!(matches!(
            encode(&body(), &[frame(1)]),
            Err(RecordError::FrameSequence {
                expected: 0,
                actual: 1
            })
        ));
        let frames = [frame(0), frame(1), frame(2), frame(3)];
        assert!(matches!(
            encode(&body(), &frames),
            Err(RecordError::FramesAfterTerminal)
        ));
    }

    #[test]
    fn frame_sequence_must_be_contiguous() {
        let mut bytes = encode(&body(), &[]).expect("编码应成立");
        bytes.extend_from_slice(&encode_frame(&frame(1)).expect("编码应成立"));
        assert!(matches!(
            decode(&bytes),
            Err(RecordError::FrameSequence {
                expected: 0,
                actual: 1
            })
        ));
    }

    #[test]
    fn frames_after_a_terminal_frame_are_rejected() {
        let frames = [frame(0), frame(1), frame(2), frame(3)];
        let mut bytes = encode(&body(), &frames[..3]).expect("编码应成立");
        bytes.extend_from_slice(&encode_frame(&frames[3]).expect("编码应成立"));
        assert!(matches!(
            decode(&bytes),
            Err(RecordError::FramesAfterTerminal)
        ));
    }

    #[test]
    fn a_declared_prefix_and_appended_frames_form_one_decoded_sequence() {
        let intent = Frame {
            seq: 0,
            kind: FrameKind::Intent,
            completed: false,
            irreversible: false,
            intent: b"step".to_vec(),
            regions: Vec::new(),
        };
        let preimage = frame(1);
        let progress = Frame {
            seq: 2,
            kind: FrameKind::Progress,
            completed: true,
            irreversible: true,
            intent: Vec::new(),
            regions: Vec::new(),
        };
        let mut bytes =
            encode(&body(), &[intent.clone(), preimage.clone()]).expect("初始前缀应编码");
        bytes.extend_from_slice(&encode_frame(&progress).expect("追加帧应编码"));

        let decoded = decode(&bytes).expect("完整记录应可严格解码");
        assert_eq!(
            decoded.frames,
            vec![intent.clone(), preimage.clone(), progress]
        );
        let prefix = decode_prefix(&bytes).expect("前缀解码应成立");
        assert_eq!(prefix.frames, decoded.frames);
        assert_eq!(prefix.trailing, 0);
    }

    #[test]
    fn appended_frames_are_read_without_rewriting_the_header() {
        let prefix = encode(&body(), &[frame(0)]).expect("编码应成立");
        let mut bytes = prefix.clone();
        bytes.extend_from_slice(&encode_frame(&frame(1)).expect("编码应成立"));
        bytes.extend_from_slice(&encode_frame(&frame(2)).expect("编码应成立"));
        let decoded = decode(&bytes).expect("追加帧应可解码");
        assert_eq!(decoded.frames, vec![frame(0), frame(1), frame(2)]);
        assert_eq!(&bytes[..prefix.len()], prefix.as_slice(), "头部保持原样");
    }

    #[test]
    fn a_partial_appended_frame_is_an_incomplete_tail() {
        let mut bytes = encode(&body(), &[frame(0)]).expect("编码应成立");
        bytes.extend_from_slice(&encode_frame(&frame(1)).expect("编码应成立"));
        let tail = encode_frame(&frame(2)).expect("编码应成立");
        bytes.extend_from_slice(&tail[..tail.len() - 1]);
        assert!(matches!(decode(&bytes), Err(RecordError::IncompleteTail)));
    }

    #[test]
    fn decode_prefix_keeps_complete_frames_and_reports_the_torn_tail() {
        let mut bytes = encode(&body(), &[frame(0)]).expect("编码应成立");
        bytes.extend_from_slice(&encode_frame(&frame(1)).expect("编码应成立"));
        let tail = encode_frame(&frame(2)).expect("编码应成立");
        bytes.extend_from_slice(&tail[..tail.len() - 1]);
        let prefix = decode_prefix(&bytes).expect("完整前缀应可解码");
        assert_eq!(prefix.frames, vec![frame(0), frame(1)]);
        assert_eq!(prefix.trailing, tail.len() - 1);
    }

    #[test]
    fn a_corrupt_appended_frame_is_rejected() {
        let mut bytes = encode(&body(), &[frame(0)]).expect("编码应成立");
        let mut appended = encode_frame(&frame(1)).expect("编码应成立");
        let last = appended.len() - 1;
        appended[last] ^= 0xff;
        bytes.extend_from_slice(&appended);
        assert!(matches!(
            decode(&bytes),
            Err(RecordError::FrameCrcMismatch { seq: 1 })
        ));
    }

    #[test]
    fn a_corrupt_byte_inside_an_appended_frame_is_caught_by_its_own_crc() {
        // 旧追加格式的载荷 CRC 只认证到头部声明的长度；声明长度之后的帧不在其
        // 覆盖范围内，但仍由自带的 CRC 逐帧保护：改动帧内部（而不是尾部 CRC
        // 字段）同样会被发现。
        let mut bytes = encode(&body(), &[frame(0)]).expect("编码应成立");
        let mut appended = encode_frame(&frame(1)).expect("编码应成立");
        let interior = appended.len() - 8;
        appended[interior] ^= 0xff;
        bytes.extend_from_slice(&appended);
        assert!(matches!(
            decode(&bytes),
            Err(RecordError::FrameCrcMismatch { seq: 1 })
        ));
    }
}
