//! 现场结论的文本渲染。

use super::LayoutField;
use crate::app::decide::report_value::{
    AddPreview, LayoutPartition, LayoutReport, RecordEntry, RecordSiteReport, RecordVerdict,
    ResizePreview,
};
use crate::app::decide::{ConfirmedPlan, StepKind};
use crate::app::execute::diagnose::DiagnoseResult;
use crate::platform::Occupancy;
use diskedit_core::fs::{ContentKind, SWAP_REBUILD_STEP, profile};

/// `layout` 的固定文本行；`--json` 的结构化明细走 `json::layout`。
pub fn layout(report: &LayoutReport) -> String {
    let mut lines = vec![
        field_line(LayoutField::Label, report.label.as_str()),
        field_line(LayoutField::Damaged, report.damaged),
        field_line(LayoutField::SectorSize, report.sector_size),
        field_line(LayoutField::SizeBytes, report.size_bytes),
    ];
    if let Some(guid) = &report.disk_guid {
        lines.push(field_line(LayoutField::DiskGuid, guid));
    }
    if let Some(last) = report.last_part {
        lines.push(field_line(LayoutField::LastPart, last));
    }
    for partition in &report.partitions {
        lines.push(partition_line(partition));
    }
    lines.join("\n")
}

fn field_line(field: LayoutField, value: impl std::fmt::Display) -> String {
    format!("{} {}", field.text_prefix(), value)
}

fn partition_line(partition: &LayoutPartition) -> String {
    let name = if partition.name.is_empty() {
        "-".to_owned()
    } else {
        partition.name.clone()
    };
    format!(
        "{}{}: LBA {}..{} ({} bytes) type {} name {} fs {}",
        LayoutField::Partitions.text_prefix(),
        partition.number,
        partition.first_lba,
        partition.last_lba,
        partition.size_bytes,
        partition.type_text,
        name,
        partition.content.as_str()
    )
}

/// 记录列表的一行；损坏与不可读记录保留路径并显式标记。
pub fn record_entry(entry: &RecordEntry) -> String {
    let id = entry.id.as_deref().unwrap_or("-");
    let bytes = entry
        .bytes
        .map(|bytes| bytes.to_string())
        .unwrap_or_else(|| "unknown".to_owned());
    format!(
        "{id} {} bytes={} state={} damaged={} {}",
        entry.path.display(),
        bytes,
        entry.state.as_str(),
        entry.damaged,
        entry.decoded
    )
}

/// `check` 的文本结论；工具未完成时明确“未认证”，不输出 clean/problems 结论。
pub fn check(result: &DiagnoseResult) -> String {
    match result {
        DiagnoseResult::Clean { message } => message.clone(),
        DiagnoseResult::Problems { message } => message.clone(),
        DiagnoseResult::Missing { message } => {
            format!(
                "unsupported: checker did not complete; {message}; the target was not certified"
            )
        }
        DiagnoseResult::Refused { message } => {
            format!("refused: {message}; no filesystem conclusion was reached")
        }
        DiagnoseResult::CheckUnavailable { message } => {
            format!("check_unavailable: {message}")
        }
    }
}

/// `records show` 的固定文本行。
pub fn show(report: &RecordSiteReport) -> String {
    let evidence = match &report.evidence {
        Some(path) => path.display().to_string(),
        None => "(none)".to_owned(),
    };
    let record = match &report.record {
        RecordVerdict::Unresolved { why } => format!("unresolved: {why}"),
        RecordVerdict::Absent => "absent".to_owned(),
        RecordVerdict::Present { bytes, decoded, .. } => {
            format!("present ({bytes} bytes; {decoded})")
        }
    };
    let occupancy = match &report.occupancy {
        Occupancy::Idle => "idle".to_owned(),
        Occupancy::Used { evidence } | Occupancy::UsedByDeviceMapper { evidence } => {
            format!("used: {evidence}")
        }
        Occupancy::MultiDeviceBtrfsMember { evidence } => {
            format!("multi-device btrfs member (cannot be written alone): {evidence}")
        }
        Occupancy::Unknown { why } => format!("undecidable: {why}"),
    };
    format!(
        "evidence: {evidence}\nrecord: {record}\nverdict: {}\noccupancy: {occupancy}",
        verdict(&report.record, &report.occupancy)
    )
}

/// `resize --dry-run` 的计算预览；不写字节。
pub fn resize(report: &ResizePreview) -> String {
    let action = match report.filesystem {
        Some(content) if report.grow => format!("grow filesystem ({content:?})"),
        Some(content) => format!("shrink filesystem ({content:?})"),
        None => "partition table only".to_owned(),
    };
    format!(
        "partition #{}: LBA {}..{} -> {}..{} (sector {}); {action}\n(dry run: no bytes were written)",
        report.partition,
        report.start_lba,
        report.old_end_lba,
        report.start_lba,
        report.new_end_lba,
        report.sector_size
    )
}

/// `add --dry-run` 的落位预览；不写字节。
pub fn add_preview(preview: &AddPreview) -> String {
    let bytes = preview.sectors().saturating_mul(preview.sector_size);
    format!(
        "partition #{}: LBA {}..{} ({} bytes)\n(dry run: no bytes were written)",
        preview.partition,
        preview.start_lba(),
        preview.end_lba(),
        bytes
    )
}

