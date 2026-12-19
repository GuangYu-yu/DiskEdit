//! 新建分区表的纯计算：容量、几何、内容、覆盖探测与冲突判定。
//!
//! 这里只回答"如果新建，应当写出哪些字节、哪些区间已有数据、是否会压到既有
//! 分区"。读盘由观察层完成，判定层把读到的字节交给这些函数；因此同一份快照
//! 总能得到同一份内容（磁盘 GUID 由调用方给定）。

use crate::region::Region;
use crate::table::gpt::entries::{PartitionEntry, PartitionName, serialize_entries};
use crate::table::gpt::header::GptHeader;
use crate::table::gpt::parse::entry_array_span;
use crate::table::mbr::primary::{TYPE_PROTECTIVE, size_in_lba};
use crate::table::{
    ENTRY_MIN_BYTES, GPT_MIN_HEADER_SIZE, Guid, MAX_ENTRIES, PRIMARY_ARRAY_LBA, PRIMARY_HEADER_LBA,
    TableError,
};

/// 新表的条目数。
pub const DEFAULT_ENTRY_COUNT: u32 = MAX_ENTRIES;
/// 新表的单条条目字节数。
pub const DEFAULT_ENTRY_SIZE: u32 = ENTRY_MIN_BYTES as u32;

/// MBR 引导扇区的固定字节数。
pub const MBR_SECTOR_BYTES: usize = 512;
/// 四条 MBR 记录的起始偏移。
pub const MBR_ENTRY_BASE: usize = 446;
/// 四条 MBR 记录的结束偏移。
pub const MBR_ENTRY_END: usize = 510;
/// 引导签名所在偏移。
pub const MBR_SIGNATURE_AT: usize = 510;

/// 新建哪一种表。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Format {
    Gpt,
    Mbr,
}

/// 容量不足以容纳请求的表。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CapacityError {
    /// GPT 至少需要这么多逻辑块。
    Gpt { min_sectors: u64, sector_size: u64 },
    /// MBR 至少需要三个逻辑块。
    Mbr { sector_size: u64 },
}

impl CapacityError {
    /// 固定的一句话成因。
    pub fn describe(self) -> String {
        match self {
            Self::Gpt {
                min_sectors,
                sector_size,
            } => format!(
                "a GPT needs at least {min_sectors} sectors of {sector_size} bytes ({} bytes)",
                min_sectors.saturating_mul(sector_size)
            ),
            Self::Mbr { sector_size } => {
                format!("an MBR needs at least 3 sectors of {sector_size} bytes")
            }
        }
    }
}

/// 条目数组占用的逻辑块数。
pub fn gpt_span(sector_size: u64) -> Result<u64, TableError> {
    entry_array_span(DEFAULT_ENTRY_COUNT, DEFAULT_ENTRY_SIZE, sector_size)
}

/// GPT 的最小逻辑块数：主头、主数组、备份数组、备份头，外加两端各一个引导块。
pub fn gpt_min_sectors(sector_size: u64) -> Result<u64, TableError> {
    Ok(gpt_span(sector_size)?.saturating_mul(2).saturating_add(4))
}

/// 容量下限检查；不合格在预检阶段落成拒绝，不写盘。
pub fn check_capacity(
    format: Format,
    total_bytes: u64,
    sector_size: u64,
) -> Result<(), CapacityError> {
    if sector_size == 0 {
        return Err(CapacityError::Mbr { sector_size });
    }
    let total_lba = total_bytes / sector_size;
    match format {
        Format::Gpt => {
            let Ok(min_sectors) = gpt_min_sectors(sector_size) else {
                return Err(CapacityError::Gpt {
                    min_sectors: u64::MAX,
                    sector_size,
                });
            };
            if total_lba < min_sectors {
                Err(CapacityError::Gpt {
                    min_sectors,
                    sector_size,
                })
            } else {
                Ok(())
            }
        }
        Format::Mbr => {
            if total_lba < 3 {
                Err(CapacityError::Mbr { sector_size })
            } else {
                Ok(())
            }
        }
    }
}

/// GPT 的固定几何与各段的字节区间。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GptLayout {
    pub sector_size: u64,
    pub total_lba: u64,
    pub span: u64,
    pub last_lba: u64,
    pub first_usable_lba: u64,
    pub last_usable_lba: u64,
    pub backup_array_lba: u64,
}

impl GptLayout {
    /// 保护 MBR。
    pub fn protective(&self) -> Region {
        Region::sized(0, self.sector_size).expect("扇区区间自洽")
    }

    pub fn primary_header(&self) -> Region {
        Region::sized(PRIMARY_HEADER_LBA * self.sector_size, self.sector_size)
            .expect("主头区间自洽")
    }

