//! GPT 的元数据保留区与类型 GUID 约束。
//!
//! 这些函数只读已经解析出的表值，不读盘、不写盘。分区的类型 GUID 属于用户数据：
//! 几何变化可以移动分区、改动起止，但不得改写已有分区的类型 GUID。

use std::fmt;

use crate::table::create::{MBR_SECTOR_BYTES, pmbr_layout_is_normalizable, protective_mbr_content};
use crate::table::gpt::entries::occupies_range;
use crate::table::gpt::parse::{GptCopy, HeaderIssue, entry_array_span};
use crate::table::mbr::primary::{MBR_ENTRY_BASE, size_in_lba};
use crate::table::{Guid, PartitionEntry};

/// 一个已有分区的类型 GUID 被改写。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TypeGuidChange {
    pub unique_partition_guid: Guid,
    pub from: Guid,
    pub to: Guid,
}

/// 校验两张表之间，仍然存在的分区没有改写类型 GUID。
///
/// 以 `unique_partition_guid` 认定"同一个分区"；零 GUID 不参与比对，
/// 因为它不构成可追踪的身份。被删除的分区不在本约束内。
pub fn preserved_type_guids(
    before: &[PartitionEntry],
    after: &[PartitionEntry],
) -> Result<(), TypeGuidChange> {
    for old in before {
        if old.unique_partition_guid.is_zero() {
            continue;
        }
        let Some(new) = after
            .iter()
            .find(|entry| entry.unique_partition_guid == old.unique_partition_guid)
        else {
            continue;
        };
        if new.partition_type_guid != old.partition_type_guid {
            return Err(TypeGuidChange {
                unique_partition_guid: old.unique_partition_guid,
                from: old.partition_type_guid,
                to: new.partition_type_guid,
            });
        }
    }
    Ok(())
}

/// 保护 MBR 不能自动修复的原因。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PmbrError {
    /// `SizeInLBA` 超出两个合法解释（或缓冲/扇区不可判读），可能是更大盘的截断副本。
    Inconsistent,
    /// 槽位不是纯保护/空白布局且 `SizeInLBA` 需要改写：重写会清掉额外槽位。
    NotNormalizable,
}

/// 保护 MBR 的唯一修复计划：readiness 与表写共用同一份结果，不各自重算字段。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PmbrPlan {
    /// 保持 LBA0 不变：要么字段已全部合规，要么混合/外来槽位且 `SizeInLBA` 无需规范化。
    Keep,
    /// 用给定完整扇区字节重写 LBA0 保护记录区。
    Write(Vec<u8>),
    /// 拒绝自动修复保护 MBR。
    Refuse(PmbrError),
}

impl PmbrPlan {
    /// 由 LBA0 原字节与容器几何派生唯一计划。
    ///
    /// 字段合规完全采用 [`protective_mbr_content`] 的全字段谓词（签名、`0x55AA`、
    /// BootIndicator、两个 CHS、类型、起点、`SizeInLBA` 与尾部零字节），因此签名或 CHS
    /// 破损但 `SizeInLBA` 正确的保护 MBR 同样判 `Write` 而不是误放行为 `Keep`。
    /// 混合/外来槽位布局永不重写：仅当 `SizeInLBA` 已等于规范值时 `Keep`，需要改写
    /// `SizeInLBA` 才能合规时 `Refuse(NotNormalizable)`，绝不顺手清掉额外槽位。
    pub fn derive(lba0: &[u8], total_bytes: u64, table_sector_size: u64) -> Self {
        if lba0.len() < MBR_SECTOR_BYTES || table_sector_size == 0 {
            return Self::Refuse(PmbrError::Inconsistent);
        }
        let base = MBR_ENTRY_BASE + 12;
        let size = u32::from_le_bytes([lba0[base], lba0[base + 1], lba0[base + 2], lba0[base + 3]]);
        let expected = size_in_lba(total_bytes / table_sector_size);
        let compat = size_in_lba(total_bytes / 512);
        if !pmbr_layout_is_normalizable(lba0) {
            return if size == expected {
                Self::Keep
            } else {
                Self::Refuse(PmbrError::NotNormalizable)
            };
        }
        if size != expected && size != compat && size > expected {
            return Self::Refuse(PmbrError::Inconsistent);
        }
        match protective_mbr_content(lba0, total_bytes / table_sector_size) {
            Some(bytes) => Self::Write(bytes),
            None => Self::Keep,
        }
    }
}

/// 修复判定不能进行的原因。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RepairError {
    /// 保护 MBR 的 SizeInLBA 大于表扇区规范值且不等于 512 字节兼容规范值：可能是更大盘的截断副本。
    ProtectiveMbrInconsistent,
    /// 保护 MBR 槽位不是纯保护布局（混合 MBR/外来槽位），规范化会破坏它们。
    ProtectiveMbrNotPure,
    /// 容器容不下备份数组与备份头。
    ContainerTooSmall,
    /// 既有分区越出修复后的可用区上界。
    PartitionsBeyondNewUsable { max_end: u64, new_last_usable: u64 },
    /// 条目步长不是 128 的倍数，不能按本实现的写盘格式重建。
    UnsupportedEntrySize { size: u32 },
    /// 主副本不可读、规范位置的备份不可读、主备副本内容分歧或头扩展字节非零：
    /// 不重建、不采纳副本，也不清零重写头扩展。
    CopiesDamagedOrDiverge,
}

