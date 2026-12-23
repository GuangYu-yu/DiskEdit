//! 报告字段的单一来源：JSON 键与 TEXT 行名都必须覆盖 `LayoutField`。

use std::collections::BTreeSet;

use diskedit::app::decide::report_value::{LayoutLabel, LayoutPartition, LayoutReport};
use diskedit::app::decide::{
    GeometryExpectation, OccupancyScope, OccupancySnapshot, Plan, Step, StepKind, WriteContext,
    confirm,
};
use diskedit::app::report::{LayoutField, json, text};
use diskedit::platform::Occupancy;
use diskedit_core::evidence::{Observation, Source};
use diskedit_core::fingerprint::Fingerprint;
use diskedit_core::fs::{ContentKind, FsKind};
use diskedit_core::region::Region;
use diskedit_core::table::TableSnapshot;

fn sample() -> LayoutReport {
    LayoutReport {
        label: LayoutLabel::Gpt,
        damaged: false,
        sector_size: 512,
        size_bytes: 1_048_576,
        disk_guid: Some("01234567-89ab-cdef-0123-456789abcdef".to_owned()),
        last_part: Some(1),
        partitions: vec![LayoutPartition {
            number: 1,
            first_lba: 2048,
            last_lba: 4095,
            size_bytes: 1_048_576,
            type_text: "linux".to_owned(),
            content: ContentKind::Unknown,
            name: "root".to_owned(),
        }],
        coexisting_issues: vec![
            diskedit::app::observe::table::CoexistingTableIssue::DamagedGpt {
                sector_size: 512,
                why: "coexisting GPT header CRC mismatch".to_owned(),
            },
        ],
    }
}

#[test]
fn layout_omits_coexisting_issues_when_none_exist() {
    let mut report = sample();
    report.coexisting_issues = Vec::new();
    let document: serde_json::Value =
        serde_json::from_str(&json::layout(&report)).expect("layout JSON 可解析");
    assert!(document.get("coexisting_issues").is_none(), "{document}");
    assert!(
        !text::layout(&report).contains("coexisting_issues:"),
        "无并存问题时文本也不输出该字段：{}",
        text::layout(&report)
    );
}

#[test]
fn layout_renders_coexisting_issues_in_json_and_text() {
    use diskedit::app::observe::table::CoexistingTableIssue;

    let mut report = sample();
    report.label = LayoutLabel::Mbr;
    report.coexisting_issues = vec![
        CoexistingTableIssue::DamagedGpt {
            sector_size: 512,
            why: "GPT: header CRC mismatch".to_owned(),
        },
        CoexistingTableIssue::UnreadableGpt {
            sector_size: 512,
            why: "injected sector read failure".to_owned(),
        },
    ];
    let document: serde_json::Value =
        serde_json::from_str(&json::layout(&report)).expect("layout JSON 可解析");
    assert_eq!(
        document["coexisting_issues"].as_array().map(Vec::len),
        Some(2)
    );
    assert_eq!(document["coexisting_issues"][0]["kind"], "damaged_gpt");
    assert_eq!(document["coexisting_issues"][0]["sector_size"], 512);
    assert_eq!(
        document["coexisting_issues"][1]["detail"],
        "injected sector read failure"
    );
    let rendered = text::layout(&report);
    assert!(
        rendered.matches("coexisting_issues:").count() == 2,
        "{rendered}"
    );
    assert!(
        rendered.contains("damaged_gpt (sector_size=512)"),
        "{rendered}"
    );
    assert!(
        rendered.contains("unreadable_gpt (sector_size=512)"),
        "{rendered}"
    );
}

#[test]
fn layout_json_and_text_cover_every_defined_field() {
    let report = sample();

    let document: serde_json::Value =
        serde_json::from_str(&json::layout(&report)).expect("layout JSON 可解析");
    let keys: BTreeSet<&str> = document
        .as_object()
        .expect("layout JSON 是对象")
        .keys()
        .map(String::as_str)
        .collect();
    let defined: BTreeSet<&str> = LayoutField::ALL.iter().map(|field| field.name()).collect();
    assert_eq!(keys, defined, "JSON 字段与定义点不一致");

    let rendered = text::layout(&report);
    for field in LayoutField::ALL {
        assert!(
            rendered.contains(field.text_prefix()),
            "TEXT 缺少字段 {}: {rendered}",
            field.name()
        );
    }
}

#[test]
fn recovery_result_text_and_exit_code_cover_every_state() {
    use diskedit::app::execute::RecoveryResult;
    use diskedit::app::report::exit::{PARTIAL, REFUSED, SUCCESS, exit_of_recovery};
    use diskedit::app::report::text::recovery_result;

    let cases = [
        (RecoveryResult::RolledBack, SUCCESS, "rolled back"),
        (RecoveryResult::Replayed, SUCCESS, "replayed"),
        (
            RecoveryResult::Released {
                discard_replay: false,
            },
            SUCCESS,
            "archived",
        ),
        (
            RecoveryResult::Released {
                discard_replay: true,
            },
            SUCCESS,
            "waived",
        ),
        (
            RecoveryResult::AlreadyCommitted,
            SUCCESS,
            "already committed",
        ),
        (RecoveryResult::Absent, REFUSED, "not executed"),
        (RecoveryResult::Changed, REFUSED, "re-verify"),
        (RecoveryResult::NeedsRecovery, PARTIAL, "did not complete"),
    ];
    for (result, code, needle) in cases {
        assert_eq!(exit_of_recovery(result), code, "{result:?}");
        let text = recovery_result(result, Some("cause"));
        assert!(text.contains(needle), "{result:?}: {text}");
    }
    let replay = recovery_result(RecoveryResult::Replayed, None);
    assert!(!replay.contains("rolled back"), "{replay}");
}

#[test]
fn an_unprobed_filesystem_grow_reports_tool_success_without_independent_verification() {
    let identity = Fingerprint::strong([0x31; 32]);
    let region = Region::sized(0, 4096).expect("区间");
    let step = Step::new(
        StepKind::GrowFilesystem {
            partition: 1,
            filesystem: FsKind::F2fs,
            bytes: 4096,
        },
        vec![region],
    );
    let snapshot = TableSnapshot::from_digest([0; 32], vec![region]);
    let context = WriteContext::new(
        snapshot,
        OccupancySnapshot {
            scope: OccupancyScope::Target,
            occupancy: Occupancy::Idle,
            partition: None,
            extra_partitions: Vec::new(),
        },
        GeometryExpectation::NotApplicable(512),
    );
    let plan = Plan::write(vec![step], identity.try_strong().expect("强身份"), context)
        .expect("计划可构造");
    let current = Observation::known(identity, Source::new("test"));
    let plan = confirm(plan, true, &current).expect("计划可确认");

    let note = text::success_verification_note(&plan).expect("必须附验证边界");
    assert!(
        note.contains("tool reported success"),
        "必须明说只是工具自报成功：{note}"
    );
    assert!(
        note.contains("not independently verified"),
        "必须与已核验完成分开：{note}"
    );
}