    pub fn primary_array(&self) -> Region {
        Region::sized(
            PRIMARY_ARRAY_LBA * self.sector_size,
            self.span * self.sector_size,
        )
        .expect("主数组区间自洽")
    }

    pub fn backup_array(&self) -> Region {
        Region::sized(
            self.backup_array_lba * self.sector_size,
            self.span * self.sector_size,
        )
        .expect("备份数组区间自洽")
    }

    pub fn backup_header(&self) -> Region {
        Region::sized(self.last_lba * self.sector_size, self.sector_size).expect("备份头区间自洽")
    }

    /// 写前/写后需要比较的全部区间，按 LBA 升序。
    pub fn regions(&self) -> [Region; 5] {
        [
            self.protective(),
            self.primary_header(),
            self.primary_array(),
            self.backup_array(),
            self.backup_header(),
        ]
    }
}

/// 计算 GPT 几何；容量不足时返回几何错误（容量拒绝由 [`check_capacity`] 先行）。
pub fn gpt_layout(total_bytes: u64, sector_size: u64) -> Result<GptLayout, TableError> {
    if sector_size == 0 {
        return Err(TableError::InvalidGeometry("sector size is zero"));
    }
    let span = gpt_span(sector_size)?;
    let min = span
        .checked_mul(2)
        .and_then(|value| value.checked_add(4))
        .ok_or(TableError::InvalidGeometry("GPT minimum overflow"))?;
    let total_lba = total_bytes / sector_size;
    if total_lba < min {
        return Err(TableError::InvalidGeometry("target is too small for a GPT"));
    }
    let last_lba = total_lba - 1;
    let first_usable_lba = PRIMARY_ARRAY_LBA
        .checked_add(span)
        .ok_or(TableError::InvalidGeometry("usable start overflow"))?;
    let backup_array_lba = last_lba - span;
    let last_usable_lba = backup_array_lba
        .checked_sub(1)
        .ok_or(TableError::InvalidGeometry("usable end underflow"))?;
    Ok(GptLayout {
        sector_size,
        total_lba,
        span,
        last_lba,
        first_usable_lba,
        last_usable_lba,
        backup_array_lba,
    })
}

/// 一段要写出的字节。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Segment {
    pub region: Region,
    pub bytes: Vec<u8>,
}

/// 一份新 GPT 的全部写段，顺序即落盘顺序（备份在前、主副本在后）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GptContent {
    pub layout: GptLayout,
    pub segments: Vec<Segment>,
}

impl GptContent {
    /// 追加保护 MBR 写段；已合规时不写，无法判读为已合规时写整扇区。
    pub fn with_protective(mut self, lba0: &[u8], total_lba: u64) -> Self {
        if let Some(bytes) = protective_mbr_content(lba0, total_lba) {
            self.push_protective(bytes);
        }
        self
    }

    /// 显式覆盖已有普通 MBR：保留引导代码，清空四条旧分区槽并写入规范保护记录。
    pub fn replacing_existing_mbr(mut self, lba0: &[u8], total_lba: u64) -> Self {
        self.push_protective(protective_mbr_image(lba0, total_lba));
        self
    }

    fn push_protective(&mut self, mut bytes: Vec<u8>) {
        let region = self.layout.protective();
        let len = usize::try_from(region.len()).expect("扇区区间自洽");
        bytes.resize(len, 0);
        self.segments.push(Segment { region, bytes });
    }
}

/// 生成一份空 GPT：重建主备头与两份条目数组。
pub fn gpt_content(
    total_bytes: u64,
    sector_size: u64,
    disk_guid: Guid,
) -> Result<GptContent, TableError> {
    let layout = gpt_layout(total_bytes, sector_size)?;
    let sector_len = usize::try_from(sector_size)
        .map_err(|_| TableError::InvalidGeometry("sector size does not fit usize"))?;
    let entries = vec![empty_entry(); DEFAULT_ENTRY_COUNT as usize];
    let array = serialize_entries(
        &entries,
        DEFAULT_ENTRY_COUNT,
        DEFAULT_ENTRY_SIZE,
        sector_len,
    )?;
    let logical = DEFAULT_ENTRY_COUNT as usize * DEFAULT_ENTRY_SIZE as usize;

    let base = GptHeader {
        revision: 0x0001_0000,
        primary_lba: PRIMARY_HEADER_LBA,
        backup_lba: layout.last_lba,
        first_usable_lba: layout.first_usable_lba,
        last_usable_lba: layout.last_usable_lba,
        disk_guid,
        partition_entry_lba: PRIMARY_ARRAY_LBA,
        number_of_partition_entries: DEFAULT_ENTRY_COUNT,
        size_of_partition_entry: DEFAULT_ENTRY_SIZE,
        header_size: GPT_MIN_HEADER_SIZE,
        // serialize 会按实际数组重算，这里的占位值不会被写出。
        entry_array_crc32: 0,
    };
    let primary_header = base.serialize(sector_len, &array[..logical])?;

    let backup = GptHeader {
        primary_lba: layout.last_lba,
        backup_lba: PRIMARY_HEADER_LBA,
        partition_entry_lba: layout.backup_array_lba,
        ..base
    };
    let backup_header = backup.serialize(sector_len, &array[..logical])?;

    Ok(GptContent {
        layout,
        segments: vec![
            Segment {
                region: layout.backup_array(),
                bytes: array.clone(),
            },
            Segment {
                region: layout.backup_header(),
                bytes: backup_header,
            },
            Segment {
                region: layout.primary_array(),
                bytes: array,
            },
            Segment {
                region: layout.primary_header(),
                bytes: primary_header,
            },
        ],
    })
}

