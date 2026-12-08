//! `new` 的记录续跑判定：同一请求可继续未收尾记录，异请求必须先处理记录。
//!
//! 判定是纯计算，这里直接构造现场；表占用非空，用来区分“续跑放行”与“普通路径
//! 被占用闸拒绝”。

use std::path::PathBuf;

use diskedit::app::decide::Decision;
use diskedit::app::decide::command::new::decide;
use diskedit::app::decide::plan::digest::request_digest;
use diskedit::app::observe::records::RecordState;
use diskedit::app::observe::table::{GptView, TableView};
use diskedit::app::observe::{
    CapturedRegion, Command, NewSnapshot, PriorRecord, PriorState, Request, TableFormat,
    TargetFacts,
};
use diskedit::platform::{Occupancy, TargetKind};
use diskedit_core::fingerprint::Fingerprint;
use diskedit_core::region::Region;
use diskedit_core::table::Guid;

const TOTAL: u64 = 4 * 1024 * 1024;
fn identity() -> Fingerprint {
    Fingerprint::strong([0x42; 32])
}

fn request() -> Request {
    Request::new(
        diskedit::app::observe::TargetSpec::new(PathBuf::from("memory"), None),
        Command::New {
            table: TableFormat::Gpt,
            overwrite: false,
        },
    )
}

fn snapshot(prior: PriorState) -> NewSnapshot {
    NewSnapshot {
        target: TargetFacts {
            display: "memory".to_owned(),
            path: PathBuf::from("memory"),
            bytes: TOTAL,
            kind: TargetKind::File,
            sector_size: 512,
            identity: Some(identity()),
        },
        occupancy: Occupancy::Idle,
        record: RecordState {
            directory: None,
            directory_exists: false,
            file: None,
            bytes: None,
            unavailable: None,
        },
        prior,
        // 非空表让普通路径必然撞上占用闸，只有 resume 才可能放行。
        table: TableView::Gpt(GptView {
            sector_size: 512,
            disk_guid: "00000000-0000-0000-0000-000000000000".to_owned(),
            last_usable_lba: 4095,
            partitions: Vec::new(),
            reserved_damaged: false,
        }),
        is_partition_node: false,
        captured: vec![CapturedRegion {
            label: "primary GPT header",
            region: Region::sized(512, 1024).expect("区间"),
            bytes: vec![0x11; 1024],
        }],
        stamp: [0; 32],
        signature_sites: Vec::new(),
        disk_guid: Guid([0; 16]),
    }
}

fn digest() -> [u8; 32] {
    request_digest(Some(identity()), TableFormat::Gpt, false, 512, TOTAL)
}
#[test]
fn the_same_request_continues_a_provisional_record() {
    let request = request();
    let prior = PriorState::Present(PriorRecord {
        plan_digest: digest(),
        pending: true,
    });
    assert!(
        matches!(decide(&snapshot(prior), &request), Decision::Execute { .. }),
        "同一请求应续跑，而不是被非空表当成占用"
    );
}

#[test]
fn a_different_request_does_not_continue_the_record() {
    let request = request();
    let prior = PriorState::Present(PriorRecord {
        plan_digest: [0x99; 32],
        pending: true,
    });
    assert!(
        matches!(
            decide(&snapshot(prior), &request),
            Decision::Refuse(diskedit::app::decide::Refusal::RecordConflict { .. })
        ),
        "异请求必须要求先处理记录"
    );
}

#[test]
fn a_settled_record_does_not_grant_the_resume_path() {
    let request = request();
    let prior = PriorState::Present(PriorRecord {
        plan_digest: digest(),
        pending: false,
    });
    assert!(
        matches!(
            decide(&snapshot(prior), &request),
            Decision::Refuse(diskedit::app::decide::Refusal::TableOccupied { .. })
        ),
        "非 pending 记录不能让占用闸失效"
    );
}
