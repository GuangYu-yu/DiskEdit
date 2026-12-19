//! 记录帧：序号、类型、完成标记、不可逆标记、意图与区间原像。
//!
//! 每帧自带 CRC，因此即使载荷尾部被截断，也能确定哪些帧已经完整落盘。
//! 帧长度由字段自身推出：序号(4) | 类型(1) | 标记(1) | 区间数(2)
//! | 区间(偏移 8、长度 8、摘要 16、原像长度 4、原像 × n、写后长度 4、写后字节 × m)
//! | 意图长度(2) | 意图 | CRC(4)。
//!
//! 原像只在表区步骤出现，用于回滚；数据区步骤的原像长度为零、标记为不可逆，
//! 回滚时不动数据区、也不回收旧位置。写后字节只随原像一起出现，让恢复能把"本工具
//! 写了一半"与"别的程序改过"分开：只有当前字节是原像、写后字节或其唯一断点切分时，
//! 才允许把原像写回。

use crate::record::{MAX_PAYLOAD_BYTES, seal};
use crate::region::Region;
use crate::table::crc32;

/// 单条原像摘要的字节数。
pub const PREIMAGE_DIGEST_BYTES: usize = 16;
/// 单条区间记录的固定前缀：偏移、长度、原像摘要、原像长度。
pub const PREIMAGE_HEADER_BYTES: usize = 8 + 8 + PREIMAGE_DIGEST_BYTES + 4;
/// 写后字节长度字段的字节数（紧跟原像字节之后）。
const POSTIMAGE_LEN_BYTES: usize = 4;
/// 帧固定前缀字节数（序号、类型、标记、区间数）。
const FRAME_PREFIX_BYTES: usize = 8;
/// 帧 CRC 字节数。
const FRAME_CRC_BYTES: usize = 4;
/// 标记位：该步的写入已全部落盘。
const FLAG_COMPLETED: u8 = 0b0000_0001;
/// 标记位：该步写入了不可回滚的数据区。
const FLAG_IRREVERSIBLE: u8 = 0b0000_0010;
/// 已定义的标记位集合。
const FLAG_MASK: u8 = FLAG_COMPLETED | FLAG_IRREVERSIBLE;

/// 计算一帧的标记字节。
fn flags_of(frame: &Frame) -> u8 {
    let mut flags = 0;
    if frame.completed {
        flags |= FLAG_COMPLETED;
    }
    if frame.irreversible {
        flags |= FLAG_IRREVERSIBLE;
    }
    flags
}

/// 帧类型。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FrameKind {
    /// 声明本步意图。
    Intent,
    /// 登记本步将覆盖区间的原像摘要。
    Preimage,
    /// 推进进度。
    Progress,
    /// 事务已提交。
    Committed,
    /// 事务已放弃。
    Aborted,
}

impl FrameKind {
    pub const fn as_byte(self) -> u8 {
        match self {
            Self::Intent => 0,
            Self::Preimage => 1,
            Self::Progress => 2,
            Self::Committed => 3,
            Self::Aborted => 4,
        }
    }

    pub const fn from_byte(byte: u8) -> Option<Self> {
        match byte {
            0 => Some(Self::Intent),
            1 => Some(Self::Preimage),
            2 => Some(Self::Progress),
            3 => Some(Self::Committed),
            4 => Some(Self::Aborted),
            _ => None,
        }
    }

    /// 事务终态帧。
    pub const fn is_terminal(self) -> bool {
        matches!(self, Self::Committed | Self::Aborted)
    }
}

/// 一条将被覆盖区间的原像。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Preimage {
    pub offset: u64,
    pub len: u64,
    pub digest: [u8; PREIMAGE_DIGEST_BYTES],
    /// 区间的原始字节；长度必须与 `len` 相等。
    pub data: Vec<u8>,
    /// 本步写完后这段区间应有的字节；未登记时为空，否则必须与 `len` 相等。
    pub after: Vec<u8>,
}

