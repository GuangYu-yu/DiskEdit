//! `resize` 的判定：把分区（与其中的文件系统）扩到或缩到请求的终点。
//!
//! 判定层先按锁前现场算出新终点与方向，再决定是否需要文件系统步骤：
//! 扩容时先写表、后扩文件系统；收缩时先缩文件系统、后写表。
//! 表字节由纯核的编辑判据生成，执行层只消费由此得到的写段。

use diskedit_core::fs::ContentKind;

use crate::app::observe::resize::ResizeSnapshot;
use crate::app::observe::table::TableView;

use super::super::plan::model::PartitionGeometry;
use super::super::plan::step::{StepKind, span_sectors};
use super::super::{Decision, OccupancyScope, OccupancySnapshot, Plan, Refusal};

mod filesystem;
mod pv;
mod relocation;
mod table;

pub use filesystem::decide_filesystem;
pub use table::decide;

fn admission(snapshot: &ResizeSnapshot) -> Option<Refusal> {
    if snapshot.is_partition_node {
        return Some(Refusal::PartitionNodeTarget {
            command: "resize".to_owned(),
            target: snapshot.target.display.clone(),
        });
    }
    match &snapshot.view {
        TableView::None => return Some(Refusal::TableMissing),
        TableView::Damaged { why, .. } => {
            return Some(Refusal::TableDamaged { why: why.clone() });
        }
        TableView::Gpt(_) | TableView::Mbr(_) => {}
    }
    crate::app::decide::admission::usage::admit_usage(
        &snapshot.occupancy,
        snapshot.partition_usage.as_ref(),
    )
    .map(crate::app::decide::admission::usage::UsageBlock::into_refusal)
}

fn finish(snapshot: &ResizeSnapshot, plan: Plan, note: String) -> Decision {
    match admit_plan(snapshot, plan) {
        Ok(plan) => Decision::Execute { plan, note },
        Err(refusal) => Decision::Refuse(refusal),
    }
}

/// 计划的最终准入：搬迁分区占用、几何与待续跑记录。
///
/// 正式路径与 dry-run 共用这一份判据；dry-run 只是不返回执行决策，不会因为
/// 预览而少检查一项。
pub(super) fn admit_plan(snapshot: &ResizeSnapshot, plan: Plan) -> Result<Plan, Refusal> {
    for number in plan
        .steps()
        .iter()
        .filter_map(|step| step.kind.relocation_source())
    {
        // 每个搬迁步骤都必须查到对应分区的使用事实；查不到说明采集与计划形态
        // 不一致，按占用读不出拒绝，而不是跳过这项检查。
        let Some(usage) = snapshot
            .relocation_usage
            .iter()
            .find(|usage| usage.number() == number)
        else {
            return Err(Refusal::OccupancyUnknown {
                why: format!("partition {number} is relocated but its usage was not observed"),
            });
        };
        if let Some(refusal) = crate::app::decide::admission::usage::admit_partition_usage(usage)
            .map(crate::app::decide::admission::usage::UsageBlock::into_refusal)
        {
            return Err(refusal);
        }
    }
    let geometry = geometry_snapshot(snapshot, &plan)?;
    let plan = plan
        .with_occupancy(occupancy_snapshot(snapshot))
        .with_geometry(geometry);
    crate::app::decide::admit_prior_plan(&snapshot.prior, plan.request_digest(), || {
        record_path(snapshot)
    })?;
    Ok(plan)
}

fn record_path(snapshot: &ResizeSnapshot) -> String {
    snapshot
        .record
        .file
        .as_ref()
        .map(|path| path.display().to_string())
        .unwrap_or_else(|| "(record path unresolved)".to_owned())
}

/// 本次观察得到的占用现场。
///
/// 整目标占用按目标形态记录；设备形态下所选分区的挂载、swap 与分区设备占用一并
/// 带上，执行层据此逐项重探比对。镜像 PV 的收尾允许 dm 持有的 loop，故用 `TargetLvm`。
fn occupancy_snapshot(snapshot: &ResizeSnapshot) -> OccupancySnapshot {
    let selected = snapshot.selected.as_ref();
    let is_pv = selected.is_some_and(|partition| partition.content == ContentKind::Lvm2Pv);
    let scope = if is_pv && !snapshot.target.kind.is_block_device() {
        OccupancyScope::TargetLvm
    } else {
        OccupancyScope::Target
    };
    let partition = snapshot.partition_usage.as_ref().cloned();
    OccupancySnapshot {
        scope,
        occupancy: snapshot.occupancy.clone(),
        partition,
        extra_partitions: snapshot.relocation_usage.clone(),
    }
}