fn empty_entry() -> PartitionEntry {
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

/// 候选逻辑块大小：当前容器值优先，其余取自 [`crate::geometry::SectorSize::ALLOWED`]；去重。
pub fn candidate_sizes(sector_size: u64) -> Vec<u64> {
    crate::geometry::SectorSize::candidates(&[sector_size])
}

/// 清掉 LBA0 尾部内嵌的 GPT 签名（可能来自旧表），保留其余字节。
pub fn clear_embedded_gpt_signature(lba0: &mut [u8], sector_size: u64) {
    const SIGNATURE: &[u8; 8] = b"EFI PART";
    for size in candidate_sizes(sector_size) {
        let Ok(at) = usize::try_from(size) else {
            continue;
        };
        if at + SIGNATURE.len() <= lba0.len() && &lba0[at..at + SIGNATURE.len()] == SIGNATURE {
            lba0[at..at + SIGNATURE.len()].fill(0);
        }
    }
}

/// 新建 MBR 的 LBA0：保留引导代码，清空四条记录并置签名。
pub fn new_mbr_lba0(lba0: &[u8], sector_size: u64) -> Vec<u8> {
    let mut out = lba0.to_vec();
    if out.len() < MBR_SECTOR_BYTES {
        out.resize(MBR_SECTOR_BYTES, 0);
    }
    clear_embedded_gpt_signature(&mut out, sector_size);
    out[MBR_ENTRY_BASE..MBR_ENTRY_END].fill(0);
    out[MBR_SIGNATURE_AT] = 0x55;
    out[MBR_SIGNATURE_AT + 1] = 0xAA;
    out
}

/// 保护 MBR 的 `SizeInLBA` 不是本容器规范值时的两种情形。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PmbrIssue {
    /// 值小于规范值：容器扩容后的旧值。
    Stale,
    /// 值等于按 512 字节逻辑扇区算出的规范值。
    Compat512,
}

/// 保护 MBR 的规格结论。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PmbrSize {
    Normal,
    NeedsRepair {
        cause: PmbrIssue,
    },
    /// 值比两个合法取值都大：可能是更大盘的截断副本，拒绝自动修复。
    Inconsistent,
    /// LBA0 的额外槽位不是纯保护/空白布局（混合 MBR 或外来非保护记录），
    /// 自动规范化会清掉它们，因此拒绝重写。
    NonProtective,
}

/// 新 GPT 建表时 LBA0 已有内容的布局分类。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Lba0Layout {
    /// 纯保护 MBR 或四条槽全零的空白布局，可由保护 MBR 规范化逻辑处理。
    ProtectiveOrBlank,
    /// 没有保护记录的普通 MBR（四条槽中至少有一条非空）。
    OrdinaryMbr,
    /// 保护记录 0xEE 与其它非空槽并存，或保护记录不在首槽的混合/异常布局。
    Hybrid,
}

/// 按四条分区槽分类 LBA0 布局；短缓冲无法判读时按混合/异常拒绝。
pub fn lba0_layout(lba0: &[u8]) -> Lba0Layout {
    if lba0.len() < MBR_SECTOR_BYTES {
        return Lba0Layout::Hybrid;
    }
    let slots = &lba0[MBR_ENTRY_BASE..MBR_ENTRY_END];
    let slots = slots.as_chunks::<16>().0;
    let non_empty: Vec<usize> = slots
        .iter()
        .enumerate()
        .filter(|(_, slot)| !slot.iter().all(|&byte| byte == 0))
        .map(|(index, _)| index)
        .collect();
    if non_empty.is_empty() {
        return Lba0Layout::ProtectiveOrBlank;
    }
    let protective = slots
        .iter()
        .enumerate()
        .filter(|(_, slot)| slot.iter().any(|&byte| byte != 0) && slot[4] == TYPE_PROTECTIVE)
        .map(|(index, _)| index)
        .collect::<Vec<_>>();
    if !protective.is_empty() {
        if protective == [0] && non_empty == [0] {
            Lba0Layout::ProtectiveOrBlank
        } else {
            Lba0Layout::Hybrid
        }
    } else {
        Lba0Layout::OrdinaryMbr
    }
}

