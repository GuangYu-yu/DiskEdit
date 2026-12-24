//! 计划构造的步骤次序、表段边界与数据目标几何。
//!
//! 这些用例只走公开的 `Plan::write` 构造口；非法计划必须在确认与执行之前拒绝。

use diskedit::app::decide::RecordBinding;
use diskedit::app::decide::plan::step::TableSegment;
use diskedit::app::decide::{
    GeometryExpectation, OccupancyScope, OccupancySnapshot, Plan, Refusal, Step, StepKind,
    TableWriteIntent, WriteContext,
};
use diskedit::app::observe::TableFormat;
use diskedit::platform::Occupancy;
use diskedit_core::fingerprint::Fingerprint;
use diskedit_core::fs::FsKind;
use diskedit_core::region::Region;

fn identity() -> diskedit_core::fingerprint::StrongFingerprint {
    Fingerprint::strong([0x31; 32])
        .try_strong()
        .expect("强身份")
}

fn context() -> WriteContext {
    let snapshot = diskedit_core::table::TableSnapshot::from_digest(
        [0; 32],
        vec![Region::sized(0, 512).expect("表区")],
    );
    WriteContext::new(
        snapshot,
        OccupancySnapshot {
            scope: OccupancyScope::Target,
            occupancy: Occupancy::Idle,
            partition: None,
            extra_partitions: Vec::new(),
        },
        GeometryExpectation::NotApplicable(512),
    )
}

fn region(start: u64, sectors: u64) -> Region {
    Region::sized(start * 512, sectors * 512).expect("区间可构造")
}

fn table_step(start_lba: u64, sectors: u64) -> Step {
    let region = region(start_lba, sectors);
    Step::new(
        StepKind::WriteTable {
            format: TableFormat::Gpt,
            intent: TableWriteIntent::Edit,
            segment_size: 512,
            stamp: [0; 32],
            segments: vec![TableSegment {
                region,
                bytes: vec![0; (sectors * 512) as usize],
            }],
        },
        vec![region],
    )
}

fn grow_step() -> Step {
    Step::new(
        StepKind::GrowFilesystem {
            partition: 1,
            filesystem: FsKind::Ext,
            bytes: 4 * 512,
        },
        vec![region(100, 4)],
    )
}

fn shrink_step() -> Step {
    Step::new(
        StepKind::ShrinkFilesystem {
            partition: 1,
            filesystem: FsKind::Ext,
            bytes: 4 * 512,
        },
        vec![region(100, 4)],
    )
}

fn lvm_grow_step() -> Step {
    Step::new(
        StepKind::LvmGrowChain {
            partition: 2,
            start_bytes: 200 * 512,
            old_bytes: 2 * 512,
            new_bytes: 4 * 512,
            lv_target: None,
        },
        vec![region(200, 4)],
    )
}

fn move_step(partition: u32, source_lba: u64, offset: i64, target_lba: u64) -> Step {
    Step::new(
        StepKind::MovePartition {
            partition,
            source_lba,
            offset_sectors: offset,
            chunk: 512,
            ntfs_hidden: false,
        },
        vec![region(target_lba, 4)],
    )
}

fn refresh_step() -> Step {
    Step::new(
        StepKind::RefreshKernelView {
            disk: std::path::PathBuf::from("/dev/sda"),
            partition: 1,
            start_bytes: 0,
            bytes: 512,
        },
        Vec::new(),
    )
}

fn online_shrink_step() -> Step {
    Step::new(
        StepKind::ShrinkFilesystemOnline {
            mount_point: std::path::PathBuf::from("/mnt"),
            device: std::path::PathBuf::from("/dev/sda1"),
            disk: std::path::PathBuf::from("/dev/sda"),
            partition: 1,
            filesystem: FsKind::Btrfs,
            bytes: 4 * 512,
        },
        vec![region(100, 4)],
    )
}

fn assert_incompatible(steps: Vec<Step>) {
    let refusal = Plan::write(steps, identity(), context())
        .expect_err("执行器不会消费的步骤组合不得通过 Plan::write");
    assert!(
        matches!(refusal, Refusal::PlanIncompatibleSteps { .. }),
        "实际拒绝：{refusal:?}"
    );
}

