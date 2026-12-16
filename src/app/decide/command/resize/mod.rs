//! `resize` 的判定：把分区（与其中的文件系统）扩到或缩到请求的终点。
//!
//! 判定层先按锁前现场算出新终点与方向，再决定是否需要文件系统步骤：
//! 扩容时先写表、后扩文件系统；收缩时先缩文件系统、后写表。
//! 表字节由纯核的编辑判据生成，执行层只消费由此得到的写段。

use diskedit_core::fs::ContentKind;

use crate::app::observe::ResizeRequest;
use crate::app::observe::resize::ResizeSnapshot;
use crate::app::observe::table::TableView;

use super::super::plan::model::PartitionGeometry;
use super::super::plan::step::{StepKind, sectors_exact, span_sectors};
use super::super::report_value::{Report, ResizePreview};
use super::super::{
    Decision, GeometryExpectation, OccupancyScope, OccupancySnapshot, Plan, Refusal, Step,
    WriteContext,
};

mod filesystem;
mod pv;
mod relocation;
mod resume;
mod table;

pub use filesystem::decide_filesystem;
pub use table::decide;

/// 与表形态直接相关的拒绝；任何 resize 分支（含 superfloppy）都先经过这里。
///
/// `TableView::None` 不在这里拒绝：无表目标的几何由 superfloppy 分支处理，
/// 分区节点、整盘占用与分区占用集仍由 [`admission`] 统一判定。
fn table_admission(snapshot: &ResizeSnapshot) -> Option<Refusal> {
    if snapshot.is_partition_node {
        return Some(Refusal::PartitionNodeTarget {
            command: "resize".to_owned(),
            target: snapshot.target.display.clone(),
        });
    }
    match &snapshot.view {
        TableView::None => {}
        TableView::Damaged { why, .. } => {
            return Some(Refusal::TableDamaged { why: why.clone() });
        }
        TableView::Gpt(_) | TableView::Mbr(_) => {
            if let Some(why) = snapshot.view.write_blocker() {
                return Some(Refusal::TableDamaged { why });
            }
        }
    }
    None
}

fn admission(snapshot: &ResizeSnapshot) -> Option<Refusal> {
    if let Some(refusal) = table_admission(snapshot) {
        return Some(refusal);
    }
    if let Some(block) = crate::app::decide::admission::usage::admit_usage(
        &snapshot.occupancy,
        snapshot.partition_usage.as_ref(),
    ) {
        return Some(block.into_refusal());
    }
    if let Err(block) = crate::app::decide::admission::usage::admit_table_partition_usage_set(
        &snapshot.table_partitions,
        None,
    ) {
        return Some(block.into_refusal());
    }
    None
}

/// 分区几何路径的唯一执行计划完成点：普通表、在线、PV、续跑与 superfloppy
/// 都在最终准入后经过这里，`--dry-run` 只返回预览，只有非 dry-run 才产出
/// [`Decision::Execute`]。`--fs-only`/挂载点形态走 `filesystem` 子模块的
/// `command_fs::finish`，其入口 [`decide_filesystem`] 先拒绝 `--dry-run`。
fn finish(
    snapshot: &ResizeSnapshot,
    resize: &ResizeRequest,
    plan: Plan,
    preview: ResizePreview,
    note: String,
) -> Decision {
    let plan = match admit_plan(snapshot, plan) {
        Ok(plan) => plan,
        Err(refusal) => return Decision::Refuse(refusal),
    };
    if resize.dry_run {
        return crate::app::decide::report_value::decision(
            Report::Resize(preview),
            vec![Step::new(StepKind::Inspect, Vec::new())],
        );
    }
    Decision::Execute { plan, note }
}

/// 计划的最终准入：搬迁分区占用与待续跑记录；几何已在构造时绑定。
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
    Ok(plan)
}

fn write_snapshot(
    snapshot: &ResizeSnapshot,
    digest: [u8; 32],
) -> Result<diskedit_core::table::TableSnapshot, Refusal> {
    let regions = crate::app::observe::new::stamp_regions(
        snapshot.target.bytes,
        snapshot.target.sector_size,
        &snapshot.view,
    )
    .map_err(|error| Refusal::GeometryUnknown {
        why: error.to_string(),
    })?;
    Ok(diskedit_core::table::TableSnapshot::from_digest(
        digest, regions,
    ))
}

/// 把完整现场快照绑定到 resize 写计划；必须在计划构造时调用。
pub(super) fn write_plan(
    snapshot: &ResizeSnapshot,
    steps: Vec<Step>,
    identity: crate::app::decide::WriteIdentity,
    stamp: [u8; 32],
) -> Result<Plan, Refusal> {
    write_plan_with_geometry(snapshot, steps, identity, stamp, false)
}

/// `table_satisfied` 只用于内容步骤续跑：当前表本身就是请求目标，
/// 首个内容阶段不得再按“计划前旧几何”要求表摘要和旧分区长度。
fn write_content_resume_plan(
    snapshot: &ResizeSnapshot,
    steps: Vec<Step>,
    identity: crate::app::decide::WriteIdentity,
    stamp: [u8; 32],
) -> Result<Plan, Refusal> {
    write_plan_with_geometry(snapshot, steps, identity, stamp, true)
}

