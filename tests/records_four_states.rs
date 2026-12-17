//! `records list` / `records verify` 出口的四态纪律：读不到不是没有。
//!
//! 判定层用构造好的现场直接调用生产入口：记录字节在场、确实缺席、读不到三种
//! 形态必须给出三个不同的结论——列出、未找到、拒绝并保留现场。

use std::path::Path;

use diskedit::app::decide::plan::records::{self, ScannedRecord};
use diskedit::app::decide::{Decision, Refusal, Report};
use diskedit::app::observe::records::RecordState;
use diskedit::app::observe::{RecordSnapshot, TargetFacts};
use diskedit::platform::TargetKind;
use diskedit_core::fingerprint::Fingerprint;
use diskedit_core::record::{RecordBody, encode, length_generation};

const TOKEN: &str = "00000000000000000000000000000000";
const TARGET: Fingerprint = Fingerprint::strong([0x42; 32]);

fn snapshot(bytes: Option<Vec<u8>>, unavailable: Option<&str>) -> RecordSnapshot {
    RecordSnapshot {
        target: TargetFacts {
            display: "disk.img".to_owned(),
            path: "disk.img".into(),
            bytes: 4 * 1024 * 1024,
            kind: TargetKind::File,
            geometry: diskedit::app::observe::GeometryContext::fixed(
                512,
                diskedit::app::observe::SectorSource::ImageDefault,
            )
            .expect("测试扇区应合法"),
            identity: Some(TARGET),
            is_partition_node: None,
        },
        record: RecordState {
            directory: Some("state/images/x".into()),
            directory_exists: true,
            file: Some("state/images/x/record".into()),
            bytes,
            unavailable: unavailable.map(str::to_owned),
        },
    }
}

fn listed(decision: Decision) -> Report {
    let Decision::Report { report, .. } = decision else {
        panic!("必须给出报告，实际：{decision:?}");
    };
    report
}

#[test]
fn list_reports_a_present_record() {
    let report = listed(records::list(
        &snapshot(Some(b"bytes".to_vec()), None),
        Some("state".into()),
    ));
    let Report::Records(report) = report else {
        panic!("列出命令必须给出记录报告：{report:?}");
    };
    assert_eq!(report.records.len(), 1, "在场的记录必须入列");
}

#[test]
fn list_does_not_turn_an_unreadable_record_into_an_empty_list() {
    let decision = records::list(
        &snapshot(
            None,
            Some("cannot read state/images/x/record: permission denied"),
        ),
        Some("state".into()),
    );
    let Decision::Refuse(Refusal::RecordUnreadable { path, .. }) = decision else {
        panic!("读不到的记录必须按不可读拒绝，实际：{decision:?}");
    };
    assert_eq!(path, "state/images/x/record");
}

#[test]
fn list_reports_an_absent_record_as_empty_and_complete() {
    let report = listed(records::list(&snapshot(None, None), Some("state".into())));
    let Report::Records(report) = report else {
        panic!("列出命令必须给出记录报告：{report:?}");
    };
    assert!(report.records.is_empty(), "缺席就是空列表");
    assert!(report.complete);
}

#[test]
fn list_with_an_unresolved_record_file_is_not_complete() {
    let mut snapshot = snapshot(None, None);
    snapshot.record.file = None;
    let report = listed(records::list(&snapshot, Some("state".into())));
    let Report::Records(report) = report else {
        panic!("记录目录可推出文件路径时仍走报告：{report:?}");
    };
    assert!(!report.complete, "没有实际读取记录文件就不能确认缺席");
}

#[test]
fn an_unreadable_root_scan_entry_remains_incomplete() {
    let decision = records::scan_with(
        Path::new("state"),
        &[ScannedRecord::Unreadable {
            path: "state/images/x/record".into(),
            why: "permission denied".to_owned(),
        }],
        true,
    );
    let report = listed(decision);
    let Report::Records(report) = report else {
        panic!("部分扫描仍先给出报告：{report:?}");
    };
    assert!(!report.complete);
    assert_eq!(report.records.len(), 1, "失败条目不能从列表消失");
}

#[test]
fn an_incomplete_directory_walk_keeps_discovered_rows_and_marks_the_report() {
    let decision = records::scan_with(
        Path::new("state"),
        &[ScannedRecord::Contents {
            path: "state/images/aa/record".into(),
            bytes: b"record".to_vec(),
        }],
        false,
    );
    let report = listed(decision);
    let Report::Records(report) = report else {
        panic!("目录遍历不完整仍需输出已得到的报告：{report:?}");
    };
    assert!(!report.complete);
    assert_eq!(report.records.len(), 1);
    assert!(
        report.error.is_none(),
        "纯判定函数不替未知遍历故障编造条目错误；CLI 在有遍历错误文本时另行保留它"
    );
    assert_eq!(report.scanned, Some(Path::new("state").to_path_buf()));
}

