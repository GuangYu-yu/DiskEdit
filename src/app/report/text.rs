//! 现场结论的文本渲染。

use super::LayoutField;
use crate::app::decide::report_value::{
    AddPreview, LayoutPartition, LayoutReport, RecordSiteReport, RecordVerdict, ResizePreview,
};
use crate::app::decide::{ConfirmedPlan, StepKind};
use crate::app::execute::RecoveryResult;
use crate::app::execute::diagnose::DiagnoseResult;
use crate::platform::Occupancy;
use diskedit_core::fs::{ContentKind, profile};
use diskedit_core::text::escape_single_line;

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
            "{} {}",
            LayoutField::CoexistingIssues.text_prefix(),
            escape_single_line(&issue.to_string())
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
        escape_single_line(&partition.name)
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

/// `records show` 的固定文本行；外部文本与路径转义为单行，避免伪造固定行。
pub fn show(report: &RecordSiteReport) -> String {
    let evidence = match &report.evidence {
        Some(path) => escape_single_line(&path.to_string_lossy()),
        None => "(none)".to_owned(),
    };
    let record = match &report.record {
        RecordVerdict::Unresolved { why } => {
            format!("unresolved: {}", escape_single_line(why))
        }
        RecordVerdict::Absent => "absent".to_owned(),
        RecordVerdict::Present { bytes, decoded, .. } => {
            format!("present ({bytes} bytes; {})", escape_single_line(decoded))
        }
    };
    let occupancy = match &report.occupancy {
        Occupancy::Idle => "idle".to_owned(),
        Occupancy::Used { evidence }
        | Occupancy::Mounted { evidence }
        | Occupancy::UsedByDeviceMapper { evidence } => {
            format!("used: {}", escape_single_line(evidence))
        }
        Occupancy::MultiDeviceBtrfsMember { evidence } => format!(
            "multi-device btrfs member (cannot be written alone): {}",
            escape_single_line(evidence)
        ),
        Occupancy::Unknown { why } => format!("undecidable: {}", escape_single_line(why)),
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

    #[test]
    fn layout_escapes_partition_names_and_coexisting_issues_on_render_only() {
        use crate::app::decide::report_value::LayoutLabel;
        use crate::app::observe::table::CoexistingTableIssue;

        let raw_name = "ok\nlabel: mbr\n\x1b[2J\x1b]52;c;SGVsbG8=\x07\u{9b}31m\u{9d}0;title\u{9c}\u{202e}gnp\u{2028}tail"
            .to_owned();
        let raw_why = "crc\nlabel: forged\r\u{1b}]0;x\u{7}\u{9b}2J\u{2028}end".to_owned();
        let report = LayoutReport {
            label: LayoutLabel::Gpt,
            damaged: false,
            sector_size: 512,
            size_bytes: 1_048_576,
            disk_guid: Some("01234567-89ab-cdef-0123-456789abcdef".to_owned()),
            last_part: Some(2),
            partitions: vec![
                LayoutPartition {
                    number: 1,
                    first_lba: 2048,
                    last_lba: 4095,
                    size_bytes: 1_048_576,
                    type_text: "linux".to_owned(),
                    content: ContentKind::Unknown,
                    name: raw_name.clone(),
                },
                LayoutPartition {
                    number: 2,
                    first_lba: 4096,
                    last_lba: 8191,
                    size_bytes: 2_097_152,
                    type_text: "linux".to_owned(),
                    content: ContentKind::Unknown,
                    name: "系统盘 root (1)".to_owned(),
                },
            ],
            coexisting_issues: vec![CoexistingTableIssue::DamagedGpt {
                sector_size: 512,
                why: raw_why.clone(),
            }],
        };

        let rendered = layout(&report);
        assert!(
            rendered.contains(
                "name ok\\nlabel: mbr\\n\\u{1b}[2J\\u{1b}]52;c;SGVsbG8=\\u{7}\\u{9b}31m\\u{9d}0;title\\u{9c}\\u{202e}gnp\\u{2028}tail fs "
            ),
            "{rendered}"
        );
        assert!(rendered.contains("name 系统盘 root (1) fs "), "{rendered}");
        assert!(
            rendered.contains(
                "coexisting_issues: damaged_gpt (sector_size=512): crc\\nlabel: forged\\r\\u{1b}]0;x\\u{7}\\u{9b}2J\\u{2028}end"
            ),
            "{rendered}"
        );

        let lines: Vec<&str> = rendered.lines().collect();
        assert_eq!(
            lines
                .iter()
                .filter(|line| line.starts_with("label:"))
                .count(),
            1,
            "label: 行必须唯一：{rendered}"
        );
        assert_eq!(lines[0], "label: gpt");
        assert_eq!(
            lines
                .iter()
                .filter(|line| line.starts_with("partition "))
                .count(),
            2,
            "分区行数必须等于分区数：{rendered}"
        );
        assert_eq!(
            lines
                .iter()
                .filter(|line| line.starts_with("coexisting_issues:"))
                .count(),
            1,
            "并存问题不得撑出额外行：{rendered}"
        );
        for line in &lines {
            assert!(
                !line.chars().any(char::is_control),
                "行内不得含控制字符：{line:?}"
            );
            assert!(
                !line.chars().any(
                    |ch| matches!(ch as u32, 0x200e..=0x200f | 0x2028..=0x202e | 0x2066..=0x2069)
                ),
                "行内不得含行分隔或方向控制字符：{line:?}"
            );
        }

        let json_text = crate::app::report::json::layout(&report);
        let value: serde_json::Value =
            serde_json::from_str(&json_text).expect("layout JSON 可解析");
        assert_eq!(value["partitions"][0]["name"], raw_name);
        assert_eq!(value["partitions"][1]["name"], "系统盘 root (1)");
        assert_eq!(value["coexisting_issues"][0]["detail"], raw_why);
    }

    #[test]
    fn show_escapes_evidence_verdicts_and_all_occupancy_variants() {
        const RAW_FIELD: &str = "why\nverdict: forged\r\x1b[2J\u{9b}\u{202e}\u{2028}";
        const ESCAPED_FIELD: &str = "why\\nverdict: forged\\r\\u{1b}[2J\\u{9b}\\u{202e}\\u{2028}";

        let expected_evidence_line =
            "evidence: /tmp/rec\\nord\\u{1b}[2J\\u{9b}31m\\u{9d}0;t\\u{202e}dir\\u{2028}x";
        let hostile_path =
            std::path::PathBuf::from("/tmp/rec\nord\x1b[2J\u{9b}31m\u{9d}0;t\u{202e}dir\u{2028}x");
        let cases = [
            (
                RecordVerdict::Unresolved {
                    why: RAW_FIELD.to_owned(),
                },
                Occupancy::Idle,
                format!("record: unresolved: {ESCAPED_FIELD}"),
                "occupancy: idle".to_owned(),
            ),
            (
                RecordVerdict::Unresolved {
                    why: RAW_FIELD.to_owned(),
                },
                Occupancy::Used {
                    evidence: RAW_FIELD.to_owned(),
                },
                format!("record: unresolved: {ESCAPED_FIELD}"),
                format!("occupancy: used: {ESCAPED_FIELD}"),
            ),
            (
                RecordVerdict::Absent,
                Occupancy::Mounted {
                    evidence: RAW_FIELD.to_owned(),
                },
                "record: absent".to_owned(),
                format!("occupancy: used: {ESCAPED_FIELD}"),
            ),
            (
                RecordVerdict::Absent,
                Occupancy::UsedByDeviceMapper {
                    evidence: RAW_FIELD.to_owned(),
                },
                "record: absent".to_owned(),
                format!("occupancy: used: {ESCAPED_FIELD}"),
            ),
            (
                RecordVerdict::Present {
                    bytes: 128,
                    decoded: RAW_FIELD.to_owned(),
                    cursor_resumable: false,
                },
                Occupancy::MultiDeviceBtrfsMember {
                    evidence: RAW_FIELD.to_owned(),
                },
                format!("record: present (128 bytes; {ESCAPED_FIELD})"),
                format!(
                    "occupancy: multi-device btrfs member (cannot be written alone): {ESCAPED_FIELD}"
                ),
            ),
            (
                RecordVerdict::Present {
                    bytes: 128,
                    decoded: RAW_FIELD.to_owned(),
                    cursor_resumable: true,
                },
                Occupancy::Unknown {
                    why: RAW_FIELD.to_owned(),
                },
                format!("record: present (128 bytes; {ESCAPED_FIELD})"),
                format!("occupancy: undecidable: {ESCAPED_FIELD}"),
            ),
        ];

        for (record, occupancy, expected_record, expected_occupancy) in &cases {
            let report = RecordSiteReport {
                evidence: Some(hostile_path.clone()),
                record: record.clone(),
                occupancy: occupancy.clone(),
            };
            let rendered = show(&report);
            let lines: Vec<&str> = rendered.lines().collect();
            assert_eq!(lines.len(), 4, "show 必须恰好四行：{rendered:?}");
            for (index, prefix) in ["evidence:", "record:", "verdict:", "occupancy:"]
                .iter()
                .enumerate()
            {
                assert!(
                    lines[index].starts_with(prefix),
                    "第 {} 行应以 {prefix} 起首：{rendered:?}",
                    index + 1
                );
                assert_eq!(
                    lines.iter().filter(|line| line.starts_with(prefix)).count(),
                    1,
                    "前缀行 {prefix} 必须恰好一次：{rendered:?}"
                );
            }
            assert_eq!(lines[0], expected_evidence_line);
            assert_eq!(lines[1], expected_record);
            assert_eq!(lines[3], expected_occupancy);
            for line in &lines {
                assert!(
                    !line.chars().any(char::is_control),
                    "行内不得含控制字符：{line:?}"
                );
                assert!(
                    !line
                        .chars()
                        .any(|ch| matches!(ch as u32, 0x200e..=0x200f | 0x2028..=0x202e | 0x2066..=0x2069)),
                    "行内不得含行分隔或方向控制字符：{line:?}"
                );
            }
        }

        let without_evidence = RecordSiteReport {
            evidence: None,
            record: RecordVerdict::Absent,
            occupancy: Occupancy::Idle,
        };
        let rendered = show(&without_evidence);
        assert_eq!(
            rendered.lines().next(),
            Some("evidence: (none)"),
            "{rendered}"
        );
    }
}
