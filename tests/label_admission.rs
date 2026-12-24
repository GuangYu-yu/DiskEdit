//! 标签分通道准入与建卷标签回读工具前置判定的行为测试：全部走判定入口，不碰真实盘与工具。

use std::path::PathBuf;

use diskedit::app::decide::{Decision, Refusal};
use diskedit::app::observe::records::RecordState;
use diskedit::app::observe::table::{MbrView, PartitionView, TableView};
use diskedit::app::observe::{
    CarrierStatus, Command, EditSnapshot, FilesystemSnapshot, GeometryContext, PartitionFacts,
    PartitionSelector, PriorState, Probe, Request, SectorSource, SetKey, SetRequest, TableFacts,
    TargetFacts, TargetSpec,
};
use diskedit::platform::{Occupancy, TargetKind};
use diskedit_core::fingerprint::Fingerprint;
use diskedit_core::fs::{ContentKind, FsKind, MkfsKind, Program, ProgramKind, catalog};
use diskedit_core::region::Region;

const PART_BASE: u64 = 1 << 20;
const PART_BYTES: u64 = 4 << 20;
const TOTAL_BYTES: u64 = 16 << 20;

fn all_tools_available() -> Vec<(Program, bool)> {
    Program::ALL
        .iter()
        .map(|program| (*program, true))
        .collect()
}

fn partition_view(content: ContentKind) -> PartitionView {
    PartitionView {
        number: 1,
        first_lba: PART_BASE / 512,
        last_lba: (PART_BASE + PART_BYTES) / 512 - 1,
        type_text: "0x83".to_owned(),
        name: String::new(),
        base_bytes: PART_BASE,
        bytes: PART_BYTES,
        content,
    }
}

fn mbr_view(part: PartitionView) -> TableView {
    TableView::Mbr(MbrView {
        sector_size: 512,
        partitions: vec![part],
        damage: None,
        stamp_regions: vec![Region::sized(0, 512).expect("stamp region")],
    })
}

fn target_facts() -> TargetFacts {
    TargetFacts {
        display: "disk.img".to_owned(),
        path: PathBuf::from("disk.img"),
        bytes: TOTAL_BYTES,
        kind: TargetKind::File,
        geometry: GeometryContext::fixed(512, SectorSource::ImageDefault)
            .expect("512-byte sector geometry"),
        identity: Some(Fingerprint::strong([0x42; 32])),
        is_partition_node: Some(false),
    }
}

fn empty_record_state() -> RecordState {
    RecordState {
        directory: None,
        directory_exists: false,
        file: None,
        bytes: None,
        unavailable: None,
    }
}

fn set_label_decision_with_tools(
    content: ContentKind,
    label: &str,
    tools: Vec<(Program, bool)>,
) -> Decision {
    let snapshot = EditSnapshot {
        target: target_facts(),
        occupancy: Occupancy::Idle,
        record: empty_record_state(),
        prior: PriorState::Absent,
        view: mbr_view(partition_view(content)),
        facts: Some(TableFacts::Mbr {
            lba0: vec![0u8; 512],
            total_lba: TOTAL_BYTES / 512,
        }),
        stamp: [0; 32],

        pre_write_stamp: diskedit_core::table::TableSnapshot::from_digest([0; 32], Vec::new()),
        is_partition_node: false,
        partition_usage: None,
        table_partitions: Probe::Known(Vec::new()),
        tools,
    };
    let request = Request::new(
        TargetSpec::new("disk.img", Some(PartitionSelector::Number(1))),
        Command::Set(SetRequest {
            partition: PartitionSelector::Number(1),
            key: SetKey::Label,
            value: label.to_owned(),
            state: String::new(),
            random: false,
            type_guid: None,
        }),
    )
    .with_confirmation(true);
    diskedit::app::decide::command::edit::set(&snapshot, &request)
}

fn set_label_decision(content: ContentKind, label: &str) -> Decision {
    set_label_decision_with_tools(content, label, all_tools_available())
}

