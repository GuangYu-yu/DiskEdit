//! GPT 副本解析与损坏分类。
//!
//! 解析只回答"这一份副本能不能用"；主备回退与分叉判定由 [`classify`] 给出，
//! 全部是纯函数：输入为已读出的扇区字节与容器几何，不读盘、不看时钟。

use super::super::{
    ENTRY_MIN_BYTES, GPT_MIN_HEADER_SIZE, PRIMARY_ARRAY_LBA, PRIMARY_HEADER_LBA, TableError,
};
use super::entries::{
    PartitionEntry, entry_array_logical_bytes, parse_entries, validate_entries,
    validate_write_shape,
};
use super::header::GptHeader;
use super::write::array_crc;

/// 主副本与备份副本。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GptCopyKind {
    Primary,
    Backup,
}

/// 整盘 GPT 分类发现的副本可用性、备份位置、副本一致性或条目形状问题。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HeaderIssue {
    /// 备份头停在旧末端。
    BackupLbaStale { expected: u64, actual: u64 },
    /// 主副本不可用，当前表来自备份。
    PrimaryUnreadable,
    /// 主副本可用但备份不可用。
    BackupUnreadable,
    /// 两份副本各自自洽但陈述不同表。
    CopiesDiverge,
    /// 声明头长内 `92..header_size` 的未建模扩展字节含非零值；序列化会把该区清零，写盘拒绝。
    HeaderExtensionNonZero,
    /// 条目步长不是 128 字节的倍数；只读可按原步长报告，写盘拒绝。
    EntrySizeNotMultiple { size: u32 },
}

/// 一份可用的 GPT 副本。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GptCopy {
    pub header: GptHeader,
    pub entries: Vec<PartitionEntry>,
    /// 这一份副本读出来时发现的全部问题；表写就绪策略按完整集合决定维护或拒绝。
    pub issues: Vec<HeaderIssue>,
}

/// 一张 GPT 的**写回**数组位置与当前几何下的可落位区间。
///
/// 读取时主备数组起点信任各自头字段并接受符合 UEFI 相对位置约束的非 canonical
/// 布局；写回仍统一使用主数组 LBA 2、备份数组紧贴盘末备份头之前。可用区间同时
/// 受头声明与当前容器约束：容器缩短后末 LBA 随之收紧，不会放行越过当前盘末的条目。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GptArrayLayout {
    /// 主条目数组起点 LBA。
    pub primary_array_lba: u64,
    /// 备份条目数组起点 LBA。
    pub backup_array_lba: u64,
    /// 条目数组占用的 LBA 数。
    pub span: u64,
    /// 首个可落位 LBA：不早于头声明的起点，也不早于主数组末端。
    pub first_usable_lba: u64,
    /// 最后可落位 LBA：不晚于头声明的末端，也不越过当前容器的备份数组。
    pub last_usable_lba: u64,
}

impl GptArrayLayout {
    /// 按头字段与当前容器几何算出数组位置与可落位区间。
    pub fn for_table(
        header: &GptHeader,
        last_lba: u64,
        sector_size: u64,
    ) -> Result<Self, TableError> {
        let span = entry_array_span(
            header.number_of_partition_entries,
            header.size_of_partition_entry,
            sector_size,
        )?;
        let backup_array_lba = last_lba
            .checked_sub(span)
            .ok_or(TableError::InvalidGeometry(
                "container too small for the backup entry array",
            ))?;
        let array_end = header
            .partition_entry_lba
            .checked_add(span)
            .ok_or(TableError::InvalidGeometry("entry array range overflow"))?;
        let first_usable_lba = header.first_usable_lba.max(array_end);
        let capacity_last = backup_array_lba
            .checked_sub(1)
            .ok_or(TableError::InvalidGeometry(
                "container too small for the usable range",
            ))?;
        let last_usable_lba = header.last_usable_lba.min(capacity_last);
        Ok(Self {
            primary_array_lba: PRIMARY_ARRAY_LBA,
            backup_array_lba,
            span,
            first_usable_lba,
            last_usable_lba,
        })
    }
}

/// 单份副本的解析结论。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ParsedCopy {
    Absent,
    Usable(GptCopy),
    Damaged(TableError),
}

/// 整盘判定结论。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GptEvidence {
    Absent,
    Usable(GptCopy),
    Damaged(TableError),
}

impl GptEvidence {
    pub fn usable(&self) -> Option<&GptCopy> {
        match self {
            Self::Usable(copy) => Some(copy),
            Self::Absent | Self::Damaged(_) => None,
        }
    }
}

/// 解析主副本：头部扇区、条目数组字节、容器最后 LBA 与逻辑块大小。
pub fn parse_primary(
    header_sector: &[u8],
    array: &[u8],
    last_lba: u64,
    sector_size: u64,
) -> ParsedCopy {
    parse_copy(
        header_sector,
        array,
        last_lba,
        sector_size,
        GptCopyKind::Primary,
    )
}

