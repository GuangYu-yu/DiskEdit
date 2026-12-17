//! 表编辑：在已读出的表上做纯计算的新增、删除与属性修改。
//!
//! 本模块只回答"改动后的字节是什么"与"这次改动为什么不能落盘"；读盘由观察层
//! 完成，写盘由执行层的唯一写通道完成。GPT 的编辑结果是一组双副本写段，MBR 的
//! 编辑结果是 LBA0 的整段字节。

use std::fmt;

use crate::region::Region;
use crate::table::create::Segment;
use crate::table::gpt::entries::{
    PartitionEntry, PartitionName, occupies_range, serialize_entries,
};
use crate::table::gpt::header::GptHeader;
use crate::table::gpt::parse::{GptArrayLayout, GptCopyKind, validate_layout};
use crate::table::mbr::primary::{
    MBR_ENTRY_BASE, MBR_ENTRY_BYTES, MBR_SIGNATURE_OFFSET, MbrEntry, TYPE_EXTENDED,
    TYPE_EXTENDED_LBA, TYPE_EXTENDED_LINUX, TYPE_PROTECTIVE,
};
use crate::table::{Guid, MAX_ENTRIES, PRIMARY_HEADER_LBA, TableError};

/// EFI System Partition 的类型 GUID。
pub const ESP_TYPE_GUID: Guid = Guid([
    0x28, 0x73, 0x2A, 0xC1, 0x1F, 0xF8, 0xD2, 0x11, 0xBA, 0x4B, 0x00, 0xA0, 0xC9, 0x3E, 0xC9, 0x3B,
]);
/// Microsoft basic data 的类型 GUID。
pub const BASIC_DATA_TYPE_GUID: Guid = Guid([
    0xA2, 0xA0, 0xD0, 0xEB, 0xE5, 0xB9, 0x33, 0x44, 0x87, 0xC0, 0x68, 0xB6, 0xB7, 0x26, 0x99, 0xC7,
]);

/// MBR 的 StartLBA / SizeInLBA 能表示的最大 LBA。
pub const MBR_LBA_MAX: u64 = u32::MAX as u64;

/// 扩展容器类型；本实现不管理逻辑分区，这三个字节在读写两侧都按结构语义对待。
/// 受支持的扩展容器类型清单（0x05、0x0F、0x85）；清单外类型字节不按容器解释。
pub const MBR_CONTAINER_TYPES: [u8; 3] = [TYPE_EXTENDED, TYPE_EXTENDED_LBA, TYPE_EXTENDED_LINUX];

/// MBR 的可见/隐藏类型码对照；映射取自 util-linux pt-mbr-partnames.h。
pub const MBR_HIDDEN_PAIRS: &[(u8, u8)] = &[
    (0x01, 0x11),
    (0x04, 0x14),
    (0x06, 0x16),
    (0x07, 0x17),
    (0x0B, 0x1B),
    (0x0C, 0x1C),
    (0x0E, 0x1E),
];

/// 一次编辑为什么不能进行。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EditError {
    /// 没有这个分区号。
    PartitionMissing(u32),
    /// 分区号指向空槽。
    PartitionEmpty(u32),
    /// 指定的槽位超出表能容纳的范围。
    SlotOutOfRange { number: u32, max: u32 },
    /// 指定的槽位已被占用。
    SlotOccupied(u32),
    /// 表里没有空槽。
    TableFull,
    /// 没有对齐后能完整容纳请求的空洞。
    NoGapFits { sectors: u64 },
    /// 区间越出可用范围。
    OutsideUsable {
        start: u64,
        end: u64,
        first: u64,
        last: u64,
    },
    /// 区间越过地址空间或 MBR 的 32 位 LBA 上限。
    PastAddressSpace {
        start: u64,
        sectors: u64,
        limit: u64,
    },
    /// 区间越出盘面。
    OutOfRange {
        start: u64,
        end: u64,
        first: u64,
        last: u64,
    },
    /// 区间与既有分区重叠。
    Overlaps {
        start: u64,
        end: u64,
        existing_start: u64,
        existing_end: u64,
    },
    /// 零长度分区不是可落位的对象。
    ZeroSize,
    /// 类型 GUID 全零是"未用条目"的形状。
    ZeroTypeGuid,
    /// MBR 类型 0x00 是空槽标记。
    ZeroTypeByte,
    /// 0xEE 是 GPT 保护记录，不是可描述的数据分区。
    ProtectiveTypeByte,
    /// 扩展容器类型不在本实现的范围内。
    ContainerTypeByte(u8),
    /// 没有对应的隐藏类型码。
    NoHiddenCounterpart(u8),
    /// 已经是目标状态，无需写入。
    AlreadyApplied,
    /// 不可用作编辑起点的表状态。
    UnusableTable(&'static str),
}

impl fmt::Display for EditError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::PartitionMissing(number) => write!(f, "partition {number} does not exist"),
            Self::PartitionEmpty(number) => write!(f, "partition {number} is empty"),
            Self::SlotOutOfRange { number, max } => {
                write!(f, "partition number {number} is outside 1..={max}")
            }
            Self::SlotOccupied(number) => {
                write!(f, "partition {number} is already in use — pick an empty slot")
            }
            Self::TableFull => f.write_str("the partition table has no empty slot"),
            Self::NoGapFits { sectors } => write!(
                f,
                "no aligned free gap fits {sectors} sectors — the target has no room for this partition"
            ),
            Self::OutsideUsable {
                start,
                end,
                first,
                last,
            } => write!(
                f,
                "range {start}..{end} is outside the usable range {first}..{last}"
            ),
            Self::PastAddressSpace {
                start,
                sectors,
                limit,
            } => write!(
                f,
                "a partition of {sectors} sectors starting at LBA {start} exceeds the expressible range (last LBA {limit})"
            ),
            Self::OutOfRange {
                start,
                end,
                first,
                last,
            } => write!(f, "range {start}..{end} is outside the disk range {first}..{last}"),
            Self::Overlaps {
                start,
                end,
                existing_start,
                existing_end,
            } => write!(
                f,
                "range {start}..{end} overlaps the partition at LBA {existing_start}..{existing_end}"
            ),
            Self::ZeroSize => f.write_str("a partition needs a size above zero"),
            Self::ZeroTypeGuid => f.write_str(
                "type GUID cannot be all-zero (that marks an unused entry — use `delete`)",
            ),
            Self::ZeroTypeByte => {
                f.write_str("type 0x00 marks an empty entry — use `delete` to remove the partition")
            }
            Self::ProtectiveTypeByte => f.write_str(
                "type 0xEE is the GPT protective record, not a data partition — use a real partition type",
            ),
            Self::ContainerTypeByte(byte) => write!(
                f,
                "extended-container type 0x{byte:02X} is out of scope — logical partitions are not supported"
            ),
            Self::NoHiddenCounterpart(byte) => write!(
                f,
                "type 0x{byte:02X} has no hidden counterpart (supported: fat12/16/32 incl. lba, ntfs)"
            ),
            Self::AlreadyApplied => f.write_str("the entry already has the requested value"),
            Self::UnusableTable(why) => f.write_str(why),
        }
    }
}

