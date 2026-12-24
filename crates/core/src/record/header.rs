//! 记录头：16 字节固定布局，两段 CRC 分别覆盖头与完整载荷。
//!
//! 字节序为小端。头 CRC 覆盖前 12 字节；载荷 CRC 覆盖 `payload_len` 声明的全部
//! 载荷。当前写者经 [`super::codec::encode`] 把完整帧序列写入载荷并整文件替换
//! 记录；载荷声明长度必须与记录实际载荷字节数一致。头只负责"这段字节是不是一份
//! 当前格式的记录开头"，不解释载荷内容。

use super::MAX_PAYLOAD_BYTES;
use crate::table::crc32;

/// DiskEdit 记录格式标识 `DREC`。
///
/// 标识本身不带版本号：布局或语义变化就换一个新标识。非本标识的记录按外来格式
/// 处理：原样保留、不读取执行；`release` 将归属为外来格式的记录归档为
/// `record.<N>.abandoned` 移出活动槽位，归属不了的拒绝。
pub const MAGIC: [u8; 4] = *b"DREC";

/// 记录头长度，字节。
pub const HEADER_LEN: usize = 16;

/// 字节前缀是否携带非当前格式标识的完整 magic。
///
/// 至少 `MAGIC.len()` 字节且前缀不等于 `MAGIC` 时为外来格式，与后续头字段或长度无关；
/// 不足 `MAGIC.len()` 字节时归属不可证，返回 `false`。
pub fn has_foreign_magic(bytes: &[u8]) -> bool {
    bytes.len() >= MAGIC.len() && bytes[..MAGIC.len()] != MAGIC
}

/// 头 CRC 覆盖的字节范围。
const HEADER_CRC_RANGE: std::ops::Range<usize> = 0..12;

/// 记录头字段。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RecordHeader {
    pub payload_len: u32,
    pub payload_crc: u32,
    pub header_crc: u32,
}

impl RecordHeader {
    /// 由载荷字节生成自洽的头。
    pub fn of_payload(payload: &[u8]) -> Option<Self> {
        let payload_len = u32::try_from(payload.len()).ok()?;
        if payload_len > MAX_PAYLOAD_BYTES {
            return None;
        }
        let mut bytes = [0u8; HEADER_LEN];
        bytes[..MAGIC.len()].copy_from_slice(&MAGIC);
        bytes[4..8].copy_from_slice(&payload_len.to_le_bytes());
        bytes[8..12].copy_from_slice(&crc32(payload).to_le_bytes());
        let header_crc = crc32(&bytes[HEADER_CRC_RANGE]);
        bytes[12..16].copy_from_slice(&header_crc.to_le_bytes());
        Some(Self {
            payload_len,
            payload_crc: crc32(payload),
            header_crc,
        })
    }

    /// 序列化为 16 字节。
    pub fn to_bytes(self) -> [u8; HEADER_LEN] {
        let mut bytes = [0u8; HEADER_LEN];
        bytes[..MAGIC.len()].copy_from_slice(&MAGIC);
        bytes[4..8].copy_from_slice(&self.payload_len.to_le_bytes());
        bytes[8..12].copy_from_slice(&self.payload_crc.to_le_bytes());
        bytes[12..16].copy_from_slice(&self.header_crc.to_le_bytes());
        bytes
    }

    /// 解析头；返回的 `header_crc` 与 `payload_len` 已通过自洽校验。
    ///
    /// 先判外来 magic 再判头长：只要前缀不少于 `MAGIC.len()` 字节且非 `MAGIC`，
    /// 即使不足完整头长也报 `ForeignFormat` 而不是 `TooShort`。
    pub fn parse(bytes: &[u8]) -> Result<Self, HeaderError> {
        if has_foreign_magic(bytes) {
            return Err(HeaderError::ForeignFormat {
                magic: [bytes[0], bytes[1], bytes[2], bytes[3]],
            });
        }
        if bytes.len() < HEADER_LEN {
            return Err(HeaderError::TooShort {
                needed: HEADER_LEN,
                actual: bytes.len(),
            });
        }
        let stored = u32::from_le_bytes([bytes[12], bytes[13], bytes[14], bytes[15]]);
        if crc32(&bytes[HEADER_CRC_RANGE]) != stored {
            return Err(HeaderError::HeaderCrcMismatch);
        }
        let payload_len = u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]);
        if payload_len > MAX_PAYLOAD_BYTES {
            return Err(HeaderError::PayloadTooLarge(payload_len));
        }
        Ok(Self {
            payload_len,
            payload_crc: u32::from_le_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]),
            header_crc: stored,
        })
    }
}