#[test]
fn overlapping_move_target_is_refused_at_construction() {
    let first = move_step(1, 100, 10, 110);
    let second = move_step(2, 200, -89, 111);
    let refusal = Plan::write(vec![first, second], identity(), context())
        .expect_err("两个搬移目标相交的计划不得构造成功");
    assert!(
        matches!(refusal, Refusal::PlanDataTargetOverlap { .. }),
        "实际拒绝：{refusal:?}"
    );
}

#[test]
fn reversed_grow_chain_is_refused_at_construction() {
    let refusal = Plan::write(vec![grow_step(), table_step(0, 1)], identity(), context())
        .expect_err("先扩文件系统再写表违反扩容次序");
    assert!(matches!(
        refusal,
        Refusal::PlanStepOrder {
            before: "WriteTable",
            after: "GrowFilesystem"
        }
    ));
}

#[test]
fn overlapping_or_misstated_table_segments_are_refused() {
    let first = region(0, 1);
    let second = region(0, 2);
    let overlapping = Step::new(
        StepKind::WriteTable {
            format: TableFormat::Gpt,
            intent: TableWriteIntent::Edit,
            segment_size: 512,
            stamp: [0; 32],
            segments: vec![
                TableSegment {
                    region: first,
                    bytes: vec![0; 512],
                },
                TableSegment {
                    region: second,
                    bytes: vec![0; 1024],
                },
            ],
        },
        vec![first, second],
    );
    assert!(matches!(
        Plan::write(vec![overlapping], identity(), context()),
        Err(Refusal::PlanInvalidTableSegments { .. })
    ));

    let short_region = region(0, 1);
    let short = Step::new(
        StepKind::WriteTable {
            format: TableFormat::Gpt,
            intent: TableWriteIntent::Edit,
            segment_size: 512,
            stamp: [0; 32],
            segments: vec![TableSegment {
                region: short_region,
                bytes: vec![0; 511],
            }],
        },
        vec![short_region],
    );
    assert!(matches!(
        Plan::write(vec![short], identity(), context()),
        Err(Refusal::PlanInvalidTableSegments { .. })
    ));
}

#[test]
fn existing_legal_orders_still_construct() {
    let table = table_step(0, 1);
    let data = move_step(1, 100, 10, 110);
    Plan::write(vec![data, table.clone()], identity(), context()).expect("搬迁数据先于表提交");

    let shrink_region = region(100, 4);
    let shrink = Step::new(
        StepKind::ShrinkFilesystem {
            partition: 1,
            filesystem: FsKind::Ext,
            bytes: 4 * 512,
        },
        vec![shrink_region],
    );
    Plan::write(vec![shrink, table.clone()], identity(), context()).expect("离线收缩先于表提交");

    Plan::write(vec![table, grow_step()], identity(), context()).expect("扩容先写表再扩文件系统");
}

#[test]
fn offline_table_grow_filesystem_and_lvm_chain_construct() {
    let plan = Plan::write(
        vec![table_step(0, 1), grow_step(), lvm_grow_step()],
        identity(),
        context(),
    )
    .expect("离线扩容按写表、扩文件系统、LVM 链执行，且不需要内核视图步");
    assert_eq!(plan.steps().len(), 3);
}

#[test]
fn shrink_filesystem_after_table_is_refused_at_construction() {
    let refusal = Plan::write(vec![table_step(0, 1), shrink_step()], identity(), context())
        .expect_err("先提交新分区边界再缩文件系统会切掉文件系统数据");
    assert!(matches!(
        refusal,
        Refusal::PlanStepOrder {
            before: "ShrinkFilesystem",
            after: "WriteTable"
        }
    ));
}

#[test]
fn a_data_step_without_its_table_commit_is_not_a_plan() {
    let data = move_step(1, 100, 10, 110);
    let refusal = Plan::write(vec![data], identity(), context())
        .expect_err("没有表提交的数据步会被 relocate 执行器拒绝");
    assert!(matches!(refusal, Refusal::PlanIncompatibleSteps { .. }));
}