impl fmt::Display for RepairError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ProtectiveMbrInconsistent => f.write_str(
                "protective MBR SizeInLBA exceeds the container — refusing auto-repair \
                 (use sgdisk/parted)",
            ),
            Self::ProtectiveMbrNotPure => f.write_str(
                "protective MBR carries extra partition slots (hybrid MBR) — refusing to \
                 normalize it and erase those slots",
            ),
            Self::ContainerTooSmall => f.write_str(
                "the container is too small for the GPT backup metadata — refusing auto-repair",
            ),
            Self::PartitionsBeyondNewUsable {
                max_end,
                new_last_usable,
            } => write!(
                f,
                "partitions end at LBA {max_end}, beyond the repaired last usable LBA \
                 {new_last_usable} — refusing to shrink the table under them"
            ),
            Self::UnsupportedEntrySize { size } => write!(
                f,
                "GPT entry size {size} is not a multiple of 128 bytes — refusing to rewrite it"
            ),
            Self::CopiesDamagedOrDiverge => f.write_str(
                "the GPT primary or backup header/array is damaged or the primary and backup \
                 copies disagree; this tool does not automatically repair or adopt an existing \
                 table and leaves its bytes unchanged",
            ),
        }
    }
}

/// 修复就绪结论：由同一 [`GptCopy`] 的非保护 MBR 问题与唯一 [`PmbrPlan`] 两轴一次性派生。
///
/// 字段私有、只有一个构造函数；调用方无法把脱钩的 `issues` 或另一份副本的字节流
/// 传进来，也不能绕过结论自行拼装修复动作。决策、准入、布局与写前 adopt 都消费
/// 这一个值。保护 MBR 计划只存在于 `pmbr` 字段，不会进入 `issues_state` 覆盖或隐藏
/// 非保护 MBR 的结构、步长、副本与几何结论。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GptReadiness {
    issues_state: ReadinessState,
    pmbr: PmbrPlan,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ReadinessState {
    /// 副本问题集合为空，无需表位置维护。
    Clean,
    /// 备份位置维护：备份指针陈旧时按容器末端重算后的 `last_usable_lba`。
    Repair { new_last_usable: u64 },
    /// 非保护 MBR 的表结构、步长、副本或几何拒绝；类型上不含保护 MBR 错误。
    Refused { error: TableIssueError },
}

/// 非保护 MBR 轴的拒绝原因；与保护 MBR 错误在类型上分离。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TableIssueError {
    ContainerTooSmall,
    PartitionsBeyondNewUsable { max_end: u64, new_last_usable: u64 },
    UnsupportedEntrySize { size: u32 },
    CopiesDamagedOrDiverge,
}

impl From<TableIssueError> for RepairError {
    fn from(error: TableIssueError) -> Self {
        match error {
            TableIssueError::ContainerTooSmall => Self::ContainerTooSmall,
            TableIssueError::PartitionsBeyondNewUsable {
                max_end,
                new_last_usable,
            } => Self::PartitionsBeyondNewUsable {
                max_end,
                new_last_usable,
            },
            TableIssueError::UnsupportedEntrySize { size } => Self::UnsupportedEntrySize { size },
            TableIssueError::CopiesDamagedOrDiverge => Self::CopiesDamagedOrDiverge,
        }
    }
}

/// 问题集合的归并结论：一份表上的多个问题按优先级落到唯一处置。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum IssueImpact {
    /// 问题集合为空。
    Clean,
    /// 条目步长不是 128 的倍数：只读可用，写盘格式不成立。
    UnsupportedEntrySize { size: u32 },
    /// 主副本不可读、规范位置的备份不可读、主备副本内容分歧或头扩展字节非零：
    /// 不重建、不采纳副本，也不清零重写头扩展。
    UnreliableCopies,
    /// 仅备份位置未处于容器末端规范位置（`BackupLbaStale` 及伴随的末端探查缺失）。
    Relocate,
}

impl IssueImpact {
    /// 逐项分类问题并保留优先级最高的一项。
    ///
    /// 对 [`HeaderIssue`] 的匹配必须穷举：新增问题变体时这里编译失败，迫使它显式
    /// 归类，而不是落进与原因无关的兜底拒绝。
    fn of(issues: &[HeaderIssue]) -> Self {
        // classify 固定在新容器末端 last_lba 探查备份头：当主头 BackupLBA 仍指向旧末端
        //（BackupLbaStale）时，新末端没有备份头会产生伴随的 BackupUnreadable，这是位置滞后
        // 的派生结果；没有 BackupLbaStale 时的 BackupUnreadable 则是规范位置备份本身损坏。
        let backup_pointer_stale = issues
            .iter()
            .any(|issue| matches!(issue, HeaderIssue::BackupLbaStale { .. }));
        let mut impact = Self::Clean;
        for issue in issues {
            let found = match issue {
                HeaderIssue::EntrySizeNotMultiple { size } => {
                    Self::UnsupportedEntrySize { size: *size }
                }
                HeaderIssue::PrimaryUnreadable
                | HeaderIssue::CopiesDiverge
                | HeaderIssue::HeaderExtensionNonZero => Self::UnreliableCopies,
                HeaderIssue::BackupUnreadable if !backup_pointer_stale => Self::UnreliableCopies,
                HeaderIssue::BackupUnreadable | HeaderIssue::BackupLbaStale { .. } => {
                    Self::Relocate
                }
            };
            if found.rank() > impact.rank() {
                impact = found;
            }
        }
        impact
    }

    /// 归并优先级：值越大越先决定处置；同优先级保留集合里先出现的一项。
    fn rank(self) -> u8 {
        match self {
            Self::Clean => 0,
            Self::Relocate => 1,
            Self::UnreliableCopies => 2,
            Self::UnsupportedEntrySize { .. } => 3,
        }
    }
}