/// 只有纯保护 MBR 或四条槽全零的空白 LBA0 才允许自动规范化。
///
/// 第一条记录可以是 0xEE 保护记录；其余槽位必须整条为零。任何其它非零槽位都
/// 按混合 MBR 或外来保护布局保留，不能被“SizeInLBA 不合规”顺手清空。
fn pmbr_layout_is_normalizable(lba0: &[u8]) -> bool {
    let slots = &lba0[MBR_ENTRY_BASE..MBR_ENTRY_END];
    for (index, slot) in slots.as_chunks::<16>().0.iter().enumerate() {
        if slot.iter().all(|&byte| byte == 0) {
            continue;
        }
        if index == 0 && slot[4] == TYPE_PROTECTIVE {
            continue;
        }
        return false;
    }
    true
}

/// 判定保护 MBR 的 SizeInLBA；只读 LBA0 前 512 字节。
///
/// 缓冲不足 512 字节或逻辑块为零时无法判读，按 `Inconsistent`（拒绝自动修复）返回，
/// 而不是折叠成 `Normal`：没有可信的 SizeInLBA 就不能声称保护 MBR 已合规。
pub fn pmbr_size_state(lba0: &[u8], total_bytes: u64, table_sector_size: u64) -> PmbrSize {
    if lba0.len() < MBR_SECTOR_BYTES || table_sector_size == 0 {
        return PmbrSize::Inconsistent;
    }
    let size = read_u32(lba0, MBR_ENTRY_BASE + 12);
    let expected = size_in_lba(total_bytes / table_sector_size);
    let compat = size_in_lba(total_bytes / 512);
    if size == expected {
        PmbrSize::Normal
    } else if !pmbr_layout_is_normalizable(lba0) {
        PmbrSize::NonProtective
    } else if size == compat {
        PmbrSize::NeedsRepair {
            cause: PmbrIssue::Compat512,
        }
    } else if size < expected {
        PmbrSize::NeedsRepair {
            cause: PmbrIssue::Stale,
        }
    } else {
        PmbrSize::Inconsistent
    }
}

/// 保护 MBR 已合规时返回 `None`，否则返回至少一整扇区（512 字节）的新内容。
///
/// 合规判据覆盖重写会改动的每个字段：签名、LBA0 尾部、槽位 2–4、槽位 1 的
/// BootIndicator、两个 CHS、类型、起点与 SizeInLBA。缓冲不足 512 字节或容器
/// 总扇区数为零时无法判读为已合规，按需要重写处理：与 [`pmbr_size_state`] 对
/// 同一输入判 `Inconsistent` 的口径一致，不能折叠成“已合规、无需写”。
pub fn protective_mbr_content(lba0: &[u8], total_lba: u64) -> Option<Vec<u8>> {
    if lba0.len() >= MBR_SECTOR_BYTES && !pmbr_layout_is_normalizable(lba0) {
        return None;
    }
    if lba0.len() >= MBR_SECTOR_BYTES && total_lba > 0 {
        let want_size = size_in_lba(total_lba);
        let reserved_zero = lba0[MBR_SECTOR_BYTES..].iter().all(|&byte| byte == 0);
        if has_signature(lba0) && reserved_zero {
            let rec = &lba0[MBR_ENTRY_BASE..MBR_ENTRY_BASE + 16];
            let other_slots_zero = lba0[MBR_ENTRY_BASE + 16..MBR_SIGNATURE_AT]
                .iter()
                .all(|&byte| byte == 0);
            if other_slots_zero
                && rec[4] == TYPE_PROTECTIVE
                && rec[0] == 0x00
                && rec[1..4] == [0x00, 0x02, 0x00]
                && rec[5..8] == [0xFF, 0xFF, 0xFF]
                && read_u32(rec, 8) == 1
                && read_u32(rec, 12) == want_size
            {
                return None;
            }
        }
    }
    Some(protective_mbr_image(lba0, total_lba))
}

/// 生成规范保护 MBR：保留 `0..446`，重写槽位 1 与 `446..510`，清空尾部并置签名。
pub fn protective_mbr_image(lba0: &[u8], total_lba: u64) -> Vec<u8> {
    let mut out = lba0.to_vec();
    if out.len() < MBR_SECTOR_BYTES {
        out.resize(MBR_SECTOR_BYTES, 0);
    }
    out[MBR_ENTRY_BASE..MBR_ENTRY_END].fill(0);
    out[MBR_SECTOR_BYTES..].fill(0);
    let rec = &mut out[MBR_ENTRY_BASE..MBR_ENTRY_BASE + 16];
    rec[0] = 0x00;
    rec[1..4].copy_from_slice(&[0x00, 0x02, 0x00]);
    rec[4] = TYPE_PROTECTIVE;
    rec[5..8].copy_from_slice(&[0xFF, 0xFF, 0xFF]);
    rec[8..12].copy_from_slice(&1u32.to_le_bytes());
    rec[12..16].copy_from_slice(&size_in_lba(total_lba).to_le_bytes());
    out[MBR_SIGNATURE_AT] = 0x55;
    out[MBR_SIGNATURE_AT + 1] = 0xAA;
    out
}

