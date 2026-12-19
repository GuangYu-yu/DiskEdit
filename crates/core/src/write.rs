//! 目标字节的唯一写请求与整批区间校验。
//!
//! 请求只携带绝对偏移和非空字节；目标长度、对齐与段间关系在真正写入前统一核对。

use crate::region::Region;

/// 写入目标长度是否可用于末端区间检查。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DiskLength {
    /// 目标长度已知，写入末端不得超过该字节数。
    Known(u64),
    /// 目标长度未知；只跳过末端越界检查。
    Unknown,
}

/// 写请求、批次或其对齐要求不合法的原因。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WriteError {
    /// 批次没有任何写段。
    EmptyBatch,
    /// 扇区尺寸不在允许集合内。
    InvalidSectorSize { sector_size: u64 },
    /// 请求没有字节。
    Empty { offset: u64 },
    /// 声明区间长度与字节切片长度不同。
    LengthMismatch {
        offset: u64,
        region_len: u64,
        byte_len: u64,
    },
    /// 偏移加长度越过 64 位地址空间。
    Overflow { offset: u64, len: u64 },
    /// 请求末端超过目标长度。
    PastEnd {
        offset: u64,
        len: u64,
        disk_len: u64,
    },
    /// 当前段与更早的段有公共字节；`offset` 是排序后当前段的起点。
    Overlap { offset: u64 },
    /// 偏移或长度不满足指定对齐。
    Misaligned {
        offset: u64,
        len: u64,
        alignment: u64,
    },
    /// 对齐值不是非零的 2 的幂。
    InvalidAlignment { alignment: u64 },
}

impl std::fmt::Display for WriteError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::EmptyBatch => f.write_str("write batch contains no segments"),
            Self::InvalidSectorSize { sector_size } => {
                write!(f, "unsupported logical sector size {sector_size}")
            }
            Self::Empty { offset } => {
                write!(f, "write request at offset {offset} contains no bytes")
            }
            Self::LengthMismatch {
                offset,
                region_len,
                byte_len,
            } => write!(
                f,
                "region at offset {offset} has length {region_len} but the byte length is {byte_len}"
            ),
            Self::Overflow { offset, len } => write!(
                f,
                "write at offset {offset} of {len} bytes overflows the address space"
            ),
            Self::PastEnd {
                offset,
                len,
                disk_len,
            } => write!(
                f,
                "write at offset {offset} of {len} bytes ends past the target length {disk_len}"
            ),
            Self::Overlap { offset } => {
                write!(
                    f,
                    "write batch contains overlapping segments at offset {offset}"
                )
            }
            Self::Misaligned {
                offset,
                len,
                alignment,
            } => write!(
                f,
                "write at offset {offset} of {len} bytes is not aligned to {alignment} bytes"
            ),
            Self::InvalidAlignment { alignment } => {
                write!(
                    f,
                    "write alignment {alignment} is not a nonzero power of two"
                )
            }
        }
    }
}

impl std::error::Error for WriteError {}

/// 一段绝对偏移写入；字节非空。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WriteRequest {
    offset: u64,
    bytes: Vec<u8>,
}

impl WriteRequest {
    pub fn new(offset: u64, bytes: Vec<u8>) -> Result<Self, WriteError> {
        if bytes.is_empty() {
            return Err(WriteError::Empty { offset });
        }
        Ok(Self { offset, bytes })
    }

    pub fn offset(&self) -> u64 {
        self.offset
    }

    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    pub fn byte_len(&self) -> u64 {
        self.bytes.len() as u64
    }

    pub fn from_region_bytes(region: Region, bytes: Vec<u8>) -> Result<Self, WriteError> {
        let byte_len = u64::try_from(bytes.len()).expect("host usize fits u64");
        if byte_len != region.len() {
            return Err(WriteError::LengthMismatch {
                offset: region.start(),
                region_len: region.len(),
                byte_len,
            });
        }
        Self::new(region.start(), bytes)
    }
}