fn write_plan_with_geometry(
    snapshot: &ResizeSnapshot,
    steps: Vec<Step>,
    identity: crate::app::decide::WriteIdentity,
    stamp: [u8; 32],
    table_satisfied: bool,
) -> Result<Plan, Refusal> {
    let geometry = geometry_snapshot_for_steps(snapshot, &steps)?;
    let planned_sector = snapshot
        .view
        .sector_size()
        .unwrap_or(snapshot.target.sector_size);
    let geometry = if table_satisfied {
        GeometryExpectation::TableAlreadySatisfied(planned_sector, geometry)
    } else if snapshot.view.partitions().is_empty() && snapshot.whole_content.is_some() {
        GeometryExpectation::NotApplicable
    } else {
        GeometryExpectation::Compare(planned_sector, geometry)
    };
    let context = WriteContext::new(
        write_snapshot(snapshot, stamp)?,
        occupancy_snapshot(snapshot, &steps)?,
        geometry,
    );
    // 阶段摘要只由当前 steps 与身份计算；完整计划里的内容步骤子序列和续跑时
    // `grow_remaining` 生成的单步都经过这里，不使用任何记录值覆盖。
    let stage_digest =
        crate::app::decide::plan::digest::stage_request_digest(identity.inner(), &steps);
    let original_digest = if table_satisfied
        && matches!(snapshot.prior, crate::app::observe::PriorState::Present(_))
    {
        if resume::table_preimage_needs_replay(&snapshot.prior) {
            return Err(Refusal::RecoveryRefused {
                why: "the table write still has an uncommitted preimage; run `diskedit replay` \
                      to finish and clear the table transaction, then rerun this resize to \
                      continue the filesystem or PV stage"
                    .to_owned(),
            });
        }
        // `grow_remaining` 已先把终态与不可读记录交给 `prior_admission`；走到
        // 这里的 Present 是 pending。缺少附件、附件不符或目标不符都不得回退到
        // “记录体恰好等于当前单步摘要”的普通准入——旧记录同样必须拒绝。
        Some(
            resume::prior_content_authorization(
                &snapshot.prior,
                &steps,
                identity.inner(),
                stage_digest,
            )
            .ok_or_else(|| Refusal::RecordConflict {
                path: record_path(snapshot),
            })?,
        )
    } else {
        None
    };
    let mut plan = match original_digest {
        Some(original) => {
            Plan::write_stage_resume(steps, identity, context, original, stage_digest)?
        }
        None => Plan::write(steps, identity, context)?,
    };
    let resumed = crate::app::decide::admit_prior_plan_with_stage(
        &snapshot.prior,
        plan.request_digest(),
        snapshot.target.identity,
        plan.record_original_digest(),
        plan.stage_resume_digest(),
        || record_path(snapshot),
    )?;
    if resumed {
        plan.mark_resumed_scene();
    }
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

pub(super) fn existing_record_blocks_noop(snapshot: &ResizeSnapshot) -> Option<Decision> {
    crate::app::decide::existing_record_blocks_noop(
        &snapshot.prior,
        snapshot.target.identity,
        || record_path(snapshot),
    )
}

/// 本次观察得到的占用现场。
///
/// 整目标占用按目标形态记录；设备形态下所选分区的挂载、swap 与分区设备占用一并
/// 带上，执行层据此逐项重探比对。镜像 PV 的收尾允许 dm 持有的 loop，故用 `TargetLvm`。
fn occupancy_snapshot(
    snapshot: &ResizeSnapshot,
    steps: &[Step],
) -> Result<OccupancySnapshot, Refusal> {
    let selected = snapshot.selected.as_ref();
    let is_pv = selected.is_some_and(|partition| partition.content == ContentKind::Lvm2Pv);
    let scope = if is_pv && !snapshot.target.kind.is_block_device() {
        OccupancyScope::TargetLvm
    } else {
        OccupancyScope::Target
    };
    let partition = snapshot.partition_usage.as_ref().cloned();
    let writes_table = steps
        .iter()
        .any(|step| matches!(step.kind, StepKind::WriteTable { .. }));
    // 表写的执行期重探覆盖完整全集；纯内容续跑只需要原有搬迁分区列表。
    let extra_partitions = if writes_table {
        match &snapshot.table_partitions {
            crate::app::observe::Probe::Known(partitions) => partitions.clone(),
            crate::app::observe::Probe::Unknown { why } => {
                return Err(Refusal::OccupancyUnknown {
                    why: format!("the target's partition usage is incomplete: {why}"),
                });
            }
        }
    } else {
        snapshot.relocation_usage.clone()
    };
    Ok(OccupancySnapshot {
        scope,
        occupancy: snapshot.occupancy.clone(),
        partition,
        extra_partitions,
    })
}

/// 本次观察得到的受影响分区几何：所选分区，以及计划要搬移/复制的内容源。
///
/// 执行层重读分区表后逐个核对起点与长度；任一不符说明表已被外部改动，写表会让
/// 计划里的新几何覆盖掉别人的改动，因此拒绝。选中的分区或计划声明的数据区间
/// 换不出一个完整几何时，核对凭据不存在，按拒绝处理而不是跳过核对。
fn geometry_snapshot_for_steps(
    snapshot: &ResizeSnapshot,
    steps: &[Step],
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
    for step in steps {
        let geometry = match &step.kind {
            StepKind::MovePartition {
                partition,
                source_lba,
                ..
            } => {
                let sectors = step
                    .regions
                    .first()
                    .map(|region| {
                        sectors_exact(region.len(), sector).map_err(|error| {
                            Refusal::GeometryUnknown {
                                why: format!(
                                    "the move region for partition {partition} is not sector-aligned: {error}"
                                ),
                            }
                        })
                    })
                    .transpose()?;
                Some((*partition, *source_lba, sectors))
            }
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