impl std::error::Error for EditError {}

/// GPT 属性旗标。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GptFlag {
    /// ESP 类型选择；类型只随请求中显式给出的 GUID 修改。
    Esp,
    /// Legacy BIOS Bootable 属性位。
    Legacy,
    Hidden,
    Required,
}

impl GptFlag {
    /// 接受的写法。
    pub const NAMES: &'static str = "esp/boot, legacy/legacy_boot, hidden, required";

    pub fn parse(name: &str) -> Option<Self> {
        match name {
            "esp" | "boot" => Some(Self::Esp),
            "legacy" | "legacy_boot" => Some(Self::Legacy),
            "hidden" => Some(Self::Hidden),
            "required" => Some(Self::Required),
            _ => None,
        }
    }

    /// 属性位；ESP 没有对应的 GPT 属性位，类型只能随显式类型选择修改。
    pub const fn attribute_bit(self) -> u64 {
        match self {
            Self::Esp => 0,
            Self::Legacy => 1 << 2,
            Self::Hidden => 1 << 1,
            Self::Required => 1 << 0,
        }
    }
}

/// MBR 主分区旗标。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MbrFlag {
    Boot,
    Hidden,
}

impl MbrFlag {
    pub fn parse(name: &str) -> Option<Self> {
        match name {
            "boot" => Some(Self::Boot),
            "hidden" => Some(Self::Hidden),
            _ => None,
        }
    }

    /// 接受的写法。
    pub const NAMES: &'static str = "boot, hidden";
}

/// 一份可编辑的 GPT 表。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GptTable {
    pub header: GptHeader,
    pub entries: Vec<PartitionEntry>,
    pub sector_size: u64,
    pub total_bytes: u64,
}

impl GptTable {
    /// 容器的最后一个 LBA。
    ///
    /// 扇区大小为零或容器容不下一整个扇区时没有末 LBA：按畸形几何拒绝，不除零、
    /// 不回绕。
    pub fn last_lba(&self) -> Result<u64, TableError> {
        let sectors = self
            .total_bytes
            .checked_div(self.sector_size)
            .filter(|sectors| *sectors > 0)
            .ok_or(TableError::InvalidGeometry(
                "the container is smaller than one sector",
            ))?;
        Ok(sectors - 1)
    }

    /// 需要避开的条目区间，按条目顺序；含零类型槽里的残留 LBA。
    pub fn used_ranges(&self) -> Vec<(u64, u64)> {
        self.entries.iter().filter_map(occupies_range).collect()
    }

    /// 已定义分区号（1 起），按条目顺序。
    pub fn live_numbers(&self) -> Vec<u32> {
        self.entries
            .iter()
            .enumerate()
            .filter(|(_, entry)| !entry.partition_type_guid.is_zero())
            .map(|(index, _)| {
                u32::try_from(index + 1).expect("GPT entries are bounded by MAX_ENTRIES")
            })
            .collect()
    }

    /// `:last` 的落点：末端最靠后的已定义分区。
    pub fn last_live(&self) -> Option<u32> {
        self.entries
            .iter()
            .enumerate()
            .filter(|(_, entry)| !entry.partition_type_guid.is_zero())
            .max_by_key(|(_, entry)| entry.ending_lba)
            .map(|(index, _)| {
                u32::try_from(index + 1).expect("GPT entries are bounded by MAX_ENTRIES")
            })
    }

    /// 1 起的已定义分区号 → 0 起的条目下标。
    pub fn live_index(&self, number: u32) -> Result<usize, EditError> {
        let Some(entry) = number
            .checked_sub(1)
            .and_then(|index| usize::try_from(index).ok())
            .and_then(|index| self.entries.get(index))
        else {
            return Err(EditError::PartitionMissing(number));
        };
        if entry.partition_type_guid.is_zero() {
            return Err(EditError::PartitionEmpty(number));
        }
        Ok(usize::try_from(number - 1).expect("上面已确认可表示"))
    }

    /// 当前几何下的条目数组位置与可落位区间。
    pub fn array_layout(&self) -> Result<GptArrayLayout, TableError> {
        GptArrayLayout::for_table(&self.header, self.last_lba()?, self.sector_size)
    }

    /// 新增条目的槽位：显式槽位须在范围内且为空，否则取第一个空槽。
    pub fn add_slot(&self, slot: Option<u32>, start: u64, end: u64) -> Result<usize, EditError> {
        // 边界与序列化同源：都按当前最后 LBA 与当前数组长度计算，不读头里的旧快照。
        // 布局计算对解析过的表不可失败：解析校验按同一公式拒绝跨度溢出、容器放不下
        // 数组与末端越过备份数组的头，与 `GptArrayLayout::for_table` 的三个失败形态
        // 一一对应；这个分支只为构造出矛盾头的调用方兜底，不承载独立成因。
        let Ok(layout) = self.array_layout() else {
            return Err(EditError::UnusableTable(
                "the table geometry cannot describe a usable range",
            ));
        };
        let first = layout.first_usable_lba;
        let last = layout.last_usable_lba;
        if start > end || start < first || end > last {
            return Err(EditError::OutsideUsable {
                start,
                end,
                first,
                last,
            });
        }
        if let Some((existing_start, existing_end)) = self
            .used_ranges()
            .into_iter()
            .find(|(used_start, used_end)| !(end < *used_start || start > *used_end))
        {
            return Err(EditError::Overlaps {
                start,
                end,
                existing_start,
                existing_end,
            });
        }
        match slot {
            Some(number) => {
                let index = number
                    .checked_sub(1)
                    .and_then(|index| usize::try_from(index).ok())
                    .filter(|index| *index < self.entries.len())
                    .ok_or(EditError::SlotOutOfRange {
                        number,
                        max: MAX_ENTRIES,
                    })?;
                if !self.entries[index].partition_type_guid.is_zero() {
                    return Err(EditError::SlotOccupied(number));
                }
                Ok(index)
            }
            None => self
                .entries
                .iter()
                .position(|entry| entry.partition_type_guid.is_zero())
                .ok_or(EditError::TableFull),
        }
    }