impl Preimage {
    /// 原像、区间几何与写后字节必须彼此自洽。
    ///
    /// 这是记录内一段区间是否可回放/可完成的唯一判据：编码、解码与两层恢复
    /// 都引用它。非零长度的区间必须携带恰好等长的原始字节；写后字节为空或与原像
    /// 等长；摘要必须与原始字节重算一致。
    pub fn verify(&self) -> Result<(), FrameError> {
        Region::sized(self.offset, self.len).map_err(|_| FrameError::RegionGeometry {
            offset: self.offset,
            len: self.len,
        })?;
        if self.data.len() as u64 != self.len {
            return Err(FrameError::PreimageLengthMismatch);
        }
        if !self.after.is_empty() && self.after.len() as u64 != self.len {
            return Err(FrameError::PostimageLengthMismatch);
        }
        if seal::content_digest16(&self.data) != self.digest {
            return Err(FrameError::RegionDigestMismatch);
        }
        Ok(())
    }
}

/// 一帧记录。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Frame {
    pub seq: u32,
    pub kind: FrameKind,
    /// 该步的写入已全部落盘。
    pub completed: bool,
    /// 该步写入了不可回滚的数据区；回滚只覆盖表区。
    pub irreversible: bool,
    pub intent: Vec<u8>,
    pub regions: Vec<Preimage>,
}

impl Frame {
    /// 本帧是否携带可回滚的表区原像。
    ///
    /// 只有原像帧、且该步不是不可逆步骤时，区间里的字节才是可写回的表区原像；
    /// 不可逆帧（格式化、数据搬移）即使带区间也不参与回滚。判定层、执行层与
    /// `release` 的区间计数共用这一条判据，帧类型与标记组合只在这里定义。
    pub const fn is_restorable_preimage(&self) -> bool {
        matches!(self.kind, FrameKind::Preimage) && !self.irreversible
    }

    /// 校验本帧携带的全部区间；编码与解码共用这一条判据。
    ///
    /// 可回滚原像帧必须覆盖非空区间并携带等长字节；不可逆或非原像帧允许零长度空
    /// 区间，但任何非零区间仍必须携带等长原始字节。同帧区间不得互相重叠。
    pub fn verify_regions(&self) -> Result<(), FrameError> {
        if self.is_restorable_preimage() && self.regions.is_empty() {
            return Err(FrameError::ZeroLengthPreimage);
        }
        let mut spans: Vec<Region> = Vec::with_capacity(self.regions.len());
        for region in &self.regions {
            if self.is_restorable_preimage() && region.len == 0 {
                return Err(FrameError::ZeroLengthPreimage);
            }
            region.verify()?;
            let span = Region::sized(region.offset, region.len).map_err(|_| {
                FrameError::RegionGeometry {
                    offset: region.offset,
                    len: region.len,
                }
            })?;
            if spans.iter().any(|other| other.overlaps(span)) {
                return Err(FrameError::RegionOverlap);
            }
            spans.push(span);
        }
        Ok(())
    }

    /// 把本帧追加到 `out`。
    pub fn encode_into(&self, out: &mut Vec<u8>) -> Result<(), FrameError> {
        self.verify_regions()?;
        let region_count =
            u16::try_from(self.regions.len()).map_err(|_| FrameError::TooManyRegions)?;
        let intent_len = u16::try_from(self.intent.len()).map_err(|_| FrameError::IntentTooLong)?;
        let start = out.len();
        out.extend_from_slice(&self.seq.to_le_bytes());
        out.push(self.kind.as_byte());
        out.push(flags_of(self));
        out.extend_from_slice(&region_count.to_le_bytes());
        for region in &self.regions {
            let data_len =
                u32::try_from(region.data.len()).map_err(|_| FrameError::PreimageTooLarge)?;
            let after_len =
                u32::try_from(region.after.len()).map_err(|_| FrameError::PreimageTooLarge)?;
            out.extend_from_slice(&region.offset.to_le_bytes());
            out.extend_from_slice(&region.len.to_le_bytes());
            out.extend_from_slice(&region.digest);
            out.extend_from_slice(&data_len.to_le_bytes());
            out.extend_from_slice(&region.data);
            out.extend_from_slice(&after_len.to_le_bytes());
            out.extend_from_slice(&region.after);
        }
        out.extend_from_slice(&intent_len.to_le_bytes());
        out.extend_from_slice(&self.intent);
        let crc = crc32(&out[start..]);
        out.extend_from_slice(&crc.to_le_bytes());
        Ok(())
    }