fn mkfs_label_decision_with_tools(
    filesystem: MkfsKind,
    label: Option<&str>,
    tools: Vec<(Program, bool)>,
) -> Decision {
    let content = filesystem.content();
    let snapshot = FilesystemSnapshot {
        target: target_facts(),
        view: mbr_view(partition_view(content)),
        record: empty_record_state(),
        occupancy: Occupancy::Idle,
        prior: PriorState::Absent,
        is_partition_node: false,
        selector: Some(PartitionSelector::Number(1)),
        selected: Some(PartitionFacts {
            number: 1,
            base_bytes: PART_BASE,
            bytes: PART_BYTES,
            content,
        }),
        tools,
        partition_usage: None,
        mount: None,
        stamp: [0; 32],
        carrier: CarrierStatus::Absent,
    };
    let request = Request::new(
        TargetSpec::new("disk.img", Some(PartitionSelector::Number(1))),
        Command::Mkfs {
            partition: Some(PartitionSelector::Number(1)),
            filesystem,
            label: label.map(str::to_owned),
        },
    )
    .with_confirmation(true);
    diskedit::app::decide::command::mkfs::decide(&snapshot, &request)
}

fn mkfs_label_decision(filesystem: MkfsKind, label: Option<&str>) -> Decision {
    mkfs_label_decision_with_tools(filesystem, label, all_tools_available())
}

fn assert_property_refused(decision: &Decision, context: &str) {
    assert!(
        matches!(decision, Decision::Refuse(Refusal::PropertyRefused { .. })),
        "{context}: expected PropertyRefused, got {decision:?}"
    );
}

#[test]
fn xfs_set_refuses_single_quotes_and_all_whitespace() {
    let xfs = ContentKind::Filesystem(FsKind::Xfs);
    for label in ["it's", "a'b", "';id;'", "MY DATA", "A\u{00A0}B"] {
        let decision = set_label_decision(xfs, label);
        assert_property_refused(&decision, &format!("xfs set label {label:?}"));
    }
    for label in ["XFSLABEL", "AB-12", "a\"b"] {
        let decision = set_label_decision(xfs, label);
        assert!(
            matches!(decision, Decision::Execute { .. }),
            "xfs set label {label:?} without quote or whitespace must be accepted: {decision:?}"
        );
    }
}

#[test]
fn xfs_mkfs_allows_quotes_and_internal_spaces() {
    for label in ["it's ok", "AB\"CD", "a'b c", "XFSLABEL"] {
        let decision = mkfs_label_decision(MkfsKind::Xfs, Some(label));
        assert!(
            matches!(decision, Decision::Execute { .. }),
            "xfs mkfs label {label:?} must be accepted by direct mkfs.xfs channel: {decision:?}"
        );
    }
    for label in [" lead", "trail ", "-lead", "none", "NONE", "<none>"] {
        let decision = mkfs_label_decision(MkfsKind::Xfs, Some(label));
        assert_property_refused(&decision, &format!("xfs mkfs general rule {label:?}"));
    }
    let too_long = "x".repeat(13);
    let decision = mkfs_label_decision(MkfsKind::Xfs, Some(&too_long));
    assert_property_refused(&decision, "xfs mkfs 13-byte label");
}