    /// 把一组条目序列化成双副本写段；顺序与建表一致：备份数组、备份头、主数组、主头。
    pub fn segments(&self, entries: &[PartitionEntry]) -> Result<Vec<Segment>, TableError> {
        let count = self.header.number_of_partition_entries;
        let entry_size = self.header.size_of_partition_entry;
        let sector = self.sector_size;
        let sector_len = usize::try_from(sector)
            .map_err(|_| TableError::InvalidGeometry("sector size does not fit usize"))?;
        let last_lba = self.last_lba()?;
        let layout = GptArrayLayout::for_table(&self.header, last_lba, sector)?;
        let primary_array_lba = layout.primary_array_lba;
        let backup_array_lba = layout.backup_array_lba;
        let logical = (count as usize)
            .checked_mul(entry_size as usize)
            .ok_or(TableError::InvalidGeometry("entry array size overflow"))?;
        let array = serialize_entries(entries, count, entry_size, sector_len)?;
        let payload = &array[..logical];
        let primary = GptHeader {
            primary_lba: PRIMARY_HEADER_LBA,
            backup_lba: last_lba,
            partition_entry_lba: primary_array_lba,
            // serialize 会按实际数组重算；这里只是占位。
            entry_array_crc32: 0,
            ..self.header.clone()
        };
        let backup = GptHeader {
            primary_lba: last_lba,
            backup_lba: PRIMARY_HEADER_LBA,
            partition_entry_lba: backup_array_lba,
            entry_array_crc32: 0,
            ..self.header.clone()
        };
        // 写路径与解析侧共用同一个校验入口：将要写出的两份副本都必须先过这一关。
        validate_layout(&primary, entries, last_lba, sector, GptCopyKind::Primary)?;
        validate_layout(&backup, entries, last_lba, sector, GptCopyKind::Backup)?;
        let primary_header = primary.serialize(sector_len, payload)?;
        let backup_header = backup.serialize(sector_len, payload)?;
        Ok(vec![
            Segment {
                region: region(backup_array_lba * sector, array.len() as u64)?,
                bytes: array.clone(),
            },
            Segment {
                region: region(last_lba * sector, sector)?,
                bytes: backup_header,
            },
            Segment {
                region: region(primary_array_lba * sector, array.len() as u64)?,
                bytes: array,
            },
            Segment {
                region: region(PRIMARY_HEADER_LBA * sector, sector)?,
                bytes: primary_header,
            },
        ])
    }
}

/// 按字节区间构造 `Region`；参数来自已验证的几何，溢出仍是畸形输入。
fn region(start: u64, len: u64) -> Result<Region, TableError> {
    Region::sized(start, len).map_err(|_| TableError::InvalidGeometry("region overflows"))
}

/// 新增条目的落地：0 属性位、空名字，名字由调用方先行校验。
pub fn new_entry(
    start: u64,
    end: u64,
    type_guid: Guid,
    unique: Guid,
    name: &str,
) -> PartitionEntry {
    PartitionEntry {
        partition_type_guid: type_guid,
        unique_partition_guid: unique,
        starting_lba: start,
        ending_lba: end,
        attributes: 0,
        name: PartitionName::from_str_lossy(name),
        tail: Vec::new(),
    }
}

/// 首末 LBA 已按 `start <= end` 排好的闭区间。
///
/// 只能由本模块在算出有序端点后构造；外部没有构造入口，`first_fit` 与
/// `fixed_start` 的 `checked_add` 已保证 `start <= end`。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LbaExtent {
    start: u64,
    end: u64,
}

impl LbaExtent {
    pub const fn start(self) -> u64 {
        self.start
    }

    pub const fn end(self) -> u64 {
        self.end
    }

    /// 闭区间包含的扇区数。
    pub const fn sectors(self) -> u64 {
        self.end - self.start + 1
    }
}

/// 自动放置：第一个按 `unit` 对齐且完整容纳 `sectors` 的空洞。
///
/// `unit == 1` 表示不额外对齐。空洞两端都按 `unit` 调整到可用范围内。
pub fn first_fit(
    used: &[(u64, u64)],
    first: u64,
    last: u64,
    unit: u64,
    sectors: u64,
) -> Result<LbaExtent, EditError> {
    if sectors == 0 {
        return Err(EditError::ZeroSize);
    }
    let unit = unit.max(1);
    for (gap_start, gap_end) in gaps(used, first, last, unit) {
        if gap_end - gap_start + 1 >= sectors {
            let start = gap_start;
            let end = start
                .checked_add(sectors - 1)
                .ok_or(EditError::PastAddressSpace {
                    start,
                    sectors,
                    limit: u64::MAX,
                })?;
            return Ok(LbaExtent { start, end });
        }
    }
    Err(EditError::NoGapFits { sectors })
}

/// 显式起点：按 `unit` 上取整后落位；越界或与既有分区重叠即拒绝。
pub fn fixed_start(
    used: &[(u64, u64)],
    first: u64,
    last: u64,
    unit: u64,
    sectors: u64,
    requested: u64,
) -> Result<LbaExtent, EditError> {
    if sectors == 0 {
        return Err(EditError::ZeroSize);
    }
    let unit = unit.max(1);
    let start = requested
        .div_ceil(unit)
        .checked_mul(unit)
        .ok_or(EditError::PastAddressSpace {
            start: requested,
            sectors,
            limit: u64::MAX,
        })?;
    let end = start
        .checked_add(sectors - 1)
        .ok_or(EditError::PastAddressSpace {
            start,
            sectors,
            limit: u64::MAX,
        })?;
    if start < first || end > last {
        return Err(EditError::OutsideUsable {
            start,
            end,
            first,
            last,
        });
    }
    if let Some((existing_start, existing_end)) = used
        .iter()
        .copied()
        .find(|(used_start, used_end)| !(end < *used_start || start > *used_end))
    {
        return Err(EditError::Overlaps {
            start,
            end,
            existing_start,
            existing_end,
        });
    }
    Ok(LbaExtent { start, end })
}

/// 对齐后的空闲区间，含两端。
fn gaps(used: &[(u64, u64)], first: u64, last: u64, unit: u64) -> Vec<(u64, u64)> {
    let mut sorted: Vec<(u64, u64)> = used
        .iter()
        .copied()
        .filter(|(start, end)| end >= start)
        .collect();
    sorted.sort_unstable();
    let mut free = Vec::new();
    let mut cursor = first;
    for (start, end) in sorted {
        if start > cursor {
            push_gap(&mut free, cursor, start - 1, unit);
        }
        cursor = cursor.max(end.saturating_add(1));
    }
    if cursor <= last {
        push_gap(&mut free, cursor, last, unit);
    }
    free
}

fn push_gap(free: &mut Vec<(u64, u64)>, start: u64, end: u64, unit: u64) {
    let Some(aligned_start) = start.div_ceil(unit).checked_mul(unit) else {
        return;
    };
    let Some(aligned_end) = end
        .checked_add(1)
        .and_then(|value| value.checked_div(unit))
        .and_then(|value| value.checked_mul(unit))
        .and_then(|value| value.checked_sub(1))
    else {
        return;
    };
    if aligned_start <= aligned_end {
        free.push((aligned_start, aligned_end));
    }
}

/// 修改一条 GPT 条目的属性位；只有显式给出的类型选择才会改写类型 GUID。
pub fn apply_gpt_flag(
    entry: &mut PartitionEntry,
    flag: GptFlag,
    on: bool,
    type_guid: Option<Guid>,
) -> Result<(), EditError> {
    if let Some(type_guid) = type_guid {
        if type_guid.is_zero() {
            return Err(EditError::ZeroTypeGuid);
        }
        entry.partition_type_guid = type_guid;
    }
    let bit = flag.attribute_bit();
    if bit == 0 {
        return Ok(());
    }
    if on {
        entry.attributes |= bit;
    } else {
        entry.attributes &= !bit;
    }
    Ok(())
}