    /// 从 `bytes` 开头解析一帧，返回帧与消耗的字节数。
    pub fn parse(bytes: &[u8]) -> Result<(Self, usize), FrameError> {
        if bytes.len() < FRAME_PREFIX_BYTES {
            return Err(FrameError::Incomplete);
        }
        let seq = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
        let kind = FrameKind::from_byte(bytes[4]).ok_or(FrameError::UnknownKind(bytes[4]))?;
        let flags = bytes[5];
        if flags & !FLAG_MASK != 0 {
            return Err(FrameError::ReservedFlags(flags));
        }
        let region_count = u16::from_le_bytes([bytes[6], bytes[7]]) as usize;
        // 每段至少含固定前缀、写后长度字段，帧尾还必须有意图长度与 CRC；
        // 在按声明数量分配之前先确认输入装得下这么多段，避免小输入放大成大分配。
        let minimum = region_count
            .checked_mul(PREIMAGE_HEADER_BYTES + POSTIMAGE_LEN_BYTES)
            .and_then(|bytes| bytes.checked_add(FRAME_PREFIX_BYTES + 2 + FRAME_CRC_BYTES))
            .ok_or(FrameError::Incomplete)?;
        if bytes.len() < minimum {
            return Err(FrameError::Incomplete);
        }
        let mut regions = Vec::with_capacity(region_count);
        let mut cursor = FRAME_PREFIX_BYTES;
        for _ in 0..region_count {
            let header_end = cursor
                .checked_add(PREIMAGE_HEADER_BYTES)
                .ok_or(FrameError::Incomplete)?;
            if bytes.len() < header_end {
                return Err(FrameError::Incomplete);
            }
            let offset = read_u64(bytes, cursor);
            let len = read_u64(bytes, cursor + 8);
            let mut digest = [0u8; PREIMAGE_DIGEST_BYTES];
            digest.copy_from_slice(&bytes[cursor + 16..cursor + 16 + PREIMAGE_DIGEST_BYTES]);
            let data_len = u32::from_le_bytes([
                bytes[cursor + 32],
                bytes[cursor + 33],
                bytes[cursor + 34],
                bytes[cursor + 35],
            ]) as usize;
            let data_end = header_end
                .checked_add(data_len)
                .ok_or(FrameError::Incomplete)?;
            let after_len_at = data_end;
            let after_at = after_len_at
                .checked_add(POSTIMAGE_LEN_BYTES)
                .ok_or(FrameError::Incomplete)?;
            if after_at > bytes.len() || bytes.len() - after_at < 2 + FRAME_CRC_BYTES {
                return Err(FrameError::Incomplete);
            }
            let after_len = u32::from_le_bytes(
                bytes[after_len_at..after_at]
                    .try_into()
                    .expect("刚校验过四个字节"),
            ) as usize;
            let after_end = after_at
                .checked_add(after_len)
                .ok_or(FrameError::Incomplete)?;
            if after_end > bytes.len() || bytes.len() - after_end < 2 + FRAME_CRC_BYTES {
                return Err(FrameError::Incomplete);
            }
            let after = bytes[after_at..after_end].to_vec();
            let data = bytes[header_end..data_end].to_vec();
            let region = Preimage {
                offset,
                len,
                digest,
                data,
                after,
            };
            region.verify()?;
            if kind == FrameKind::Preimage && flags & FLAG_IRREVERSIBLE == 0 && len == 0 {
                return Err(FrameError::ZeroLengthPreimage);
            }
            regions.push(region);
            cursor = after_end;
        }
        let intent_at = cursor;
        if bytes.len() - intent_at < 2 + FRAME_CRC_BYTES {
            return Err(FrameError::Incomplete);
        }
        let intent_len = u16::from_le_bytes([bytes[intent_at], bytes[intent_at + 1]]) as usize;
        let total = intent_at + 2 + intent_len + FRAME_CRC_BYTES;
        if bytes.len() < total {
            return Err(FrameError::Incomplete);
        }
        let stored = u32::from_le_bytes([
            bytes[total - 4],
            bytes[total - 3],
            bytes[total - 2],
            bytes[total - 1],
        ]);
        if crc32(&bytes[..total - FRAME_CRC_BYTES]) != stored {
            return Err(FrameError::CrcMismatch { seq, used: total });
        }
        let intent = bytes[intent_at + 2..intent_at + 2 + intent_len].to_vec();
        let frame = Self {
            seq,
            kind,
            completed: flags & FLAG_COMPLETED != 0,
            irreversible: flags & FLAG_IRREVERSIBLE != 0,
            intent,
            regions,
        };
        frame.verify_regions()?;
        Ok((frame, total))
    }
}