/// 解析备份副本；头部须自述位于容器末端、对端为 LBA1。
pub fn parse_backup(
    header_sector: &[u8],
    array: &[u8],
    last_lba: u64,
    sector_size: u64,
) -> ParsedCopy {
    match parse_copy(
        header_sector,
        array,
        last_lba,
        sector_size,
        GptCopyKind::Backup,
    ) {
        ParsedCopy::Usable(mut copy) => {
            if copy.header.primary_lba != last_lba || copy.header.backup_lba != PRIMARY_HEADER_LBA {
                return ParsedCopy::Damaged(TableError::InvalidGeometry(
                    "backup header reverse pointers contradict its position",
                ));
            }
            copy.header.primary_lba = PRIMARY_HEADER_LBA;
            copy.header.backup_lba = last_lba;
            // 编辑事实以规范主布局为基准：主数组固定在 LBA 2，备份数组由写回路径
            // 按当前几何重新推导。原始观测区间仍由观察层单独保留用于摘要。
            copy.header.partition_entry_lba = PRIMARY_ARRAY_LBA;
            copy.issues.push(HeaderIssue::PrimaryUnreadable);
            ParsedCopy::Usable(copy)
        }
        other @ (ParsedCopy::Absent | ParsedCopy::Damaged(_)) => other,
    }
}

fn parse_copy(
    header_sector: &[u8],
    array: &[u8],
    last_lba: u64,
    sector_size: u64,
    view: GptCopyKind,
) -> ParsedCopy {
    let header = match GptHeader::parse(header_sector) {
        Ok(header) => header,
        Err(TableError::MissingSignature) => return ParsedCopy::Absent,
        Err(error) => return ParsedCopy::Damaged(error),
    };
    // 条目数组逻辑字节数与 16 KiB 下限在 entries 层单源判定，早于缓冲与 CRC 检查。
    let logical = match entry_array_logical_bytes(
        header.number_of_partition_entries,
        header.size_of_partition_entry,
    ) {
        Ok(logical) => logical,
        Err(error) => return ParsedCopy::Damaged(error),
    };
    let header_extension_nonzero = header_sector
        [GPT_MIN_HEADER_SIZE as usize..header.header_size as usize]
        .iter()
        .any(|&byte| byte != 0);
    if logical > array.len() {
        return ParsedCopy::Damaged(TableError::BufferTooSmall {
            needed: logical,
            actual: array.len(),
        });
    }
    let entries = match parse_entries(
        array,
        header.number_of_partition_entries,
        header.size_of_partition_entry,
    ) {
        Ok(entries) => entries,
        Err(error) => return ParsedCopy::Damaged(error),
    };
    if array_crc(&array[..logical]) != header.entry_array_crc32 {
        return ParsedCopy::Damaged(TableError::EntryArrayCrcMismatch);
    }
    let stale = match validate_read_layout(&header, &entries, last_lba, sector_size, view) {
        Ok(stale) => stale,
        Err(error) => return ParsedCopy::Damaged(error),
    };
    let issues = collect_issues(stale, &header, header_extension_nonzero);
    // 备份返回路径把“主不可读”作为附加问题；主副本自身的 stale 已在上面收集。
    ParsedCopy::Usable(GptCopy {
        header,
        entries,
        issues,
    })
}

/// 把只读布局校验发现的头部陈旧、未建模头扩展与条目步长问题合成完整问题集合。
fn collect_issues(
    stale: Option<HeaderIssue>,
    header: &GptHeader,
    header_extension_nonzero: bool,
) -> Vec<HeaderIssue> {
    let mut issues = Vec::new();
    if let Some(cause) = stale {
        issues.push(cause);
    }
    if header_extension_nonzero {
        issues.push(HeaderIssue::HeaderExtensionNonZero);
    }
    if !header
        .size_of_partition_entry
        .is_multiple_of(ENTRY_MIN_BYTES as u32)
    {
        issues.push(HeaderIssue::EntrySizeNotMultiple {
            size: header.size_of_partition_entry,
        });
    }
    issues
}

/// 只读布局校验：数组 16 KiB 下限 + 头几何 + 条目区间/重叠；非 128 倍数步长留作具名问题。
fn validate_read_layout(
    header: &GptHeader,
    entries: &[PartitionEntry],
    last_lba: u64,
    sector_size: u64,
    view: GptCopyKind,
) -> Result<Option<HeaderIssue>, TableError> {
    entry_array_logical_bytes(
        header.number_of_partition_entries,
        header.size_of_partition_entry,
    )?;
    let stale = validate_geometry(header, last_lba, sector_size, view)?;
    if entries.len() != header.number_of_partition_entries as usize {
        return Err(TableError::InvalidGeometry(
            "entry count does not match the array length",
        ));
    }
    validate_entries(entries, header.first_usable_lba, header.last_usable_lba)?;
    Ok(stale)
}

/// 写准入：在只读布局结论之上，再拒绝不能写出的条目步长；通过时返回 `Ok(())`。
///
/// 写格式校验已拒绝非 128 倍数步长，因此这里只表达“可写/不可写”，不返回问题切片。
pub fn validate_layout(
    header: &GptHeader,
    entries: &[PartitionEntry],
    last_lba: u64,
    sector_size: u64,
    view: GptCopyKind,
) -> Result<(), TableError> {
    validate_write_shape(
        header.number_of_partition_entries,
        header.size_of_partition_entry,
    )?;
    validate_read_layout(header, entries, last_lba, sector_size, view)?;
    Ok(())
}

