//! 分区表错误：解析、几何校验与编解码的失败原因。
//!
//! 每个变体只描述一件已判定的事实；调用方据此决定拒绝、修复还是回退，
//! 错误本身不携带策略。

use std::fmt;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TableError {
    /// 头部签名不是 `EFI PART`。
    MissingSignature,
    /// 头部长度小于固定字段数或不大于扇区长度。
    InvalidHeaderSize(u32),
    /// 头部 CRC 与计算值不符。
    HeaderCrcMismatch,
    /// 条目数组 CRC 与头内记录不符。
    EntryArrayCrcMismatch,
    /// 扇区或缓冲区不足以容纳所需字节。
    BufferTooSmall { needed: usize, actual: usize },
    /// 条目大小小于 128 字节。
    InvalidEntrySize(u32),
    /// 条目数超过实现上限。
    TooManyEntries { count: u32, max: u32 },
    /// 头字段落到容器之外。
    BeyondContainer {
        field: &'static str,
        value: u64,
        last_lba: u64,
    },
    /// 头字段彼此矛盾。
    InvalidGeometry(&'static str),
    /// 已定义条目的起止颠倒。
    InvalidEntry { index: usize, start: u64, end: u64 },
    /// 已定义条目越出可用区间。
    BeyondUsable {
        index: usize,
        start: u64,
        end: u64,
        first: u64,
        last: u64,
    },
    /// 已定义的 GPT 条目两两重叠（1 起的条目号）。
    OverlappingEntries { first: usize, second: usize },
    /// MBR 引导签名缺失。
    MbrSignatureMissing,
    /// 主 MBR 记录的长度为零或区间加法溢出。
    MbrInvalidEntry {
        index: usize,
        start_lba: u32,
        size_lba: u32,
    },
    /// 主 MBR 记录越过容器末尾；`end_lba` 是半开区间端点。
    MbrBeyondContainer {
        index: usize,
        end_lba: u64,
        total_lba: u64,
    },
    /// 主 MBR 记录的半开区间两两重叠（1 起的槽位号）。
    MbrOverlappingEntries { first: usize, second: usize },
    /// 扩展链的起始 EBR 落在 LBA0。
    ExtendedChainStartZero,
    /// 扩展链或其中的记录指向容器 `[base, end)` 之外。
    ExtendedChainOutOfRange { lba: u64, base: u64, end: u64 },
    /// 扩展链中的已用记录带了非法的引导指示字节。
    ExtendedEntryBoot { lba: u64, boot: u8 },
    /// 扩展链的链接槽有内容，但类型不是扩展分区。
    ExtendedLinkNotExtended { lba: u64, part_type: u8 },
    /// 扩展链的逻辑分区记录有类型但不声明长度。
    ExtendedEntryZeroLength { lba: u64 },
    /// 两个逻辑分区的半开 LBA 区间重叠；编号从 5 起。
    ExtendedLogicalOverlap { first: u32, second: u32 },
    /// 逻辑分区的半开 LBA 区间覆盖了一个 EBR；逻辑分区编号从 5 起。
    ExtendedEbrOverlap { ebr_lba: u64, logical: u32 },
    /// 扩展链超过给定上限仍未结束。
    ExtendedChainTooLong { max: usize },
    /// 扩展链出现环或回指自身。
    ExtendedChainLoop { lba: u64 },
}

impl fmt::Display for TableError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MissingSignature => write!(f, "GPT signature is absent"),
            Self::InvalidHeaderSize(size) => write!(f, "invalid GPT header size: {size}"),
            Self::HeaderCrcMismatch => write!(f, "GPT header CRC mismatch"),
            Self::EntryArrayCrcMismatch => write!(f, "GPT entry array CRC mismatch"),
            Self::BufferTooSmall { needed, actual } => {
                write!(f, "buffer too small: need {needed} bytes, got {actual}")
            }
            Self::InvalidEntrySize(size) => write!(f, "invalid partition entry size: {size}"),
            Self::TooManyEntries { count, max } => {
                write!(f, "too many partition entries: {count} > {max}")
            }
            Self::BeyondContainer {
                field,
                value,
                last_lba,
            } => write!(
                f,
                "{field} = {value} is beyond the container last LBA {last_lba}"
            ),
            Self::InvalidGeometry(detail) => write!(f, "invalid GPT geometry: {detail}"),
            Self::InvalidEntry { index, start, end } => {
                write!(f, "entry {index} has start {start} > end {end}")
            }
            Self::BeyondUsable {
                index,
                start,
                end,
                first,
                last,
            } => write!(
                f,
                "entry {index} [{start}, {end}] is outside the usable range [{first}, {last}]"
            ),
            Self::OverlappingEntries { first, second } => {
                write!(f, "entries {first} and {second} overlap")
            }
            Self::MbrSignatureMissing => write!(f, "MBR boot signature is absent"),
            Self::MbrInvalidEntry {
                index,
                start_lba,
                size_lba,
            } => write!(
                f,
                "MBR entry {index} has invalid start {start_lba} or size {size_lba}"
            ),
            Self::MbrBeyondContainer {
                index,
                end_lba,
                total_lba,
            } => write!(
                f,
                "MBR entry {index} ends at LBA {end_lba}, beyond the {total_lba}-sector container"
            ),
            Self::MbrOverlappingEntries { first, second } => {
                write!(f, "MBR entries {first} and {second} overlap")
            }
            Self::ExtendedChainStartZero => {
                write!(f, "extended partition chain starts at LBA 0")
            }
            Self::ExtendedChainOutOfRange { lba, base, end } => write!(
                f,
                "extended chain points at LBA {lba}, outside the container [{base}, {end})"
            ),
            Self::ExtendedEntryBoot { lba, boot } => write!(
                f,
                "extended entry at LBA {lba} has boot indicator 0x{boot:02X}"
            ),
            Self::ExtendedLinkNotExtended { lba, part_type } => write!(
                f,
                "extended chain link at LBA {lba} has type 0x{part_type:02X}, which is not an extended partition"
            ),
            Self::ExtendedEntryZeroLength { lba } => write!(
                f,
                "extended entry at LBA {lba} declares a type but no sectors"
            ),
            Self::ExtendedLogicalOverlap { first, second } => {
                write!(f, "logical partitions {first} and {second} overlap")
            }
            Self::ExtendedEbrOverlap { ebr_lba, logical } => write!(
                f,
                "logical partition {logical} overlaps the EBR sector at LBA {ebr_lba}"
            ),
            Self::ExtendedChainTooLong { max } => {
                write!(f, "extended partition chain exceeds {max} entries")
            }
            Self::ExtendedChainLoop { lba } => {
                write!(f, "extended partition chain revisits LBA {lba}")
            }
        }
    }
}

impl std::error::Error for TableError {}
