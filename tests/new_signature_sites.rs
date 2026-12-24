//! `new` 建表签名清除与覆盖披露的判定层契约。
//!
//! 直接构造现场调用 `decide`（纯计算、跨平台可跑，不触发宿主写后端），把返回的
//! `WriteTable` 写段应用到镜像副本上逐字节核对：非签名字节的候选站点不被清零，
//! 真实 `EFI PART` 旧签名清除，LBA1/末扇区整扇区清零策略保留；`overwrite=false`
//! 时仍返回 `TableOccupied` 并披露全部采集区间。

use diskedit::app::decide::command::new::decide;
use diskedit::app::decide::{Decision, Refusal, StepKind};
use diskedit::app::observe::records::RecordState;
use diskedit::app::observe::table::TableView;
use diskedit::app::observe::{
    CapturedRegion, Command, GeometryContext, NewSnapshot, PriorState, Probe, Request,
    SectorSource, TableFormat, TargetFacts, TargetSpec,
};
use diskedit::platform::{Occupancy, TargetKind};
use diskedit_core::fingerprint::Fingerprint;
use diskedit_core::region::Region;
use diskedit_core::table::Guid;
use diskedit_core::table::create;
use std::path::PathBuf;

const SECTOR: u64 = 512;
const TOTAL: u64 = 16 * 1024 * 1024;

fn request(format: TableFormat, overwrite: bool) -> Request {
    Request::new(
        TargetSpec::new(PathBuf::from("memory"), None),
        Command::New {
            table: format,
            overwrite,
        },
    )
    .with_sector_size(Some(SECTOR))
}

fn image_with_markers() -> Vec<u8> {
    let mut image = vec![0u8; TOTAL as usize];
    image[10] = 0x90;
    image[32768..32776].copy_from_slice(b"PART-DAT");
    image[16711680..16711688].copy_from_slice(b"DATA-END");
    image[65536..65544].copy_from_slice(b"EFI PART");
    image[16744448..16744456].copy_from_slice(b"EFI PART");
    image
}

fn gpt_captured_base() -> Vec<(Region, &'static str)> {
    let layout = create::gpt_layout(TOTAL, SECTOR).expect("GPT 布局合法");
    let labels = [
        "protective MBR",
        "primary GPT header",
        "primary entry array",
        "backup entry array",
        "backup GPT header",
    ];
    layout.regions().into_iter().zip(labels).collect()
}

fn mbr_captured_base(image: &mut [u8]) -> Vec<(Region, &'static str)> {
    image[512..1024].fill(0xA5);
    image[(TOTAL - SECTOR) as usize..].fill(0x5A);
    vec![
        (
            Region::sized(0, SECTOR).expect("LBA0 区间"),
            "the MBR sector",
        ),
        (
            Region::sized(SECTOR, SECTOR).expect("LBA1 区间"),
            "the GPT header sector this msdos table zeros",
        ),
        (
            Region::sized(TOTAL - SECTOR, SECTOR).expect("末扇区区间"),
            "the last sector this msdos table zeros",
        ),
    ]
}

