//! GPT 分区条目：128 字节固定布局的解析与序列化。

use super::super::{ENTRY_MIN_BYTES, ENTRY_NAME_BYTES, Guid, MAX_ENTRIES, TableError};

const OFFSET_TYPE: usize = 0;
const OFFSET_UNIQUE: usize = 16;
const OFFSET_START: usize = 32;
const OFFSET_END: usize = 40;
const OFFSET_ATTRIBUTES: usize = 48;
const OFFSET_NAME: usize = 56;

/// 条目数组逻辑字节总量的下限（规范实现要求至少 16 KiB）。
pub(crate) const MIN_ARRAY_BYTES: usize = 16_384;

/// 一条 GPT 分区条目。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PartitionEntry {
    pub partition_type_guid: Guid,
    pub unique_partition_guid: Guid,
    pub starting_lba: u64,
    pub ending_lba: u64,
    pub attributes: u64,
    pub name: PartitionName,
    /// 128 字节固定布局之后的原始字节；新建条目为空，按零写出。
    pub tail: Vec<u8>,
}

impl PartitionEntry {
    /// 全零条目：GPT 用它表示"槽位为空"。
    pub const EMPTY: PartitionEntry = PartitionEntry {
        partition_type_guid: Guid::ZERO,
        unique_partition_guid: Guid::ZERO,
        starting_lba: 0,
        ending_lba: 0,
        attributes: 0,
        name: PartitionName::EMPTY,
        tail: Vec::new(),
    };
}

/// 分区名，盘上为 36 个 UTF-16LE 码元；保留原始字节以便逐字节往返。
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct PartitionName {
    raw: [u8; ENTRY_NAME_BYTES],
}

impl PartitionName {
    pub const EMPTY: PartitionName = PartitionName {
        raw: [0u8; ENTRY_NAME_BYTES],
    };

    pub fn from_bytes(raw: [u8; ENTRY_NAME_BYTES]) -> Self {
        Self { raw }
    }

    pub fn as_bytes(&self) -> &[u8; ENTRY_NAME_BYTES] {
        &self.raw
    }

    /// 按 UTF-16LE 解码并去掉尾部空码元；孤立代理项由替换字符表示。
    pub fn to_string_lossy(&self) -> String {
        let (chunks, _) = self.raw.as_chunks::<2>();
        let units: Vec<u16> = chunks
            .iter()
            .map(|pair| u16::from_le_bytes(*pair))
            .collect();
        String::from_utf16_lossy(&units)
            .trim_end_matches('\0')
            .to_owned()
    }

    /// 由字符串编码，超出 36 码元的部分截断。
    pub fn from_str_lossy(name: &str) -> Self {
        let mut raw = [0u8; ENTRY_NAME_BYTES];
        let (chunks, _) = raw.as_chunks_mut::<2>();
        for (slot, unit) in chunks.iter_mut().zip(name.encode_utf16()) {
            *slot = unit.to_le_bytes();
        }
        Self { raw }
    }
}

impl Default for PartitionName {
    fn default() -> Self {
        Self::EMPTY
    }
}

impl std::fmt::Debug for PartitionName {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "PartitionName({:?})", self.to_string_lossy())
    }
}

/// 解析一条条目；`raw` 是该条目的完整 stride，固定布局之后的字节原样保留。
pub fn parse_entry(raw: &[u8]) -> Result<PartitionEntry, TableError> {
    if raw.len() < ENTRY_MIN_BYTES {
        return Err(TableError::BufferTooSmall {
            needed: ENTRY_MIN_BYTES,
            actual: raw.len(),
        });
    }
    let mut name = [0u8; ENTRY_NAME_BYTES];
    name.copy_from_slice(&raw[OFFSET_NAME..OFFSET_NAME + ENTRY_NAME_BYTES]);
    Ok(PartitionEntry {
        partition_type_guid: Guid::from(read_guid(raw, OFFSET_TYPE)),
        unique_partition_guid: Guid::from(read_guid(raw, OFFSET_UNIQUE)),
        starting_lba: read_u64(raw, OFFSET_START),
        ending_lba: read_u64(raw, OFFSET_END),
        attributes: read_u64(raw, OFFSET_ATTRIBUTES),
        name: PartitionName::from_bytes(name),
        tail: raw[ENTRY_MIN_BYTES..].to_vec(),
    })
}