fn has_signature(lba0: &[u8]) -> bool {
    lba0.len() > MBR_SIGNATURE_AT
        && lba0[MBR_SIGNATURE_AT] == 0x55
        && lba0[MBR_SIGNATURE_AT + 1] == 0xAA
}

fn read_u32(bytes: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes(bytes[offset..offset + 4].try_into().expect("偏移已校验"))
}

/// 覆盖门的三态探测结论。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TableProbe {
    /// 表区与签名区全零。
    Empty,
    /// 不是可识别的表，但表区有非零字节。
    Unrecognized,
    /// 已能识别出 GPT 或 MBR。
    Recognized,
}

impl TableProbe {
    /// 识别优先；无法识别时再看表区是否全零。
    pub fn classify(recognized: bool, blank: bool) -> Self {
        if recognized {
            Self::Recognized
        } else if blank {
            Self::Empty
        } else {
            Self::Unrecognized
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Empty => "empty",
            Self::Unrecognized => "unrecognized",
            Self::Recognized => "recognized",
        }
    }
}

/// 既有分区占用的字节区间，半开 `[start, end)`。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PartitionSpan {
    pub label: String,
    pub start: u64,
    /// 区间末端（不含）。调用方必须按半开区间构造；闭区间的末扇区在此之外。
    pub end: u64,
}

/// 一段带名字的写入区间，用于冲突消息。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LabeledRegion {
    pub label: &'static str,
    pub region: Region,
}

/// 新表写入与既有分区的一次重叠。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Conflict {
    pub partition: String,
    pub written: &'static str,
    pub written_region: Region,
}

/// 第一个与写入区间重叠的既有分区。
///
/// 区间倒置或越界不是"没有冲突"：那是判不了，按错误返回，调用方不得继续写表。
pub fn first_conflict(
    regions: &[LabeledRegion],
    spans: &[PartitionSpan],
) -> Result<Option<Conflict>, TableError> {
    for span in spans {
        let occupied = Region::new(span.start, span.end).map_err(|_| {
            TableError::InvalidGeometry("an existing partition span is inverted or out of range")
        })?;
        for written in regions {
            if written.region.overlaps(occupied) {
                return Ok(Some(Conflict {
                    partition: span.label.clone(),
                    written: written.label,
                    written_region: written.region,
                }));
            }
        }
    }
    Ok(None)
}

/// 所有采集区间是否全零（至少一段）。
pub fn regions_blank(regions: &[(Region, Vec<u8>)]) -> bool {
    !regions.is_empty()
        && regions
            .iter()
            .all(|(_, bytes)| bytes.iter().all(|&b| b == 0))
}

/// MBR 表写入需要清掉的 GPT 签名绝对偏移（不含表头/表尾三段本身）。
pub fn signature_sites(total_bytes: u64, sector_size: u64) -> Vec<u64> {
    let mut sites = Vec::new();
    for size in candidate_sizes(sector_size) {
        // 主 GPT 头在 LBA 1、备份头在倒数扇区；两个站点都必须完整落在目标内。
        if total_bytes / size < 2 {
            continue;
        }
        let first = size;
        let last = (total_bytes / size - 1) * size;
        for offset in [first, last] {
            if !sites.contains(&offset) {
                sites.push(offset);
            }
        }
    }
    sites
}

#[cfg(test)]
mod tests {
    use super::*;

    const SS: u64 = 512;
    const TOTAL: u64 = 4 * 1024 * 1024;

    #[test]
    fn gpt_minimum_matches_the_classic_layout() {
        assert_eq!(gpt_span(SS).unwrap(), 32);
        assert_eq!(gpt_min_sectors(SS).unwrap(), 68);
        assert!(check_capacity(Format::Gpt, 67 * SS, SS).is_err());
        assert!(check_capacity(Format::Gpt, 68 * SS, SS).is_ok());
    }