#[test]
fn vfat_set_and_mkfs_refuse_dosfstools_disallowed_characters() {
    let vfat = ContentKind::Filesystem(FsKind::Vfat);
    let mut accepted_bad = Vec::new();
    for ch in [
        '"', '*', '+', ',', '.', '/', ':', ';', '<', '=', '>', '?', '[', '\\', ']', '|',
    ] {
        let label = format!("A{ch}B");
        let set_decision = set_label_decision(vfat, &label);
        if !matches!(
            set_decision,
            Decision::Refuse(Refusal::PropertyRefused { .. })
        ) {
            accepted_bad.push(format!("set label {label:?} -> {set_decision:?}"));
        }
        let mkfs_decision = mkfs_label_decision(MkfsKind::Vfat, Some(&label));
        if !matches!(
            mkfs_decision,
            Decision::Refuse(Refusal::PropertyRefused { .. })
        ) {
            accepted_bad.push(format!("mkfs vfat label {label:?} -> {mkfs_decision:?}"));
        }
    }
    assert!(
        accepted_bad.is_empty(),
        "dosfstools validate_volume_label 0x04 characters must be refused before tool call:\n{}",
        accepted_bad.join("\n")
    );

    // `-` (0x2D) sits between the refused 0x2A..=0x2C and 0x2E ranges in common.c, so internal
    // hyphens, apostrophes (0x27), `_` (0x5F) and internal spaces stay legal.
    for label in ["A-B", "A_B", "MY DATA", "A'(", "A#%"] {
        let set_decision = set_label_decision(vfat, label);
        assert!(
            matches!(set_decision, Decision::Execute { .. }),
            "legal vfat set label {label:?} must not be refused: {set_decision:?}"
        );
        let mkfs_decision = mkfs_label_decision(MkfsKind::Vfat, Some(label));
        assert!(
            matches!(mkfs_decision, Decision::Execute { .. }),
            "legal vfat mkfs label {label:?} must not be refused: {mkfs_decision:?}"
        );
    }
    assert!(matches!(
        set_label_decision(vfat, &"x".repeat(11)),
        Decision::Execute { .. }
    ));
    assert_property_refused(
        &set_label_decision(vfat, &"x".repeat(12)),
        "12-byte vfat label",
    );
    assert_property_refused(&set_label_decision(vfat, "卷标"), "non-ASCII vfat label");
}

#[test]
fn exfat_set_and_mkfs_refuse_non_ascii_and_exfat_bad_chars() {
    let exfat = ContentKind::Filesystem(FsKind::Exfat);
    let mut accepted_bad = Vec::new();
    for label in ["café", "中文", "é", "a\u{00A3}"] {
        let set_decision = set_label_decision(exfat, label);
        if !matches!(
            set_decision,
            Decision::Refuse(Refusal::PropertyRefused { .. })
        ) {
            accepted_bad.push(format!("exfat set non-ASCII {label:?} -> {set_decision:?}"));
        }
        let mkfs_decision = mkfs_label_decision(MkfsKind::Exfat, Some(label));
        if !matches!(
            mkfs_decision,
            Decision::Refuse(Refusal::PropertyRefused { .. })
        ) {
            accepted_bad.push(format!(
                "exfat mkfs non-ASCII {label:?} -> {mkfs_decision:?}"
            ));
        }
    }
    for ch in ['"', '*', '/', ':', '<', '>', '?', '\\', '|'] {
        let label = format!("A{ch}B");
        let set_decision = set_label_decision(exfat, &label);
        if !matches!(
            set_decision,
            Decision::Refuse(Refusal::PropertyRefused { .. })
        ) {
            accepted_bad.push(format!("exfat set bad_char {label:?} -> {set_decision:?}"));
        }
        let mkfs_decision = mkfs_label_decision(MkfsKind::Exfat, Some(&label));
        if !matches!(
            mkfs_decision,
            Decision::Refuse(Refusal::PropertyRefused { .. })
        ) {
            accepted_bad.push(format!(
                "exfat mkfs bad_char {label:?} -> {mkfs_decision:?}"
            ));
        }
    }
    assert!(
        accepted_bad.is_empty(),
        "exfat labels outside printable exfat_bad_char-free ASCII must be refused in both channels:\n{}",
        accepted_bad.join("\n")
    );

    for label in [
        "MY DATA", "A.B", "A+B", "A,B", "A;B", "A=B", "A[B]", "A'Q", "A+B_C.D",
    ] {
        let set_decision = set_label_decision(exfat, label);
        assert!(
            matches!(set_decision, Decision::Execute { .. }),
            "exFAT-legal printable ASCII set label {label:?} must stay accepted: {set_decision:?}"
        );
        let mkfs_decision = mkfs_label_decision(MkfsKind::Exfat, Some(label));
        assert!(
            matches!(mkfs_decision, Decision::Execute { .. }),
            "exFAT-legal printable ASCII mkfs label {label:?} must stay accepted: {mkfs_decision:?}"
        );
    }
    assert!(matches!(
        mkfs_label_decision(MkfsKind::Exfat, Some("ABCDEFGHIJK")),
        Decision::Execute { .. }
    ));
    assert_property_refused(
        &mkfs_label_decision(MkfsKind::Exfat, Some("ABCDEFGHIJKL")),
        "12-character exfat label",
    );
}

