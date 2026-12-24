//! `layout` 的判定：把快照变成整盘视图；`--json` 的选择由请求携带。

use crate::app::observe::Request;
use crate::app::observe::snapshot::Snapshot;
use crate::app::observe::table::{PartitionView, TableView};

use super::super::report_value::{
    self as report, LayoutLabel, LayoutPartition, LayoutReport, Report,
};
use super::super::{Decision, Refusal, Step, StepKind};

/// 判定 `layout`。
pub fn decide(snapshot: &Snapshot, _request: &Request) -> Decision {
    let report = match build(snapshot) {
        Ok(report) => report,
        Err(refusal) => return Decision::Refuse(refusal),
    };
    report::decision(
        Report::Layout(report),
        vec![Step::new(StepKind::Inspect, Vec::new())],
    )
}

fn build(snapshot: &Snapshot) -> Result<LayoutReport, Refusal> {
    let (label, partition_views, disk_guid) = match &snapshot.table {
        TableView::Gpt(view) => (
            LayoutLabel::Gpt,
            view.partitions.as_slice(),
            Some(view.disk_guid.clone()),
        ),
        TableView::Mbr(view) => (LayoutLabel::Mbr, view.partitions.as_slice(), None),
        TableView::None => (LayoutLabel::None, &[][..], None),
        TableView::Damaged { why, .. } => {
            return Err(Refusal::TableDamaged { why: why.clone() });
        }
    };
    let partitions: Vec<LayoutPartition> = partition_views.iter().map(layout_partition).collect();
    let damaged = table_damaged(&snapshot.table);
    Ok(LayoutReport {
        label,
        damaged,
        sector_size: snapshot.sector_size(),
        size_bytes: snapshot.target.bytes,
        disk_guid,
        last_part: partitions.last().map(|partition| partition.number),
        partitions,
        coexisting_issues: snapshot.coexisting_issues.clone(),
    })
}

fn table_damaged(view: &TableView) -> bool {
    match view {
        // 头保留字节非零与非 Clean 的非 Pmbr 表问题轴（结构拒绝或位置维护）只作 damaged 诊断标志，不丢弃分区列表。
        TableView::Gpt(view) => view.reserved_damaged || !view.readiness.table_issues_clean(),
        TableView::Mbr(view) => view.damage.is_some(),
        TableView::None | TableView::Damaged { .. } => false,
    }
}

fn layout_partition(partition: &PartitionView) -> LayoutPartition {
    LayoutPartition {
        number: partition.number,
        first_lba: partition.first_lba,
        last_lba: partition.last_lba,
        size_bytes: partition.bytes,
        type_text: partition.type_text.clone(),
        content: partition.content,
        name: partition.name.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::observe::table::MbrView;

    #[test]
    fn mbr_geometry_damage_sets_the_existing_damaged_flag() {
        let view = TableView::Mbr(MbrView {
            sector_size: 512,
            partitions: Vec::new(),
            damage: Some("MBR entries 1 and 2 overlap".to_owned()),
            stamp_regions: Vec::new(),
        });
        assert!(table_damaged(&view));
    }

    fn gpt_table_damaged(
        issues: Vec<diskedit_core::table::gpt::HeaderIssue>,
        pmbr: diskedit_core::policy::gpt::PmbrPlan,
        reserved_damaged: bool,
    ) -> bool {
        use diskedit_core::policy::gpt::GptReadiness;
        use diskedit_core::table::gpt::HeaderIssue;
        use diskedit_core::table::gpt::parse::GptCopy;

        let size = if issues
            .iter()
            .any(|issue| matches!(issue, HeaderIssue::EntrySizeNotMultiple { .. }))
        {
            130
        } else {
            128
        };
        let header = diskedit_core::table::GptHeader {
            revision: 0x0001_0000,
            primary_lba: 1,
            backup_lba: 4095,
            first_usable_lba: 34,
            last_usable_lba: 4062,
            disk_guid: diskedit_core::table::Guid::ZERO,
            partition_entry_lba: 2,
            number_of_partition_entries: 128,
            size_of_partition_entry: size,
            header_size: 92,
            entry_array_crc32: 0,
        };
        let copy = GptCopy {
            header,
            entries: Vec::new(),
            issues: issues.clone(),
        };
        let readiness = GptReadiness::derive(&copy, &pmbr, 4095, 512);
        table_damaged(&TableView::Gpt(crate::app::observe::table::GptView {
            sector_size: 512,
            disk_guid: String::new(),
            last_usable_lba: 4062,
            partitions: Vec::new(),
            reserved_damaged,
            issues,
            readiness,
            stamp_regions: Vec::new(),
            entry_arrays: [None, None],
            unadopted_entries: false,
        }))
    }

    #[test]
    fn header_extension_nonzero_marks_gpt_layout_damaged() {
        use diskedit_core::policy::gpt::{PmbrError, PmbrPlan};
        use diskedit_core::table::gpt::HeaderIssue;

        for pmbr in [PmbrPlan::Keep, PmbrPlan::Refuse(PmbrError::Inconsistent)] {
            assert!(gpt_table_damaged(
                vec![HeaderIssue::HeaderExtensionNonZero],
                pmbr,
                false
            ));
        }
    }

    #[test]
    fn gpt_damaged_follows_table_issues_not_protective_mbr_plan() {
        use diskedit_core::policy::gpt::{PmbrError, PmbrPlan};
        use diskedit_core::table::gpt::HeaderIssue;

        assert!(!gpt_table_damaged(Vec::new(), PmbrPlan::Keep, false));
        assert!(!gpt_table_damaged(
            Vec::new(),
            PmbrPlan::Write(vec![0u8; 512]),
            false
        ));
        for pmbr in [
            PmbrPlan::Refuse(PmbrError::Inconsistent),
            PmbrPlan::Refuse(PmbrError::NotNormalizable),
        ] {
            assert!(
                !gpt_table_damaged(Vec::new(), pmbr.clone(), false),
                "{pmbr:?}"
            );
            assert!(gpt_table_damaged(Vec::new(), pmbr.clone(), true));
            assert!(gpt_table_damaged(
                vec![HeaderIssue::EntrySizeNotMultiple { size: 130 }],
                pmbr.clone(),
                false,
            ));
            assert!(gpt_table_damaged(
                vec![HeaderIssue::PrimaryUnreadable],
                pmbr.clone(),
                false,
            ));
            assert!(gpt_table_damaged(
                vec![HeaderIssue::CopiesDiverge],
                pmbr,
                false,
            ));
        }
        assert!(gpt_table_damaged(
            vec![HeaderIssue::EntrySizeNotMultiple { size: 130 }],
            PmbrPlan::Keep,
            false,
        ));
        for issue in [
            HeaderIssue::PrimaryUnreadable,
            HeaderIssue::BackupUnreadable,
            HeaderIssue::CopiesDiverge,
            HeaderIssue::BackupLbaStale {
                expected: 4095,
                actual: 4000,
            },
        ] {
            assert!(
                gpt_table_damaged(vec![issue], PmbrPlan::Keep, false),
                "{issue:?}"
            );
        }
    }
}