/// 在任何写入前核对整批请求。
///
/// 输入不要求按偏移排序；相邻半开区间不算重叠。`alignment` 为 `Some(n)` 时，
/// 每段的起点和非零长度都必须是 `n` 的倍数。
pub fn validate_batch(
    writes: &[WriteRequest],
    disk_len: DiskLength,
    alignment: Option<u64>,
) -> Result<(), WriteError> {
    if writes.is_empty() {
        return Err(WriteError::EmptyBatch);
    }
    if let Some(alignment) = alignment
        && (alignment == 0 || !alignment.is_power_of_two())
    {
        return Err(WriteError::InvalidAlignment { alignment });
    }

    let mut spans = Vec::with_capacity(writes.len());
    for write in writes {
        let len = write.byte_len();
        if len == 0 {
            return Err(WriteError::Empty {
                offset: write.offset,
            });
        }
        let end = write.offset.checked_add(len).ok_or(WriteError::Overflow {
            offset: write.offset,
            len,
        })?;
        if let DiskLength::Known(disk_len) = disk_len
            && end > disk_len
        {
            return Err(WriteError::PastEnd {
                offset: write.offset,
                len,
                disk_len,
            });
        }
        if let Some(alignment) = alignment
            && (write.offset % alignment != 0 || len % alignment != 0)
        {
            return Err(WriteError::Misaligned {
                offset: write.offset,
                len,
                alignment,
            });
        }
        spans.push((write.offset, end));
    }

    spans.sort_unstable_by_key(|&(start, end)| (start, end));
    let mut covered_end = 0u64;
    for (start, end) in spans {
        if start < covered_end {
            return Err(WriteError::Overlap { offset: start });
        }
        covered_end = covered_end.max(end);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(offset: u64, len: usize) -> WriteRequest {
        WriteRequest::new(offset, vec![0x5a; len]).expect("非空写请求")
    }

    #[test]
    fn an_empty_write_request_is_refused() {
        assert_eq!(
            WriteRequest::new(17, Vec::new()),
            Err(WriteError::Empty { offset: 17 })
        );
    }

    #[test]
    fn an_empty_write_batch_is_refused() {
        assert_eq!(
            validate_batch(&[], DiskLength::Known(8192), None),
            Err(WriteError::EmptyBatch)
        );
        assert_eq!(
            validate_batch(&[], DiskLength::Unknown, Some(512)),
            Err(WriteError::EmptyBatch)
        );
    }

    #[test]
    fn a_write_batch_rejects_an_end_past_the_target() {
        let error = validate_batch(&[request(4096, 1)], DiskLength::Known(4096), None)
            .expect_err("越过目标长度的写入必须拒绝");
        assert!(matches!(error, WriteError::PastEnd { .. }), "{error}");
    }

    #[test]
    fn a_write_batch_rejects_overflow() {
        let error = validate_batch(&[request(u64::MAX, 1)], DiskLength::Known(u64::MAX), None)
            .expect_err("偏移加长度溢出必须拒绝");
        assert!(matches!(error, WriteError::Overflow { .. }), "{error}");
    }

    #[test]
    fn a_write_batch_rejects_overlap_regardless_of_input_order() {
        let writes = [request(512, 1024), request(0, 1024)];
        let error = validate_batch(&writes, DiskLength::Known(8192), Some(512))
            .expect_err("未排序的重叠段必须拒绝");
        assert!(matches!(error, WriteError::Overlap { .. }), "{error}");
    }

    #[test]
    fn a_write_batch_rejects_misaligned_offset_and_length() {
        let offset = validate_batch(&[request(1, 512)], DiskLength::Known(8192), Some(512))
            .expect_err("未对齐偏移必须拒绝");
        assert!(matches!(offset, WriteError::Misaligned { .. }));
        let len = validate_batch(&[request(0, 1)], DiskLength::Known(8192), Some(512))
            .expect_err("未对齐长度必须拒绝");
        assert!(matches!(len, WriteError::Misaligned { .. }));
        let alignment = validate_batch(&[request(0, 512)], DiskLength::Known(8192), Some(0))
            .expect_err("零对齐值必须拒绝");
        assert!(matches!(alignment, WriteError::InvalidAlignment { .. }));
    }

    #[test]
    fn unknown_disk_length_skips_only_the_past_end_check() {
        assert_eq!(
            validate_batch(&[request(1 << 40, 512)], DiskLength::Unknown, None),
            Ok(())
        );
        assert!(matches!(
            validate_batch(&[request(u64::MAX, 1)], DiskLength::Unknown, None),
            Err(WriteError::Overflow { .. })
        ));
        let writes = [request(512, 1024), request(0, 1024)];
        assert!(matches!(
            validate_batch(&writes, DiskLength::Unknown, None),
            Err(WriteError::Overlap { .. })
        ));
        assert!(matches!(
            validate_batch(&[request(1, 512)], DiskLength::Unknown, Some(512)),
            Err(WriteError::Misaligned { .. })
        ));
    }

    #[test]
    fn a_legal_unsorted_adjacent_batch_passes() {
        let writes = [request(512, 512), request(0, 512), request(1024, 512)];
        validate_batch(&writes, DiskLength::Known(8192), Some(512))
            .expect("相邻且对齐的批次应合法");
    }
}