/// 解析条目数组：`count` 条、每条 `entry_size` 字节。
///
/// 这里只检查读取所需的最小形状；128 倍数由写准入与观察层分别处理，避免无法
/// 识别步长的镜像在只读路径整体消失。
pub fn parse_entries(
    raw: &[u8],
    count: u32,
    entry_size: u32,
) -> Result<Vec<PartitionEntry>, TableError> {
    validate_read_shape(count, entry_size)?;
    let needed =
        (count as usize)
            .checked_mul(entry_size as usize)
            .ok_or(TableError::BufferTooSmall {
                needed: usize::MAX,
                actual: raw.len(),
            })?;
    if raw.len() < needed {
        return Err(TableError::BufferTooSmall {
            needed,
            actual: raw.len(),
        });
    }
    (0..count as usize)
        .map(|index| {
            let offset = index * entry_size as usize;
            parse_entry(&raw[offset..offset + entry_size as usize])
        })
        .collect()
}

/// 序列化一条 128 字节条目。
fn write_entry(entry: &PartitionEntry) -> [u8; ENTRY_MIN_BYTES] {
    let mut raw = [0u8; ENTRY_MIN_BYTES];
    raw[OFFSET_TYPE..OFFSET_TYPE + 16].copy_from_slice(&entry.partition_type_guid.0);
    raw[OFFSET_UNIQUE..OFFSET_UNIQUE + 16].copy_from_slice(&entry.unique_partition_guid.0);
    raw[OFFSET_START..OFFSET_START + 8].copy_from_slice(&entry.starting_lba.to_le_bytes());
    raw[OFFSET_END..OFFSET_END + 8].copy_from_slice(&entry.ending_lba.to_le_bytes());
    raw[OFFSET_ATTRIBUTES..OFFSET_ATTRIBUTES + 8].copy_from_slice(&entry.attributes.to_le_bytes());
    raw[OFFSET_NAME..OFFSET_NAME + ENTRY_NAME_BYTES].copy_from_slice(entry.name.as_bytes());
    raw
}

/// 序列化条目数组，末端补齐到整扇区；CRC 只覆盖 `count * entry_size` 字节。
pub fn serialize_entries(
    entries: &[PartitionEntry],
    count: u32,
    entry_size: u32,
    sector_size: usize,
) -> Result<Vec<u8>, TableError> {
    validate_write_shape(count, entry_size)?;
    if sector_size == 0 {
        return Err(TableError::InvalidGeometry("sector size is zero"));
    }
    if entries.len() != count as usize {
        return Err(TableError::InvalidGeometry(
            "entry count does not match array length",
        ));
    }
    let logical = (count as usize)
        .checked_mul(entry_size as usize)
        .ok_or(TableError::InvalidGeometry("entry array size overflow"))?;
    let padded = logical
        .checked_add(sector_size - 1)
        .map(|end| end / sector_size * sector_size)
        .ok_or(TableError::InvalidGeometry("entry array size overflow"))?;
    let mut raw = vec![0u8; padded];
    for (index, entry) in entries.iter().enumerate() {
        let offset = index * entry_size as usize;
        let tail = offset + ENTRY_MIN_BYTES;
        raw[offset..tail].copy_from_slice(&write_entry(entry));
        let end = offset + entry_size as usize;
        let retained = entry.tail.len().min(end - tail);
        raw[tail..tail + retained].copy_from_slice(&entry.tail[..retained]);
    }
    Ok(raw)
}

/// 已定义分区的判据：类型 GUID 非零。
///
/// 这是"哪些条目是一条分区"的唯一口径；类型为零但残留 LBA 的槽位仍不算分区，
/// 但它会进入 [`validate_entries`] 的区间/重叠检查，不能借零类型躲过校验。
pub fn is_used(entry: &PartitionEntry) -> bool {
    !entry.partition_type_guid.is_zero()
}