#[test]
fn other_filesystems_keep_general_label_rules() {
    let ext = ContentKind::Filesystem(FsKind::Ext);
    for label in ["it's ok", "A.B+C"] {
        assert!(matches!(
            set_label_decision(ext, label),
            Decision::Execute { .. }
        ));
    }
    for label in ["-x", " x", "x ", "none", "NONE", "<none>", "a\nb"] {
        assert_property_refused(
            &set_label_decision(ext, label),
            &format!("ext general rule {label:?}"),
        );
    }
    assert!(matches!(
        set_label_decision(ext, &"x".repeat(16)),
        Decision::Execute { .. }
    ));
    assert_property_refused(
        &set_label_decision(ext, &"x".repeat(17)),
        "17-byte ext label",
    );

    let btrfs = ContentKind::Filesystem(FsKind::Btrfs);
    assert!(matches!(
        set_label_decision(btrfs, "it's ok"),
        Decision::Execute { .. }
    ));
    assert_property_refused(&set_label_decision(btrfs, "none"), "btrfs reserved none");
    assert_property_refused(
        &set_label_decision(btrfs, &"x".repeat(256)),
        "256-byte btrfs label",
    );

    let ntfs = ContentKind::Filesystem(FsKind::Ntfs);
    assert!(matches!(
        set_label_decision(ntfs, "it's ok"),
        Decision::Execute { .. }
    ));
    assert!(matches!(
        set_label_decision(ntfs, &"x".repeat(128)),
        Decision::Execute { .. }
    ));
    assert_property_refused(
        &set_label_decision(ntfs, &"x".repeat(129)),
        "129-unit ntfs label",
    );

    let f2fs = ContentKind::Filesystem(FsKind::F2fs);
    assert!(
        matches!(
            set_label_decision(f2fs, "DATA"),
            Decision::Refuse(Refusal::ContentUnsupported { .. })
        ),
        "f2fs still has no set label capability"
    );
    assert!(matches!(
        mkfs_label_decision(MkfsKind::F2fs, Some(&"x".repeat(512))),
        Decision::Execute { .. }
    ));
    assert_property_refused(
        &mkfs_label_decision(MkfsKind::F2fs, Some(&"x".repeat(513))),
        "513-byte f2fs label",
    );
}

#[test]
fn mkfs_with_label_requires_label_readback_tool_at_decide_time() {
    let content = ContentKind::Filesystem(FsKind::Ext);
    let (mkfs_program, _) = catalog::mkfs_invocation(MkfsKind::Ext4, Some("DATA"))
        .expect("ext4 mkfs invocation exists");
    let (read_program, _, _) = catalog::profile(content)
        .label_readback
        .verified()
        .expect("ext label readback is verified");
    let probe_program = Program::from_kind(ProgramKind::Blkid);
    assert_ne!(read_program, mkfs_program);
    assert_ne!(read_program, probe_program);

    let tools: Vec<(Program, bool)> = Program::ALL
        .iter()
        .map(|program| {
            let available = *program == mkfs_program || *program == probe_program;
            (*program, available)
        })
        .collect();
    let decision = mkfs_label_decision_with_tools(MkfsKind::Ext4, Some("DATA"), tools);
    assert!(
        matches!(
            decision,
            Decision::Refuse(Refusal::ToolMissing { program }) if program == read_program
        ),
        "mkfs with a label must refuse as ToolMissing for the label read-back program {read_program:?}: {decision:?}"
    );
}

#[test]
fn mkfs_without_label_does_not_require_label_readback_tool() {
    let probe_program = Program::from_kind(ProgramKind::Blkid);
    let (mkfs_program, _) =
        catalog::mkfs_invocation(MkfsKind::Ext4, None).expect("ext4 mkfs invocation exists");
    let tools: Vec<(Program, bool)> = Program::ALL
        .iter()
        .map(|program| {
            (
                *program,
                *program == mkfs_program || *program == probe_program,
            )
        })
        .collect();
    let decision = mkfs_label_decision_with_tools(MkfsKind::Ext4, None, tools);
    assert!(
        matches!(decision, Decision::Execute { .. }),
        "mkfs without a label must not require the label read-back program: {decision:?}"
    );
}
