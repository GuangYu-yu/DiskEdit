//! `records list` / `records verify` 出口的四态纪律：读不到不是没有。
//!
//! 判定层用构造好的现场直接调用生产入口：记录字节在场、确实缺席、读不到三种
//! 形态必须给出三个不同的结论——列出、未找到、拒绝并保留现场。

use diskedit::app::decide::plan::records;
use diskedit::app::decide::{Decision, Refusal, Report};
use diskedit::app::observe::records::RecordState;
use diskedit::app::observe::{RecordSnapshot, TargetFacts};
use diskedit::platform::TargetKind;
use diskedit_core::fingerprint::Fingerprint;

const TOKEN: &str = "00000000000000000000000000000000";

fn snapshot(bytes: Option<Vec<u8>>, unavailable: Option<&str>) -> RecordSnapshot {
    RecordSnapshot {
        target: TargetFacts {
            display: "disk.img".to_owned(),
            path: "disk.img".into(),
            bytes: 4 * 1024 * 1024,
            kind: TargetKind::File,
            sector_size: 512,
            identity: Some(Fingerprint::strong([0x42; 32])),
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
        Some(&snapshot(Some(b"bytes".to_vec()), None)),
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
        Some(&snapshot(
            None,
            Some("cannot read state/images/x/record: permission denied"),
        )),
        Some("state".into()),
    );
    let Decision::Refuse(Refusal::RecordUnreadable { path }) = decision else {
        panic!("读不到的记录必须按不可读拒绝，实际：{decision:?}");
    };
    assert_eq!(path, "state/images/x/record");
}

#[test]
fn list_reports_an_absent_record_as_empty() {
    let report = listed(records::list(
        Some(&snapshot(None, None)),
        Some("state".into()),
    ));
    let Report::Records(report) = report else {
        panic!("列出命令必须给出记录报告：{report:?}");
    };
    assert!(report.records.is_empty(), "缺席就是空列表");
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
    let Decision::Refuse(Refusal::RecordUnreadable { path }) = decision else {
        panic!("读不到的记录不得按未找到拒绝，实际：{decision:?}");
    };
    assert_eq!(path, "state/images/x/record");
}

#[test]
fn verify_reports_an_absent_record_as_not_found() {
    let decision = records::verify(&snapshot(None, None), TOKEN);
    let Decision::Refuse(Refusal::RecordNotFound { token }) = decision else {
        panic!("确实缺席的记录按未找到拒绝，实际：{decision:?}");
    };
    assert_eq!(token, TOKEN);
}