/// 条目在表上声明的 LBA 区间：已定义分区，或类型为零但残留非零 LBA 的槽位；
/// 完全未定义（零类型且起止 LBA 均为零）返回 `None`。
///
/// 这是"哪些条目携带一段必须参与区间复查的 LBA"的唯一口径；解析校验与 policy
/// 上界过滤都从这里取区间，不另写一份类型判断。
pub fn occupies_range(entry: &PartitionEntry) -> Option<(u64, u64)> {
    (is_used(entry) || has_residual_range(entry)).then_some((entry.starting_lba, entry.ending_lba))
}

/// 槽位是否留下了区间痕迹：类型为零但 LBA 非零的条目。
fn has_residual_range(entry: &PartitionEntry) -> bool {
    entry.starting_lba != 0 || entry.ending_lba != 0
}

/// 条目级校验：区间有序、落在可用区内，且全表两两不重叠。
///
/// 类型为零但残留 LBA 的条目也要参与区间与重叠检查：否则畸形镜像可以把一段越界或
/// 与真实分区重叠的区间藏在"空槽"里，流到写路径再被复用。
pub fn validate_entries(
    entries: &[PartitionEntry],
    first_usable: u64,
    last_usable: u64,
) -> Result<(), TableError> {
    // (1 起的条目号, 起, 止)：已定义分区与残留区间都收进来。
    let mut ranges = Vec::new();
    for (index, entry) in entries.iter().enumerate() {
        let Some((start, end)) = occupies_range(entry) else {
            continue;
        };
        if start > end {
            return Err(TableError::InvalidEntry {
                index: index + 1,
                start,
                end,
            });
        }
        if start < first_usable || end > last_usable {
            return Err(TableError::BeyondUsable {
                index: index + 1,
                start,
                end,
                first: first_usable,
                last: last_usable,
            });
        }
        ranges.push((index + 1, start, end));
    }
    // 按起点排序后只需与当前延伸最远的区间比较，闭区间相接也算重叠。
    ranges.sort_unstable_by_key(|&(_, start, end)| (start, end));
    let mut furthest: Option<(usize, u64)> = None;
    for &(number, start, end) in &ranges {
        if let Some((other, furthest_end)) = furthest
            && start <= furthest_end
        {
            return Err(TableError::OverlappingEntries {
                first: other,
                second: number,
            });
        }
        if furthest.is_none_or(|(_, furthest_end)| end > furthest_end) {
            furthest = Some((number, end));
        }
    }
    Ok(())
}

/// 条目数组的逻辑字节数：按只读条目形状与 checked 乘法求值，并拒绝小于 16 KiB 的数组。
///
/// 读取单份副本与写准入布局校验共用这一下限；`entry_size` 是否为 128 倍数仍由写准入
/// [`validate_write_shape`] 单独检查，只读解析不因非 128 倍数步长丢失可读副本。
pub(crate) fn entry_array_logical_bytes(count: u32, entry_size: u32) -> Result<usize, TableError> {
    validate_read_shape(count, entry_size)?;
    let logical = (count as usize)
        .checked_mul(entry_size as usize)
        .ok_or(TableError::InvalidGeometry("entry array size overflow"))?;
    if logical < MIN_ARRAY_BYTES {
        return Err(TableError::InvalidGeometry(
            "entry array is smaller than 16384 bytes",
        ));
    }
    Ok(logical)
}

fn validate_read_shape(count: u32, entry_size: u32) -> Result<(), TableError> {
    if entry_size < ENTRY_MIN_BYTES as u32 {
        return Err(TableError::InvalidEntrySize(entry_size));
    }
    if count > MAX_ENTRIES {
        return Err(TableError::TooManyEntries {
            count,
            max: MAX_ENTRIES,
        });
    }
    Ok(())
}