/// 在 LBA0 上写入一条主分区记录，返回整扇区新内容与 1 起槽位号。
pub fn add_mbr(
    lba0: &[u8],
    slot: Option<u32>,
    start: u64,
    end: u64,
    os_type: u8,
    total_lba: u64,
) -> Result<(Vec<u8>, u32), EditError> {
    check_mbr_add_type(os_type)?;
    // 结果扇区末尾要写 0x55AA；输入不足一整扇区时不能靠索引写进不存在的字节。
    if lba0.len() < MBR_SIGNATURE_OFFSET + 2 {
        return Err(EditError::UnusableTable(
            "the MBR sector is shorter than 512 bytes",
        ));
    }
    if total_lba < 2 {
        return Err(EditError::OutOfRange {
            start,
            end,
            first: 1,
            last: 0,
        });
    }
    if start < 1 || start > end || end >= total_lba {
        return Err(EditError::OutOfRange {
            start,
            end,
            first: 1,
            last: total_lba - 1,
        });
    }
    if end > MBR_LBA_MAX {
        return Err(EditError::PastAddressSpace {
            start,
            sectors: end - start + 1,
            limit: MBR_LBA_MAX,
        });
    }
    reject_mbr_geometry(lba0, Some(total_lba))?;
    let mut out = lba0.to_vec();
    let mut first_empty = None;
    for index in 0..4usize {
        let record = mbr_record(&out, index)?;
        if record.is_empty() {
            first_empty.get_or_insert(index);
        }
        let Some((used_start, used_end)) = record.occupied_range(Some(total_lba)) else {
            continue;
        };
        if !(end < used_start || start > used_end) {
            return Err(EditError::Overlaps {
                start,
                end,
                existing_start: used_start,
                existing_end: used_end,
            });
        }
    }
    let index = match slot {
        Some(number) => {
            let index = usize::try_from(number)
                .ok()
                .and_then(|number| number.checked_sub(1))
                .filter(|index| *index < 4)
                .ok_or(EditError::SlotOutOfRange { number, max: 4 })?;
            if out[MBR_ENTRY_BASE + index * MBR_ENTRY_BYTES + 4] != 0 {
                return Err(EditError::SlotOccupied(number));
            }
            index
        }
        None => first_empty.ok_or(EditError::TableFull)?,
    };
    let offset = MBR_ENTRY_BASE + index * MBR_ENTRY_BYTES;
    let record = &mut out[offset..offset + MBR_ENTRY_BYTES];
    record.fill(0);
    record[1..4].copy_from_slice(&[0xFE, 0xFF, 0xFF]);
    record[4] = os_type;
    record[5..8].copy_from_slice(&[0xFE, 0xFF, 0xFF]);
    record[8..12].copy_from_slice(&(start as u32).to_le_bytes());
    record[12..16].copy_from_slice(&((end - start + 1) as u32).to_le_bytes());
    out[MBR_SIGNATURE_OFFSET] = 0x55;
    out[MBR_SIGNATURE_OFFSET + 1] = 0xAA;
    Ok((out, u32::try_from(index + 1).expect("槽位 1..=4")))
}

/// 在 LBA0 上清掉一条主分区记录。
pub fn delete_mbr(lba0: &[u8], number: u32) -> Result<Vec<u8>, EditError> {
    primary_slot(number)?;
    reject_mbr_geometry(lba0, None)?;
    let index = slot_index(number);
    require_live_mbr(lba0, number, index)?;
    let mut out = lba0.to_vec();
    let offset = MBR_ENTRY_BASE + index * MBR_ENTRY_BYTES;
    out[offset..offset + MBR_ENTRY_BYTES].fill(0);
    Ok(out)
}

/// 读一条在用 MBR 记录的类型字节；调用方用它把最终类型写进成功提示。
pub fn mbr_partition_type(lba0: &[u8], number: u32) -> Result<u8, EditError> {
    primary_slot(number)?;
    reject_mbr_geometry(lba0, None)?;
    require_live_mbr(lba0, number, slot_index(number))
}

/// 改一条 MBR 记录的类型字节。
pub fn set_mbr_type(lba0: &[u8], number: u32, os_type: u8) -> Result<Vec<u8>, EditError> {
    primary_slot(number)?;
    reject_mbr_geometry(lba0, None)?;
    check_mbr_add_type(os_type)?;
    let index = slot_index(number);
    require_live_mbr(lba0, number, index)?;
    let mut out = lba0.to_vec();
    out[MBR_ENTRY_BASE + index * MBR_ENTRY_BYTES + 4] = os_type;
    Ok(out)
}

/// 置位/清除 boot 标志；置位时清掉其他三条记录的同一字节。
pub fn set_mbr_boot(lba0: &[u8], number: u32, on: bool) -> Result<Vec<u8>, EditError> {
    primary_slot(number)?;
    reject_mbr_geometry(lba0, None)?;
    let index = slot_index(number);
    require_live_mbr(lba0, number, index)?;
    let mut out = lba0.to_vec();
    if on {
        for other in 0..4usize {
            out[MBR_ENTRY_BASE + other * MBR_ENTRY_BYTES] = 0;
        }
    }
    out[MBR_ENTRY_BASE + index * MBR_ENTRY_BYTES] = if on { 0x80 } else { 0x00 };
    Ok(out)
}

/// 改一条 MBR 主分区记录的起止；起点与长度原样落位，不改类型与 boot 标志。
///
/// 只覆盖主分区 1..4：扩展容器与逻辑分区不在收缩/扩容范围内。
pub fn resize_mbr(
    lba0: &[u8],
    number: u32,
    start: u64,
    end: u64,
    total_lba: u64,
) -> Result<Vec<u8>, EditError> {
    primary_slot(number)?;
    let index = slot_index(number);
    require_live_mbr(lba0, number, index)?;
    if total_lba < 2 || start < 1 || start > end || end >= total_lba {
        return Err(EditError::OutOfRange {
            start,
            end,
            first: 1,
            last: total_lba.saturating_sub(1),
        });
    }
    if end > MBR_LBA_MAX {
        return Err(EditError::PastAddressSpace {
            start,
            sectors: end - start + 1,
            limit: MBR_LBA_MAX,
        });
    }
    reject_mbr_geometry(lba0, Some(total_lba))?;
    // 邻接自守（与 add_mbr 同判据）：其余槽位任一与新区间重叠即拒绝，且必须挡在
    // 返回新 LBA0 之前——决定层在写盘前只凭这里的结果放行。
    for other in 0..4usize {
        if other == index {
            continue;
        }
        let record = mbr_record(lba0, other)?;
        let Some((used_start, used_end)) = record.occupied_range(Some(total_lba)) else {
            continue;
        };
        if !(end < used_start || start > used_end) {
            return Err(EditError::Overlaps {
                start,
                end,
                existing_start: used_start,
                existing_end: used_end,
            });
        }
    }
    let mut out = lba0.to_vec();
    let offset = MBR_ENTRY_BASE + index * MBR_ENTRY_BYTES;
    out[offset + 8..offset + 12].copy_from_slice(&(start as u32).to_le_bytes());
    out[offset + 12..offset + 16].copy_from_slice(&((end - start + 1) as u32).to_le_bytes());
    Ok(out)
}

