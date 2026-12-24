//! `--dry-run` 与正式执行的准入一致性：预览只能在非拒绝决策后替换输出。

use std::path::{Path, PathBuf};

use diskedit::app::decide::Decision;
use diskedit::app::decide::command::{edit, resize};
use diskedit::app::observe::edit::EditSnapshot;
use diskedit::app::observe::new::PriorReadError;
use diskedit::app::observe::records::RecordState;
use diskedit::app::observe::resize::ResizeSnapshot;
use diskedit::app::observe::table::{self, TableView};
use diskedit::app::observe::{
    AddRequest, Alignment, Command, PartitionSelector, PriorState, Probe, Request, ResizeRequest,
    SizeSpec, TableFacts, TargetSpec,
};
use diskedit::app::report::exit;
use diskedit::platform::{Occupancy, PlatformError, PlatformResult, TargetHandle, TargetKind};
use diskedit_core::table::Guid;
use diskedit_core::table::create::gpt_content;
use diskedit_core::table::edit::{GptTable, new_entry};
use diskedit_core::table::gpt::entries::PartitionEntry;
use diskedit_core::table::gpt::header::GptHeader;

const SECTOR: u64 = 512;
const TOTAL: u64 = 16 << 20;
const IDENTITY: diskedit_core::fingerprint::Fingerprint =
    diskedit_core::fingerprint::Fingerprint::strong([0x5C; 32]);

struct ReadHandle {
    bytes: Vec<u8>,
}

impl TargetHandle for ReadHandle {
    fn path(&self) -> &Path {
        Path::new("memory")
    }

    fn len(&self) -> u64 {
        self.bytes.len() as u64
    }

    fn kind(&self) -> TargetKind {
        TargetKind::File
    }

    fn raw_fd(&self) -> Option<i32> {
        None
    }

    fn sector_size(&self) -> Option<u64> {
        Some(SECTOR)
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> PlatformResult<usize> {
        let start = offset as usize;
        if start >= self.bytes.len() {
            return Ok(0);
        }
        let len = buf.len().min(self.bytes.len() - start);
        buf[..len].copy_from_slice(&self.bytes[start..start + len]);
        Ok(len)
    }

    fn write_at(&mut self, _offset: u64, _buf: &[u8]) -> PlatformResult<usize> {
        Err(PlatformError::not_supported("read-only test handle"))
    }

    fn barrier(&mut self) -> PlatformResult<()> {
        Ok(())
    }

    fn refresh_partitions(&mut self) -> PlatformResult<()> {
        Ok(())
    }
}

fn gpt_image(entries: &[(u64, u64)]) -> Vec<u8> {
    let content = gpt_content(TOTAL, SECTOR, Guid([9; 16])).expect("GPT 内容可生成");
    let mut bytes = vec![0u8; TOTAL as usize];
    for segment in &content.segments {
        let start = segment.region.start() as usize;
        let end = segment.region.end() as usize;
        bytes[start..end].copy_from_slice(&segment.bytes);
    }
    let header =
        GptHeader::parse(&bytes[SECTOR as usize..(SECTOR as usize) * 2]).expect("主头可解析");
    let mut all = vec![PartitionEntry::EMPTY; header.number_of_partition_entries as usize];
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
        total_bytes: TOTAL,
    };
    for segment in table.segments(&all).expect("GPT 表段可生成") {
        let start = segment.region.start() as usize;
        let end = segment.region.end() as usize;
        bytes[start..end].copy_from_slice(&segment.bytes);
    }
    bytes
}

fn target_facts(
    geometry: diskedit::app::observe::GeometryContext,
) -> diskedit::app::observe::TargetFacts {
    diskedit::app::observe::TargetFacts {
        display: "memory".to_owned(),
        path: PathBuf::from("memory"),
        bytes: TOTAL,
        kind: TargetKind::File,
        geometry,
        identity: Some(IDENTITY),
        is_partition_node: Some(false),
    }
}