impl GptReadiness {
    /// 由同一次 classify 得到的 `&GptCopy`、同一次 LBA0 派生的 `&PmbrPlan` 与容器几何
    /// 派生两轴正交的就绪结论，不写盘、不读盘。
    ///
    /// `issues_state` 只由 `copy.issues` 与容器几何派生，不看保护 MBR：
    /// 1. `EntrySizeNotMultiple`（步长非 128 倍数）判 `Refused(UnsupportedEntrySize)`；
    /// 2. `PrimaryUnreadable`、无 `BackupLbaStale` 伴随的 `BackupUnreadable`（规范位置
    ///    备份缺失或损坏）、`CopiesDiverge`（两份自洽副本内容分歧，不论元数据还是 LBA）
    ///    或 `HeaderExtensionNonZero`（头声明长内 `92..header_size` 扩展字节非零，写回会
    ///    将其清零）一律 `Refused(CopiesDamagedOrDiverge)`：不重建头、不用一份副本覆盖另一份；
    /// 3. 仅 `BackupLbaStale`（含主头指针仍指旧末端时在新末端探查不到备份头伴随的
    ///    `BackupUnreadable`）按容器末端减数组跨度减一重算备份位置与 `last_usable_lba`
    ///    并复查分区上界，判 `Repair`；容器容不下备份元数据或分区越出新上界时 `Refused`；
    /// 4. 其余无问题时判 `Clean`。
    ///
    /// 保护 MBR 轴原样保存 `PmbrPlan`，由 `refusal_error()` 与 `protective_mbr_bytes()`
    /// 与表结构轴合并消费。
    pub fn derive(
        copy: &GptCopy,
        pmbr: &PmbrPlan,
        container_last_lba: u64,
        sector_size: u64,
    ) -> Self {
        let issues_state = Self::issues_state_of(copy, container_last_lba, sector_size);
        Self {
            issues_state,
            pmbr: pmbr.clone(),
        }
    }

    fn issues_state_of(
        copy: &GptCopy,
        container_last_lba: u64,
        sector_size: u64,
    ) -> ReadinessState {
        if sector_size == 0 {
            return ReadinessState::Refused {
                error: TableIssueError::ContainerTooSmall,
            };
        }
        match IssueImpact::of(&copy.issues) {
            IssueImpact::UnsupportedEntrySize { size } => ReadinessState::Refused {
                error: TableIssueError::UnsupportedEntrySize { size },
            },
            IssueImpact::UnreliableCopies => ReadinessState::Refused {
                error: TableIssueError::CopiesDamagedOrDiverge,
            },
            IssueImpact::Clean => ReadinessState::Clean,
            IssueImpact::Relocate => {
                let span = match entry_array_span(
                    copy.header.number_of_partition_entries,
                    copy.header.size_of_partition_entry,
                    sector_size,
                ) {
                    Ok(span) => span,
                    Err(_) => {
                        return ReadinessState::Refused {
                            error: TableIssueError::ContainerTooSmall,
                        };
                    }
                };
                let new_last_usable = match container_last_lba
                    .checked_sub(span)
                    .and_then(|value| value.checked_sub(1))
                {
                    Some(value) => value,
                    None => {
                        return ReadinessState::Refused {
                            error: TableIssueError::ContainerTooSmall,
                        };
                    }
                };
                let max_end = copy
                    .entries
                    .iter()
                    .filter_map(occupies_range)
                    .map(|(_, end)| end)
                    .max()
                    .unwrap_or(0);
                if max_end > new_last_usable {
                    return ReadinessState::Refused {
                        error: TableIssueError::PartitionsBeyondNewUsable {
                            max_end,
                            new_last_usable,
                        },
                    };
                }
                ReadinessState::Repair { new_last_usable }
            }
        }
    }

    /// 无需任何表头、备份位置或保护 MBR 写入时为真。
    pub fn is_clean(&self) -> bool {
        matches!(self.issues_state, ReadinessState::Clean) && matches!(self.pmbr, PmbrPlan::Keep)
    }

    /// 非保护 MBR 表问题轴是否为 `Clean`（无副本问题且无需位置维护）；
    /// 保护 MBR 的 `Write` 维护或 `Refuse` 拒绝不影响此判据。
    pub fn table_issues_clean(&self) -> bool {
        matches!(self.issues_state, ReadinessState::Clean)
    }

    /// 表维护被拒绝时的总原因：先返回非保护 MBR 的 `issues_state` 拒绝，再返回保护 MBR
    /// `PmbrPlan::Refuse` 拒绝；两轴均可放行（含位置/保护 MBR 维护）时为 `None`。
    pub fn refusal_error(&self) -> Option<RepairError> {
        if let ReadinessState::Refused { error } = self.issues_state {
            return Some(error.into());
        }
        match &self.pmbr {
            PmbrPlan::Refuse(PmbrError::Inconsistent) => {
                Some(RepairError::ProtectiveMbrInconsistent)
            }
            PmbrPlan::Refuse(PmbrError::NotNormalizable) => Some(RepairError::ProtectiveMbrNotPure),
            PmbrPlan::Keep | PmbrPlan::Write(_) => None,
        }
    }

    /// 非保护 MBR 表结构、条目步长、副本或几何对内容写与表写准入的阻断。
    ///
    /// 直接取自不含保护 MBR 错误的 `issues_state`，保护 MBR `Refuse` 既不进入返回值，
    /// 也不能覆盖并存的非保护 MBR 拒绝。表写命令另经 `refusal_error()`（`repair::adopt`）
    /// 拒绝保护 MBR 修复拒绝。返回的错误与 `refusal_error()` 共享同一 `Display` 文案。
    pub fn table_write_blocker(&self) -> Option<RepairError> {
        match self.issues_state {
            ReadinessState::Refused { error } => Some(error.into()),
            ReadinessState::Clean | ReadinessState::Repair { .. } => None,
        }
    }

    /// 非保护 MBR 轴是否因条目步长非 128 倍数而拒绝。
    pub fn has_unsupported_entry_size(&self) -> bool {
        matches!(
            self.issues_state,
            ReadinessState::Refused {
                error: TableIssueError::UnsupportedEntrySize { .. }
            }
        )
    }