#[test]
fn recovery_does_not_share_a_plan_with_target_stages() {
    let recovery = Step::new(
        StepKind::RecoverRecords {
            mode: diskedit::app::observe::RecoverMode::Undo,
        },
        Vec::new(),
    );
    let table = table_step(0, 1);
    assert!(matches!(
        Plan::recover_write(
            vec![recovery, table],
            identity(),
            RecordBinding::new(identity().inner(), b"record", Vec::new()),
        ),
        Err(Refusal::PlanIncompatibleSteps { .. })
    ));
}

#[test]
fn online_and_lvm_orders_match_the_existing_constructors() {
    use std::path::PathBuf;

    let table = table_step(0, 1);
    let refresh = Step::new(
        StepKind::RefreshKernelView {
            disk: PathBuf::from("/dev/sda"),
            partition: 1,
            start_bytes: 0,
            bytes: 512,
        },
        Vec::new(),
    );
    let online_shrink = Step::new(
        StepKind::ShrinkFilesystemOnline {
            mount_point: PathBuf::from("/mnt"),
            device: PathBuf::from("/dev/sda1"),
            disk: PathBuf::from("/dev/sda"),
            partition: 1,
            filesystem: FsKind::Btrfs,
            bytes: 4 * 512,
        },
        vec![region(100, 4)],
    );
    Plan::write(
        vec![online_shrink, table.clone(), refresh.clone()],
        identity(),
        context(),
    )
    .expect("在线收缩先于表与内核视图");

    let online_grow = Step::new(
        StepKind::GrowFilesystemOnline {
            mount_point: PathBuf::from("/mnt"),
            device: PathBuf::from("/dev/sda1"),
            disk: PathBuf::from("/dev/sda"),
            partition: 1,
            filesystem: FsKind::Ext,
            bytes: 4 * 512,
        },
        vec![region(100, 4)],
    );
    Plan::write(
        vec![table.clone(), refresh.clone(), online_grow],
        identity(),
        context(),
    )
    .expect("在线扩容先表、再内核视图、最后文件系统");

    let lvm_grow = Step::new(
        StepKind::LvmGrowChain {
            partition: 1,
            start_bytes: 100 * 512,
            old_bytes: 512,
            new_bytes: 1024,
            lv_target: None,
        },
        vec![region(100, 2)],
    );
    Plan::write(vec![table, refresh, lvm_grow], identity(), context())
        .expect("PV 增长链在表与内核视图之后");
}

#[test]
fn pv_online_rejects_a_data_step_that_dispatch_would_skip() {
    assert_incompatible(vec![
        move_step(1, 100, 10, 110),
        table_step(0, 1),
        refresh_step(),
        lvm_grow_step(),
    ]);
}

#[test]
fn pv_online_rejects_a_filesystem_step_that_dispatch_would_skip() {
    assert_incompatible(vec![
        table_step(0, 1),
        refresh_step(),
        lvm_grow_step(),
        grow_step(),
    ]);
}

#[test]
fn pv_online_rejects_pv_shrink_dispatched_after_table_commit() {
    let pv_shrink = Step::new(
        StepKind::LvmPvShrink {
            partition: 1,
            start_bytes: 0,
            bytes: 4 * 512,
        },
        vec![region(100, 4)],
    );
    assert_incompatible(vec![pv_shrink, table_step(0, 1), refresh_step()]);
}

#[test]
fn offline_grow_fs_lvm_chain_remains_accepted_by_shape_whitelist() {
    Plan::write(
        vec![table_step(0, 1), grow_step(), lvm_grow_step()],
        identity(),
        context(),
    )
    .expect("离线扩容执行器依次执行表、文件系统与 LVM 步");
}

#[test]
fn online_shrink_chain_remains_accepted_by_shape_whitelist() {
    Plan::write(
        vec![online_shrink_step(), table_step(0, 1), refresh_step()],
        identity(),
        context(),
    )
    .expect("在线收缩执行器依次执行文件系统、表与内核视图步");
}