fn add_edit_snapshot(prior: PriorState) -> EditSnapshot {
    let handle = ReadHandle {
        bytes: gpt_image(&[(2048, 4095)]),
    };
    let geometry = diskedit::app::observe::GeometryContext::fixed(
        SECTOR,
        diskedit::app::observe::SectorSource::ExplicitRequest,
    )
    .expect("显式扇区尺寸合法");
    let observed = table::observe(&handle, &geometry).expect("GPT 表观察成功");
    let gpt = observed.gpt.clone().expect("GPT 观察必带单次事实");
    let view: TableView = observed.view;
    EditSnapshot {
        target: target_facts(observed.geometry),
        occupancy: Occupancy::Idle,
        record: RecordState {
            directory: None,
            directory_exists: false,
            file: Some(PathBuf::from("/state/images/test/record")),
            bytes: None,
            unavailable: None,
        },
        prior,
        view,
        facts: Some(TableFacts::Gpt {
            header: gpt.header,
            entries: gpt.entries,
            sector_size: SECTOR,
            total_bytes: TOTAL,
            readiness: gpt.readiness,
        }),
        stamp: gpt.stamp,
        pre_write_stamp: diskedit_core::table::TableSnapshot::from_digest(gpt.stamp, Vec::new()),
        is_partition_node: false,
        partition_usage: None,
        table_partitions: Probe::Known(Vec::new()),
        tools: Vec::new(),
    }
}

fn add_request(dry_run: bool) -> Request {
    Request::new(
        TargetSpec::new("memory", None),
        Command::Add(AddRequest {
            size: 512 * SECTOR,
            start: None,
            align: Alignment::Default,
            part_number: Some(2),
            name: None,
            type_guid: Some(diskedit::app::observe::TypeSelector::Guid(
                Guid::parse("0FC63DAF-8483-4772-8E79-3D69D8477DE4").expect("合法 GUID"),
            )),
            dry_run,
        }),
    )
    .with_sector_size(Some(SECTOR))
    .with_confirmation(true)
}

#[test]
fn add_dry_run_refuses_blocking_records_like_execution() {
    let identity = IDENTITY;
    let priors = [
        (
            "foreign",
            PriorState::Unreadable {
                why: PriorReadError {
                    message: "foreign record magic".to_owned(),
                    foreign: true,
                },
            },
        ),
        (
            "unreadable",
            PriorState::Unreadable {
                why: PriorReadError {
                    message: "corrupt payload crc".to_owned(),
                    foreign: false,
                },
            },
        ),
        (
            "different pending plan",
            PriorState::Present(diskedit::app::observe::PriorRecord {
                target: identity,
                plan_digest: [0xAB; 32],
                pending: true,
                intent: None,
                table_preimage: false,
                create_intent: false,
                relocation_chunk: None,
            }),
        ),
        (
            "terminal record",
            PriorState::Present(diskedit::app::observe::PriorRecord {
                target: identity,
                plan_digest: [0xAC; 32],
                pending: false,
                intent: None,
                table_preimage: false,
                create_intent: false,
                relocation_chunk: None,
            }),
        ),
    ];

    for (label, prior) in priors {
        let exec = edit::add(&add_edit_snapshot(prior.clone()), &add_request(false));
        let Decision::Refuse(exec_refusal) = exec else {
            panic!("{label}: 非 dry-run 必须拒绝阻断记录：{exec:?}");
        };
        assert_eq!(
            exit::exit_of_refusal(&exec_refusal),
            exit::REFUSED,
            "{label}: 非 dry-run 拒绝退出码应为 3"
        );
        let dry = edit::add(&add_edit_snapshot(prior), &add_request(true));
        let Decision::Refuse(dry_refusal) = dry else {
            panic!("{label}: --dry-run 必须与正式执行同样拒绝阻断记录，实际：{dry:?}");
        };
        assert_eq!(
            exit::exit_of_refusal(&dry_refusal),
            exit::REFUSED,
            "{label}: --dry-run 拒绝退出码应为 3"
        );
        assert_eq!(
            dry_refusal.describe(),
            exec_refusal.describe(),
            "{label}: dry-run 与非 dry-run 的拒绝成因必须一致"
        );
    }
}