/// 头部解析失败的原因。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HeaderError {
    /// 字节数不足一个头。
    TooShort { needed: usize, actual: usize },
    /// 标识不是本实现的格式。
    ForeignFormat { magic: [u8; 4] },
    /// 头 CRC 与计算值不符。
    HeaderCrcMismatch,
    /// 声明的载荷长度超过实现上限。
    PayloadTooLarge(u32),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip_keeps_all_fields() {
        let payload = b"payload bytes";
        let header = RecordHeader::of_payload(payload).expect("载荷应可编码");
        let parsed = RecordHeader::parse(&header.to_bytes()).expect("头应可解析");
        assert_eq!(parsed, header);
        assert_eq!(parsed.payload_len as usize, payload.len());
        assert_eq!(parsed.payload_crc, crc32(payload));
    }

    #[test]
    fn the_record_magic_is_drec() {
        assert_eq!(MAGIC, *b"DREC");
    }

    #[test]
    fn a_non_drec_magic_is_treated_as_a_foreign_format() {
        let mut bytes = RecordHeader::of_payload(b"x")
            .expect("载荷应可编码")
            .to_bytes();
        bytes[..4].copy_from_slice(b"XREC");
        let crc = crc32(&bytes[HEADER_CRC_RANGE]);
        bytes[12..16].copy_from_slice(&crc.to_le_bytes());
        assert_eq!(
            RecordHeader::parse(&bytes),
            Err(HeaderError::ForeignFormat { magic: *b"XREC" })
        );
    }

    #[test]
    fn foreign_magic_is_rejected() {
        let mut bytes = RecordHeader::of_payload(b"x")
            .expect("载荷应可编码")
            .to_bytes();
        bytes[0] = b'X';
        assert!(matches!(
            RecordHeader::parse(&bytes),
            Err(HeaderError::ForeignFormat { .. })
        ));
    }

    #[test]
    fn a_non_current_magic_is_refused_as_a_foreign_format() {
        // 头字段自洽但标识不是当前值的记录只能按外来格式拒绝，不能被当成本
        // 实现的记录解析；清理走 `diskedit release`。
        let mut bytes = RecordHeader::of_payload(b"x")
            .expect("载荷应可编码")
            .to_bytes();
        bytes[..4].copy_from_slice(b"ZZZZ");
        let crc = crc32(&bytes[HEADER_CRC_RANGE]);
        bytes[12..16].copy_from_slice(&crc.to_le_bytes());
        assert!(matches!(
            RecordHeader::parse(&bytes),
            Err(HeaderError::ForeignFormat { .. })
        ));
    }

    #[test]
    fn header_crc_detects_any_header_change() {
        let mut bytes = RecordHeader::of_payload(b"x")
            .expect("载荷应可编码")
            .to_bytes();
        bytes[4] = bytes[4].wrapping_add(1);
        assert_eq!(
            RecordHeader::parse(&bytes),
            Err(HeaderError::HeaderCrcMismatch)
        );
    }

    #[test]
    fn short_header_is_rejected() {
        for prefix in [&b"D"[..], b"DR", b"DRE"] {
            assert_eq!(
                RecordHeader::parse(prefix),
                Err(HeaderError::TooShort {
                    needed: HEADER_LEN,
                    actual: prefix.len(),
                })
            );
        }
        for actual in 4..HEADER_LEN {
            let mut prefix = MAGIC.to_vec();
            prefix.resize(actual, 0);
            assert_eq!(
                RecordHeader::parse(&prefix),
                Err(HeaderError::TooShort {
                    needed: HEADER_LEN,
                    actual
                })
            );
        }
        for actual in [4usize, 15] {
            let foreign = vec![b'Z'; actual];
            assert_eq!(
                RecordHeader::parse(&foreign),
                Err(HeaderError::ForeignFormat { magic: *b"ZZZZ" })
            );
        }
        assert!(has_foreign_magic(b"ZZZZ"));
        assert!(has_foreign_magic(b"ZZZZZZZZZZZZZZZ"));
        assert!(!has_foreign_magic(&MAGIC));
        assert!(!has_foreign_magic(b"DRE"));
        assert!(!has_foreign_magic(b""));
    }

    #[test]
    fn non_drec_magic_of_four_bytes_or_more_is_foreign_before_header_length() {
        for actual in [4usize, 15] {
            let bytes = vec![b'Z'; actual];
            assert_eq!(
                RecordHeader::parse(&bytes),
                Err(HeaderError::ForeignFormat { magic: *b"ZZZZ" }),
                "{actual}-byte non-DREC magic must be foreign"
            );
        }
        for prefix in [&b"D"[..], b"DR", b"DRE"] {
            assert_eq!(
                RecordHeader::parse(prefix),
                Err(HeaderError::TooShort {
                    needed: HEADER_LEN,
                    actual: prefix.len(),
                })
            );
        }
        for actual in [4usize, 8, 15] {
            let mut bytes = b"DREC".to_vec();
            bytes.resize(actual, 0);
            assert_eq!(
                RecordHeader::parse(&bytes),
                Err(HeaderError::TooShort {
                    needed: HEADER_LEN,
                    actual,
                })
            );
        }
    }
}
