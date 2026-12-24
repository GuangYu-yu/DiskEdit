//! 现场结论的文本渲染。

use super::LayoutField;
use crate::app::decide::report_value::{
    AddPreview, LayoutPartition, LayoutReport, RecordEntry, RecordSiteReport, RecordVerdict,
    ResizePreview,
};
use crate::app::decide::{ConfirmedPlan, StepKind};
use crate::app::execute::RecoveryResult;
use crate::app::execute::diagnose::DiagnoseResult;
use crate::platform::Occupancy;
use diskedit_core::fs::{ContentKind, profile};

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
    for issue in &report.coexisting_issues {
        lines.push(format!(
            "{} {issue}",
            LayoutField::CoexistingIssues.text_prefix()
        ));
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
        Occupancy::Used { evidence }
        | Occupancy::Mounted { evidence }
        | Occupancy::UsedByDeviceMapper { evidence } => {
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
pub fn success_verification_note(plan: &ConfirmedPlan) -> Option<String> {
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
                "{} size was not read back; the tool reported success, but the result was not \
                 independently verified (based only on the tool exit status)",
                filesystem.as_str()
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

/// 恢复动作结果的固定文本；每个 [`RecoveryResult`] 都有独立句子，成功与失败
/// 都不借用别的动作的说法。
pub fn recovery_result(result: RecoveryResult, reason: Option<&str>) -> String {
    match result {
        RecoveryResult::RolledBack => {
            "rolled back the recorded write and removed the recovery record".to_owned()
        }
        RecoveryResult::Replayed => {
            "replayed the recorded table write forward and removed the recovery record".to_owned()
        }
        RecoveryResult::Released { discard_replay } => {
            if discard_replay {
                "released the recovery record and archived it without touching the target; \
                 --discard-replay waived the refusal for replayable or unknown ranges or a \
                 recorded relocation cursor; the current write is preserved and the archive \
                 is not a hidden deletion"
                    .to_owned()
            } else {
                "released the recovery record and archived it without touching the target; the \
                 current write is preserved and the archive is not a hidden deletion"
                    .to_owned()
            }
        }
        RecoveryResult::AlreadyCommitted => {
            "the recorded operation had already committed — the recovery record was removed"
                .to_owned()
        }
        RecoveryResult::Absent => match reason {
            Some(why) if why.starts_with("not executed") => why.to_owned(),
            Some(why) => format!("not executed: {why}"),
            None => "not executed: no recovery record was present under the lock".to_owned(),
        },
        RecoveryResult::Changed => format!(
            "not executed: the recovery record changed after confirmation; re-verify its state \
             before retrying — {}",
            reason.unwrap_or("the record no longer matches the confirmed binding")
        ),
        RecoveryResult::NeedsRecovery => reason
            .map(|why| format!("recovery did not complete: {why}"))
            .unwrap_or_else(|| {
                "recovery did not complete; inspect the target and record".to_owned()
            }),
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
            _,
            Occupancy::Used { .. }
            | Occupancy::Mounted { .. }
            | Occupancy::UsedByDeviceMapper { .. },
        ) => "target is in use; read-only commands remain available",
        (_, Occupancy::Unknown { .. }) => {
            "occupancy cannot be decided; treat the target as occupied"
        }
        (
            RecordVerdict::Present {
                cursor_resumable: true,
                ..
            },
            Occupancy::Idle,
        ) => {
            "record present; rerun the original command to finish the move before writing anything else"
        }
        (RecordVerdict::Present { .. }, _) => "record present; run undo before writing",
        (RecordVerdict::Absent, Occupancy::Idle) => "no record and no usage; target is idle",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::decide::{ExecutionShape, Step};
    use diskedit_core::fs::FsKind;

    #[test]
    fn recovery_result_texts_name_the_action_without_borrowing_another() {
        let replayed = recovery_result(RecoveryResult::Replayed, None);
        assert!(replayed.contains("replayed"), "{replayed}");
        assert!(replayed.contains("forward"), "{replayed}");
        assert!(!replayed.contains("rolled back"), "{replayed}");

        let released = recovery_result(
            RecoveryResult::Released {
                discard_replay: false,
            },
            None,
        );
        assert!(released.contains("released"), "{released}");
        assert!(released.contains("archived"), "{released}");
        assert!(released.contains("not a hidden deletion"), "{released}");
        assert!(!released.contains("discard-replay"), "{released}");

        let waived = recovery_result(
            RecoveryResult::Released {
                discard_replay: true,
            },
            None,
        );
        assert!(waived.contains("--discard-replay"), "{waived}");
        assert!(waived.contains("waived"), "{waived}");
        assert!(waived.contains("replayable or unknown ranges"), "{waived}");
        assert!(waived.contains("recorded relocation cursor"), "{waived}");

        let absent = recovery_result(RecoveryResult::Absent, Some("not executed: gone"));
        assert!(absent.contains("not executed"), "{absent}");
        assert!(!absent.contains("rolled back"), "{absent}");
        assert!(!absent.contains("replayed"), "{absent}");
    }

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
        let note = success_verification_note(&plan).expect("无探针族必须附说明");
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
        assert!(
            success_verification_note(&plan).is_none(),
            "swap 重建由写后读回核验身份，不得附未核验说明"
        );
    }

    #[test]
    fn a_present_record_points_at_undo_and_occupancy_takes_priority() {
        let present = RecordVerdict::Present {
            bytes: 128,
            decoded: "request digest".to_owned(),
            cursor_resumable: false,
        };
        let text = verdict(&present, &Occupancy::Idle);
        assert!(text.contains("run undo"), "{text}");

        let mounted = Occupancy::Mounted {
            evidence: "mounted at /mnt".to_owned(),
        };
        let busy = verdict(&present, &mounted);
        assert!(busy.contains("target is in use"), "{busy}");
        assert!(!busy.contains("run undo"), "{busy}");
        let unknown = Occupancy::Unknown {
            why: "holders unreadable".to_owned(),
        };
        let blocked = verdict(&present, &unknown);
        assert!(blocked.contains("cannot be decided"), "{blocked}");
        assert!(!blocked.contains("run undo"), "{blocked}");
    }

    #[test]
    fn a_cursor_resumable_record_points_at_rerunning_the_move_when_idle() {
        let cursor = RecordVerdict::Present {
            bytes: 128,
            decoded: "request digest".to_owned(),
            cursor_resumable: true,
        };
        let idle = verdict(&cursor, &Occupancy::Idle);
        assert!(idle.contains("rerun the original command"), "{idle}");
        assert!(!idle.contains("run undo"), "{idle}");

        let unknown = verdict(
            &cursor,
            &Occupancy::Unknown {
                why: "holders unreadable".to_owned(),
            },
        );
        assert!(unknown.contains("cannot be decided"), "{unknown}");
        let mounted = verdict(
            &cursor,
            &Occupancy::Mounted {
                evidence: "mounted at /mnt".to_owned(),
            },
        );
        assert!(mounted.contains("target is in use"), "{mounted}");
    }
}