#[test]
fn add_dry_run_without_record_still_previews() {
    let decision = edit::add(&add_edit_snapshot(PriorState::Absent), &add_request(true));
    assert!(
        matches!(
            decision,
            Decision::Report {
                report: diskedit::app::decide::Report::Add(_),
                ..
            }
        ),
        "无记录阻断时 add --dry-run 预览输出保持不变：{decision:?}"
    );
}

fn resize_gpt_snapshot() -> ResizeSnapshot {
    let handle = ReadHandle {
        bytes: gpt_image(&[(2048, 4095)]),
    };
    let geometry = diskedit::app::observe::GeometryContext::fixed(
        SECTOR,
        diskedit::app::observe::SectorSource::ExplicitRequest,
    )
    .expect("显式扇区尺寸合法");
    let observed = table::observe(&handle, &geometry).expect("GPT 表观察成功");
    let gpt = observed.gpt.clone().expect("GPT 观察必带单次事实");
    let view: TableView = observed.view;
    let selected = view
        .partitions()
        .iter()
        .find(|partition| partition.number == 1)
        .cloned()
        .expect("分区 1 存在");
    ResizeSnapshot {
        target: target_facts(observed.geometry),
        occupancy: Occupancy::Idle,
        record: RecordState {
            directory: None,
            directory_exists: false,
            file: Some(PathBuf::from("/state/images/test/record")),
            bytes: None,
            unavailable: None,
        },
        prior: PriorState::Absent,
        view,
        facts: Some(TableFacts::Gpt {
            header: gpt.header,
            entries: gpt.entries,
            sector_size: SECTOR,
            total_bytes: TOTAL,
            readiness: gpt.readiness,
        }),
        whole_content: None,
        stamp: gpt.stamp,
        pre_write_stamp: diskedit_core::table::TableSnapshot::from_digest(gpt.stamp, Vec::new()),
        is_partition_node: false,
        selector: Some(PartitionSelector::Number(1)),
        selected: Some(selected),
        tools: Vec::new(),
        lvm: None,
        online: None,
        kernel_partition: None,
        content_size: None,
        partition_usage: None,
        table_partitions: Probe::Known(Vec::new()),
        relocation_usage: Vec::new(),
        min_bytes: None,
        carrier: diskedit::app::observe::CarrierStatus::Absent,
    }
}

#[test]
fn resize_zero_increment_flags_refuse_dry_run_like_execution() {
    for (size, end, label) in [
        (
            Some(SizeSpec::Delta {
                grow: true,
                bytes: 0,
            }),
            None,
            "+0",
        ),
        (None, Some(4095), "--end current"),
    ] {
        for (allow_move, chunk, flag) in [
            (true, None, "--allow-move"),
            (false, Some(64 * SECTOR), "--chunk"),
        ] {
            for dry_run in [false, true] {
                let snapshot = resize_gpt_snapshot();
                let resize_req = ResizeRequest {
                    partition: Some(PartitionSelector::Number(1)),
                    size,
                    end,
                    grow_to_end: false,
                    align: None,
                    allow_move,
                    chunk,
                    grow_lv: false,
                    lv: None,
                    no_fs: false,
                    fs_only: false,
                    dry_run,
                };
                let request = Request::new(
                    TargetSpec::new("memory", Some(PartitionSelector::Number(1))),
                    Command::Resize(resize_req),
                )
                .with_sector_size(Some(SECTOR))
                .with_confirmation(true);
                let decision = resize::decide(&snapshot, &request);
                let Decision::Refuse(refusal) = &decision else {
                    panic!(
                        "{label} {flag} dry_run={dry_run}: 零增量未消费旗标必须拒绝：{decision:?}"
                    );
                };
                assert_eq!(
                    exit::exit_of_refusal(refusal),
                    exit::REFUSED,
                    "{label} {flag} dry_run={dry_run}: 拒绝退出码应为 3，实际 {refusal:?}"
                );
                assert!(
                    refusal.describe().contains(flag),
                    "{label} dry_run={dry_run}: 拒绝文案必须点名旗标 {flag}：{refusal:?}"
                );
            }
        }
    }
}
