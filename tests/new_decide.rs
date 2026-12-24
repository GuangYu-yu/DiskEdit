//! `new` 的记录续跑判定：同一请求可继续未收尾记录，异请求必须先处理记录。
//!
//! 判定是纯计算，这里直接构造现场；表占用非空，用来区分“续跑放行”与“普通路径
//! 被占用闸拒绝”。

use std::path::PathBuf;

use diskedit::app::decide::Decision;
use diskedit::app::decide::command::new::decide;
use diskedit::app::observe::records::RecordState;
use diskedit::app::observe::table::{GptView, TableView};
use diskedit::app::observe::{
    CapturedRegion, Command, NewSnapshot, PriorRecord, PriorState, Probe, Request, TableFormat,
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
            geometry: diskedit::app::observe::GeometryContext::fixed(
                512,
                diskedit::app::observe::SectorSource::ImageDefault,
            )
            .expect("测试扇区应合法"),
            identity: Some(identity()),
            is_partition_node: Some(false),
        },
        occupancy: Occupancy::Idle,
        partition_usage: Probe::Known(Vec::new()),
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
            issues: Vec::new(),
            readiness: diskedit_core::policy::gpt::GptReadiness::derive(
                &diskedit_core::table::gpt::parse::GptCopy {
                    header: diskedit_core::table::GptHeader {
                        revision: 0x0001_0000,
                        primary_lba: 1,
                        backup_lba: 4095,
                        first_usable_lba: 34,
                        last_usable_lba: 4062,
                        disk_guid: Guid::ZERO,
                        partition_entry_lba: 2,
                        number_of_partition_entries: 128,
                        size_of_partition_entry: 128,
                        header_size: 92,
                        entry_array_crc32: 0,
                    },
                    entries: Vec::new(),
                    issues: Vec::new(),
                },
                &diskedit_core::policy::gpt::PmbrPlan::Keep,
                4095,
                512,
            ),
            stamp_regions: Vec::new(),
            entry_arrays: [None; 2],
            unadopted_entries: false,
        }),
        is_partition_node: false,
        captured: vec![CapturedRegion {
            label: "primary GPT header",
            region: Region::sized(512, 1024).expect("区间"),
            bytes: vec![0x11; 1024],
        }],
        stamp: [0; 32],
        pre_write_stamp: diskedit_core::table::TableSnapshot::from_digest([0; 32], Vec::new()),
        resume_segments: None,
        signature_sites: Vec::new(),
        disk_guid: Guid([0; 16]),
    }
}

fn digest() -> [u8; 32] {
    [0x42; 32]
}

#[test]
fn a_matching_request_continues_the_pending_table_record() {
    use diskedit::app::decide::plan::step::TableSegment;
    use diskedit::app::decide::{Step, StepKind};

    let request = request();
    let region = Region::sized(512, 1024).expect("区间");
    let segments = vec![TableSegment {
        region,
        bytes: vec![0x22; 1024],
    }];
    let recorded: Vec<CapturedRegion> = segments
        .iter()
        .map(|segment| CapturedRegion {
            label: "recorded table segment",
            region: segment.region,
            bytes: segment.bytes.clone(),
        })
        .collect();
    // 续跑摘要与记录体里的摘要必须由同一函数算出；这里用同一个步骤重算。
    let step = Step::new(
        StepKind::WriteTable {
            format: TableFormat::Gpt,
            intent: diskedit::app::decide::TableWriteIntent::Create,
            segment_size: 512,
            stamp: [0; 32],
            segments,
        },
        vec![region],
    );
    let digest = diskedit::app::decide::plan::digest::request_digest(Some(identity()), &[step]);
    let mut snapshot = snapshot(PriorState::Present(PriorRecord {
        target: identity(),
        plan_digest: digest,
        pending: true,
        intent: None,
        table_preimage: false,
        create_intent: true,
        relocation_chunk: None,
    }));
    snapshot.resume_segments = Some(recorded);
    snapshot.record.file = Some(PathBuf::from("/state/images/pending/record"));
    snapshot.record.bytes = Some(b"record".to_vec());
    assert!(
        matches!(decide(&snapshot, &request), Decision::Execute { .. }),
        "同一请求的待续跑记录应被继续"
    );
}
#[test]
fn an_unreadable_postimage_collection_is_not_an_empty_resume_plan() {
    let request = request();
    let prior = PriorState::Present(PriorRecord {
        target: identity(),
        plan_digest: digest(),
        pending: true,
        intent: None,
        table_preimage: false,
        create_intent: true,
        relocation_chunk: None,
    });
    assert!(matches!(
        decide(&snapshot(prior), &request),
        Decision::Refuse(diskedit::app::decide::Refusal::RecordUnreadable { .. })
    ));
}

#[test]
fn a_different_request_does_not_continue_the_record() {
    let request = request();
    let prior = PriorState::Present(PriorRecord {
        target: identity(),
        plan_digest: [0x99; 32],
        pending: true,
        intent: None,
        table_preimage: false,
        create_intent: true,
        relocation_chunk: None,
    });
    let mut snapshot = snapshot(prior);
    snapshot.resume_segments = Some(vec![CapturedRegion {
        label: "recorded table segment",
        region: Region::sized(512, 1024).expect("区间"),
        bytes: vec![0x22; 1024],
    }]);
    assert!(
        matches!(
            decide(&snapshot, &request),
            Decision::Refuse(diskedit::app::decide::Refusal::RecordConflict { .. })
        ),
        "异请求必须要求先处理记录"
    );
}

#[test]
fn unknown_partition_usage_refuses_instead_of_becoming_an_empty_list() {
    let request = Request::new(
        diskedit::app::observe::TargetSpec::new(PathBuf::from("memory"), None),
        Command::New {
            table: TableFormat::Gpt,
            overwrite: true,
        },
    );
    let mut snapshot = snapshot(PriorState::Absent);
    snapshot.partition_usage = Probe::unknown("kernel partition enumeration is incomplete");
    match decide(&snapshot, &request) {
        Decision::Refuse(diskedit::app::decide::Refusal::OccupancyUnknown { why }) => {
            assert!(why.contains("partition usage is incomplete"), "{why}");
            assert!(why.contains("enumeration is incomplete"), "{why}");
        }
        other @ (Decision::Report { .. }
        | Decision::Execute { .. }
        | Decision::Unchanged { .. }
        | Decision::Refuse(_)) => panic!("未知分区事实必须拒绝，实际：{other:?}"),
    }
}

#[test]
fn a_settled_record_must_be_cleared_before_another_table_is_written() {
    let request = request();
    let prior = PriorState::Present(PriorRecord {
        target: identity(),
        plan_digest: digest(),
        pending: false,
        intent: None,
        table_preimage: false,
        create_intent: true,
        relocation_chunk: None,
    });
    assert!(
        matches!(
            decide(&snapshot(prior), &request),
            Decision::Refuse(diskedit::app::decide::Refusal::RecordConflict { .. })
        ),
        "终态记录即使尚未删除也不能被新事务覆盖"
    );
}