/// 本次观察得到的受影响分区几何：所选分区，以及计划要搬移/复制的内容源。
///
/// 执行层重读分区表后逐个核对起点与长度；任一不符说明表已被外部改动，写表会让
/// 计划里的新几何覆盖掉别人的改动，因此拒绝。选中的分区或计划声明的数据区间
/// 换不出一个完整几何时，核对凭据不存在，按拒绝处理而不是跳过核对。
fn geometry_snapshot(
    snapshot: &ResizeSnapshot,
    plan: &Plan,
) -> Result<Vec<PartitionGeometry>, Refusal> {
    let sector = snapshot.target.sector_size;
    if sector == 0 {
        return Err(Refusal::GeometryUnknown {
            why: "the target reports no logical sector size".to_owned(),
        });
    }
    let mut out = Vec::new();
    if let Some(selected) = &snapshot.selected {
        let sectors = span_sectors(selected.first_lba, selected.last_lba).ok_or_else(|| {
            Refusal::GeometryUnknown {
                why: format!("partition {} has an inverted LBA span", selected.number),
            }
        })?;
        out.push(PartitionGeometry {
            number: selected.number,
            start_lba: selected.first_lba,
            sectors,
        });
    }
    for step in plan.steps() {
        let geometry = match &step.kind {
            StepKind::MovePartition {
                partition,
                source_lba,
                ..
            } => Some((
                *partition,
                *source_lba,
                step.regions.first().map(|region| region.len() / sector),
            )),
            StepKind::CopyPartition {
                source,
                source_lba,
                sectors,
                ..
            } => Some((*source, *source_lba, Some(*sectors))),
            // 数据步之外的动作不登记几何：其余步骤声明的是表与元数据区间。
            StepKind::Inspect
            | StepKind::Check { .. }
            | StepKind::ListRecords
            | StepKind::VerifyRecord { .. }
            | StepKind::ScanRecords
            | StepKind::WriteTable { .. }
            | StepKind::SetProperty { .. }
            | StepKind::MakeFilesystem { .. }
            | StepKind::GrowFilesystem { .. }
            | StepKind::ShrinkFilesystem { .. }
            | StepKind::RebuildSwap { .. }
            | StepKind::GrowFilesystemOnline { .. }
            | StepKind::ShrinkFilesystemOnline { .. }
            | StepKind::LvmPvShrink { .. }
            | StepKind::LvmGrowChain { .. }
            | StepKind::RefreshKernelView { .. }
            | StepKind::RecoverRecords { .. } => None,
        };
        let Some((number, start_lba, sectors)) = geometry else {
            continue;
        };
        let Some(sectors) = sectors.filter(|sectors| *sectors > 0) else {
            return Err(Refusal::GeometryUnknown {
                why: format!("the planned data step for partition {number} carries no sector span"),
            });
        };
        out.push(PartitionGeometry {
            number,
            start_lba,
            sectors,
        });
    }
    out.sort_by_key(|geometry| geometry.number);
    out.dedup();
    Ok(out)
}

fn unusable(snapshot: &ResizeSnapshot) -> Refusal {
    match &snapshot.view {
        TableView::None => Refusal::TableMissing,
        TableView::Damaged { why, .. } => Refusal::TableDamaged { why: why.clone() },
        TableView::Gpt(_) | TableView::Mbr(_) => Refusal::TableEdit {
            why: "the table bytes could not be read back for editing".to_owned(),
        },
    }
}

fn refuse_selector() -> Refusal {
    Refusal::TableEdit {
        why: "there is no partition to point the selector at".to_owned(),
    }
}

fn refuse(why: &str) -> Decision {
    Decision::Refuse(Refusal::TableEdit {
        why: why.to_owned(),
    })
}

/// 尺寸请求越出表可以表达的区间：拒绝写表，退出码 3（不是用法错误）。
fn beyond_table(why: impl Into<String>) -> Refusal {
    Refusal::TableEdit { why: why.into() }
}