#[test]
fn pv_online_grow_chain_remains_accepted_by_shape_whitelist() {
    Plan::write(
        vec![table_step(0, 1), refresh_step(), lvm_grow_step()],
        identity(),
        context(),
    )
    .expect("在线 PV 执行器依次执行表、内核视图与 LVM 增长链");
}

#[test]
fn adjacent_declared_regions_cover_one_table_segment_as_a_union() {
    let segment_region = region(0, 2);
    let first = region(0, 1);
    let second = region(1, 1);
    let step = Step::new(
        StepKind::WriteTable {
            format: TableFormat::Gpt,
            intent: TableWriteIntent::Edit,
            segment_size: 512,
            stamp: [0; 32],
            segments: vec![TableSegment {
                region: segment_region,
                bytes: vec![0; 1024],
            }],
        },
        vec![first, second],
    );
    Plan::write(vec![step], identity(), context())
        .expect("声明区间的并集完整覆盖写段即可，不要求单个区间包含整段");
}

#[test]
fn content_geometry_is_checked_after_step_order_for_every_write_constructor() {
    use std::path::PathBuf;

    let table = table_step(0, 1);
    let refresh = refresh_step();

    let offline_grow = Step::new(
        StepKind::GrowFilesystem {
            partition: 1,
            filesystem: FsKind::Ext,
            bytes: 3 * 512,
        },
        vec![region(100, 4)],
    );
    let refusal = Plan::write(
        vec![table_step(0, 1), offline_grow.clone()],
        identity(),
        context(),
    )
    .expect_err("显式 bytes 与 region 不一致必须在构造期拒绝");
    assert!(
        matches!(refusal, Refusal::PlanIncompatibleSteps { .. })
            && refusal.describe().contains("invalid content geometry")
    );

    let online_grow = Step::new(
        StepKind::GrowFilesystemOnline {
            mount_point: PathBuf::from("/mnt"),
            device: PathBuf::from("/dev/sda1"),
            disk: PathBuf::from("/dev/sda"),
            partition: 1,
            filesystem: FsKind::Ext,
            bytes: 3 * 512,
        },
        vec![region(100, 4)],
    );
    let refusal = Plan::write(
        vec![table_step(0, 1), refresh_step(), online_grow.clone()],
        identity(),
        context(),
    )
    .expect_err("在线 grow 的授权长度必须自洽");
    assert!(
        matches!(refusal, Refusal::PlanIncompatibleSteps { .. })
            && refusal.describe().contains("invalid content geometry")
    );

    let pv_grow = Step::new(
        StepKind::LvmGrowChain {
            partition: 1,
            start_bytes: 0,
            old_bytes: 512,
            new_bytes: 4 * 512,
            lv_target: None,
        },
        vec![region(100, 4)],
    );
    let refusal = Plan::write(vec![table, refresh, pv_grow.clone()], identity(), context())
        .expect_err("PV online 的 start_bytes 与 region 不一致必须在构造期拒绝");
    assert!(
        matches!(refusal, Refusal::PlanIncompatibleSteps { .. })
            && refusal.describe().contains("invalid content geometry")
    );

    let refusal = Plan::write(vec![online_grow], identity(), context())
        .expect_err("Plan::write 也必须执行同一几何不变量");
    assert!(
        matches!(refusal, Refusal::PlanIncompatibleSteps { .. })
            && refusal.describe().contains("invalid content geometry")
    );

    // 保留前面的合法次序断言，避免把 order 错误误当成 geometry 覆盖。
    assert!(matches!(
        Plan::write(vec![grow_step(), table_step(0, 1)], identity(), context(),),
        Err(Refusal::PlanStepOrder { .. })
    ));
}