/// 切换 visible ↔ hidden 类型码；已在目标态时返回 `None`。
pub fn set_mbr_hidden(lba0: &[u8], number: u32, on: bool) -> Result<Option<Vec<u8>>, EditError> {
    primary_slot(number)?;
    reject_mbr_geometry(lba0, None)?;
    let index = slot_index(number);
    let current = require_live_mbr(lba0, number, index)?;
    if MBR_HIDDEN_PAIRS.iter().any(|&(visible, hidden)| {
        if on {
            hidden == current
        } else {
            visible == current
        }
    }) {
        return Ok(None);
    }
    let next = hidden_counterpart(current, on).ok_or(EditError::NoHiddenCounterpart(current))?;
    let mut out = lba0.to_vec();
    out[MBR_ENTRY_BASE + index * MBR_ENTRY_BYTES + 4] = next;
    Ok(Some(out))
}

/// MBR 主分区记录的重叠避让视图，返回闭区间。
///
/// 这是 `add`/`resize` 的空闲计算与最终重叠闸使用的集合，不是“在用记录末端”
/// 或表损伤判定视图。类型 0 残留与容器相交的部分仍在集合内；完全位于容器外
/// 的残留不产生区间。扩展链的全部 EBR 与逻辑项都由 `walk_extended` 限制在
/// 容器的半开区间 `[start, start + size)` 内，因此无需把扩展容器之后的盘尾
/// 一并划为已用。
pub fn mbr_used_ranges(lba0: &[u8], total_lba: u64) -> Result<Vec<(u64, u64)>, EditError> {
    reject_mbr_geometry(lba0, Some(total_lba))?;
    let mut used = Vec::new();
    for index in 0..4usize {
        let record = mbr_record(lba0, index)?;
        if let Some(range) = record.occupied_range(Some(total_lba)) {
            used.push(range);
        }
    }
    Ok(used)
}

/// MBR 在用记录的末端核对视图，返回闭区间。
///
/// 与 [`mbr_used_ranges`] 分开：类型 0 残留即使声明了很大的 LBA 范围，也不
/// 能进入 `last_usable` 的损伤核对；其盘内部分只在重叠避让视图中保留。
/// 在用记录的越界仍由 [`crate::table::mbr::primary::validate_entries`] 严格拒绝。
pub fn mbr_live_ranges(lba0: &[u8], total_lba: u64) -> Result<Vec<(u64, u64)>, EditError> {
    reject_mbr_geometry(lba0, Some(total_lba))?;
    let mut live = Vec::new();
    for index in 0..4usize {
        let record = mbr_record(lba0, index)?;
        if let Some(range) = record.live_range(Some(total_lba)) {
            live.push(range);
        }
    }
    Ok(live)
}

/// 写准入与占用读取共用的主 MBR 几何闸；解析层的纯 `parse` 仍只负责字节解码。
///
/// `total_lba` 未知（只改单字段的入口没有容器总扇区数）时跳过越容器边界判定，
/// 但仍拒绝条目间的重叠、零长度、地址空间溢出与超出 32 位 LBA 的区间。
fn reject_mbr_geometry(lba0: &[u8], total_lba: Option<u64>) -> Result<(), EditError> {
    let mut entries = [MbrEntry::default(); 4];
    for (index, entry) in entries.iter_mut().enumerate() {
        *entry = mbr_record(lba0, index)?;
    }
    for entry in entries.iter().filter(|entry| !entry.is_empty()) {
        let end = u64::from(entry.start_lba) + u64::from(entry.size_lba);
        if end > u64::from(u32::MAX) + 1 {
            return Err(EditError::UnusableTable(
                "an MBR entry exceeds the 32-bit LBA address space",
            ));
        }
    }
    crate::table::mbr::primary::validate_entries(&entries, total_lba).map_err(|error| {
        let why = if matches!(error, TableError::MbrInvalidEntry { .. }) {
            "an MBR entry has a zero length or an overflowing LBA range; repair the damaged MBR geometry or clear the slot with external partitioning tools"
        } else if matches!(error, TableError::MbrBeyondContainer { .. }) {
            "an MBR entry extends beyond the container"
        } else if matches!(error, TableError::MbrOverlappingEntries { .. }) {
            "two MBR entry ranges overlap; refusing to edit the table"
        } else {
            "the MBR entry geometry is invalid"
        };
        EditError::UnusableTable(why)
    })
}

/// MBR 的 `:last`：末端最靠后的主分区，扩展容器与保护记录除外。
pub fn mbr_last_live(lba0: &[u8]) -> Result<Option<u32>, EditError> {
    let mut best: Option<(u64, u32)> = None;
    for index in 0..4usize {
        let record = mbr_record(lba0, index)?;
        if record.is_empty()
            || record.part_type == TYPE_PROTECTIVE
            || MBR_CONTAINER_TYPES.contains(&record.part_type)
        {
            continue;
        }
        let end = u64::from(record.start_lba)
            .saturating_add(u64::from(record.size_lba))
            .saturating_sub(1);
        let number = u32::try_from(index + 1).expect("槽位 1..=4");
        if best.is_none_or(|(best_end, _)| end > best_end) {
            best = Some((end, number));
        }
    }
    Ok(best.map(|(_, number)| number))
}

fn check_mbr_add_type(os_type: u8) -> Result<(), EditError> {
    if os_type == 0 {
        return Err(EditError::ZeroTypeByte);
    }
    check_mbr_type_byte(os_type)
}

fn check_mbr_type_byte(os_type: u8) -> Result<(), EditError> {
    if os_type == TYPE_PROTECTIVE {
        return Err(EditError::ProtectiveTypeByte);
    }
    if MBR_CONTAINER_TYPES.contains(&os_type) {
        return Err(EditError::ContainerTypeByte(os_type));
    }
    Ok(())
}

fn primary_slot(number: u32) -> Result<(), EditError> {
    if (1..=4).contains(&number) {
        Ok(())
    } else {
        Err(EditError::SlotOutOfRange { number, max: 4 })
    }
}

fn slot_index(number: u32) -> usize {
    usize::try_from(number - 1).expect("槽位 1..=4")
}

fn require_live_mbr(lba0: &[u8], number: u32, index: usize) -> Result<u8, EditError> {
    let record = mbr_record(lba0, index)?;
    if record.is_empty() {
        return Err(EditError::PartitionEmpty(number));
    }
    if record.size_lba == 0 {
        return Err(EditError::UnusableTable(
            "the entry has a type byte but zero sectors; repair the damaged MBR geometry or clear the slot with external partitioning tools",
        ));
    }
    if record.part_type == TYPE_PROTECTIVE {
        return Err(EditError::ProtectiveTypeByte);
    }
    if MBR_CONTAINER_TYPES.contains(&record.part_type) {
        return Err(EditError::ContainerTypeByte(record.part_type));
    }
    Ok(record.part_type)
}

fn mbr_record(lba0: &[u8], index: usize) -> Result<MbrEntry, EditError> {
    let offset = MBR_ENTRY_BASE + index * MBR_ENTRY_BYTES;
    let Some(record) = lba0.get(offset..offset + MBR_ENTRY_BYTES) else {
        return Err(EditError::UnusableTable(
            "the MBR sector is shorter than 512 bytes",
        ));
    };
    Ok(MbrEntry {
        boot: record[0],
        part_type: record[4],
        start_lba: u32::from_le_bytes(record[8..12].try_into().expect("偏移已校验")),
        size_lba: u32::from_le_bytes(record[12..16].try_into().expect("偏移已校验")),
    })
}