    /// 修复后应写入表头的 `last_usable_lba`；不做备份位置维护时为 `None`。
    pub fn new_last_usable(&self) -> Option<u64> {
        match self.issues_state {
            ReadinessState::Repair { new_last_usable } => Some(new_last_usable),
            ReadinessState::Clean | ReadinessState::Refused { .. } => None,
        }
    }

    /// 需要写入的保护 MBR 完整字节；保持 LBA0 不变或任一轴拒绝写盘时为 `None`。
    pub fn protective_mbr_bytes(&self) -> Option<Vec<u8>> {
        if matches!(self.issues_state, ReadinessState::Refused { .. }) {
            return None;
        }
        match &self.pmbr {
            PmbrPlan::Write(bytes) => Some(bytes.clone()),
            PmbrPlan::Keep | PmbrPlan::Refuse(_) => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::table::create::gpt_content;
    use crate::table::edit::{GptTable, new_entry};
    use crate::table::gpt::header::GptHeader;
    use crate::table::gpt::parse::{GptEvidence, classify};
    use crate::table::{MAX_ENTRIES, PRIMARY_HEADER_LBA};

    fn preserved_entry(unique: u8, type_guid: u8) -> PartitionEntry {
        let mut unique_bytes = [0u8; 16];
        unique_bytes[0] = unique;
        let mut type_bytes = [0u8; 16];
        type_bytes[0] = type_guid;
        PartitionEntry {
            partition_type_guid: Guid(type_bytes),
            unique_partition_guid: Guid(unique_bytes),
            starting_lba: 34,
            ending_lba: 40,
            attributes: 0,
            name: crate::table::gpt::entries::PartitionName::EMPTY,
            tail: Vec::new(),
        }
    }

    #[test]
    fn preserved_type_guids_checks_present_and_deleted_partitions() {
        let before = vec![preserved_entry(1, 0x0c)];
        let after = vec![preserved_entry(1, 0x0c), preserved_entry(2, 0x07)];
        assert_eq!(preserved_type_guids(&before, &after), Ok(()));
        assert_eq!(
            preserved_type_guids(&before, &[preserved_entry(2, 0x07)]),
            Ok(())
        );
        let change = preserved_type_guids(&before, &[preserved_entry(1, 0x07)])
            .expect_err("rewritten type GUID must be reported");
        assert_eq!(change.from, before[0].partition_type_guid);
        assert_eq!(
            change.to,
            Guid([0x07, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0])
        );

        let mut anonymous = preserved_entry(1, 0x0c);
        anonymous.unique_partition_guid = Guid::ZERO;
        assert_eq!(
            preserved_type_guids(&[anonymous], &[preserved_entry(1, 0x07)]),
            Ok(())
        );
    }

    const SECTOR: u64 = 512;
    const TOTAL_LBA: u64 = 2000;
    const TOTAL_BYTES: u64 = TOTAL_LBA * SECTOR;

    struct Image {
        bytes: Vec<u8>,
        primary_array: std::ops::Range<usize>,
        backup_array: std::ops::Range<usize>,
        primary_header: usize,
        backup_header: usize,
        last_lba: u64,
    }

    fn make_image(entries: &[(u64, u64)]) -> Image {
        let content = gpt_content(TOTAL_BYTES, SECTOR, Guid([9; 16])).expect("GPT content");
        let layout = content.layout;
        let mut bytes = vec![0u8; TOTAL_BYTES as usize];
        for segment in content.segments {
            let start = segment.region.start() as usize;
            let end = segment.region.end() as usize;
            bytes[start..end].copy_from_slice(&segment.bytes);
        }
        let header = GptHeader::parse(
            &bytes
                [layout.primary_header().start() as usize..layout.primary_header().end() as usize],
        )
        .expect("primary header");
        let mut all = vec![PartitionEntry::EMPTY; MAX_ENTRIES as usize];
        for (index, &(start, end)) in entries.iter().enumerate() {
            all[index] = new_entry(
                start,
                end,
                Guid([0x83; 16]),
                Guid([index as u8 + 1; 16]),
                "",
            );
        }
        let table = GptTable {
            header,
            entries: all.clone(),
            sector_size: SECTOR,
            total_bytes: TOTAL_BYTES,
        };
        for segment in table.segments(&all).expect("table segments") {
            let start = segment.region.start() as usize;
            let end = segment.region.end() as usize;
            bytes[start..end].copy_from_slice(&segment.bytes);
        }
        let pmbr = crate::table::create::protective_mbr_image(&[0u8; 512], layout.last_lba() + 1);
        bytes[..512].copy_from_slice(&pmbr);
        Image {
            bytes,
            primary_array: layout.primary_array().start() as usize
                ..layout.primary_array().end() as usize,
            backup_array: layout.backup_array().start() as usize
                ..layout.backup_array().end() as usize,
            primary_header: layout.primary_header().start() as usize,
            backup_header: layout.backup_header().start() as usize,
            last_lba: layout.last_lba(),
        }
    }

    fn repair_header_crc(bytes: &mut [u8], at: usize) {
        let size =
            u32::from_le_bytes(bytes[at + 12..at + 16].try_into().expect("header size")) as usize;
        bytes[at + 16..at + 20].fill(0);
        let crc = crate::table::crc32(&bytes[at..at + size]);
        bytes[at + 16..at + 20].copy_from_slice(&crc.to_le_bytes());
    }

    impl Image {
        fn classify(&self) -> GptCopy {
            let b = &self.bytes;
            match classify(
                &b[self.primary_header..self.primary_header + 512],
                &b[self.primary_array.clone()],
                &b[self.backup_header..self.backup_header + 512],
                &b[self.backup_array.clone()],
                self.last_lba,
                SECTOR,
            ) {
                GptEvidence::Usable(copy) => copy,
                other @ (GptEvidence::Absent | GptEvidence::Damaged(_)) => {
                    panic!("expected usable GPT copy, got {other:?}")
                }
            }
        }

        fn lba0(&self) -> &[u8] {
            &self.bytes[..SECTOR as usize]
        }

        fn readiness(&self) -> GptReadiness {
            let copy = self.classify();
            let pmbr = PmbrPlan::derive(self.lba0(), TOTAL_BYTES, SECTOR);
            GptReadiness::derive(&copy, &pmbr, self.last_lba, SECTOR)
        }
    }

    #[test]
    fn clean_image_is_clean_only_when_pmbr_fields_and_copies_are_clean() {
        let image = make_image(&[(100, 200)]);
        let readiness = image.readiness();
        assert!(
            readiness.is_clean(),
            "clean image must be Clean: {:?}",
            image.classify().issues
        );
        assert_eq!(readiness.refusal_error(), None);
        assert_eq!(readiness.new_last_usable(), None);
        assert_eq!(readiness.protective_mbr_bytes(), None);

        // 签名与 CHS 单独损坏（SizeInLBA 不变）也必须修复 PMBR，不能误判 Clean。
        for (offset, byte) in [(510usize, 0u8), (MBR_ENTRY_BASE + 1, 0xAA), (446, 0x80)] {
            let mut broken = make_image(&[(100, 200)]);
            broken.bytes[offset] = byte;
            let copy = broken.classify();
            assert!(copy.issues.is_empty(), "PMBR 字节破损不影响 GPT 头 issues");
            let pmbr = PmbrPlan::derive(broken.lba0(), TOTAL_BYTES, SECTOR);
            let expected_bytes =
                protective_mbr_content(broken.lba0(), TOTAL_LBA).expect("破损 PMBR 必须产生新内容");
            assert_eq!(pmbr, PmbrPlan::Write(expected_bytes.clone()));
            let readiness = GptReadiness::derive(&copy, &pmbr, broken.last_lba, SECTOR);
            assert!(!readiness.is_clean(), "offset {offset} 破损不得判 Clean");
            assert_eq!(readiness.refusal_error(), None);
            assert_eq!(readiness.new_last_usable(), None);
            assert_eq!(readiness.protective_mbr_bytes(), Some(expected_bytes));
        }
    }

    #[test]
    fn pmbr_stale_size_and_inconsistent_and_hybrid_follow_one_plan() {
        let mut stale = make_image(&[(100, 200)]);
        stale.bytes[MBR_ENTRY_BASE + 12..MBR_ENTRY_BASE + 16].copy_from_slice(&32u32.to_le_bytes());
        let pmbr = PmbrPlan::derive(stale.lba0(), TOTAL_BYTES, SECTOR);
        assert!(
            matches!(pmbr, PmbrPlan::Write(_)),
            "stale PMBR must be rewritten"
        );
        let readiness = GptReadiness::derive(&stale.classify(), &pmbr, stale.last_lba, SECTOR);
        assert!(!readiness.is_clean());
        assert_eq!(readiness.new_last_usable(), None);
        assert!(readiness.protective_mbr_bytes().is_some());

        let mut inconsistent = make_image(&[(100, 200)]);
        inconsistent.bytes[MBR_ENTRY_BASE + 12..MBR_ENTRY_BASE + 16]
            .copy_from_slice(&u32::MAX.to_le_bytes());
        assert_eq!(
            PmbrPlan::derive(inconsistent.lba0(), TOTAL_BYTES, SECTOR),
            PmbrPlan::Refuse(PmbrError::Inconsistent)
        );
        assert_eq!(
            GptReadiness::derive(
                &inconsistent.classify(),
                &PmbrPlan::derive(inconsistent.lba0(), TOTAL_BYTES, SECTOR),
                inconsistent.last_lba,
                SECTOR,
            )
            .refusal_error(),
            Some(RepairError::ProtectiveMbrInconsistent)
        );

        let mut hybrid = make_image(&[(100, 200)]);
        hybrid.bytes[MBR_ENTRY_BASE + 16 + 4] = 0x83;
        // 混合布局 SizeInLBA 已正确：Keep 不动槽位；SizeInLBA 需要改：Refuse 拒绝。
        assert_eq!(
            PmbrPlan::derive(hybrid.lba0(), TOTAL_BYTES, SECTOR),
            PmbrPlan::Keep
        );
        hybrid.bytes[MBR_ENTRY_BASE + 12..MBR_ENTRY_BASE + 16]
            .copy_from_slice(&30u32.to_le_bytes());
        assert_eq!(
            PmbrPlan::derive(hybrid.lba0(), TOTAL_BYTES, SECTOR),
            PmbrPlan::Refuse(PmbrError::NotNormalizable)
        );
        assert_eq!(
            PmbrPlan::derive(&[0u8; 511], TOTAL_BYTES, SECTOR),
            PmbrPlan::Refuse(PmbrError::Inconsistent)
        );
        assert_eq!(
            PmbrPlan::derive(&[0u8; 512], TOTAL_BYTES, 0),
            PmbrPlan::Refuse(PmbrError::Inconsistent)
        );
    }

    #[test]
    fn pmbr_4k_logical_sector_uses_table_geometry_not_hardcoded_512() {
        let total_bytes: u64 = 4 * 1024 * 1024;
        let table_sector: u64 = 4096;
        let total_lba = total_bytes / table_sector;
        let canonical = crate::table::create::protective_mbr_image(&vec![0u8; 4096], total_lba);
        assert_eq!(
            PmbrPlan::derive(&canonical, total_bytes, table_sector),
            PmbrPlan::Keep
        );
        let compat_size = size_in_lba(total_bytes / 512);
        let mut compat = canonical.clone();
        compat[MBR_ENTRY_BASE + 12..MBR_ENTRY_BASE + 16]
            .copy_from_slice(&compat_size.to_le_bytes());
        assert!(matches!(
            PmbrPlan::derive(&compat, total_bytes, table_sector),
            PmbrPlan::Write(_)
        ));
    }

    const COPIES_REFUSED_TEXT: &str = "the GPT primary or backup header/array is damaged or the primary and backup copies disagree; this tool does not automatically repair or adopt an existing table and leaves its bytes unchanged";

    #[test]
    fn primary_unreadable_is_refused_without_adopting_backup() {
        for mutate in ["crc", "signature"] {
            let mut image = make_image(&[(100, 200)]);
            if mutate == "crc" {
                image.bytes[image.primary_header + 16] ^= 0xFF;
            } else {
                image.bytes[image.primary_header..image.primary_header + 8].fill(0);
            }
            let copy = image.classify();
            assert!(
                copy.issues.contains(&HeaderIssue::PrimaryUnreadable),
                "{mutate}: {:?}",
                copy.issues
            );
            let readiness = image.readiness();
            assert!(!readiness.is_clean(), "{mutate}");
            let error = readiness
                .refusal_error()
                .unwrap_or_else(|| panic!("{mutate}: primary damage must refuse"));
            assert_eq!(error, RepairError::CopiesDamagedOrDiverge, "{mutate}");
            assert_eq!(error.to_string(), COPIES_REFUSED_TEXT, "{mutate}");
            assert_eq!(
                readiness.table_write_blocker(),
                Some(RepairError::CopiesDamagedOrDiverge),
                "{mutate}"
            );
            assert_eq!(readiness.new_last_usable(), None, "{mutate}");
            assert_eq!(readiness.protective_mbr_bytes(), None, "{mutate}");
        }
    }

    #[test]
    fn grown_container_stale_backup_with_unreadable_new_end_allows_position_maintenance() {
        let mut image = make_image(&[(100, 200)]);
        let old_last_lba = image.last_lba;
        let new_last_lba = old_last_lba + 500;
        image
            .bytes
            .resize((new_last_lba + 1) as usize * SECTOR as usize, 0);
        let b = &image.bytes;
        let zeros = vec![0u8; 128 * 128];
        let copy = match classify(
            &b[image.primary_header..image.primary_header + 512],
            &b[image.primary_array.clone()],
            &b[(new_last_lba * SECTOR) as usize..((new_last_lba + 1) * SECTOR) as usize],
            &zeros,
            new_last_lba,
            SECTOR,
        ) {
            GptEvidence::Usable(copy) => copy,
            other @ (GptEvidence::Absent | GptEvidence::Damaged(_)) => {
                panic!("grown primary must remain usable: {other:?}")
            }
        };
        assert!(
            copy.issues.contains(&HeaderIssue::BackupLbaStale {
                expected: new_last_lba,
                actual: old_last_lba,
            }),
            "{:?}",
            copy.issues
        );
        assert!(
            copy.issues.contains(&HeaderIssue::BackupUnreadable),
            "canonical backup read at the new container end finds no header: {:?}",
            copy.issues
        );
        let pmbr = PmbrPlan::derive(&b[..512], (new_last_lba + 1) * SECTOR, SECTOR);
        let readiness = GptReadiness::derive(&copy, &pmbr, new_last_lba, SECTOR);
        assert_eq!(readiness.refusal_error(), None);
        assert_eq!(readiness.table_write_blocker(), None);
        assert_eq!(
            readiness.new_last_usable(),
            Some(new_last_lba - 32 - 1),
            "stale backup pointer maintenance rebases backup position to the container end"
        );
    }

    #[test]
    fn stale_backup_lba_recomputes_last_usable_from_container_end() {
        let mut image = make_image(&[]);
        let at = image.primary_header;
        image.bytes[at + 32..at + 40].copy_from_slice(&(image.last_lba - 100).to_le_bytes());
        repair_header_crc(&mut image.bytes, at);
        let copy = image.classify();
        assert!(
            copy.issues
                .iter()
                .any(|issue| matches!(issue, HeaderIssue::BackupLbaStale { .. })),
            "{:?}",
            copy.issues
        );
        let readiness = image.readiness();
        assert_eq!(readiness.new_last_usable(), Some(image.last_lba - 32 - 1));
        assert_eq!(readiness.refusal_error(), None);
    }

    #[test]
    fn backup_unreadable_at_canonical_lba_is_refused() {
        let mut unreadable = make_image(&[(100, 200)]);
        let at = unreadable.backup_header;
        unreadable.bytes[at + 16] ^= 0xFF;
        assert_eq!(
            unreadable.classify().issues,
            vec![HeaderIssue::BackupUnreadable]
        );
        let readiness = unreadable.readiness();
        assert!(!readiness.is_clean());
        assert_eq!(
            readiness.refusal_error(),
            Some(RepairError::CopiesDamagedOrDiverge)
        );
        assert_eq!(
            readiness.refusal_error().map(|error| error.to_string()),
            Some(COPIES_REFUSED_TEXT.to_owned())
        );
        assert_eq!(readiness.new_last_usable(), None);
        assert_eq!(readiness.protective_mbr_bytes(), None);
    }

    #[test]
    fn metadata_and_lba_copies_divergence_are_both_refused() {
        for change_lba in [false, true] {
            let mut diverge = make_image(&[(100, 200)]);
            if change_lba {
                diverge.bytes[diverge.primary_array.start + 40..diverge.primary_array.start + 48]
                    .copy_from_slice(&201u64.to_le_bytes());
            } else {
                diverge.bytes[diverge.primary_array.start + 56] = b'Z';
            }
            let at = diverge.primary_header;
            let array_crc = crate::table::crc32(&diverge.bytes[diverge.primary_array.clone()]);
            diverge.bytes[at + 88..at + 92].copy_from_slice(&array_crc.to_le_bytes());
            repair_header_crc(&mut diverge.bytes, at);
            assert_eq!(diverge.classify().issues, vec![HeaderIssue::CopiesDiverge]);
            let readiness = diverge.readiness();
            assert!(!readiness.is_clean());
            assert_eq!(
                readiness.refusal_error(),
                Some(RepairError::CopiesDamagedOrDiverge)
            );
            assert_eq!(
                readiness.table_write_blocker(),
                Some(RepairError::CopiesDamagedOrDiverge)
            );
            assert_eq!(
                readiness.refusal_error().map(|error| error.to_string()),
                Some(COPIES_REFUSED_TEXT.to_owned()),
                "change_lba={change_lba}"
            );
            assert_eq!(readiness.new_last_usable(), None);
        }
    }

    #[test]
    fn header_extension_nonzero_from_real_classify_is_refused_without_relocation() {
        let mut backup_only = make_image(&[(100, 200)]);
        let bat = backup_only.backup_header;
        backup_only.bytes[bat + 12..bat + 16].copy_from_slice(&128u32.to_le_bytes());
        backup_only.bytes[bat + 92..bat + 128].fill(0xAA);
        repair_header_crc(&mut backup_only.bytes, bat);
        let pat = backup_only.primary_header;
        backup_only.bytes[pat + 12..pat + 16].copy_from_slice(&128u32.to_le_bytes());
        repair_header_crc(&mut backup_only.bytes, pat);
        let copy = backup_only.classify();
        assert_eq!(
            copy.issues,
            vec![HeaderIssue::HeaderExtensionNonZero],
            "只有备份扩展非零也要记到整盘 issues，且不被误当成 CopiesDiverge：{:?}",
            copy.issues
        );
        let readiness = backup_only.readiness();
        assert_eq!(
            readiness.refusal_error(),
            Some(RepairError::CopiesDamagedOrDiverge)
        );
        assert_eq!(
            readiness.table_write_blocker(),
            Some(RepairError::CopiesDamagedOrDiverge)
        );
        assert!(!readiness.table_issues_clean());

        let mut stale_with_extension = make_image(&[(100, 200)]);
        let pat = stale_with_extension.primary_header;
        stale_with_extension.bytes[pat + 32..pat + 40]
            .copy_from_slice(&(stale_with_extension.last_lba - 100).to_le_bytes());
        stale_with_extension.bytes[pat + 12..pat + 16].copy_from_slice(&128u32.to_le_bytes());
        stale_with_extension.bytes[pat + 92..pat + 128].fill(0x5A);
        repair_header_crc(&mut stale_with_extension.bytes, pat);
        let copy = stale_with_extension.classify();
        assert!(copy.issues.contains(&HeaderIssue::HeaderExtensionNonZero));
        assert!(
            copy.issues
                .iter()
                .any(|issue| matches!(issue, HeaderIssue::BackupLbaStale { .. }))
        );
        let readiness = stale_with_extension.readiness();
        assert_eq!(
            readiness.refusal_error(),
            Some(RepairError::CopiesDamagedOrDiverge),
            "非零扩展优先于备份位置维护，不得借维护清零扩展"
        );
        assert_eq!(
            readiness.table_write_blocker(),
            Some(RepairError::CopiesDamagedOrDiverge)
        );
        assert_eq!(readiness.new_last_usable(), None);
        assert_eq!(readiness.protective_mbr_bytes(), None);
    }

    #[test]
    fn shrunk_container_bounds_are_checked_explicitly() {
        let mut image = make_image(&[(1800, 1960)]);
        let at = image.primary_header;
        image.bytes[at + 32..at + 40].copy_from_slice(&1900u64.to_le_bytes());
        repair_header_crc(&mut image.bytes, at);
        let copy = image.classify();
        assert_eq!(
            copy.issues,
            vec![HeaderIssue::BackupLbaStale {
                expected: image.last_lba,
                actual: 1900,
            }]
        );

        let fits = GptReadiness::derive(&copy, &PmbrPlan::Keep, image.last_lba, SECTOR);
        assert_eq!(fits.refusal_error(), None);
        assert_eq!(fits.new_last_usable(), Some(image.last_lba - 33));

        let beyond = GptReadiness::derive(&copy, &PmbrPlan::Keep, 1990, SECTOR);
        assert_eq!(
            beyond.refusal_error(),
            Some(RepairError::PartitionsBeyondNewUsable {
                max_end: 1960,
                new_last_usable: 1957,
            })
        );
        assert_eq!(beyond.new_last_usable(), None);

        let too_small = GptReadiness::derive(&copy, &PmbrPlan::Keep, 32, SECTOR);
        assert_eq!(
            too_small.refusal_error(),
            Some(RepairError::ContainerTooSmall)
        );
    }

    #[test]
    fn non_multiple_entry_size_from_real_classify_is_refused() {
        let last = TOTAL_LBA - 1;
        let count: u32 = 128;
        let entry_size: u32 = 130;
        let logical = count as usize * entry_size as usize;
        let mut array = vec![0u8; logical];
        array[0..16].copy_from_slice(&[3; 16]);
        array[32..40].copy_from_slice(&40u64.to_le_bytes());
        array[40..48].copy_from_slice(&60u64.to_le_bytes());
        let crc = crate::table::gpt::write::array_crc(&array);
        // 直接构造 CRC 正确的盘上头扇区字节（新 serializer 按写格式拒绝 130 步长）。
        let mut bytes = vec![0u8; SECTOR as usize];
        bytes[..8].copy_from_slice(b"EFI PART");
        bytes[8..12].copy_from_slice(&0x0001_0000u32.to_le_bytes());
        bytes[12..16].copy_from_slice(&92u32.to_le_bytes());
        bytes[24..32].copy_from_slice(&PRIMARY_HEADER_LBA.to_le_bytes());
        bytes[32..40].copy_from_slice(&last.to_le_bytes());
        bytes[40..48].copy_from_slice(&35u64.to_le_bytes());
        bytes[48..56].copy_from_slice(&(last - 34).to_le_bytes());
        bytes[72..80].copy_from_slice(&2u64.to_le_bytes());
        bytes[80..84].copy_from_slice(&count.to_le_bytes());
        bytes[84..88].copy_from_slice(&entry_size.to_le_bytes());
        bytes[88..92].copy_from_slice(&crc.to_le_bytes());
        bytes[16..20].fill(0);
        let header_crc = crate::table::crc32(&bytes[..92]);
        bytes[16..20].copy_from_slice(&header_crc.to_le_bytes());

        let zeros = vec![0u8; 512];
        let copy = match classify(&bytes, &array, &zeros, &zeros, last, SECTOR) {
            GptEvidence::Usable(copy) => copy,
            other @ (GptEvidence::Absent | GptEvidence::Damaged(_)) => {
                panic!("130-byte step is readable: {other:?}")
            }
        };
        assert!(
            copy.issues
                .contains(&HeaderIssue::EntrySizeNotMultiple { size: 130 })
        );
        let readiness = GptReadiness::derive(&copy, &PmbrPlan::Keep, last, SECTOR);
        assert_eq!(
            readiness.refusal_error(),
            Some(RepairError::UnsupportedEntrySize { size: 130 })
        );
        assert!(readiness.protective_mbr_bytes().is_none());
        assert!(
            crate::table::gpt::parse::validate_layout(
                &copy.header,
                &copy.entries,
                last,
                SECTOR,
                crate::table::gpt::parse::GptCopyKind::Primary,
            )
            .is_err(),
            "写格式校验拒绝 130 步长"
        );
    }

    #[test]
    fn pmbr_refuse_does_not_mask_non_pmbr_refusals() {
        let base = make_image(&[(100, 200)]).classify();
        for pmbr_error in [PmbrError::Inconsistent, PmbrError::NotNormalizable] {
            let pmbr = PmbrPlan::Refuse(pmbr_error);
            let pmbr_only = GptReadiness::derive(&base, &pmbr, TOTAL_LBA - 1, SECTOR);
            let expected_pmbr_refusal = match pmbr_error {
                PmbrError::Inconsistent => RepairError::ProtectiveMbrInconsistent,
                PmbrError::NotNormalizable => RepairError::ProtectiveMbrNotPure,
            };
            assert_eq!(pmbr_only.table_write_blocker(), None, "{pmbr_error:?}");
            assert_eq!(
                pmbr_only.refusal_error(),
                Some(expected_pmbr_refusal),
                "{pmbr_error:?}"
            );
            assert!(!pmbr_only.is_clean(), "{pmbr_error:?}");
            assert!(pmbr_only.table_issues_clean(), "{pmbr_error:?}");
            assert!(!pmbr_only.has_unsupported_entry_size());

            for (issues, expected) in [
                (
                    vec![HeaderIssue::CopiesDiverge],
                    RepairError::CopiesDamagedOrDiverge,
                ),
                (
                    vec![HeaderIssue::PrimaryUnreadable],
                    RepairError::CopiesDamagedOrDiverge,
                ),
                (
                    vec![HeaderIssue::EntrySizeNotMultiple { size: 130 }],
                    RepairError::UnsupportedEntrySize { size: 130 },
                ),
            ] {
                let mut copy = base.clone();
                copy.issues = issues;
                let readiness = GptReadiness::derive(&copy, &pmbr, TOTAL_LBA - 1, SECTOR);
                assert_eq!(
                    readiness.table_write_blocker(),
                    Some(expected),
                    "{pmbr_error:?} must not mask {expected:?}"
                );
                assert_eq!(readiness.refusal_error(), Some(expected), "{pmbr_error:?}");
                assert!(!readiness.is_clean(), "{pmbr_error:?}");
                assert!(!readiness.table_issues_clean(), "{pmbr_error:?}");
                assert_eq!(
                    readiness.has_unsupported_entry_size(),
                    matches!(expected, RepairError::UnsupportedEntrySize { .. })
                );
                assert_eq!(readiness.protective_mbr_bytes(), None, "{pmbr_error:?}");
            }

            let mut relocating = base.clone();
            relocating.issues = vec![HeaderIssue::BackupLbaStale {
                expected: TOTAL_LBA - 1,
                actual: TOTAL_LBA - 101,
            }];
            let position_only = GptReadiness::derive(
                &relocating,
                &PmbrPlan::Write(vec![0u8; SECTOR as usize]),
                TOTAL_LBA - 1,
                SECTOR,
            );
            assert!(!position_only.table_issues_clean());
            assert!(!position_only.is_clean());
            assert!(!position_only.has_unsupported_entry_size());
            assert_eq!(position_only.table_write_blocker(), None);
            assert_eq!(position_only.refusal_error(), None);
            assert_eq!(position_only.new_last_usable(), Some(TOTAL_LBA - 34));

            let pure_pmbr_write = GptReadiness::derive(
                &base,
                &PmbrPlan::Write(vec![0u8; SECTOR as usize]),
                TOTAL_LBA - 1,
                SECTOR,
            );
            assert!(pure_pmbr_write.table_issues_clean());
            assert!(!pure_pmbr_write.is_clean());
            assert_eq!(pure_pmbr_write.new_last_usable(), None);
            assert_eq!(
                pure_pmbr_write.protective_mbr_bytes(),
                Some(vec![0u8; SECTOR as usize])
            );
        }
    }
}