fn snapshot(image: &[u8], base_regions: &[(Region, &'static str)]) -> NewSnapshot {
    let signature_sites = create::signature_sites(TOTAL, SECTOR);
    let mut captured: Vec<CapturedRegion> = base_regions
        .iter()
        .map(|(region, label)| {
            let start = region.start() as usize;
            let end = region.end() as usize;
            CapturedRegion {
                label,
                region: *region,
                bytes: image[start..end].to_vec(),
            }
        })
        .collect();
    for offset in &signature_sites {
        if base_regions
            .iter()
            .any(|(region, _)| region.contains_offset(*offset))
        {
            continue;
        }
        assert!(offset + 8 <= TOTAL);
        let start = *offset as usize;
        captured.push(CapturedRegion {
            label: "candidate GPT signature site",
            region: Region::sized(*offset, 8).expect("候选签名区间合法"),
            bytes: image[start..start + 8].to_vec(),
        });
    }
    captured.sort_by_key(|region| region.region.start());
    NewSnapshot {
        target: TargetFacts {
            display: "memory".to_owned(),
            path: PathBuf::from("memory"),
            bytes: TOTAL,
            kind: TargetKind::File,
            geometry: GeometryContext::fixed(SECTOR, SectorSource::ImageDefault)
                .expect("512 是合法扇区"),
            identity: Some(Fingerprint::strong([0x42; 32])),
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
        prior: PriorState::Absent,
        table: TableView::None,
        is_partition_node: false,
        captured,
        stamp: [0; 32],
        pre_write_stamp: diskedit_core::table::TableSnapshot::from_digest([0; 32], Vec::new()),
        resume_segments: None,
        signature_sites,
        disk_guid: Guid([0x5A; 16]),
    }
}

fn apply_write_table(decision: Decision, image: &mut [u8]) {
    let Decision::Execute { plan, .. } = decision else {
        panic!("应生成执行计划，实际：{decision:?}");
    };
    let mut write_count = 0usize;
    for step in plan.steps() {
        if let StepKind::WriteTable { segments, .. } = &step.kind {
            write_count += 1;
            for segment in segments {
                let start = usize::try_from(segment.region.start()).expect("起点可表示");
                let len = usize::try_from(segment.region.len()).expect("长度可表示");
                assert_eq!(len, segment.bytes.len(), "写段字节数须与区间长度一致");
                image[start..start + len].copy_from_slice(&segment.bytes);
            }
        }
    }
    assert_eq!(write_count, 1, "建表计划应恰有一个 WriteTable 步骤");
}

#[test]
fn gpt_decide_clears_only_efi_part_signatures_and_new_table_regions() {
    let image = image_with_markers();
    let base = gpt_captured_base();
    let snapshot = snapshot(&image, &base);

    let mut actual = image.clone();
    apply_write_table(
        decide(&snapshot, &request(TableFormat::Gpt, true)),
        &mut actual,
    );

    assert_eq!(
        &actual[32768..32776],
        b"PART-DAT",
        "非签名候选点字节不得被清零"
    );
    assert_eq!(&actual[16711680..16711688], b"DATA-END");
    assert_eq!(
        &actual[65536..65544],
        &[0u8; 8],
        "候选 EFI PART 签名必须清零"
    );
    assert_eq!(&actual[16744448..16744456], &[0u8; 8]);

    let content = create::gpt_content(TOTAL, SECTOR, Guid([0x5A; 16])).expect("GPT 内容可构造");
    let mut expected = image.clone();
    if let Some(pmbr) = create::protective_mbr_content(&image[..512], TOTAL / SECTOR) {
        expected[..pmbr.len()].copy_from_slice(&pmbr);
    }
    for segment in &content.segments {
        let start = segment.region.start() as usize;
        let end = segment.region.end() as usize;
        expected[start..end].copy_from_slice(&segment.bytes);
    }
    let layout_regions = layout_regions_of(&snapshot);
    for offset in create::signature_sites(TOTAL, SECTOR) {
        if layout_regions
            .iter()
            .any(|region| region.contains_offset(offset))
        {
            continue;
        }
        let at = offset as usize;
        if image[at..at + 8] == b"EFI PART"[..] {
            expected[at..at + 8].fill(0);
        }
    }
    assert_eq!(actual, expected, "全镜像只改动新表段与真实 EFI PART 签名");
}

fn layout_regions_of(_snapshot: &NewSnapshot) -> [Region; 5] {
    create::gpt_layout(TOTAL, SECTOR)
        .expect("GPT 布局合法")
        .regions()
}

#[test]
fn mbr_decide_clears_signatures_and_whole_sectors_only() {
    let mut image = image_with_markers();
    let base = mbr_captured_base(&mut image);
    let snapshot = snapshot(&image, &base);

    let mut actual = image.clone();
    apply_write_table(
        decide(&snapshot, &request(TableFormat::Mbr, true)),
        &mut actual,
    );

    assert_eq!(actual[10], 0x90, "LBA0 引导代码保留");
    assert!(
        actual[446..510].iter().all(|&byte| byte == 0),
        "MBR 分区槽清空"
    );
    assert_eq!(&actual[510..512], &[0x55, 0xAA]);
    assert_eq!(
        &actual[32768..32776],
        b"PART-DAT",
        "非签名候选点字节不得被清零"
    );
    assert_eq!(&actual[16711680..16711688], b"DATA-END");

    let mut expected = image.clone();
    expected[446..510].fill(0);
    expected[510..512].copy_from_slice(&[0x55, 0xAA]);
    expected[512..1024].fill(0);
    expected[(TOTAL - SECTOR) as usize..].fill(0);
    for offset in create::signature_sites(TOTAL, SECTOR) {
        let at = offset as usize;
        if at < 1024 || at >= (TOTAL - SECTOR) as usize {
            continue;
        }
        if image[at..at + 8] == b"EFI PART"[..] {
            expected[at..at + 8].fill(0);
        }
    }
    assert_eq!(actual, expected, "LBA1/末扇区整扇区清零保留且只清真实签名");
}

#[test]
fn overwrite_false_refuses_table_occupied_with_captured_candidate_intervals() {
    let mut mbr_image = image_with_markers();
    let mbr_base = mbr_captured_base(&mut mbr_image);

    for (format, image, base) in [
        (TableFormat::Gpt, image_with_markers(), gpt_captured_base()),
        (TableFormat::Mbr, mbr_image, mbr_base),
    ] {
        let snapshot = snapshot(&image, &base);
        let decision = decide(&snapshot, &request(format, false));
        let Decision::Refuse(refusal) = decision else {
            panic!("overwrite=false 且表区非空时仍须拒绝，实际：{decision:?}");
        };
        let rendered = refusal.describe();
        let Refusal::TableOccupied { regions, .. } = &refusal else {
            panic!("overwrite=false 须返回 TableOccupied：{rendered}");
        };
        assert!(regions.contains("[32768, 32776)"), "{regions}");
        assert!(regions.contains("[16744448, 16744456)"), "{regions}");
        assert!(rendered.contains("would be overwritten"), "{rendered}");
        assert!(rendered.contains("[32768, 32776)"), "{rendered}");
    }
}