fn hidden_counterpart(current: u8, hide: bool) -> Option<u8> {
    MBR_HIDDEN_PAIRS.iter().find_map(|&(visible, hidden)| {
        if hide && visible == current {
            Some(hidden)
        } else if !hide && hidden == current {
            Some(visible)
        } else {
            None
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mbr_bytes(entries: &[(u8, u32, u32)]) -> Vec<u8> {
        let mut sector = vec![0u8; 512];
        for (index, &(part_type, start, size)) in entries.iter().enumerate() {
            let offset = MBR_ENTRY_BASE + index * MBR_ENTRY_BYTES;
            sector[offset + 4] = part_type;
            sector[offset + 8..offset + 12].copy_from_slice(&start.to_le_bytes());
            sector[offset + 12..offset + 16].copy_from_slice(&size.to_le_bytes());
        }
        sector[MBR_SIGNATURE_OFFSET] = 0x55;
        sector[MBR_SIGNATURE_OFFSET + 1] = 0xAA;
        sector
    }

    #[test]
    fn resize_mbr_rewrites_start_and_size_in_place() {
        let lba0 = mbr_bytes(&[(0x83, 2048, 1024)]);
        let resized = resize_mbr(&lba0, 1, 2048, 4095, 8192).expect("主分区可扩");
        let record = mbr_record(&resized, 0).expect("记录可读");
        assert_eq!(record.part_type, 0x83, "类型字节保持不变");
        assert_eq!(record.start_lba, 2048);
        assert_eq!(record.size_lba, 2048);
        assert!(matches!(
            resize_mbr(&lba0, 1, 0, 100, 8192),
            Err(EditError::OutOfRange { .. })
        ));
        assert!(matches!(
            resize_mbr(&lba0, 1, 2048, 9000, 8192),
            Err(EditError::OutOfRange { .. })
        ));
    }

    #[test]
    fn an_extended_container_does_not_reserve_the_space_after_its_declared_end() {
        let lba0 = mbr_bytes(&[(0x0F, 100, 100)]);
        assert_eq!(mbr_used_ranges(&lba0, 1024), Ok(vec![(100, 199)]));

        let (added, number) = add_mbr(&lba0, Some(2), 300, 300, 0x83, 1024)
            .expect("容器声明结束后的 LBA300 应可新增主分区");
        assert_eq!(number, 2);
        assert_eq!(mbr_record(&added, 1).expect("新记录").start_lba, 300);

        let error = add_mbr(&lba0, Some(2), 150, 160, 0x83, 1024)
            .expect_err("容器内部仍必须被最终重叠闸拒绝");
        assert!(matches!(
            error,
            EditError::Overlaps {
                existing_start: 100,
                existing_end: 199,
                ..
            }
        ));
    }

    #[test]
    fn crossing_empty_residue_blocks_only_its_in_container_part() {
        let lba0 = mbr_bytes(&[(0, 1000, 100)]);
        assert_eq!(
            mbr_used_ranges(&lba0, 1024),
            Ok(vec![(1000, 1023)]),
            "越界空槽的盘内部分仍须参与落位避让"
        );
        assert_eq!(mbr_live_ranges(&lba0, 1024), Ok(vec![]));

        assert!(matches!(
            add_mbr(&lba0, Some(2), 1000, 1009, 0x83, 1024),
            Err(EditError::Overlaps {
                start: 1000,
                end: 1009,
                existing_start: 1000,
                existing_end: 1023,
            })
        ));
        let (added, number) =
            add_mbr(&lba0, Some(2), 990, 999, 0x83, 1024).expect("完全位于残留之前的请求应可新增");
        assert_eq!(number, 2);
        assert_eq!(mbr_record(&added, 1).expect("新槽").start_lba, 990);

        let lba0 = mbr_bytes(&[(0x83, 990, 5), (0, 1000, 100)]);
        assert_eq!(
            mbr_used_ranges(&lba0, 1024),
            Ok(vec![(990, 994), (1000, 1023)])
        );
        assert_eq!(mbr_live_ranges(&lba0, 1024), Ok(vec![(990, 994)]));
        assert!(matches!(
            resize_mbr(&lba0, 1, 990, 1009, 1024),
            Err(EditError::Overlaps {
                existing_start: 1000,
                existing_end: 1023,
                ..
            })
        ));
        let resized = resize_mbr(&lba0, 1, 990, 999, 1024).expect("扩到残留起点前一个扇区应成功");
        let resized = mbr_record(&resized, 0).expect("改后记录");
        assert_eq!(resized.start_lba, 990);
        assert_eq!(resized.size_lba, 10);
    }

    #[test]
    fn crossing_empty_residue_overlapping_a_live_entry_makes_the_table_unusable() {
        let lba0 = mbr_bytes(&[(0x83, 990, 5), (0, 992, 100)]);
        assert!(matches!(
            mbr_used_ranges(&lba0, 1024),
            Err(EditError::UnusableTable(why))
                if why.contains("two MBR entry ranges overlap")
        ));
        assert!(matches!(
            mbr_live_ranges(&lba0, 1024),
            Err(EditError::UnusableTable(why))
                if why.contains("two MBR entry ranges overlap")
        ));
        assert!(matches!(
            add_mbr(&lba0, Some(3), 100, 109, 0x83, 1024),
            Err(EditError::UnusableTable(_))
        ));
        assert!(matches!(
            resize_mbr(&lba0, 1, 990, 994, 1024),
            Err(EditError::UnusableTable(_))
        ));
    }

    #[test]
    fn completely_out_of_container_empty_residue_is_ignored_by_add_resize_and_ranges() {
        let mut entries = [
            (0x83u8, 100u32, 20u32),
            (0, 5000, 100),
            (0, 0, 0),
            (0, 0, 0),
        ];
        let lba0 = mbr_bytes(&entries);
        assert_eq!(
            mbr_used_ranges(&lba0, 1024),
            Ok(vec![(100, 119)]),
            "越界 type=0 残留不得进入 resize 的 last-usable/空闲计算"
        );

        let (added, number) =
            add_mbr(&lba0, Some(3), 300, 310, 0x83, 1024).expect("越界空槽不应阻止其他槽位新增");
        assert_eq!(number, 3);
        assert_eq!(mbr_record(&added, 2).expect("新槽").start_lba, 300);

        let resized =
            resize_mbr(&lba0, 1, 100, 199, 1024).expect("越界空槽不得作为现有分区扩容的邻居");
        assert_eq!(mbr_record(&resized, 0).expect("改后记录").size_lba, 100);

        entries[1] = (0x83, 5000, 100);
        let live_outside = mbr_bytes(&entries);
        assert!(
            matches!(
                mbr_used_ranges(&live_outside, 1024),
                Err(EditError::UnusableTable(_))
            ),
            "在用类型越界仍必须严格拒绝"
        );
    }

    #[test]
    fn in_container_empty_residue_still_blocks_add_and_resize() {
        let lba0 = mbr_bytes(&[(0x83, 100, 20), (0, 130, 10)]);
        assert_eq!(
            mbr_used_ranges(&lba0, 1024),
            Ok(vec![(100, 119), (130, 139)])
        );

        assert!(matches!(
            add_mbr(&lba0, Some(3), 135, 145, 0x83, 1024),
            Err(EditError::Overlaps {
                existing_start: 130,
                existing_end: 139,
                ..
            })
        ));
        assert!(matches!(
            resize_mbr(&lba0, 1, 100, 135, 1024),
            Err(EditError::Overlaps {
                existing_start: 130,
                existing_end: 139,
                ..
            })
        ));
    }

    #[test]
    fn a_primary_partition_after_an_extended_container_can_grow_right() {
        let lba0 = mbr_bytes(&[(0x0F, 100, 100), (0x83, 300, 20)]);
        let resized =
            resize_mbr(&lba0, 2, 300, 400, 1024).expect("主分区可以向容器声明终点之后的空闲区扩展");
        let record = mbr_record(&resized, 1).expect("调整后的记录");
        assert_eq!(record.start_lba, 300);
        assert_eq!(record.size_lba, 101);

        let error = resize_mbr(&lba0, 2, 150, 160, 1024).expect_err("把主分区移入扩展容器仍须拒绝");
        assert!(matches!(
            error,
            EditError::Overlaps {
                existing_start: 100,
                existing_end: 199,
                ..
            }
        ));
    }

    #[test]
    fn every_supported_extended_container_type_is_excluded_from_primary_edits() {
        for kind in MBR_CONTAINER_TYPES {
            let lba0 = mbr_bytes(&[(kind, 100, 100)]);
            assert!(mbr_used_ranges(&lba0, 1024).is_ok(), "容器自身仍参与避让");
            assert!(
                delete_mbr(&lba0, 1).is_err(),
                "0x{kind:02X} 容器不能按普通主槽删除"
            );
            assert!(
                set_mbr_type(&lba0, 1, 0x83).is_err(),
                "0x{kind:02X} 容器不能被改写类型"
            );
            assert!(
                resize_mbr(&lba0, 1, 100, 199, 1024).is_err(),
                "0x{kind:02X} 容器不能被当普通主分区收缩/扩容"
            );
        }
    }

    #[test]
    fn first_fit_picks_the_first_aligned_gap() {
        let used = [(2048, 4095)];
        let placed = first_fit(&used, 34, 8189, 2048, 1024).expect("应找到空洞");
        assert_eq!((placed.start(), placed.end()), (4096, 5119));
        assert_eq!(
            first_fit(&used, 2048, 4095, 1, 10),
            Err(EditError::NoGapFits { sectors: 10 })
        );
    }

    #[test]
    fn fixed_start_aligns_and_rejects_overlap() {
        let used = [(2048, 4095)];
        let placed = fixed_start(&used, 34, 8189, 2048, 10, 2100).expect("应对齐并落位");
        assert_eq!((placed.start(), placed.end()), (4096, 4105));
        assert!(matches!(
            fixed_start(&used, 34, 8189, 1, 10, 3000),
            Err(EditError::Overlaps { .. })
        ));
    }

    #[test]
    fn add_slot_stays_inside_a_shrunk_container() {
        let header = GptHeader {
            revision: 0x0001_0000,
            primary_lba: 1,
            backup_lba: 1000,
            first_usable_lba: 34,
            last_usable_lba: 967,
            disk_guid: Guid::ZERO,
            partition_entry_lba: 2,
            number_of_partition_entries: 128,
            size_of_partition_entry: 128,
            header_size: 92,
            entry_array_crc32: 0,
        };
        let mut entries = vec![PartitionEntry::EMPTY; 128];
        entries[0] = new_entry(100, 110, Guid([1; 16]), Guid([2; 16]), "keep");
        let mut table = GptTable {
            header,
            entries,
            sector_size: 512,
            total_bytes: 1001 * 512,
        };
        assert_eq!(table.add_slot(None, 900, 950), Ok(1));
        table.entries[1] = PartitionEntry {
            starting_lba: 500,
            ending_lba: 510,
            ..PartitionEntry::EMPTY
        };
        assert_eq!(
            table.add_slot(None, 505, 508),
            Err(EditError::Overlaps {
                start: 505,
                end: 508,
                existing_start: 500,
                existing_end: 510
            })
        );
        table.entries[1] = PartitionEntry::EMPTY;
        // 容器缩到 800 个扇区后末 LBA 为 799，备份数组从 767 起，可用末端收到 766。
        table.total_bytes = 800 * 512;
        assert_eq!(
            table.add_slot(None, 780, 790),
            Err(EditError::OutsideUsable {
                start: 780,
                end: 790,
                first: 34,
                last: 766,
            })
        );
    }

    #[test]
    fn mbr_add_uses_the_first_empty_slot_and_rejects_overlap() {
        let lba0 = mbr_bytes(&[(0x83, 2048, 1024)]);
        let (out, number) = add_mbr(&lba0, None, 4096, 5119, 0x83, 8192).expect("应可新增");
        assert_eq!(number, 2);
        assert_eq!(out[MBR_ENTRY_BASE + 16 + 4], 0x83);
        // CHS 两字段写 LBA-only 占位（gdisk 同值；fdisk/parted 在 >1023 柱面溢出钳位
        // 后也是同值）：起点 [FE FF FF]、终点 [FE FF FF]
        assert_eq!(
            &out[MBR_ENTRY_BASE + 16 + 1..MBR_ENTRY_BASE + 16 + 4],
            &[0xFE, 0xFF, 0xFF]
        );
        assert_eq!(
            &out[MBR_ENTRY_BASE + 16 + 5..MBR_ENTRY_BASE + 16 + 8],
            &[0xFE, 0xFF, 0xFF]
        );
        assert!(matches!(
            add_mbr(&out, None, 3000, 3500, 0x83, 8192),
            Err(EditError::Overlaps { .. })
        ));
    }

    #[test]
    fn mbr_add_and_resize_avoid_residual_type_zero_ranges() {
        let lba0 = mbr_bytes(&[(0x83, 2048, 1024), (0, 5000, 100)]);
        assert!(matches!(
            add_mbr(&lba0, None, 4900, 5050, 0x83, 8192),
            Err(EditError::Overlaps {
                existing_start: 5000,
                existing_end: 5099,
                ..
            })
        ));

        let resize_source = mbr_bytes(&[(0x83, 2048, 1024), (0x83, 4096, 100), (0, 5000, 100)]);
        assert!(matches!(
            resize_mbr(&resize_source, 2, 4096, 5050, 8192),
            Err(EditError::Overlaps { .. })
        ));
    }

    #[test]
    fn mbr_add_rejects_overlapping_existing_geometry_before_writing() {
        let lba0 = mbr_bytes(&[(0x83, 2048, 1024), (0x83, 3000, 1024)]);
        assert!(matches!(
            add_mbr(&lba0, None, 6000, 6100, 0x83, 8192),
            Err(EditError::UnusableTable(_))
        ));
    }

    #[test]
    fn zero_length_mbr_error_does_not_promise_an_inapplicable_delete() {
        let lba0 = mbr_bytes(&[(0x83, 2048, 0)]);
        let error = set_mbr_type(&lba0, 1, 0x83).expect_err("零长度坏槽不得进入属性修改");
        let EditError::UnusableTable(why) = error else {
            panic!("应给出不可编辑几何错误：{error:?}");
        };
        assert!(!why.contains("`delete` clears it"), "{why}");
        assert!(why.contains("external partitioning tools"), "{why}");
    }

    #[test]
    fn mbr_delete_clears_only_the_record() {
        let lba0 = mbr_bytes(&[(0x83, 2048, 1024)]);
        let out = delete_mbr(&lba0, 1).expect("应可删除");
        assert_eq!(&out[MBR_ENTRY_BASE..MBR_ENTRY_BASE + 16], &[0u8; 16]);
        assert_eq!(&out[510..512], &[0x55, 0xAA]);
    }

    #[test]
    fn hidden_flag_round_trips_and_has_no_counterpart_for_linux() {
        let lba0 = mbr_bytes(&[(0x0C, 2048, 1024), (0x83, 4096, 1024)]);
        let hidden = set_mbr_hidden(&lba0, 1, true).expect("FAT32 LBA 有隐藏码");
        assert_eq!(
            hidden.as_ref().map(|bytes| bytes[MBR_ENTRY_BASE + 4]),
            Some(0x1C)
        );
        let visible = set_mbr_hidden(hidden.as_ref().expect("有内容"), 1, false).expect("应可还原");
        assert_eq!(
            visible.as_ref().map(|bytes| bytes[MBR_ENTRY_BASE + 4]),
            Some(0x0C)
        );
        assert_eq!(
            set_mbr_hidden(&lba0, 2, true),
            Err(EditError::NoHiddenCounterpart(0x83))
        );
    }

    #[test]
    fn boot_flag_on_an_extended_container_is_refused() {
        let lba0 = mbr_bytes(&[(TYPE_EXTENDED, 2048, 1024)]);
        assert_eq!(
            set_mbr_boot(&lba0, 1, true),
            Err(EditError::ContainerTypeByte(TYPE_EXTENDED))
        );
    }

    #[test]
    fn mbr_boot_flag_moves_between_slots() {
        let mut lba0 = mbr_bytes(&[(0x83, 2048, 1024), (0x83, 4096, 1024), (0x83, 6144, 1024)]);
        lba0[MBR_ENTRY_BASE] = 0x80;
        lba0[MBR_ENTRY_BASE + MBR_ENTRY_BYTES] = 0x80;
        let with_boot = set_mbr_boot(&lba0, 3, true).expect("应可置位");
        assert_eq!(with_boot[MBR_ENTRY_BASE], 0);
        assert_eq!(with_boot[MBR_ENTRY_BASE + MBR_ENTRY_BYTES], 0);
        assert_eq!(with_boot[MBR_ENTRY_BASE + 2 * MBR_ENTRY_BYTES], 0x80);
    }

    #[test]
    fn protective_record_is_not_an_editable_boot_or_hidden_target() {
        let mut lba0 = mbr_bytes(&[(TYPE_PROTECTIVE, 1, 100), (0x83, 200, 20)]);
        lba0[MBR_ENTRY_BASE] = 0x80;
        let original = lba0.clone();
        assert_eq!(
            set_mbr_boot(&lba0, 1, true),
            Err(EditError::ProtectiveTypeByte)
        );
        assert_eq!(
            set_mbr_boot(&lba0, 1, false),
            Err(EditError::ProtectiveTypeByte)
        );
        assert_eq!(
            set_mbr_hidden(&lba0, 1, true),
            Err(EditError::ProtectiveTypeByte)
        );
        assert_eq!(lba0, original);
    }

    #[test]
    fn mbr_last_live_skips_protective_record() {
        let mixed = mbr_bytes(&[(TYPE_PROTECTIVE, 1, 1000), (0x83, 2000, 100)]);
        assert_eq!(mbr_last_live(&mixed), Ok(Some(2)));
        let only_protective = mbr_bytes(&[(TYPE_PROTECTIVE, 1, 1000)]);
        assert_eq!(mbr_last_live(&only_protective), Ok(None));
    }

    #[test]
    fn damaged_mbr_geometry_blocks_single_field_edits() {
        let cases: Vec<(Vec<u8>, u32)> = vec![
            // 目标槽 3 正常，前两条重叠。
            (
                mbr_bytes(&[(0x83, 100, 20), (0x83, 110, 20), (0x83, 400, 10)]),
                3,
            ),
            // 目标槽 2 正常，槽 1 零长度。
            (mbr_bytes(&[(0x83, 100, 0), (0x83, 400, 10)]), 2),
            // 目标槽 2 正常，槽 1 越过 32 位 LBA 地址空间。
            (mbr_bytes(&[(0x83, u32::MAX - 4, 16), (0x83, 400, 10)]), 2),
        ];
        for (lba0, number) in cases {
            assert!(
                matches!(delete_mbr(&lba0, number), Err(EditError::UnusableTable(_))),
                "delete_mbr 应拒绝几何损伤的表"
            );
            assert!(
                matches!(
                    set_mbr_type(&lba0, number, 0x83),
                    Err(EditError::UnusableTable(_))
                ),
                "set_mbr_type 应拒绝几何损伤的表"
            );
            assert!(
                matches!(
                    set_mbr_boot(&lba0, number, true),
                    Err(EditError::UnusableTable(_))
                ),
                "set_mbr_boot 应拒绝几何损伤的表"
            );
            assert!(
                matches!(
                    set_mbr_hidden(&lba0, number, true),
                    Err(EditError::UnusableTable(_))
                ),
                "set_mbr_hidden 应拒绝几何损伤的表"
            );
        }
    }

    #[test]
    fn esp_flag_has_no_attribute_effect_and_only_an_explicit_type_changes_it() {
        let original = PartitionEntry {
            partition_type_guid: Guid([0x11; 16]),
            unique_partition_guid: Guid([0x22; 16]),
            starting_lba: 2048,
            ending_lba: 3071,
            attributes: 0xABCD,
            name: PartitionName::EMPTY,
            tail: vec![0x77; 16],
        };
        for on in [true, false] {
            let mut unchanged = original.clone();
            apply_gpt_flag(&mut unchanged, GptFlag::Esp, on, None).expect("ESP 无属性位");
            assert_eq!(unchanged, original);
        }

        let esp = Guid::parse("C12A7328-F81F-11D2-BA4B-00A0C93EC93B").expect("ESP GUID");
        let mut typed = original.clone();
        apply_gpt_flag(&mut typed, GptFlag::Esp, true, Some(esp)).expect("显式类型可写");
        assert_eq!(typed.partition_type_guid, esp);
        assert_eq!(typed.attributes, original.attributes);
        assert_eq!(typed.unique_partition_guid, original.unique_partition_guid);
        assert_eq!(typed.name, original.name);
        assert_eq!(typed.tail, original.tail);
    }
}