    #[test]
    fn gpt_content_writes_both_copies_with_consistent_crc() {
        let content = gpt_content(TOTAL, SS, Guid([7; 16])).expect("应可构造");
        assert_eq!(content.segments.len(), 4);
        let layout = content.layout;
        assert_eq!(layout.last_lba, TOTAL / SS - 1);
        assert_eq!(layout.first_usable_lba, 34);
        assert_eq!(layout.last_usable_lba, layout.last_lba - 33);

        let primary = &content.segments[3];
        let backup = &content.segments[1];
        let header = GptHeader::parse(&primary.bytes).expect("主头可解析");
        assert_eq!(header.primary_lba, 1);
        assert_eq!(header.backup_lba, layout.last_lba);
        let backup_header = GptHeader::parse(&backup.bytes).expect("备份头可解析");
        assert_eq!(backup_header.primary_lba, layout.last_lba);
        assert_eq!(backup_header.partition_entry_lba, layout.backup_array_lba);
        assert_eq!(header.entry_array_crc32, backup_header.entry_array_crc32);
    }

    #[test]
    fn protective_mbr_is_rewritten_only_when_non_canonical() {
        let canonical = protective_mbr_image(&[0u8; 512], 2048);
        // CHS 两字段写 UEFI 2.10 §5.2.3 Table 5.4 的推荐占位：
        // StartCHS 0x000200、EndCHS 0xFFFFFF（GPT 下固件不使用 CHS）
        assert_eq!(
            &canonical[MBR_ENTRY_BASE + 1..MBR_ENTRY_BASE + 4],
            &[0x00, 0x02, 0x00]
        );
        assert_eq!(
            &canonical[MBR_ENTRY_BASE + 5..MBR_ENTRY_BASE + 8],
            &[0xFF, 0xFF, 0xFF]
        );
        assert!(protective_mbr_content(&canonical, 2048).is_none());

        let mut stale = canonical.clone();
        stale[446 + 12..446 + 16].copy_from_slice(&7u32.to_le_bytes());
        let rewritten = protective_mbr_content(&stale, 2048).expect("应重写");
        assert_eq!(&rewritten[446 + 12..446 + 16], &2047u32.to_le_bytes());

        let mut dirty_tail = canonical;
        dirty_tail.resize(4096, 0);
        dirty_tail[3000] = 1;
        assert!(protective_mbr_content(&dirty_tail, 2048).is_some());
    }

    #[test]
    fn pmbr_size_state_distinguishes_stale_compat_and_inconsistent() {
        let mut lba0 = vec![0u8; 4096];
        lba0[446 + 4] = TYPE_PROTECTIVE;
        // 4Kn 容器：规范值是 total/4096 - 1。
        lba0[446 + 12..446 + 16].copy_from_slice(&1023u32.to_le_bytes());
        assert_eq!(
            pmbr_size_state(&lba0, 4 * 1024 * 1024, 4096),
            PmbrSize::Normal
        );
        lba0[446 + 12..446 + 16].copy_from_slice(&32u32.to_le_bytes());
        assert_eq!(
            pmbr_size_state(&lba0, 4 * 1024 * 1024, 4096),
            PmbrSize::NeedsRepair {
                cause: PmbrIssue::Stale
            }
        );
        lba0[446 + 12..446 + 16].copy_from_slice(&(4u32 * 1024 * 1024 / 512 - 1).to_le_bytes());
        assert_eq!(
            pmbr_size_state(&lba0, 4 * 1024 * 1024, 4096),
            PmbrSize::NeedsRepair {
                cause: PmbrIssue::Compat512
            }
        );
        lba0[446 + 12..446 + 16].copy_from_slice(&u32::MAX.to_le_bytes());
        assert_eq!(
            pmbr_size_state(&lba0, 4 * 1024 * 1024, 4096),
            PmbrSize::Inconsistent
        );
    }

    #[test]
    fn hybrid_mbr_is_not_normalized_or_wiped() {
        let mut lba0 = vec![0u8; MBR_SECTOR_BYTES];
        lba0[MBR_ENTRY_BASE + 4] = TYPE_PROTECTIVE;
        lba0[MBR_ENTRY_BASE + 8..MBR_ENTRY_BASE + 12].copy_from_slice(&1u32.to_le_bytes());
        lba0[MBR_ENTRY_BASE + 12..MBR_ENTRY_BASE + 16].copy_from_slice(&30u32.to_le_bytes());
        let hybrid = MBR_ENTRY_BASE + 16;
        lba0[hybrid + 4] = 0x83;
        lba0[hybrid + 8..hybrid + 12].copy_from_slice(&16u32.to_le_bytes());
        lba0[hybrid + 12..hybrid + 16].copy_from_slice(&8u32.to_le_bytes());
        lba0[MBR_SIGNATURE_AT..MBR_SIGNATURE_AT + 2].copy_from_slice(&[0x55, 0xAA]);
        assert_eq!(
            pmbr_size_state(&lba0, 64 * 512, 512),
            PmbrSize::NonProtective,
            "混合 MBR 的旧 SizeInLBA 不得触发自动规范化"
        );
        assert_eq!(
            protective_mbr_content(&lba0, 64),
            None,
            "混合 MBR 规范化必须保持槽位不变而不是清空四条槽"
        );
    }