/// 写盘形状：UEFI 条目大小至少 128 字节且为 128 的倍数。
pub(crate) fn validate_write_shape(count: u32, entry_size: u32) -> Result<(), TableError> {
    validate_read_shape(count, entry_size)?;
    if !entry_size.is_multiple_of(ENTRY_MIN_BYTES as u32) {
        return Err(TableError::InvalidEntrySize(entry_size));
    }
    Ok(())
}

fn read_u64(buffer: &[u8], offset: usize) -> u64 {
    u64::from_le_bytes(buffer[offset..offset + 8].try_into().expect("偏移已校验"))
}

fn read_guid(buffer: &[u8], offset: usize) -> [u8; 16] {
    buffer[offset..offset + 16].try_into().expect("偏移已校验")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn used(start: u64, end: u64) -> PartitionEntry {
        PartitionEntry {
            partition_type_guid: Guid([1; 16]),
            unique_partition_guid: Guid([2; 16]),
            starting_lba: start,
            ending_lba: end,
            attributes: 4,
            name: PartitionName::from_str_lossy("root"),
            tail: Vec::new(),
        }
    }

    fn unused() -> PartitionEntry {
        PartitionEntry {
            partition_type_guid: Guid::ZERO,
            unique_partition_guid: Guid::ZERO,
            starting_lba: 0,
            ending_lba: 0,
            attributes: 0,
            name: PartitionName::EMPTY,
            tail: Vec::new(),
        }
    }

    #[test]
    fn entry_round_trip() {
        let entries = vec![used(34, 100), unused(), used(200, 300)];
        let raw = serialize_entries(&entries, 3, 128, 512).expect("序列化应成功");
        assert_eq!(raw.len(), 512);
        assert_eq!(parse_entries(&raw, 3, 128), Ok(entries));
    }

    #[test]
    fn name_round_trip_and_truncation() {
        let name = PartitionName::from_str_lossy("系统盘");
        assert_eq!(name.to_string_lossy(), "系统盘");
        let long = "a".repeat(100);
        let truncated = PartitionName::from_str_lossy(&long);
        assert_eq!(truncated.to_string_lossy().chars().count(), 36);
    }

    #[test]
    fn rejects_short_entry_size_and_excess_count() {
        assert_eq!(
            parse_entries(&[0u8; 128], 1, 64),
            Err(TableError::InvalidEntrySize(64))
        );
        assert_eq!(
            parse_entries(&[0u8; 16], 1, 128),
            Err(TableError::BufferTooSmall {
                needed: 128,
                actual: 16
            })
        );
        assert_eq!(
            parse_entries(&[0u8; 129 * 128], 129, 128),
            Err(TableError::TooManyEntries {
                count: 129,
                max: 128
            })
        );
    }

    #[test]
    fn validates_used_entries_only() {
        let entries = vec![used(34, 100), unused()];
        assert_eq!(validate_entries(&entries, 34, 100), Ok(()));
        assert!(matches!(
            validate_entries(&[used(100, 34)], 34, 200),
            Err(TableError::InvalidEntry { .. })
        ));
        assert!(matches!(
            validate_entries(&[used(1, 100)], 34, 200),
            Err(TableError::BeyondUsable { .. })
        ));
    }

    #[test]
    fn occupies_range_reports_the_range_of_defined_and_residual_entries() {
        assert_eq!(occupies_range(&used(34, 100)), Some((34, 100)));
        assert_eq!(occupies_range(&unused()), None);
        let leftover = PartitionEntry {
            starting_lba: 50,
            ending_lba: 60,
            ..unused()
        };
        assert_eq!(occupies_range(&leftover), Some((50, 60)));
    }

    #[test]
    fn zero_type_guid_marks_unused_even_with_leftover_lba() {
        let leftover = PartitionEntry {
            starting_lba: 50,
            ending_lba: 60,
            ..unused()
        };
        assert!(!is_used(&leftover));
        assert_eq!(validate_entries(&[leftover], 34, 100), Ok(()));
    }

    #[test]
    fn a_residual_range_cannot_hide_an_overlap_or_escape_the_usable_zone() {
        // 类型为零但残留一段与真实分区重叠的 LBA：不能因为"空槽"就跳过重叠检查。
        let leftover = PartitionEntry {
            starting_lba: 50,
            ending_lba: 60,
            ..unused()
        };
        assert_eq!(
            validate_entries(&[used(40, 55), leftover], 34, 100),
            Err(TableError::OverlappingEntries {
                first: 1,
                second: 2
            })
        );
        // 残留区间越出可用区同样要拒绝。
        assert!(matches!(
            validate_entries(
                &[PartitionEntry {
                    starting_lba: 1,
                    ending_lba: 99,
                    ..unused()
                }],
                34,
                100
            ),
            Err(TableError::BeyondUsable { .. })
        ));
    }

    #[test]
    fn rejects_overlapping_entries_including_touching_bounds() {
        assert_eq!(
            validate_entries(&[used(34, 100), used(90, 200)], 34, 200),
            Err(TableError::OverlappingEntries {
                first: 1,
                second: 2
            })
        );
        // 闭区间在同一个 LBA 相接也算重叠。
        assert!(matches!(
            validate_entries(&[used(34, 100), used(100, 200)], 34, 200),
            Err(TableError::OverlappingEntries { .. })
        ));
        // 相邻但不相交仍然合法。
        assert_eq!(
            validate_entries(&[used(34, 99), used(100, 200)], 34, 200),
            Ok(())
        );
    }

    #[test]
    fn a_wide_entry_size_reads_and_preserves_each_stride_tail() {
        // entry_size = 256：第二条从 256 起，128..256 的尾部按原字节保留。
        let mut raw = vec![0u8; 2 * 256];
        raw[0..16].copy_from_slice(&[1; 16]);
        raw[32..40].copy_from_slice(&34u64.to_le_bytes());
        raw[40..48].copy_from_slice(&40u64.to_le_bytes());
        raw[256..272].copy_from_slice(&[2; 16]);
        raw[256 + 32..256 + 40].copy_from_slice(&50u64.to_le_bytes());
        raw[256 + 40..256 + 48].copy_from_slice(&60u64.to_le_bytes());
        raw[200] = 0xFF;
        raw[456] = 0xA5;
        let parsed = parse_entries(&raw, 2, 256).expect("宽条目应可解析");
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].starting_lba, 34);
        assert_eq!(parsed[0].tail[72], 0xFF);
        assert_eq!(parsed[1].starting_lba, 50);
        assert_eq!(parsed[1].ending_lba, 60);
        assert_eq!(parsed[1].tail[72], 0xA5);

        let serialized = serialize_entries(&parsed, 2, 256, 512).expect("宽条目应可写");
        assert_eq!(&serialized[..2 * 256], &raw[..2 * 256]);
        let mut changed = parsed.clone();
        changed[0].tail[0] ^= 1;
        assert_ne!(parsed, changed, "主备条目比较包含保留尾部");
    }

    #[test]
    fn a_non_multiple_entry_stride_is_readable_but_not_writable() {
        let raw = vec![0u8; 2 * 130];
        let parsed = parse_entries(&raw, 2, 130).expect("只读按原 stride 解码");
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].tail.len(), 2);
        assert_eq!(
            serialize_entries(&parsed, 2, 130, 512),
            Err(TableError::InvalidEntrySize(130))
        );
    }

    #[test]
    fn zero_sector_size_is_refused_before_allocation() {
        assert_eq!(
            serialize_entries(&[PartitionEntry::EMPTY], 1, 128, 0),
            Err(TableError::InvalidGeometry("sector size is zero"))
        );
    }

    #[test]
    fn an_empty_slot_serializes_to_all_zero_bytes() {
        let raw =
            serialize_entries(&[PartitionEntry::EMPTY], 1, 128, 512).expect("空槽序列化应成功");
        assert!(
            raw[..128].iter().all(|&byte| byte == 0),
            "空槽 128 字节必须全零"
        );
        assert!(!is_used(&PartitionEntry::EMPTY), "全零类型 GUID 不算分区");
        assert_eq!(parse_entries(&raw, 1, 128), Ok(vec![PartitionEntry::EMPTY]));
    }
}
