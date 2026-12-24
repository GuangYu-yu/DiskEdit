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

/// 判定 `resize`；内容或几何的早期准入拒绝不隐去盘上已有的未收尾恢复记录。
pub fn decide(snapshot: &ResizeSnapshot, request: &crate::app::observe::Request) -> Decision {
    let prior = super::super::prior_admission(&snapshot.prior, || record_path(snapshot));
    let decision = table::decide(snapshot, request);
    super::super::with_prior_record_context(
        prior,
        snapshot.record.bytes.as_deref(),
        snapshot.target.bytes,
        &record_path(snapshot),
        decision,
    )
}

/// 判定 `resize --fs-only` 与挂载文件系统；同样附带未收尾记录上下文。
pub fn decide_filesystem(
    snapshot: &crate::app::observe::FilesystemSnapshot,
    request: &crate::app::observe::Request,
) -> Decision {
    let path = super::filesystem::record_path(snapshot);
    let prior = super::super::prior_admission(&snapshot.prior, || path.clone());
    let decision = filesystem::decide_filesystem(snapshot, request);
    super::super::with_prior_record_context(
        prior,
        snapshot.record.bytes.as_deref(),
        snapshot.target.bytes,
        &path,
        decision,
    )
}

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
    crate::app::decide::admission::table::admit_table_write(
        &snapshot.view,
        &snapshot.table_partitions,
    )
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
    if let Some(program) = super::super::plan::step::missing_step_program_with_carrier(
        plan.steps(),
        &snapshot.tools,
        &snapshot.carrier,
    ) {
        return Decision::Refuse(Refusal::ToolMissing { program });
    }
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

/// 把完整现场快照绑定到 resize 写计划；必须在计划构造时调用。
pub(super) fn write_plan(
    snapshot: &ResizeSnapshot,
    steps: Vec<Step>,
    identity: crate::app::decide::WriteIdentity,
) -> Result<Plan, Refusal> {
    write_plan_with_geometry(snapshot, steps, identity, false)
}

/// `table_satisfied` 只用于内容步骤续跑：当前表本身就是请求目标，
/// 首个内容阶段不得再按“计划前旧几何”要求表摘要和旧分区长度。
fn write_content_resume_plan(
    snapshot: &ResizeSnapshot,
    steps: Vec<Step>,
    identity: crate::app::decide::WriteIdentity,
) -> Result<Plan, Refusal> {
    write_plan_with_geometry(snapshot, steps, identity, true)
}