    #[test]
    fn pmbr_unreadable_inputs_are_not_folded_to_normal() {
        // 短缓冲与零扇区都无法判读 SizeInLBA：按不可自动修复拒绝，而不是静默 Normal。
        assert_eq!(
            pmbr_size_state(&[0u8; 511], 4096, 512),
            PmbrSize::Inconsistent
        );
        assert_eq!(
            pmbr_size_state(&[0u8; 512], 4096, 0),
            PmbrSize::Inconsistent
        );
    }

    #[test]
    fn short_protective_mbr_input_is_rewritten_as_a_full_sector() {
        for short in [Vec::new(), vec![0u8; 511]] {
            let rewritten =
                protective_mbr_content(&short, 2048).expect("短缓冲不得折叠为保护 MBR 已合规");
            assert_eq!(rewritten.len(), MBR_SECTOR_BYTES);
            assert_eq!(&rewritten[510..512], &[0x55, 0xAA]);
            assert_eq!(rewritten[MBR_ENTRY_BASE + 4], TYPE_PROTECTIVE);
            assert_eq!(
                &rewritten[MBR_ENTRY_BASE + 12..MBR_ENTRY_BASE + 16],
                &2047u32.to_le_bytes()
            );
        }
        let zero_blocks = protective_mbr_image(&[0u8; MBR_SECTOR_BYTES], 0);
        assert!(
            protective_mbr_content(&zero_blocks, 0).is_some(),
            "零总块数不得判为保护 MBR 已合规"
        );
        let content = gpt_content(TOTAL, SS, Guid([7; 16]))
            .expect("应可构造")
            .with_protective(&[], 2048);
        assert_eq!(content.segments.len(), 5);
        let protective = content.segments.last().expect("保护 MBR 段");
        assert_eq!(protective.region, content.layout.protective());
        assert_eq!(protective.bytes.len() as u64, protective.region.len());
        assert_eq!(protective.bytes[MBR_ENTRY_BASE + 4], TYPE_PROTECTIVE);
        assert_eq!(&protective.bytes[510..512], &[0x55, 0xAA]);
    }

    #[test]
    fn mbr_creation_preserves_boot_code_and_clears_entries() {
        let mut lba0 = vec![0xAAu8; 4096];
        lba0[0] = 0xEB;
        lba0[100] = 0x90;
        lba0[512..520].copy_from_slice(b"EFI PART");
        let out = new_mbr_lba0(&lba0, 512);
        assert_eq!(&out[..2], &[0xEB, 0xAA]);
        assert_eq!(out[100], 0x90);
        assert!(out[446..510].iter().all(|&b| b == 0));
        assert_eq!(&out[510..512], &[0x55, 0xAA]);
        assert!(out[512..520].iter().all(|&b| b == 0));
    }

    #[test]
    fn probe_prefers_recognition_then_emptiness() {
        assert_eq!(TableProbe::classify(true, false), TableProbe::Recognized);
        assert_eq!(TableProbe::classify(false, true), TableProbe::Empty);
        assert_eq!(TableProbe::classify(false, false), TableProbe::Unrecognized);
        assert!(!regions_blank(&[]));
    }

    #[test]
    fn conflict_reports_the_first_overlap() {
        let regions = [LabeledRegion {
            label: "primary entry array",
            region: Region::new(1024, 4096).unwrap(),
        }];
        let spans = [PartitionSpan {
            label: "GPT partition 1".to_owned(),
            start: 2048,
            end: 4096,
        }];
        let conflict = first_conflict(&regions, &spans)
            .expect("区间合法")
            .expect("应重叠");
        assert_eq!(conflict.partition, "GPT partition 1");
        assert_eq!(conflict.written, "primary entry array");
    }

    #[test]
    fn an_inverted_partition_span_is_an_error_not_a_clean_disk() {
        // 判不了与"没冲突"必须分开：倒置的既有区间不得让整盘被判为可写。
        let regions = [LabeledRegion {
            label: "primary entry array",
            region: Region::new(1024, 4096).expect("区间"),
        }];
        let spans = [PartitionSpan {
            label: "broken entry".to_owned(),
            start: 4096,
            end: 2048,
        }];
        assert!(first_conflict(&regions, &spans).is_err());
    }

    #[test]
    fn signature_sites_are_unique_and_include_both_ends() {
        let sites = signature_sites(1 << 20, 512);
        assert!(sites.contains(&512));
        assert!(sites.contains(&((1 << 20) - 512)));
        assert!(sites.contains(&4096));
    }