/// 单帧编解码失败的原因。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FrameError {
    /// 字节数不足一帧。
    Incomplete,
    /// 帧 CRC 不符；`used` 是按帧内长度字段算出的完整帧边界，供调用方区分
    /// “损坏发生在最后一帧”与“损坏之后还有字节”。
    CrcMismatch { seq: u32, used: usize },
    /// 类型字节不属于本实现。
    UnknownKind(u8),
    /// 标记位含有未定义位。
    ReservedFlags(u8),
    /// 区间数超出 `u16`。
    TooManyRegions,
    /// 意图长度超出 `u16`。
    IntentTooLong,
    /// 原像长度与区间长度不一致。
    PreimageLengthMismatch,
    /// 写后字节与原像不等长。
    PostimageLengthMismatch,
    /// 原像字节数超出 `u32`。
    PreimageTooLarge,
    /// 区间几何在地址空间内倒置或溢出。
    RegionGeometry { offset: u64, len: u64 },
    /// 可回滚原像帧声明了零长度区间。
    ZeroLengthPreimage,
    /// 同一帧内的区间互相重叠。
    RegionOverlap,
    /// 区间摘要与原像字节重算结果不符。
    RegionDigestMismatch,
}

impl std::fmt::Display for FrameError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Incomplete => f.write_str("frame is incomplete"),
            Self::CrcMismatch { seq, .. } => write!(f, "frame {seq} CRC does not match"),
            Self::UnknownKind(kind) => write!(f, "frame kind {kind} is not known"),
            Self::ReservedFlags(flags) => {
                write!(f, "frame flags {flags:#04x} carry undefined bits")
            }
            Self::TooManyRegions => f.write_str("frame declares too many regions"),
            Self::IntentTooLong => f.write_str("frame intent text is too long"),
            Self::PreimageLengthMismatch => {
                f.write_str("frame preimage length does not match its region")
            }
            Self::PostimageLengthMismatch => {
                f.write_str("frame postimage length does not match its preimage")
            }
            Self::PreimageTooLarge => f.write_str("frame preimage exceeds the size limit"),
            Self::RegionGeometry { offset, len } => write!(
                f,
                "frame region [{offset}, +{len}) is inverted or overflows the address space"
            ),
            Self::ZeroLengthPreimage => {
                f.write_str("a restorable preimage frame covers an empty region")
            }
            Self::RegionOverlap => f.write_str("frame regions overlap within one frame"),
            Self::RegionDigestMismatch => {
                f.write_str("frame region digest does not match its preimage bytes")
            }
        }
    }
}

fn read_u64(bytes: &[u8], offset: usize) -> u64 {
    let mut raw = [0u8; 8];
    raw.copy_from_slice(&bytes[offset..offset + 8]);
    u64::from_le_bytes(raw)
}