fn write_plan_with_geometry(
    snapshot: &ResizeSnapshot,
    steps: Vec<Step>,
    identity: crate::app::decide::WriteIdentity,
    table_satisfied: bool,
) -> Result<Plan, Refusal> {
    let geometry = geometry_snapshot_for_steps(snapshot, &steps)?;
    let planned_sector = snapshot.target.sector_size();
    let geometry = if table_satisfied {
        GeometryExpectation::TableAlreadySatisfied(planned_sector, geometry)
    } else if snapshot.view.partitions().is_empty() && snapshot.whole_content.is_some() {
        GeometryExpectation::NotApplicable(planned_sector)
    } else {
        GeometryExpectation::Compare(planned_sector, geometry)
    };
    let context = WriteContext::new(
        snapshot.pre_write_table_stamp(),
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
            return Err(table_preimage_replay_refusal());
        }
        // `grow_remaining` 已先把终态与不可读记录交给 `prior_admission`；走到
        // 这里的 Present 是 pending。缺少附件、附件不符或目标不符的记录都不得回退到
        // “记录体恰好等于当前单步摘要”的普通准入，必须拒绝。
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
        let Some(bytes) = snapshot.record.bytes.as_deref() else {
            return Err(Refusal::RecordConflict {
                path: record_path(snapshot),
            });
        };
        plan.mark_resumed_scene(bytes);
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

/// 原始 `resize` 请求的规范摘要：只编码用户给出的原意，不含当前盘面尺寸。
fn request_digest(resize: &ResizeRequest, partition: u32, sector_size: u64) -> [u8; 32] {
    use crate::app::observe::{PartitionSelector, SizeSpec};
    use diskedit_core::record::seal;

    seal::digest(b"diskedit/resize-request/v1", |encoder| {
        encoder.u32(partition);
        encoder.u64(sector_size);
        match &resize.partition {
            None => encoder.u8(0),
            Some(PartitionSelector::Number(number)) => {
                encoder.u8(1);
                encoder.u32(*number);
            }
            Some(PartitionSelector::Last) => encoder.u8(2),
        }
        match &resize.size {
            None => encoder.u8(0),
            Some(SizeSpec::Grow) => encoder.u8(1),
            Some(SizeSpec::Absolute(bytes)) => {
                encoder.u8(2);
                encoder.u64(*bytes);
            }
            Some(SizeSpec::Delta { grow, bytes }) => {
                encoder.u8(3);
                encoder.u8(u8::from(*grow));
                encoder.u64(*bytes);
            }
            Some(SizeSpec::Percent { grow, num, denom }) => {
                encoder.u8(4);
                encoder.u8(u8::from(*grow));
                encoder.u64(*num);
                encoder.u64(*denom);
            }
        }
        match resize.end {
            Some(end) => {
                encoder.u8(1);
                encoder.u64(end);
            }
            None => encoder.u8(0),
        }
        encoder.u8(u8::from(resize.grow_to_end));
        match resize.align {
            Some(align) => {
                encoder.u8(1);
                encoder.u64(align);
            }
            None => encoder.u8(0),
        }
        encoder.u8(u8::from(resize.allow_move));
        match resize.chunk {
            Some(chunk) => {
                encoder.u8(1);
                encoder.u64(chunk);
            }
            None => encoder.u8(0),
        }
        encoder.u8(u8::from(resize.grow_lv));
        match &resize.lv {
            Some(lv) => {
                encoder.u8(1);
                encoder.field(lv.as_bytes());
            }
            None => encoder.u8(0),
        }
        encoder.u8(u8::from(resize.no_fs));
        encoder.u8(u8::from(resize.fs_only));
    })
}

/// 读取已有记录中的阶段意图绑定，并在同一 `argv` 的绝对目标已被表提交满足时
/// 返回绑定的终点；不同请求、表尚未提交或没有绑定都返回 `None` 交回正常判定。
pub(super) fn bound_resize_target(
    snapshot: &ResizeSnapshot,
    resize: &ResizeRequest,
    partition: u32,
    start_lba: u64,
    old_end_lba: u64,
    current_bytes: u64,
    sector: u64,
) -> Result<Option<u64>, Refusal> {
    let crate::app::observe::PriorState::Present(record) = &snapshot.prior else {
        return Ok(None);
    };
    if !record.pending
        || !crate::app::decide::prior_target_matches(record, snapshot.target.identity)
    {
        return Ok(None);
    }
    let Some(binding) =
        crate::app::recovery::recorded_resize_stage_binding(snapshot.record.bytes.as_deref())
    else {
        return Ok(None);
    };
    if binding.operation != record.plan_digest {
        return Err(Refusal::RecoveryRefused {
            why: "the recovery record's stage intent binding does not match its plan digest; \
                  inspect the record and target manually before retrying"
                .to_owned(),
        });
    }
    if binding.partition != partition
        || binding.sector_size != sector
        || binding.start_lba != start_lba
    {
        return Err(Refusal::RecoveryRefused {
            why: format!(
                "the recovery record binds partition #{} at LBA start {} with {}-byte sectors, \
                 but the current partition #{} starts at LBA {start_lba} with {sector}-byte \
                 sectors; inspect the table and record manually",
                binding.partition, binding.start_lba, binding.sector_size, partition
            ),
        });
    }
    let request = request_digest(resize, partition, sector);
    if binding.request != request {
        return Ok(None);
    }
    if old_end_lba == binding.target_end_lba && current_bytes == binding.target_bytes {
        return Ok(Some(binding.target_end_lba));
    }
    if old_end_lba == binding.old_end_lba && current_bytes == binding.old_bytes {
        return Ok(None);
    }
    Err(Refusal::RecoveryRefused {
        why: format!(
            "the recovery record binds this request to target LBA {} ({} bytes), but partition \
             #{} currently ends at LBA {old_end_lba} ({current_bytes} bytes), which matches \
             neither the bound original geometry nor the bound target; inspect the table and \
             record manually before retrying",
            binding.target_end_lba, binding.target_bytes, partition
        ),
    })
}

/// 首次判定的分区几何快照；与请求一起构成阶段意图绑定。
#[derive(Clone, Copy, Debug)]
pub(super) struct ResizeBindingGeometry {
    pub partition: u32,
    pub sector: u64,
    pub start_lba: u64,
    pub old_end_lba: u64,
    pub old_bytes: u64,
    pub target_end_lba: u64,
    pub target_bytes: u64,
}

/// 给完整 resize 写计划附上首次判定的阶段意图绑定帧。
pub(super) fn attach_resize_binding(
    mut plan: Plan,
    resize: &ResizeRequest,
    geometry: ResizeBindingGeometry,
) -> Result<Plan, Refusal> {
    if plan.record_original_digest().is_some() {
        return Ok(plan);
    }
    let request = request_digest(resize, geometry.partition, geometry.sector);
    let operation = plan.request_digest();
    let binding = crate::app::recovery::ResizeStageBinding {
        request,
        operation,
        partition: geometry.partition,
        sector_size: geometry.sector,
        start_lba: geometry.start_lba,
        old_end_lba: geometry.old_end_lba,
        old_bytes: geometry.old_bytes,
        target_end_lba: geometry.target_end_lba,
        target_bytes: geometry.target_bytes,
        grow: geometry.target_end_lba > geometry.old_end_lba,
    };
    let Some(encoded) = crate::app::recovery::encode_resize_stage_binding(&binding) else {
        return Err(Refusal::PlanIncompatibleSteps {
            why: "the resize stage intent binding is not self-consistent".to_owned(),
        });
    };
    plan.set_resize_binding(encoded);
    Ok(plan)
}

pub(super) fn existing_record_blocks_noop(snapshot: &ResizeSnapshot) -> Option<Decision> {
    crate::app::decide::existing_record_blocks_noop(
        &snapshot.prior,
        snapshot.target.identity,
        || record_path(snapshot),
    )
}

/// 表写仍持有未结原像时的统一拒绝：指引先 `diskedit replay` 结清表事务再重跑 resize。
pub(super) fn table_preimage_replay_refusal() -> Refusal {
    Refusal::RecoveryRefused {
        why: "the table write still has an uncommitted preimage; run `diskedit replay` \
              to finish and clear the table transaction, then rerun this resize to \
              continue the filesystem or PV stage"
            .to_owned(),
    }
}

/// 当前请求是否命中记录里绑定的原 `resize` 请求（阶段意图绑定帧与原 argv 摘要一致）。
pub(super) fn bound_resize_argv_matches(
    snapshot: &ResizeSnapshot,
    resize: &ResizeRequest,
    partition: u32,
    start_lba: u64,
    sector: u64,
) -> bool {
    let crate::app::observe::PriorState::Present(record) = &snapshot.prior else {
        return false;
    };
    if !record.pending {
        return false;
    }
    let Some(binding) =
        crate::app::recovery::recorded_resize_stage_binding(snapshot.record.bytes.as_deref())
    else {
        return false;
    };
    binding.operation == record.plan_digest
        && binding.request == request_digest(resize, partition, sector)
        && binding.partition == partition
        && binding.sector_size == sector
        && binding.start_lba == start_lba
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
    let sector = snapshot.target.sector_size();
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