    #[test]
    fn signature_sites_fit_entirely_inside_small_targets() {
        assert!(signature_sites(512, 512).is_empty());
        assert_eq!(signature_sites(1024, 512), vec![512]);
        assert!(signature_sites(2048, 1024).contains(&1024));
        for total in [512u64, 1024, 2048, 4096, 8192, 65536, 1 << 20] {
            let sites = signature_sites(total, 512);
            for &offset in &sites {
                assert!(
                    offset > 0 && offset + 8 <= total,
                    "site {offset} must stay readable inside {total}"
                );
            }
            for size in candidate_sizes(512) {
                if total / size >= 2 {
                    assert!(sites.contains(&size), "{total}/{size} 应包含前端站点");
                    let last = (total / size - 1) * size;
                    assert!(sites.contains(&last), "{total}/{size} 应包含末端站点");
                }
            }
        }
    }

    #[test]
    fn a_protective_segment_matches_its_region_length() {
        let content = gpt_content(TOTAL, SS, Guid([7; 16]))
            .expect("应可构造")
            .replacing_existing_mbr(&vec![0u8; 4096], TOTAL / SS);
        let segment = content.segments.last().expect("保护 MBR 段存在");
        assert_eq!(segment.region.len(), SS);
        assert_eq!(segment.bytes.len() as u64, segment.region.len());
    }

    #[test]
    fn candidate_sizes_cover_the_whole_allowed_sector_set() {
        let candidates = candidate_sizes(512);
        for size in crate::geometry::SectorSize::ALLOWED {
            assert!(
                candidates.contains(&size),
                "候选集合遗漏允许扇区 {size}: {candidates:?}"
            );
        }
        let sites = signature_sites(1 << 20, 512);
        for size in crate::geometry::SectorSize::ALLOWED {
            assert!(
                sites.contains(&size),
                "旧 GPT 站点枚举遗漏 {size} 字节候选：{sites:?}"
            );
        }
    }

    #[test]
    fn new_mbr_lba0_clears_every_allowed_embedded_gpt_signature_offset() {
        let mut lba0 = vec![0u8; 16 * 1024];
        let offsets = [512usize, 1024, 2048, 4096, 8192];
        for offset in offsets {
            lba0[offset..offset + 8].copy_from_slice(b"EFI PART");
        }
        let out = new_mbr_lba0(&lba0, 512);
        for offset in offsets {
            assert!(
                out[offset..offset + 8].iter().all(|&byte| byte == 0),
                "偏移 {offset} 的旧 GPT 签名应被清除"
            );
        }
    }
    #[test]
    fn lba0_layout_separates_ordinary_hybrid_and_pure_protective_tables() {
        let mut ordinary = vec![0u8; MBR_SECTOR_BYTES];
        ordinary[MBR_ENTRY_BASE + 4] = 0x83;
        ordinary[MBR_ENTRY_BASE + 8..MBR_ENTRY_BASE + 12].copy_from_slice(&2048u32.to_le_bytes());
        ordinary[MBR_ENTRY_BASE + 12..MBR_ENTRY_BASE + 16].copy_from_slice(&1024u32.to_le_bytes());
        assert_eq!(lba0_layout(&ordinary), Lba0Layout::OrdinaryMbr);

        let mut hybrid = ordinary.clone();
        hybrid[MBR_ENTRY_BASE..MBR_ENTRY_BASE + 16].fill(0);
        hybrid[MBR_ENTRY_BASE + 4] = TYPE_PROTECTIVE;
        hybrid[MBR_ENTRY_BASE + 8..MBR_ENTRY_BASE + 12].copy_from_slice(&1u32.to_le_bytes());
        hybrid[MBR_ENTRY_BASE + 12..MBR_ENTRY_BASE + 16].copy_from_slice(&30u32.to_le_bytes());
        hybrid[MBR_ENTRY_BASE + 16 + 4] = 0x83;
        hybrid[MBR_ENTRY_BASE + 16 + 8..MBR_ENTRY_BASE + 16 + 12]
            .copy_from_slice(&16u32.to_le_bytes());
        hybrid[MBR_ENTRY_BASE + 16 + 12..MBR_ENTRY_BASE + 16 + 16]
            .copy_from_slice(&8u32.to_le_bytes());
        assert_eq!(lba0_layout(&hybrid), Lba0Layout::Hybrid);

        let mut protective = vec![0u8; MBR_SECTOR_BYTES];
        protective[MBR_ENTRY_BASE + 4] = TYPE_PROTECTIVE;
        assert_eq!(lba0_layout(&protective), Lba0Layout::ProtectiveOrBlank);
        assert_eq!(
            lba0_layout(&vec![0u8; MBR_SECTOR_BYTES]),
            Lba0Layout::ProtectiveOrBlank
        );
        assert_eq!(lba0_layout(&[0u8; 511]), Lba0Layout::Hybrid);
    }
}