/// 残尾字节是否恰好是一个合法帧的前缀（物理 EOF 截断在单帧中间）。
///
/// 残尾范围内不得藏有任何完整可解码帧；若长度字段足以推出完整帧边界，则必须
/// 满足边界未越过残尾且总长在载荷上限内。任何字段不自洽都按不可续跑的残尾处理。
pub fn trailing_is_single_truncated_frame(trailing: &[u8]) -> bool {
    if trailing.is_empty() {
        return false;
    }
    // 残尾内任意后缀若构成完整合法帧，说明有完整帧藏在截断帧之后。
    // 只尝试长度够一帧、且类型字节与标记位合法的起点，避免逐字节做无谓解析。
    const MINIMUM_FRAME_BYTES: usize = FRAME_PREFIX_BYTES + 2 + FRAME_CRC_BYTES;
    if trailing.len() >= MINIMUM_FRAME_BYTES {
        for offset in 1..=trailing.len() - MINIMUM_FRAME_BYTES {
            if FrameKind::from_byte(trailing[offset + 4]).is_none()
                || trailing[offset + 5] & !FLAG_MASK != 0
            {
                continue;
            }
            if Frame::parse(&trailing[offset..]).is_ok() {
                return false;
            }
        }
    }
    if trailing.len() < FRAME_PREFIX_BYTES {
        return true;
    }
    let kind = match FrameKind::from_byte(trailing[4]) {
        Some(kind) => kind,
        None => return false,
    };
    let flags = trailing[5];
    if flags & !FLAG_MASK != 0 {
        return false;
    }
    let restorable = kind == FrameKind::Preimage && flags & FLAG_IRREVERSIBLE == 0;
    let region_count = u16::from_le_bytes([trailing[6], trailing[7]]) as usize;
    let Some(minimum) = region_count
        .checked_mul(PREIMAGE_HEADER_BYTES)
        .and_then(|bytes| bytes.checked_add(FRAME_PREFIX_BYTES))
    else {
        return false;
    };
    if minimum > MAX_PAYLOAD_BYTES as usize {
        return false;
    }
    let mut cursor = FRAME_PREFIX_BYTES;
    for _ in 0..region_count {
        let header_end = cursor + PREIMAGE_HEADER_BYTES;
        if trailing.len() < header_end {
            return true;
        }
        let offset = read_u64(trailing, cursor);
        let len = read_u64(trailing, cursor + 8);
        let data_len = u32::from_le_bytes([
            trailing[cursor + 32],
            trailing[cursor + 33],
            trailing[cursor + 34],
            trailing[cursor + 35],
        ]) as usize;
        if Region::sized(offset, len).is_err() || (restorable && len == 0) {
            return false;
        }
        if data_len as u64 != len {
            return false;
        }
        let Some(data_end) = header_end.checked_add(data_len) else {
            return false;
        };
        let Some(after_at) = data_end.checked_add(POSTIMAGE_LEN_BYTES) else {
            return false;
        };
        if data_end > MAX_PAYLOAD_BYTES as usize || after_at > MAX_PAYLOAD_BYTES as usize {
            return false;
        }
        if trailing.len() < after_at {
            return true;
        }
        let after_len = u32::from_le_bytes(
            trailing[data_end..after_at]
                .try_into()
                .expect("刚校验过四个字节"),
        ) as usize;
        if after_len != 0 && after_len as u64 != len {
            return false;
        }
        let Some(after_end) = after_at.checked_add(after_len) else {
            return false;
        };
        if after_end > MAX_PAYLOAD_BYTES as usize {
            return false;
        }
        if trailing.len() < after_end {
            return true;
        }
        cursor = after_end;
    }
    if trailing.len() - cursor < 2 {
        return true;
    }
    let intent_len = u16::from_le_bytes([trailing[cursor], trailing[cursor + 1]]) as usize;
    let Some(total) = cursor
        .checked_add(2)
        .and_then(|at| at.checked_add(intent_len))
        .and_then(|at| at.checked_add(FRAME_CRC_BYTES))
    else {
        return false;
    };
    if total > MAX_PAYLOAD_BYTES as usize {
        return false;
    }
    trailing.len() < total
}

#[cfg(test)]
mod tests {
    use super::*;

    fn filled(offset: u64, len: usize, fill: u8) -> Preimage {
        let data = vec![fill; len];
        Preimage {
            offset,
            len: len as u64,
            digest: seal::content_digest16(&data),
            data,
            after: Vec::new(),
        }
    }

    fn frame(seq: u32, kind: FrameKind, completed: bool) -> Frame {
        Frame {
            seq,
            kind,
            completed,
            irreversible: false,
            intent: b"resize ext4".to_vec(),
            regions: vec![filled(512, 4096, 0), filled(8192, 512, 1)],
        }
    }

    #[test]
    fn round_trip_preserves_every_field() {
        let original = frame(3, FrameKind::Preimage, true);
        let mut bytes = Vec::new();
        original.encode_into(&mut bytes).expect("编码应成立");
        let (parsed, consumed) = Frame::parse(&bytes).expect("解析应成立");
        assert_eq!(parsed, original);
        assert_eq!(consumed, bytes.len());
    }

    #[test]
    fn table_preimage_bytes_survive_the_round_trip() {
        let mut original = frame(0, FrameKind::Preimage, false);
        original.regions[0] = filled(512, 4096, 0xab);
        original.regions[1] = filled(8192, 512, 0xcd);
        let mut bytes = Vec::new();
        original.encode_into(&mut bytes).expect("编码应成立");
        let (parsed, _) = Frame::parse(&bytes).expect("解析应成立");
        assert_eq!(parsed.regions[0].data, vec![0xab; 4096]);
        assert_eq!(parsed.regions[1].data, vec![0xcd; 512]);
    }