/// 几何校验：头字段自洽、不越出容器，且条目数组不侵占可用区；主副本备份指针
/// 停在旧末端时返回唯一的陈旧问题。
pub fn validate_geometry(
    header: &GptHeader,
    last_lba: u64,
    sector_size: u64,
    view: GptCopyKind,
) -> Result<Option<HeaderIssue>, TableError> {
    let invalid = TableError::InvalidGeometry;
    // 只设高版本上限：更高版本可能改变条目语义。低于 1.2 的修订沿用同一固定头
    // 布局，没有规范依据仅因版本号偏低而拒绝。
    if header.revision > 0x0001_0200 {
        return Err(invalid("revision is newer than 1.2"));
    }
    let expected_my_lba = match view {
        GptCopyKind::Primary => PRIMARY_HEADER_LBA,
        GptCopyKind::Backup => last_lba,
    };
    if header.primary_lba != expected_my_lba {
        return Err(invalid("MyLBA does not match the copy position"));
    }
    if header.first_usable_lba > header.last_usable_lba {
        return Err(invalid("first_usable_lba exceeds last_usable_lba"));
    }
    if header.last_usable_lba > last_lba {
        return Err(TableError::BeyondContainer {
            field: "last_usable_lba",
            value: header.last_usable_lba,
            last_lba,
        });
    }
    if header.backup_lba > last_lba {
        return Err(TableError::BeyondContainer {
            field: "backup_lba",
            value: header.backup_lba,
            last_lba,
        });
    }
    if header.partition_entry_lba < PRIMARY_ARRAY_LBA {
        return Err(invalid(
            "partition_entry_lba covers the header or protective MBR",
        ));
    }
    let span = entry_array_span(
        header.number_of_partition_entries,
        header.size_of_partition_entry,
        sector_size,
    )?;
    let array_end = header
        .partition_entry_lba
        .checked_add(span)
        .ok_or(invalid("entry array range overflow"))?;
    if header.first_usable_lba < PRIMARY_ARRAY_LBA + span {
        return Err(invalid(
            "first_usable_lba leaves no room for the entry array",
        ));
    }
    if last_lba < PRIMARY_ARRAY_LBA + span {
        return Err(invalid("container too small for the entry array"));
    }
    // 合法备份数组最晚紧贴备份头，因此可用区绝不能越过这个 canonical 上界。
    // 更早的实际备份数组由 Backup 分支再按头字段检查一次。
    if header.last_usable_lba > last_lba - span - 1 {
        return Err(invalid("last_usable_lba overlaps the backup entry array"));
    }
    match view {
        GptCopyKind::Primary => {
            // UEFI 约束的是相对位置：主数组在主头之后，并在 FirstUsableLBA 之前
            // 完整结束；并不强制它必须从 LBA 2 开始。
            if array_end > header.first_usable_lba {
                return Err(invalid("primary entry array overlaps the usable range"));
            }
        }
        GptCopyKind::Backup => {
            // 备份数组同样由头字段定位：它必须在 LastUsableLBA 之后，并在本副本
            // 备份头之前完整结束。允许数组与可用区、备份头之间存在空隙；写回时
            // 仍规范化为紧贴盘末备份头。
            if header.partition_entry_lba <= header.last_usable_lba {
                return Err(invalid("backup entry array overlaps the usable range"));
            }
            if array_end > expected_my_lba {
                return Err(invalid(
                    "backup entry array extends beyond the backup header",
                ));
            }
        }
    }
    if view == GptCopyKind::Primary && header.backup_lba != last_lba {
        Ok(Some(HeaderIssue::BackupLbaStale {
            expected: last_lba,
            actual: header.backup_lba,
        }))
    } else {
        Ok(None)
    }
}

/// 条目数组占用的 LBA 数：字节数按逻辑块向上取整。
pub fn entry_array_span(count: u32, entry_size: u32, sector_size: u64) -> Result<u64, TableError> {
    if sector_size == 0 {
        return Err(TableError::InvalidGeometry("sector size is zero"));
    }
    let bytes = (count as u64)
        .checked_mul(entry_size as u64)
        .ok_or(TableError::InvalidGeometry("entry array size overflow"))?;
    Ok(bytes.div_ceil(sector_size))
}

/// 两份副本是否陈述同一张表：指向各自副本的 LBA 字段不参与比较。
///
/// `92..header_size` 的扩展字节未由 `GptHeader` 建模，不在此比较：非零扩展在解析各副本时
/// 已记入 [`HeaderIssue::HeaderExtensionNonZero`]，由 [`classify`] 汇总到结果副本上，普通表写
/// 按问题集合拒绝而不是把扩展字节清零规范化；只有全零扩展会按全零逐字写回。
fn same_table(left: &GptCopy, right: &GptCopy) -> bool {
    left.entries == right.entries
        && left.header.revision == right.header.revision
        && left.header.first_usable_lba == right.header.first_usable_lba
        && left.header.last_usable_lba == right.header.last_usable_lba
        && left.header.disk_guid == right.header.disk_guid
        && left.header.number_of_partition_entries == right.header.number_of_partition_entries
        && left.header.size_of_partition_entry == right.header.size_of_partition_entry
        && left.header.header_size == right.header.header_size
        && left.header.entry_array_crc32 == right.header.entry_array_crc32
}

