//! 记录的整体编解码：头、载荷与帧序列。
//!
//! 写者经 [`encode`] 把固定前缀与完整帧序列写入载荷，由头部声明的长度与载荷 CRC
//! 完整覆盖，并整文件替换记录。`decode` 要求实际载荷字节数与声明长度严格相等，
//! 载荷 CRC 相符，且从固定前缀之后按帧解析到载荷末尾；未声明尾随字节或不完整帧
//! 都使整条记录解码失败。

use super::frame::{Frame, FrameError};
use super::header::{HEADER_LEN, HeaderError, RecordHeader};
use super::{BODY_LEN, RecordBody};
use crate::fingerprint::Fingerprint;
use crate::region::Region;
use crate::table::crc32;

/// 一份完整解码的记录。
#[derive(Clone, Debug)]
pub struct DecodedRecord {
    pub body: RecordBody,
    pub frames: Vec<Frame>,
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
    /// 载荷固定前缀自身的 CRC 不符。
    BodyCrcMismatch,
    /// 指纹来源标记含有未定义位。
    ReservedFingerprintFlags(u8),
    /// 头部声明的载荷长度与实际载荷字节数不一致。
    PayloadLengthMismatch { declared: u32, actual: usize },
    /// 声明载荷内存在不完整的帧。
    IncompleteFrame,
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
            Self::PayloadLengthMismatch { declared, actual } => write!(
                f,
                "record payload length mismatch: declared {declared} bytes, file holds {actual}"
            ),
            Self::IncompleteFrame => f.write_str("record payload ends with an incomplete frame"),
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
            FrameError::Incomplete => Self::IncompleteFrame,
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

/// 编码单帧，供帧级测试与手工载荷样本构造；帧字段越界时返回错误。
pub fn encode_frame(frame: &Frame) -> Result<Vec<u8>, RecordError> {
    let mut out = Vec::new();
    frame.encode_into(&mut out)?;
    Ok(out)
}

/// 解码一份完整记录：载荷长度与 CRC 核对成立后，按帧线性解析到声明载荷末尾。
///
/// 任何长度不符、尾随未声明字节、不完整帧、帧 CRC、序号或终态之后的帧问题都报错；
/// 解码不会停在最后一个完整帧处给出部分可用的结论。
pub fn decode(bytes: &[u8]) -> Result<DecodedRecord, RecordError> {
    let header = RecordHeader::parse(bytes)?;
    let payload = &bytes[HEADER_LEN..];
    let declared = header.payload_len as usize;
    if payload.len() != declared {
        return Err(RecordError::PayloadLengthMismatch {
            declared: header.payload_len,
            actual: payload.len(),
        });
    }
    if crc32(payload) != header.payload_crc {
        return Err(RecordError::PayloadCrcMismatch);
    }
    let body = decode_body(payload)?;
    let mut frames = Vec::new();
    let mut offset = BODY_LEN;
    while offset < payload.len() {
        let (frame, used) = Frame::parse(&payload[offset..])?;
        push_frame(&mut frames, frame)?;
        offset += used;
    }
    validate_preimage_order(&frames)?;
    Ok(DecodedRecord { body, frames })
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
    fn fingerprint_flags_three_are_refused_even_with_valid_crcs() {
        for flags in [3u8, 0x83, 0xff] {
            let mut payload = Vec::new();
            encode_body(&body(), &mut payload);
            payload[32] = flags;
            let crc_at = BODY_LEN - 4;
            let body_crc = crc32(&payload[..crc_at]);
            payload[crc_at..crc_at + 4].copy_from_slice(&body_crc.to_le_bytes());
            let bytes = wrap_payload(&payload);
            assert!(
                matches!(
                    decode(&bytes),
                    Err(RecordError::ReservedFingerprintFlags(got)) if got == flags
                ),
                "flags {flags:#04x} 组合未定义，重算 CRC 后仍须拒绝"
            );
        }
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

    fn wrap_payload(payload: &[u8]) -> Vec<u8> {
        let header = RecordHeader::of_payload(payload).expect("载荷头可编码");
        let mut bytes = header.to_bytes().to_vec();
        bytes.extend_from_slice(payload);
        bytes
    }

    fn payload_of(frames: &[Frame]) -> Vec<u8> {
        let mut payload = Vec::new();
        encode_body(&body(), &mut payload);
        for frame in frames {
            frame.encode_into(&mut payload).expect("帧可编码");
        }
        payload
    }

    #[test]
    fn frame_sequence_must_be_contiguous() {
        let bytes = wrap_payload(&payload_of(&[frame(1)]));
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
        let bytes = wrap_payload(&payload_of(&[frame(0), frame(1), frame(2), frame(3)]));
        assert!(matches!(
            decode(&bytes),
            Err(RecordError::FramesAfterTerminal)
        ));
    }

    #[test]
    fn decode_rejects_complete_frames_appended_after_the_declared_payload() {
        let mut bytes = encode(&body(), &[frame(0)]).expect("编码应成立");
        bytes.extend_from_slice(&encode_frame(&frame(1)).expect("帧可编码"));
        assert!(matches!(
            decode(&bytes),
            Err(RecordError::PayloadLengthMismatch { .. })
        ));
    }

    #[test]
    fn decode_rejects_arbitrary_undeclared_trailing_bytes() {
        let mut bytes = encode(&body(), &[frame(0)]).expect("编码应成立");
        bytes.extend_from_slice(b"undeclared");
        assert!(matches!(
            decode(&bytes),
            Err(RecordError::PayloadLengthMismatch { .. })
        ));
    }

    #[test]
    fn decode_rejects_truncation_at_the_physical_end_of_a_complete_record() {
        let bytes = encode(&body(), &[frame(0), frame(1)]).expect("编码应成立");
        for cut in [bytes.len() - 1, bytes.len() - 20, HEADER_LEN + BODY_LEN] {
            assert!(
                matches!(
                    decode(&bytes[..cut]),
                    Err(RecordError::PayloadLengthMismatch { .. })
                ),
                "cut {cut} must report payload length mismatch"
            );
        }
    }

    #[test]
    fn an_incomplete_frame_inside_a_self_consistent_payload_is_rejected() {
        let mut payload = payload_of(&[frame(0), frame(1)]);
        payload.pop();
        let bytes = wrap_payload(&payload);
        assert_eq!(decode(&bytes).err(), Some(RecordError::IncompleteFrame));
    }

    #[test]
    fn a_frame_crc_error_is_caught_once_the_payload_crc_is_self_consistent() {
        let mut payload = payload_of(&[frame(0), frame(1)]);
        let last = payload.len() - 1;
        payload[last] ^= 0xff;
        let bytes = wrap_payload(&payload);
        assert!(matches!(
            decode(&bytes),
            Err(RecordError::FrameCrcMismatch { seq: 1 })
        ));
    }
}