    #[test]
    fn postimage_bytes_survive_the_round_trip() {
        let mut original = frame(0, FrameKind::Preimage, false);
        original.regions[0] = filled(512, 4096, 0xab);
        original.regions[0].after = vec![0xcd; 4096];
        let mut bytes = Vec::new();
        original.encode_into(&mut bytes).expect("编码应成立");
        let (parsed, _) = Frame::parse(&bytes).expect("解析应成立");
        assert_eq!(parsed.regions[0].after, vec![0xcd; 4096]);
        assert!(parsed.regions[1].after.is_empty());
    }

    #[test]
    fn a_postimage_of_a_different_length_is_rejected() {
        let mut original = frame(0, FrameKind::Preimage, false);
        original.regions[0].data = vec![0xab; 4096];
        original.regions[0].after = vec![0xcd; 8];
        let mut bytes = Vec::new();
        assert_eq!(
            original.encode_into(&mut bytes),
            Err(FrameError::PostimageLengthMismatch)
        );
    }

    #[test]
    fn preimage_bytes_must_match_the_region_length() {
        let mut longer = frame(0, FrameKind::Preimage, false);
        longer.regions[0].data = vec![0u8; 4097];
        let mut bytes = Vec::new();
        assert_eq!(
            longer.encode_into(&mut bytes),
            Err(FrameError::PreimageLengthMismatch)
        );

        let mut empty = frame(0, FrameKind::Preimage, false);
        empty.regions[0].data.clear();
        empty.regions[0].digest = seal::content_digest16(&[]);
        assert_eq!(
            empty.encode_into(&mut Vec::new()),
            Err(FrameError::PreimageLengthMismatch)
        );
    }

    #[test]
    fn a_restorable_preimage_must_cover_a_non_empty_region() {
        let mut original = frame(0, FrameKind::Preimage, false);
        original.regions[0].len = 0;
        original.regions[0].data.clear();
        original.regions[0].digest = seal::content_digest16(&[]);
        assert_eq!(
            original.encode_into(&mut Vec::new()),
            Err(FrameError::ZeroLengthPreimage)
        );
        original.kind = FrameKind::Progress;
        original.regions[0].offset = 0;
        assert!(
            original.encode_into(&mut Vec::new()).is_ok(),
            "非可回滚帧允许零长度空区间"
        );
    }

    #[test]
    fn an_empty_restorable_preimage_frame_is_rejected() {
        let mut original = frame(0, FrameKind::Preimage, false);
        original.regions.clear();
        assert_eq!(
            original.encode_into(&mut Vec::new()),
            Err(FrameError::ZeroLengthPreimage)
        );
        original.kind = FrameKind::Progress;
        assert!(
            original.encode_into(&mut Vec::new()).is_ok(),
            "非可回滚帧允许不带区间"
        );
    }

    #[test]
    fn a_region_count_larger_than_the_input_is_incomplete_before_allocating() {
        let mut bytes = Vec::new();
        frame(0, FrameKind::Preimage, false)
            .encode_into(&mut bytes)
            .expect("编码应成立");
        bytes[6..8].copy_from_slice(&u16::MAX.to_le_bytes());
        assert_eq!(Frame::parse(&bytes), Err(FrameError::Incomplete));

        let trailing = [0u8; 24];
        assert!(!trailing_is_single_truncated_frame(&trailing));
    }

    #[test]
    fn overlapping_regions_in_one_frame_are_rejected() {
        let mut original = frame(0, FrameKind::Preimage, false);
        original.regions[1] = filled(1024, 512, 1);
        assert_eq!(
            original.encode_into(&mut Vec::new()),
            Err(FrameError::RegionOverlap)
        );
    }

    #[test]
    fn a_region_digest_that_does_not_match_the_preimage_is_rejected() {
        let mut original = frame(0, FrameKind::Preimage, false);
        original.regions[0] = filled(512, 64, 0xab);
        let mut bytes = Vec::new();
        original.encode_into(&mut bytes).expect("编码应成立");
        // 篡改登记摘要：原像字节仍与长度自洽，只有摘要不符。
        let digest_at = FRAME_PREFIX_BYTES + 16;
        bytes[digest_at..digest_at + PREIMAGE_DIGEST_BYTES].fill(0xff);
        assert!(matches!(
            Frame::parse(&bytes),
            Err(FrameError::RegionDigestMismatch)
        ));
    }