#[test]
fn copy_partition_fields_must_match_its_declared_target_region() {
    let target = region(110, 4);
    let copy = Step::new(
        StepKind::CopyPartition {
            source: 1,
            source_lba: 100,
            start_lba: 111,
            sectors: 4,
            chunk: 512,
            ntfs_hidden: false,
        },
        vec![target],
    );
    let refusal = Plan::write(vec![copy, table_step(0, 1)], identity(), context())
        .expect_err("copy 的 start_lba 与声明目标区间不一致必须在构造期拒绝");
    assert!(
        matches!(refusal, Refusal::PlanIncompatibleSteps { .. }),
        "实际拒绝：{refusal:?}"
    );

    let wrong_length = Step::new(
        StepKind::CopyPartition {
            source: 1,
            source_lba: 100,
            start_lba: 110,
            sectors: 5,
            chunk: 512,
            ntfs_hidden: false,
        },
        vec![target],
    );
    let refusal = Plan::write(vec![wrong_length, table_step(0, 1)], identity(), context())
        .expect_err("copy 的 sectors 与声明目标区间不一致必须在构造期拒绝");
    assert!(
        matches!(refusal, Refusal::PlanIncompatibleSteps { .. }),
        "实际拒绝：{refusal:?}"
    );
}

#[test]
fn move_partition_source_offset_and_target_must_belong_together() {
    let mismatched = move_step(1, 100, 10, 111);
    let refusal = Plan::write(vec![mismatched, table_step(0, 1)], identity(), context())
        .expect_err("MovePartition 的 source_lba 加位移必须等于目标区间起点");
    assert!(
        matches!(refusal, Refusal::PlanIncompatibleSteps { .. }),
        "实际拒绝：{refusal:?}"
    );

    let zero_shift = Step::new(
        StepKind::MovePartition {
            partition: 1,
            source_lba: 100,
            offset_sectors: 0,
            chunk: 512,
            ntfs_hidden: false,
        },
        vec![region(100, 4)],
    );
    let refusal = Plan::write(vec![zero_shift, table_step(0, 1)], identity(), context())
        .expect_err("零位移搬移不是合法数据步");
    assert!(
        matches!(refusal, Refusal::PlanIncompatibleSteps { .. }),
        "实际拒绝：{refusal:?}"
    );

    let source_mismatch = Step::new(
        StepKind::MovePartition {
            partition: 1,
            source_lba: 99,
            offset_sectors: 11,
            chunk: 512,
            ntfs_hidden: false,
        },
        vec![region(100, 4), region(110, 4)],
    );
    let refusal = Plan::write(
        vec![source_mismatch, table_step(0, 1)],
        identity(),
        context(),
    )
    .expect_err("显式声明的源区间必须与 source_lba 一致");
    assert!(
        matches!(refusal, Refusal::PlanIncompatibleSteps { .. }),
        "实际拒绝：{refusal:?}"
    );
}

#[test]
fn table_segment_outside_declared_regions_is_refused_before_execution() {
    let segment_region = region(0, 2);
    let declared = region(0, 1);
    let step = Step::new(
        StepKind::WriteTable {
            format: TableFormat::Gpt,
            intent: TableWriteIntent::Edit,
            segment_size: 512,
            stamp: [0; 32],
            segments: vec![TableSegment {
                region: segment_region,
                bytes: vec![0; 1024],
            }],
        },
        vec![declared],
    );
    let refusal = Plan::write(vec![step], identity(), context())
        .expect_err("写段超出声明区间时必须在构造期拒绝");
    assert!(
        matches!(refusal, Refusal::PlanInvalidTableSegments { .. }),
        "实际拒绝：{refusal:?}"
    );
}

#[test]
fn plan_write_refuses_recovery_shape_steps() {
    use diskedit::app::observe::RecoverMode;

    let recovery = Step::new(
        StepKind::RecoverRecords {
            mode: RecoverMode::Undo,
        },
        Vec::new(),
    );
    let refusal = Plan::write(vec![recovery.clone()], identity(), context())
        .expect_err("Plan::write 不得构造带 Recovery 执行形态的计划，恢复必须走记录链构造口");
    assert!(
        matches!(refusal, Refusal::PlanIncompatibleSteps { .. }),
        "Recovery shape 组合应报 PlanIncompatibleSteps：{refusal:?}"
    );

    let recover = Plan::recover_write(
        vec![recovery],
        identity(),
        RecordBinding::new(identity().inner(), b"record", Vec::new()),
    );
    assert!(
        recover.is_ok(),
        "记录链恢复构造口自身仍应能构造 Recovery 计划：{:?}",
        recover.err()
    );
}