/// 整盘判定：主副本优先；主副本不可用时回退可用备份供只读报告并记录 `PrimaryUnreadable`。
pub fn classify(
    primary_header: &[u8],
    primary_array: &[u8],
    backup_header: &[u8],
    backup_array: &[u8],
    last_lba: u64,
    sector_size: u64,
) -> GptEvidence {
    let mut damaged = None;
    let primary = parse_primary(primary_header, primary_array, last_lba, sector_size);
    if let ParsedCopy::Usable(mut copy) = primary {
        match parse_backup(backup_header, backup_array, last_lba, sector_size) {
            ParsedCopy::Usable(backup) => {
                if !same_table(&copy, &backup) {
                    copy.issues.push(HeaderIssue::CopiesDiverge);
                }
                // 只有备份头带非零扩展时，same_table 不感知该区，问题不能随未采纳副本丢失。
                if backup.issues.contains(&HeaderIssue::HeaderExtensionNonZero)
                    && !copy.issues.contains(&HeaderIssue::HeaderExtensionNonZero)
                {
                    copy.issues.push(HeaderIssue::HeaderExtensionNonZero);
                }
            }
            ParsedCopy::Absent | ParsedCopy::Damaged(_) => {
                copy.issues.push(HeaderIssue::BackupUnreadable);
            }
        }
        return GptEvidence::Usable(copy);
    }
    if let ParsedCopy::Damaged(error) = primary {
        damaged = Some(error);
    }
    match parse_backup(backup_header, backup_array, last_lba, sector_size) {
        ParsedCopy::Usable(copy) => GptEvidence::Usable(copy),
        ParsedCopy::Absent => match damaged {
            Some(error) => GptEvidence::Damaged(error),
            None => GptEvidence::Absent,
        },
        ParsedCopy::Damaged(error) => GptEvidence::Damaged(damaged.unwrap_or(error)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::table::gpt::entries::serialize_entries;
    use crate::table::gpt::entries::{PartitionEntry, PartitionName};
    use crate::table::{Guid, crc32};

    const SECTOR: usize = 512;
    const SS: u64 = 512;

    fn primary_header(backup_lba: u64, last_lba: u64, array_crc: u32) -> GptHeader {
        GptHeader {
            revision: 0x0001_0000,
            primary_lba: 1,
            backup_lba,
            first_usable_lba: 34,
            last_usable_lba: last_lba - 34,
            disk_guid: Guid([9; 16]),
            partition_entry_lba: 2,
            number_of_partition_entries: 128,
            size_of_partition_entry: 128,
            header_size: 92,
            entry_array_crc32: array_crc,
        }
    }

    fn backup_header(last_lba: u64, array_crc: u32) -> GptHeader {
        GptHeader {
            revision: 0x0001_0000,
            primary_lba: last_lba,
            backup_lba: 1,
            first_usable_lba: 34,
            last_usable_lba: last_lba - 34,
            disk_guid: Guid([9; 16]),
            partition_entry_lba: last_lba - 32,
            number_of_partition_entries: 128,
            size_of_partition_entry: 128,
            header_size: 92,
            entry_array_crc32: array_crc,
        }
    }

    fn entries() -> Vec<PartitionEntry> {
        let mut entries = vec![
            PartitionEntry {
                partition_type_guid: Guid::ZERO,
                unique_partition_guid: Guid::ZERO,
                starting_lba: 0,
                ending_lba: 0,
                attributes: 0,
                name: PartitionName::EMPTY,
                tail: Vec::new(),
            };
            128
        ];
        entries[0] = PartitionEntry {
            partition_type_guid: Guid([3; 16]),
            unique_partition_guid: Guid([4; 16]),
            starting_lba: 40,
            ending_lba: 60,
            attributes: 0,
            name: PartitionName::from_str_lossy("data"),
            tail: Vec::new(),
        };
        entries
    }

    fn pair(last_lba: u64) -> (Vec<u8>, Vec<u8>, Vec<u8>, Vec<u8>) {
        let array = serialize_entries(&entries(), 128, 128, SECTOR).expect("序列化应成功");
        let crc = array_crc(&array[..128 * 128]);
        let primary = primary_header(last_lba, last_lba, crc)
            .serialize(SECTOR, &array[..128 * 128])
            .expect("序列化应成功");
        let backup = backup_header(last_lba, crc)
            .serialize(SECTOR, &array[..128 * 128])
            .expect("序列化应成功");
        (primary, array.clone(), backup, array)
    }

    #[test]
    fn a_primary_array_off_lba_2_is_accepted_when_it_precedes_first_usable() {
        let last = 2047;
        let (_, array, _, _) = pair(last);
        let crc = array_crc(&array[..128 * 128]);
        let mut header = primary_header(last, last, crc);
        header.partition_entry_lba = 3;
        header.first_usable_lba = 35;
        let sector = header
            .serialize(SECTOR, &array[..128 * 128])
            .expect("序列化应成功");
        let ParsedCopy::Usable(copy) = parse_primary(&sector, &array, last, SS) else {
            panic!("UEFI 允许主数组位于主头之后、FirstUsable 之前：{last}");
        };
        assert_eq!(copy.header.partition_entry_lba, 3);

        // 写回布局仍是 canonical，但不能把读取到的头位置误当成写回位置。
        let layout = GptArrayLayout::for_table(&copy.header, last, SS).expect("写回几何应可计算");
        assert_eq!(layout.primary_array_lba, PRIMARY_ARRAY_LBA);
        assert_eq!(layout.first_usable_lba, 35);
    }

    #[test]
    fn a_primary_array_overlapping_first_usable_is_still_rejected() {
        let last = 2047;
        let (_, array, _, _) = pair(last);
        let crc = array_crc(&array[..128 * 128]);
        let mut header = primary_header(last, last, crc);
        header.partition_entry_lba = 3;
        let sector = header
            .serialize(SECTOR, &array[..128 * 128])
            .expect("序列化应成功");
        assert_eq!(
            parse_primary(&sector, &array, last, SS),
            ParsedCopy::Damaged(TableError::InvalidGeometry(
                "primary entry array overlaps the usable range"
            ))
        );
    }

    #[test]
    fn the_array_layout_tracks_the_header_and_the_current_container() {
        let header = primary_header(2047, 2047, 0);
        let layout = GptArrayLayout::for_table(&header, 2047, SS).expect("几何应可计算");
        assert_eq!(layout.primary_array_lba, PRIMARY_ARRAY_LBA);
        assert_eq!(layout.backup_array_lba, 2047 - 32);
        assert_eq!(layout.first_usable_lba, 34);
        // 头声明的上界 2013 比容器允许的 2014 更紧，取较小者。
        assert_eq!(layout.last_usable_lba, 2013);

        // 容器缩小时，可用末端跟着收紧，不沿用头里的旧上界。
        let shrunk = GptArrayLayout::for_table(&header, 800, SS).expect("几何应可计算");
        assert_eq!(shrunk.backup_array_lba, 768);
        assert_eq!(shrunk.last_usable_lba, 767);
    }

    #[test]
    fn a_backup_copy_describes_the_canonical_primary_array_position() {
        let last = 2047;
        let (_, array, backup, backup_array) = pair(last);
        let ParsedCopy::Usable(copy) = parse_backup(&backup, &backup_array, last, SS) else {
            panic!("备份副本应可用");
        };
        // 返回的表以主布局描述：主数组固定在 LBA 2，备份数组位置写回时按几何重算。
        assert_eq!(copy.header.partition_entry_lba, PRIMARY_ARRAY_LBA);
        assert!(
            !copy
                .issues
                .iter()
                .any(|issue| matches!(issue, HeaderIssue::BackupLbaStale { .. }))
        );
        assert_eq!(
            copy.entries,
            parse_entries(&array, 128, 128).expect("条目应可解析")
        );
    }

    #[test]
    fn a_revision_above_1_2_is_rejected() {
        let last = 2047;
        let (_, array, _, _) = pair(last);
        let mut header = primary_header(last, last, array_crc(&array[..128 * 128]));
        header.revision = 0x0001_0201;
        let sector = header
            .serialize(SECTOR, &array[..128 * 128])
            .expect("序列化应成功");
        assert_eq!(
            parse_primary(&sector, &array, last, SS),
            ParsedCopy::Damaged(TableError::InvalidGeometry("revision is newer than 1.2"))
        );
    }

    #[test]
    fn a_low_revision_is_read_with_the_fixed_1_0_layout() {
        let last = 2047;
        let (_, array, _, _) = pair(last);
        let crc = array_crc(&array[..128 * 128]);
        let mut header = primary_header(last, last, crc);
        header.revision = 0;
        let sector = header
            .serialize(SECTOR, &array[..128 * 128])
            .expect("低版本号不影响序列化");
        let ParsedCopy::Usable(copy) = parse_primary(&sector, &array, last, SS) else {
            panic!("没有规范依据拒绝低 revision");
        };
        assert_eq!(copy.header.revision, 0);
        assert!(copy.issues.is_empty());
    }

    #[test]
    fn an_entry_array_below_16_kib_is_rejected() {
        let last = 2047;
        let mut header = primary_header(last, last, 0);
        header.number_of_partition_entries = 64;
        let array = vec![0u8; 64 * 128];
        let sector = header.serialize(SECTOR, &array).expect("序列化应成功");
        assert_eq!(
            parse_primary(&sector, &array, last, SS),
            ParsedCopy::Damaged(TableError::InvalidGeometry(
                "entry array is smaller than 16384 bytes"
            ))
        );
    }

    #[test]
    fn primary_round_trip_is_usable() {
        let last = 2047;
        let (sector, array, _, _) = pair(last);
        let ParsedCopy::Usable(copy) = parse_primary(&sector, &array, last, SS) else {
            panic!("主副本应可用");
        };
        assert!(copy.issues.is_empty());
        assert_eq!(copy.entries[0].starting_lba, 40);
    }

    #[test]
    fn crc_damaged_array_is_reported() {
        let last = 2047;
        let (sector, mut array, _, _) = pair(last);
        array[0] ^= 0xFF;
        assert_eq!(
            parse_primary(&sector, &array, last, SS),
            ParsedCopy::Damaged(TableError::EntryArrayCrcMismatch)
        );
    }

    #[test]
    fn missing_signature_is_absent_not_damaged() {
        let last = 2047;
        let (mut sector, array, _, _) = pair(last);
        sector[0] = 0;
        assert_eq!(parse_primary(&sector, &array, last, SS), ParsedCopy::Absent);
    }

    #[test]
    fn stale_backup_lba_needs_repair() {
        let last = 4095;
        let (_, array, _, _) = pair(last);
        let crc = array_crc(&array[..128 * 128]);
        let stale = primary_header(2047, last, crc)
            .serialize(SECTOR, &array[..128 * 128])
            .expect("序列化应成功");
        let ParsedCopy::Usable(copy) = parse_primary(&stale, &array, last, SS) else {
            panic!("主副本应可用");
        };
        assert!(copy.issues.contains(&HeaderIssue::BackupLbaStale {
            expected: last,
            actual: 2047
        }));
        assert_eq!(copy.issues.len(), 1);
    }

    #[test]
    fn classify_falls_back_to_backup() {
        let last = 2047;
        let (_, array, backup, backup_array) = pair(last);
        let bad_primary = vec![0u8; SECTOR];
        let evidence = classify(&bad_primary, &array, &backup, &backup_array, last, SS);
        let copy = evidence.usable().expect("应回退到备份");
        assert!(copy.issues.contains(&HeaderIssue::PrimaryUnreadable));
        assert_eq!(copy.issues.len(), 1);
    }

    #[test]
    fn classify_flags_diverging_copies() {
        let last = 2047;
        let (primary, array, _backup, _) = pair(last);
        let mut changed = entries();
        changed[0].ending_lba = 61;
        let changed_array = serialize_entries(&changed, 128, 128, SECTOR).expect("序列化应成功");
        let crc = array_crc(&changed_array[..128 * 128]);
        let changed_backup = backup_header(last, crc)
            .serialize(SECTOR, &changed_array[..128 * 128])
            .expect("序列化应成功");
        let evidence = classify(&primary, &array, &changed_backup, &changed_array, last, SS);
        let copy = evidence.usable().expect("主副本应可用");
        assert!(copy.issues.contains(&HeaderIssue::CopiesDiverge));
    }

    #[test]
    fn header_size_divergence_is_reported() {
        let last = 2047;
        let (primary, array, _, _) = pair(last);
        let crc = array_crc(&array[..128 * 128]);
        let mut changed = backup_header(last, crc);
        changed.header_size = 100;
        let backup = changed
            .serialize(SECTOR, &array[..128 * 128])
            .expect("较长的头可序列化");
        let evidence = classify(&primary, &array, &backup, &array, last, SS);
        let copy = evidence.usable().expect("主副本应可用");
        assert!(copy.issues.contains(&HeaderIssue::CopiesDiverge));
    }

    #[test]
    fn stale_primary_keeps_stale_issue_and_reports_backup_divergence() {
        let last = 4095;
        let (_, array, _, _) = pair(last);
        let crc = array_crc(&array[..128 * 128]);
        let stale = primary_header(2047, last, crc)
            .serialize(SECTOR, &array[..128 * 128])
            .expect("序列化应成功");
        let mut changed = entries();
        changed[0].ending_lba = 61;
        let changed_array = serialize_entries(&changed, 128, 128, SECTOR).expect("序列化应成功");
        let changed_crc = array_crc(&changed_array[..128 * 128]);
        let backup = backup_header(last, changed_crc)
            .serialize(SECTOR, &changed_array[..128 * 128])
            .expect("序列化应成功");

        let evidence = classify(&stale, &array, &backup, &changed_array, last, SS);
        let copy = evidence.usable().expect("主副本仍应可读");
        assert!(copy.issues.contains(&HeaderIssue::CopiesDiverge));
        assert!(copy.issues.contains(&HeaderIssue::BackupLbaStale {
            expected: last,
            actual: 2047
        }));
    }

    #[test]
    fn a_non_multiple_entry_size_is_readable_but_blocked_for_writing() {
        let last = 4095;
        let count = 128u32;
        let entry_size = 130u32;
        let logical = count as usize * entry_size as usize;
        let mut array = vec![0u8; logical];
        array[0..16].copy_from_slice(&[3; 16]);
        array[32..40].copy_from_slice(&40u64.to_le_bytes());
        array[40..48].copy_from_slice(&60u64.to_le_bytes());
        let crc = array_crc(&array);
        let mut header = primary_header(last, last, crc);
        header.size_of_partition_entry = entry_size;
        let sector = header
            .serialize(SECTOR, &array)
            .expect_err("serialize 自身必须拒绝 130 字节步长");
        assert_eq!(sector, TableError::InvalidEntrySize(130));

        // 直接构造 CRC 正确的盘上字节，绕过新 serializer，验证只读分层。
        let mut bytes = vec![0u8; SECTOR];
        bytes[..8].copy_from_slice(b"EFI PART");
        bytes[12..16].copy_from_slice(&92u32.to_le_bytes());
        bytes[24..32].copy_from_slice(&1u64.to_le_bytes());
        bytes[32..40].copy_from_slice(&last.to_le_bytes());
        bytes[40..48].copy_from_slice(&35u64.to_le_bytes());
        bytes[48..56].copy_from_slice(&(last - 34).to_le_bytes());
        bytes[72..80].copy_from_slice(&2u64.to_le_bytes());
        bytes[80..84].copy_from_slice(&count.to_le_bytes());
        bytes[84..88].copy_from_slice(&entry_size.to_le_bytes());
        bytes[88..92].copy_from_slice(&crc.to_le_bytes());
        let mut checked = bytes[..92].to_vec();
        checked[16..20].fill(0);
        let header_crc = crc32(&checked);
        bytes[16..20].copy_from_slice(&header_crc.to_le_bytes());

        let parsed = parse_primary(&bytes, &array, last, SS);
        let ParsedCopy::Usable(copy) = parsed else {
            panic!("非倍数步长在只读路径应保留为可用副本");
        };
        assert!(
            copy.issues
                .contains(&HeaderIssue::EntrySizeNotMultiple { size: 130 })
        );
        assert_eq!(copy.issues.len(), 1);
        assert_eq!(copy.entries.len(), count as usize);
        assert!(
            validate_layout(&copy.header, &copy.entries, last, SS, GptCopyKind::Primary).is_err()
        );
    }

    #[test]
    fn classify_reports_absent_when_both_missing() {
        let last = 2047;
        let zeros = vec![0u8; SECTOR];
        assert_eq!(
            classify(&zeros, &zeros, &zeros, &zeros, last, SS),
            GptEvidence::Absent
        );
    }

    #[test]
    fn a_backup_with_a_contradictory_reverse_pointer_is_damaged_not_absent() {
        let last = 2047;
        let (_, array, _, _) = pair(last);
        let crc = array_crc(&array[..128 * 128]);
        let mut header = backup_header(last, crc);
        // 备份头的 AlternateLBA 必须指回主头 LBA1；指到别处说明副本被篡改或错位。
        header.backup_lba = 7;
        let sector = header
            .serialize(SECTOR, &array[..128 * 128])
            .expect("序列化应成功");
        assert_eq!(
            parse_backup(&sector, &array, last, SS),
            ParsedCopy::Damaged(TableError::InvalidGeometry(
                "backup header reverse pointers contradict its position"
            ))
        );
    }

    #[test]
    fn a_backup_array_with_a_gap_before_the_header_is_accepted() {
        let last = 2047;
        let (_, array, _, _) = pair(last);
        let crc = array_crc(&array[..128 * 128]);
        let mut header = backup_header(last, crc);
        // canonical 起点是 2015；2014 仍在 LastUsable=2013 之后，且数组在备份头
        // LBA2047 之前结束，只是末尾留有一个未使用扇区。
        header.partition_entry_lba = last - 33;
        let sector = header
            .serialize(SECTOR, &array[..128 * 128])
            .expect("序列化应成功");
        let ParsedCopy::Usable(copy) = parse_backup(&sector, &array, last, SS) else {
            panic!("合法的非紧贴备份数组不应被拒绝");
        };
        assert_eq!(copy.header.partition_entry_lba, PRIMARY_ARRAY_LBA);
    }

    #[test]
    fn a_backup_array_overlapping_last_usable_is_rejected() {
        let last = 2047;
        let (_, array, _, _) = pair(last);
        let crc = array_crc(&array[..128 * 128]);
        let mut header = backup_header(last, crc);
        header.partition_entry_lba = last - 64;
        let sector = header
            .serialize(SECTOR, &array[..128 * 128])
            .expect("序列化应成功");
        assert_eq!(
            parse_backup(&sector, &array, last, SS),
            ParsedCopy::Damaged(TableError::InvalidGeometry(
                "backup entry array overlaps the usable range"
            ))
        );
    }

    #[test]
    fn a_backup_array_extending_past_the_backup_header_is_rejected() {
        let last = 2047;
        let (_, array, _, _) = pair(last);
        let crc = array_crc(&array[..128 * 128]);
        let mut header = backup_header(last, crc);
        header.partition_entry_lba = last - 31;
        let sector = header
            .serialize(SECTOR, &array[..128 * 128])
            .expect("序列化应成功");
        assert_eq!(
            parse_backup(&sector, &array, last, SS),
            ParsedCopy::Damaged(TableError::InvalidGeometry(
                "backup entry array extends beyond the backup header"
            ))
        );
    }

    #[test]
    fn a_contradictory_backup_does_not_fold_to_absent() {
        let last = 2047;
        let (_, array, _, _) = pair(last);
        let crc = array_crc(&array[..128 * 128]);
        let mut header = backup_header(last, crc);
        header.backup_lba = 7;
        let backup = header
            .serialize(SECTOR, &array[..128 * 128])
            .expect("序列化应成功");
        let zeros = vec![0u8; SECTOR];
        assert!(
            matches!(
                classify(&zeros, &array, &backup, &array, last, SS),
                GptEvidence::Damaged(_)
            ),
            "主头缺失且备份头反向指针矛盾时必须是损坏，而不是没有表"
        );
    }

    #[test]
    fn entry_array_floor_rejects_short_arrays_in_layout_and_segments() {
        use crate::table::edit::GptTable;

        let last = 2047;
        for count in [0u32, 1, 64] {
            let size = 128u32;
            let mut header = primary_header(last, last, 0);
            header.number_of_partition_entries = count;
            header.size_of_partition_entry = size;
            let entries = vec![PartitionEntry::EMPTY; count as usize];

            assert_eq!(
                validate_layout(&header, &entries, last, SS, GptCopyKind::Primary),
                Err(TableError::InvalidGeometry(
                    "entry array is smaller than 16384 bytes"
                )),
                "validate_layout 必须拒绝不足 16 KiB 的数组 count={count}"
            );

            let table = GptTable {
                header,
                entries: entries.clone(),
                sector_size: SS,
                total_bytes: (last + 1) * SS,
            };
            assert_eq!(
                table.segments(&entries).map(|_| ()),
                Err(TableError::InvalidGeometry(
                    "entry array is smaller than 16384 bytes"
                )),
                "GptTable::segments 必须拒绝不足 16 KiB 的数组 count={count}"
            );
        }
    }

    #[test]
    fn entry_array_floor_admits_16_kib_arrays_and_rejects_excess_count() {
        use crate::table::{MAX_ENTRIES, edit::GptTable};

        let last = 2047;
        for (count, size) in [(128u32, 128u32), (64, 256)] {
            let logical = (count as usize) * (size as usize);
            assert_eq!(logical, 16_384);
            let entries = vec![PartitionEntry::EMPTY; count as usize];
            let array = serialize_entries(&entries, count, size, SECTOR).expect("序列化数组应成功");
            let mut header = primary_header(last, last, array_crc(&array[..logical]));
            header.number_of_partition_entries = count;
            header.size_of_partition_entry = size;

            assert_eq!(
                validate_layout(&header, &entries, last, SS, GptCopyKind::Primary),
                Ok(())
            );
            let table = GptTable {
                header: header.clone(),
                entries: entries.clone(),
                sector_size: SS,
                total_bytes: (last + 1) * SS,
            };
            assert!(table.segments(&entries).is_ok());

            let sector = header
                .serialize(SECTOR, &array[..logical])
                .expect("序列化头应成功");
            let ParsedCopy::Usable(copy) = parse_primary(&sector, &array, last, SS) else {
                panic!("16 KiB 数组（count={count}, size={size}）解析应可用");
            };
            assert!(copy.issues.is_empty());
            assert_eq!(copy.entries.len(), count as usize);
        }

        let mut excessive = primary_header(last, last, 0);
        excessive.number_of_partition_entries = MAX_ENTRIES + 1;
        let too_many = vec![PartitionEntry::EMPTY; (MAX_ENTRIES + 1) as usize];
        assert!(matches!(
            validate_layout(&excessive, &too_many, last, SS, GptCopyKind::Primary),
            Err(TableError::TooManyEntries { .. })
        ));
    }

    fn sector_with_extension(base: Vec<u8>, header_size: u32, fill: u8) -> Vec<u8> {
        use crate::table::GPT_MIN_HEADER_SIZE;

        let mut bytes = base;
        bytes[12..16].copy_from_slice(&header_size.to_le_bytes());
        for byte in &mut bytes[GPT_MIN_HEADER_SIZE as usize..header_size as usize] {
            *byte = fill;
        }
        bytes[16..20].fill(0);
        let crc = crc32(&bytes[..header_size as usize]);
        bytes[16..20].copy_from_slice(&crc.to_le_bytes());
        bytes
    }

    #[test]
    fn header_extension_nonzero_bytes_refuse_table_writes() {
        use crate::policy::gpt::{GptReadiness, PmbrPlan, RepairError};
        use crate::table::GPT_MIN_HEADER_SIZE;

        let last = 2047;
        let (primary, array, backup, _) = pair(last);
        let cases = [
            ("primary 0xAA / backup 0xBB", 128u32, 0xAA, 0xBB),
            ("primary 0xAA / backup 0xAA", 128u32, 0xAA, 0xAA),
            ("primary 0xAA / backup zero", 128u32, 0xAA, 0x00),
            ("primary zero / backup 0xBB", 128u32, 0x00, 0xBB),
            ("full-sector header extension", 512u32, 0x5A, 0x00),
        ];
        for (name, header_size, primary_fill, backup_fill) in cases {
            let p = sector_with_extension(primary.clone(), header_size, primary_fill);
            let b = sector_with_extension(backup.clone(), header_size, backup_fill);
            let evidence = classify(&p, &array, &b, &array, last, SS);
            let copy = evidence
                .usable()
                .unwrap_or_else(|| panic!("{name}: 两份头 CRC 与几何自洽，应可读"));
            assert!(
                copy.issues.contains(&HeaderIssue::HeaderExtensionNonZero),
                "{name}: 非零扩展必须记入 HeaderExtensionNonZero：{:?}",
                copy.issues
            );
            assert_eq!(
                copy.issues
                    .iter()
                    .filter(|issue| **issue == HeaderIssue::HeaderExtensionNonZero)
                    .count(),
                1,
                "{name}: HeaderExtensionNonZero 不重复记录：{:?}",
                copy.issues
            );

            let readiness = GptReadiness::derive(copy, &PmbrPlan::Keep, last, SS);
            assert_eq!(
                readiness.table_write_blocker(),
                Some(RepairError::CopiesDamagedOrDiverge),
                "{name}: table_write_blocker"
            );
            assert_eq!(
                readiness.refusal_error(),
                Some(RepairError::CopiesDamagedOrDiverge),
                "{name}: refusal_error"
            );
            assert!(!readiness.table_issues_clean(), "{name}");
            assert!(!readiness.is_clean(), "{name}");
            assert_eq!(readiness.new_last_usable(), None, "{name}");
            assert!(readiness.protective_mbr_bytes().is_none(), "{name}");

            let rewritten = copy
                .header
                .serialize(SECTOR, &array[..128 * 128])
                .expect("序列化");
            assert!(
                rewritten[GPT_MIN_HEADER_SIZE as usize..header_size as usize]
                    .iter()
                    .all(|&byte| byte == 0),
                "{name}: 序列化会把扩展区写成全零，故必须在写出前阻断"
            );
        }
    }

    #[test]
    fn header_extension_all_zero_bytes_are_lossless_and_clean() {
        use crate::policy::gpt::{GptReadiness, PmbrPlan};

        let last = 2047;
        let (primary, array, backup, _) = pair(last);
        let p = sector_with_extension(primary, 128, 0);
        let b = sector_with_extension(backup, 128, 0);
        let evidence = classify(&p, &array, &b, &array, last, SS);
        let copy = evidence.usable().expect("全零扩展的主备头应可读");
        assert!(
            copy.issues.is_empty(),
            "全零扩展不产生问题：{:?}",
            copy.issues
        );
        assert_eq!(copy.header.header_size, 128);
        assert!(
            validate_layout(&copy.header, &copy.entries, last, SS, GptCopyKind::Primary).is_ok()
        );
        let rewritten = copy
            .header
            .serialize(SECTOR, &array[..128 * 128])
            .expect("序列化");
        assert_eq!(rewritten, p, "全零扩展序列化与原字节逐字一致");

        let readiness = GptReadiness::derive(copy, &PmbrPlan::Keep, last, SS);
        assert!(readiness.is_clean());
        assert!(readiness.table_issues_clean());
        assert!(readiness.refusal_error().is_none());
        assert!(readiness.table_write_blocker().is_none());
    }
}