    #[test]
    fn a_region_geometry_that_overflows_the_address_space_is_rejected_by_encode_and_decode() {
        let mut original = frame(0, FrameKind::Preimage, false);
        original.regions[0].offset = u64::MAX;
        original.regions[0].len = 1;
        assert_eq!(
            original.encode_into(&mut Vec::new()),
            Err(FrameError::RegionGeometry {
                offset: u64::MAX,
                len: 1
            })
        );
        // 手工拼出同形的帧字节：解码端同样拒绝，不产生编码与解码判据分叉。
        let mut raw = Vec::new();
        raw.extend_from_slice(&0u32.to_le_bytes());
        raw.push(FrameKind::Progress.as_byte());
        raw.push(0);
        raw.extend_from_slice(&1u16.to_le_bytes());
        raw.extend_from_slice(&u64::MAX.to_le_bytes());
        raw.extend_from_slice(&1u64.to_le_bytes());
        raw.extend_from_slice(&seal::content_digest16(&[0]));
        raw.extend_from_slice(&1u32.to_le_bytes());
        raw.push(0);
        raw.extend_from_slice(&0u32.to_le_bytes());
        raw.extend_from_slice(&0u16.to_le_bytes());
        let crc = crate::table::crc32(&raw);
        raw.extend_from_slice(&crc.to_le_bytes());
        assert!(matches!(
            Frame::parse(&raw),
            Err(FrameError::RegionGeometry {
                offset: u64::MAX,
                len: 1
            })
        ));
    }

    #[test]
    fn a_region_length_that_disagrees_with_the_preimage_is_rejected() {
        let mut original = frame(0, FrameKind::Preimage, false);
        original.regions[0] = filled(512, 4, 0xab);
        let mut bytes = Vec::new();
        original.encode_into(&mut bytes).expect("编码应成立");
        // 篡改区间长度字段：原像字节数仍为 4。
        let len_at = FRAME_PREFIX_BYTES + 8;
        bytes[len_at..len_at + 8].copy_from_slice(&8u64.to_le_bytes());
        assert!(matches!(
            Frame::parse(&bytes),
            Err(FrameError::PreimageLengthMismatch)
        ));
    }

    #[test]
    fn truncated_prefix_is_incomplete_but_never_misparsed() {
        let original = frame(0, FrameKind::Intent, false);
        let mut bytes = Vec::new();
        original.encode_into(&mut bytes).expect("编码应成立");
        for cut in 0..bytes.len() {
            assert_eq!(Frame::parse(&bytes[..cut]), Err(FrameError::Incomplete));
        }
    }

    #[test]
    fn crc_detects_any_field_change() {
        let original = frame(0, FrameKind::Progress, false);
        let mut bytes = Vec::new();
        original.encode_into(&mut bytes).expect("编码应成立");
        let last = bytes.len() - 6;
        bytes[last] ^= 0xff;
        assert!(matches!(
            Frame::parse(&bytes),
            Err(FrameError::CrcMismatch { .. })
        ));
    }

    #[test]
    fn unknown_kind_and_reserved_flags_are_rejected() {
        let mut bytes = Vec::new();
        frame(0, FrameKind::Intent, false)
            .encode_into(&mut bytes)
            .expect("编码应成立");
        let mut kind = bytes.clone();
        kind[4] = 9;
        assert_eq!(Frame::parse(&kind), Err(FrameError::UnknownKind(9)));

        let mut flags = bytes;
        flags[5] = 0b100;
        assert_eq!(Frame::parse(&flags), Err(FrameError::ReservedFlags(4)));
    }

    #[test]
    fn irreversible_flag_survives_the_round_trip() {
        let mut original = frame(0, FrameKind::Preimage, false);
        original.irreversible = true;
        let mut bytes = Vec::new();
        original.encode_into(&mut bytes).expect("编码应成立");
        let (parsed, _) = Frame::parse(&bytes).expect("解析应成立");
        assert!(parsed.irreversible);
        assert!(!parsed.completed);
    }

    #[test]
    fn terminal_kinds_are_identified() {
        assert!(FrameKind::Committed.is_terminal());
        assert!(FrameKind::Aborted.is_terminal());
        assert!(!FrameKind::Intent.is_terminal());
        assert!(!FrameKind::Preimage.is_terminal());
        assert!(!FrameKind::Progress.is_terminal());
    }
}