/// 成功摘要必须保留的验证边界；没有附加事实时为空。
///
/// 这不是 `verified=true`：无探针族的工具退出状态只能说明外部程序自报成功。
pub fn success_verification_note(
    plan: &ConfirmedPlan,
    program_name: impl Fn(diskedit_core::fs::Program) -> &'static str,
) -> Option<String> {
    let mut notes = Vec::new();
    for step in plan.steps() {
        let sized = match &step.kind {
            StepKind::GrowFilesystem { filesystem, .. }
            | StepKind::ShrinkFilesystem { filesystem, .. }
            | StepKind::GrowFilesystemOnline { filesystem, .. }
            | StepKind::ShrinkFilesystemOnline { filesystem, .. } => Some(*filesystem),
            StepKind::Inspect
            | StepKind::Check { .. }
            | StepKind::ListRecords
            | StepKind::VerifyRecord { .. }
            | StepKind::ScanRecords
            | StepKind::WriteTable { .. }
            | StepKind::SetProperty { .. }
            | StepKind::MakeFilesystem { .. }
            | StepKind::RebuildSwap { .. }
            | StepKind::LvmPvShrink { .. }
            | StepKind::LvmGrowChain { .. }
            | StepKind::CopyPartition { .. }
            | StepKind::MovePartition { .. }
            | StepKind::RefreshKernelView { .. }
            | StepKind::RecoverRecords { .. } => None,
        };
        if let Some(filesystem) = sized
            && !profile(ContentKind::Filesystem(filesystem))
                .size_readback
                .is_probe()
        {
            notes.push(format!(
                "{} size was not read back; success is based only on the tool exit status",
                filesystem.as_str()
            ));
        }
        if matches!(step.kind, StepKind::RebuildSwap { .. }) {
            let program = program_name(SWAP_REBUILD_STEP.program);
            notes.push(format!(
                "swap was rebuilt by {program}; its UUID/label identity was not read back afterwards"
            ));
        }
    }
    notes.sort();
    notes.dedup();
    if notes.is_empty() {
        None
    } else {
        Some(format!("verification boundary: {}", notes.join("; ")))
    }
}

/// 退出码 `5` 的人读指引：三要素（发生了什么、证据在哪、下一步）固定，
/// 末尾追加本次运行的具体原因，便于排障。
pub fn recovery(cause: &str) -> String {
    format!(
        "— the target may already have been changed; check with `diskedit layout` before retrying\n\
         evidence: `diskedit records show <target>` names any recovery file left for the target\n\
         next: `diskedit undo` restores the bytes recorded for this target when the record still \
         allows it; `diskedit release` releases the record and leaves those bytes in place\n\
         cause: {cause}"
    )
}

fn verdict(record: &RecordVerdict, occupancy: &Occupancy) -> &'static str {
    match (record, occupancy) {
        (RecordVerdict::Unresolved { .. }, _) => "nothing inspected",
        (_, Occupancy::MultiDeviceBtrfsMember { .. }) => {
            "this member cannot be written alone; read-only commands remain available"
        }
        (
            RecordVerdict::Present {
                resumable: true, ..
            },
            _,
        ) => {
            "record present and resumable; rerun the original command to continue from the last complete frame"
        }
        (RecordVerdict::Present { .. }, _) => "record present; run undo before writing",
        (_, Occupancy::Used { .. } | Occupancy::UsedByDeviceMapper { .. }) => {
            "target is in use; read-only commands remain available"
        }
        (_, Occupancy::Unknown { .. }) => {
            "occupancy cannot be decided; treat the target as occupied"
        }
        (RecordVerdict::Absent, Occupancy::Idle) => "no record and no usage; target is idle",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::decide::{ExecutionShape, Step};
    use diskedit_core::fs::FsKind;

    #[test]
    fn recovery_text_keeps_the_three_elements_and_adds_the_cause() {
        let text = recovery("the write barrier failed");
        assert!(
            text.contains("the target may already have been changed"),
            "{text}"
        );
        assert!(text.contains("evidence:"), "{text}");
        assert!(text.contains("next:"), "{text}");
        assert!(text.contains("cause: the write barrier failed"), "{text}");
    }

    #[test]
    fn successful_unprobed_filesystem_and_swap_keep_their_verification_boundary() {
        let unprobed = Step::new(
            StepKind::GrowFilesystem {
                partition: 1,
                filesystem: FsKind::F2fs,
                bytes: 4096,
            },
            Vec::new(),
        );
        let plan = ConfirmedPlan::for_test(ExecutionShape::Filesystem, vec![unprobed]);
        let note = success_verification_note(&plan, |_| "mkswap").expect("无探针族必须附说明");
        assert!(note.contains("f2fs size was not read back"), "{note}");
        assert!(note.contains("tool exit status"), "{note}");

        let swap = Step::new(
            StepKind::RebuildSwap {
                partition: 1,
                start_bytes: 0,
                bytes: 4096,
            },
            Vec::new(),
        );
        let plan = ConfirmedPlan::for_test(ExecutionShape::Filesystem, vec![swap]);
        let note = success_verification_note(&plan, |_| "mkswap").expect("swap 必须附说明");
        assert!(
            note.contains("UUID/label identity was not read back"),
            "{note}"
        );
    }

    #[test]
    fn a_resumable_record_points_at_rerunning_and_any_other_record_at_undo() {
        // `records show` 的下一步文案由判定层给出的 `resumable` 决定：可续跑才提示
        // 重跑原命令，其余（含终态帧 + 残尾、非搬移残尾）一律转人工。
        let resumable = RecordVerdict::Present {
            bytes: 128,
            decoded: "request digest".to_owned(),
            resumable: true,
        };
        let text = verdict(&resumable, &Occupancy::Idle);
        assert!(text.contains("rerun the original command"), "{text}");

        let manual = RecordVerdict::Present {
            bytes: 128,
            decoded: "request digest".to_owned(),
            resumable: false,
        };
        let text = verdict(&manual, &Occupancy::Idle);
        assert!(text.contains("run undo"), "{text}");
        assert!(!text.contains("rerun the original command"), "{text}");
    }
}