#[test]
fn list_keeps_an_empty_record_file_as_damage_instead_of_absent() {
    let report = listed(records::list(
        &snapshot(Some(Vec::new()), None),
        Some("state".into()),
    ));
    let Report::Records(report) = report else {
        panic!("空文件应形成记录报告：{report:?}");
    };
    assert_eq!(report.records.len(), 1, "空记录文件不是没有记录");
    assert_eq!(
        report.records[0].state,
        diskedit::app::decide::report_value::RecordEntryState::Damaged
    );
}

#[test]
fn verify_does_not_turn_an_unreadable_record_into_not_found() {
    let decision = records::verify(
        &snapshot(
            None,
            Some("cannot read state/images/x/record: permission denied"),
        ),
        TOKEN,
    );
    let Decision::Refuse(Refusal::RecordUnreadable { path, .. }) = decision else {
        panic!("读不到的记录不得按未找到拒绝，实际：{decision:?}");
    };
    assert_eq!(path, "state/images/x/record");
}

#[test]
fn verify_without_directory_or_identity_is_structurally_unavailable_not_a_panic() {
    let mut snapshot = snapshot(None, Some("the target exposes no stable identity"));
    snapshot.record.directory = None;
    snapshot.record.file = None;
    let decision = records::verify(&snapshot, TOKEN);
    let Decision::Refuse(Refusal::RecordUnavailable { why }) = decision else {
        panic!("无目录的不可用记录必须结构化拒绝，实际：{decision:?}");
    };
    assert!(why.contains("stable identity"), "{why}");
}

#[test]
fn verify_reports_an_absent_record_as_not_found() {
    let decision = records::verify(&snapshot(None, None), TOKEN);
    let Decision::Refuse(Refusal::RecordNotFound { token }) = decision else {
        panic!("确实缺席的记录按未找到拒绝，实际：{decision:?}");
    };
    assert_eq!(token, TOKEN);
}

fn valid_record(target: Fingerprint) -> Vec<u8> {
    let body = RecordBody {
        target,
        length_generation: length_generation(4 * 1024 * 1024),
        plan_digest: [0x11; 32],
    };
    encode(&body, &[]).expect("记录可编码")
}

#[test]
fn verify_accepts_a_valid_record_with_the_requested_id() {
    let bytes = valid_record(TARGET);
    let id = records::record_id(&bytes);
    let decision = records::verify(&snapshot(Some(bytes), None), &id);
    let Report::Records(report) = listed(decision) else {
        panic!("有效且属于当前目标的记录必须给出报告");
    };
    assert_eq!(report.records.len(), 1);
    assert_eq!(
        report.records[0].state,
        diskedit::app::decide::report_value::RecordEntryState::Valid
    );
}

#[test]
fn verify_checks_the_id_before_decoding_or_ownership() {
    let bytes = valid_record(Fingerprint::strong([0x99; 32]));
    let decision = records::verify(&snapshot(Some(bytes), None), TOKEN);
    assert!(
        matches!(decision, Decision::Refuse(Refusal::RecordNotFound { .. })),
        "错误 ID 按未找到拒绝，实际：{decision:?}"
    );
}

#[test]
fn verify_refuses_a_27_byte_damaged_record_after_matching_id() {
    let mut bytes = vec![0x5a; 27];
    bytes[..4].copy_from_slice(b"DREC");
    let id = records::record_id(&bytes);
    let decision = records::verify(&snapshot(Some(bytes), None), &id);
    assert!(
        matches!(decision, Decision::Refuse(Refusal::RecordDamaged { .. })),
        "结构损坏不得输出 valid 报告，实际：{decision:?}"
    );
}

#[test]
fn verify_refuses_a_valid_record_owned_by_another_target() {
    let bytes = valid_record(Fingerprint::strong([0x99; 32]));
    let id = records::record_id(&bytes);
    let decision = records::verify(&snapshot(Some(bytes), None), &id);
    assert!(
        matches!(decision, Decision::Refuse(Refusal::RecordForeign { .. })),
        "外来有效记录必须拒绝，实际：{decision:?}"
    );
}

#[test]
fn constructed_record_snapshots_still_defend_ownership_without_a_comparable_identity() {
    // 这是公开判定 API 对人工构造快照的防御分支。真实采集在 identity=None 时不会
    // 填入记录字节；那条生产入口由 observe::snapshot 的 capture 级测试单独覆盖。
    let bytes = valid_record(TARGET);
    let id = records::record_id(&bytes);
    let mut snapshot = snapshot(Some(bytes), None);
    snapshot.target.identity = Some(Fingerprint::unusable(TARGET.bytes()));
    let decision = records::verify(&snapshot, &id);
    assert!(
        matches!(
            decision,
            Decision::Refuse(Refusal::IdentityUnprovable { .. })
        ),
        "不可比身份只能说明归属无法证明，不能断言为外来记录，实际：{decision:?}"
    );

    snapshot.target.identity = None;
    let decision = records::verify(&snapshot, &id);
    assert!(
        matches!(
            decision,
            Decision::Refuse(Refusal::IdentityUnprovable { .. })
        ),
        "缺少目标身份时不能把无法认证说成外来记录，实际：{decision:?}"
    );
}
