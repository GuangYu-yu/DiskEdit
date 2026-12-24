//! LVM PV 链的执行：经记录意图包围 PV resize，必要时再扩 LV。
//!
//! 写链函数私有于本模块；共享 `app::lvm` 只提供只读查询与选择。链改的是目标上的
//! 元数据，没有可回滚原像，因此先落不可逆意图记录，再动外部工具。

use std::path::Path;

use diskedit_core::region::Region;

use super::attempt::ExecutionAttempt;
use super::transaction::RecordSession;
use super::{ExecError, Outcome};
use crate::app::decide::{ConfirmedPlan, LvGrowTarget, Step, StepKind};
use crate::app::lvm::{
    self, LvSelection, LvState, LvmError, PvSizeReport, lv_state, pv_size_report, select_lv,
    tool_stdout_with,
};
use crate::app::readback;
use crate::app::recovery::LVM_INTENT;
use crate::platform::{MountControl, Platform, TargetIo, ToolOutcome, ToolRunner};
use diskedit_core::fs::{
    CONTENT_TYPE_READ, LVM_LV_EXTEND, LVM_PV_RESIZE, filesystem_from_type_token,
};

/// 执行一份只含 LVM 步骤的计划。
pub fn run(platform: &dyn Platform, target: &Path, plan: &ConfirmedPlan) -> Outcome {
    let mut attempt = ExecutionAttempt::begin(plan);
    match execute_plan(platform, target, plan, &mut attempt) {
        Ok(()) => attempt.completed(None),
        Err(error) => attempt.fail(error),
    }
}

enum Action {
    Shrink {
        partition: u32,
        bytes: u64,
    },
    Grow {
        partition: u32,
        old_bytes: u64,
        new_bytes: u64,
        lv_target: Option<LvGrowTarget>,
    },
}

fn action(step: &Step) -> Result<(Action, Region), ExecError> {
    let action = match &step.kind {
        StepKind::LvmPvShrink {
            partition, bytes, ..
        } => Action::Shrink {
            partition: *partition,
            bytes: *bytes,
        },
        StepKind::LvmGrowChain {
            partition,
            old_bytes,
            new_bytes,
            lv_target,
            ..
        } => Action::Grow {
            partition: *partition,
            old_bytes: *old_bytes,
            new_bytes: *new_bytes,
            lv_target: lv_target.clone(),
        },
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
        | StepKind::CopyPartition { .. }
        | StepKind::MovePartition { .. }
        | StepKind::RefreshKernelView { .. }
        | StepKind::RecoverRecords { .. } => {
            return Err(ExecError::InvalidPlan(
                "the LVM action index does not point to an LVM step".to_owned(),
            ));
        }
    };
    let region = step
        .regions
        .first()
        .copied()
        .ok_or_else(|| ExecError::InvalidPlan("the LVM step declares no region".to_owned()))?;
    Ok((action, region))
}

/// 缩 PV 的边界判据：已分配 extent 的末端超出目标尺寸即拒绝。
///
/// 这个判据必须能用"删除即红"的用例守住：把它退化成无条件放行，
/// 缩 PV 会截断仍在使用的 extent。
fn shrink_allocated_check(allocated: u64, bytes: u64) -> Result<(), ExecError> {
    if allocated > bytes {
        return Err(ExecError::InvalidPlan(format!(
            "the PV's allocated extents end at {allocated} bytes, past the shrink target {bytes} bytes"
        )));
    }
    Ok(())
}

pub(super) fn execute_plan(
    platform: &dyn Platform,
    target: &Path,
    plan: &ConfirmedPlan,
    attempt: &mut ExecutionAttempt,
) -> Result<(), ExecError> {
    let step_index = super::single_step_index(plan, "LVM", StepKind::is_lvm)?;
    let (action, region) = action(&plan.steps()[step_index])?;
    // 决策层只产出变大的 PV 尺寸；new < old 说明计划自相矛盾。差值不能按 0 处理
    // 后照常放大/改写 PV 元数据——那会把 PV 静默缩小。
    if let Action::Grow {
        old_bytes,
        new_bytes,
        ..
    } = &action
        && new_bytes < old_bytes
    {
        return Err(ExecError::InvalidPlan(format!(
            "the grow target {new_bytes} bytes is smaller than the recorded PV size {old_bytes} bytes"
        )));
    }
    super::filesystem::ensure_block_capability(platform, target)?;
    let probe = platform
        .open_target_read_only(target)
        .map_err(ExecError::from)?;
    super::preflight::verify_identity(plan, probe.as_ref())?;
    let total_bytes = probe.len();
    let mut session =
        RecordSession::prepare_for_plan(platform, target, plan, total_bytes, attempt)?;
    // `resumed` 只认尝试级第一个记录会话在开局是否接手了既有记录：复合计划首跑
    // 在本进程内由表阶段交出的新记录不算续跑。
    let resumed = attempt.note_record_session(session.adopted());
    // `resumed` 是尝试级事实（开局首个记录会话是否接手既有记录）；跳过 `pvresize`
    // 还要求记录带有基线证据且当前事实相对该基线已满足吸收证明。
    super::preflight::verify_identity(plan, probe.as_ref())?;
    // 快照类判据只在首个写目标字节之前成立：复合计划里表先被计划自己改写后，
    // 后续 LVM 步面对的是计划内的当前表。
    let phase = super::preflight::phase_for_step(plan, step_index);
    super::preflight::gate_for_step(
        platform,
        target,
        plan,
        step_index,
        probe.as_ref(),
        None,
        phase,
    )?;

    let partition = match &action {
        Action::Shrink { partition, .. } | Action::Grow { partition, .. } => *partition,
    };
    let intent = plan
        .bound_stage_intent(step_index, LVM_INTENT)
        .map_err(ExecError::InvalidPlan)?;
    if matches!(&action, Action::Grow { .. })
        && session.has_unfinished_irreversible(&intent)
        && session
            .recorded_progress(PV_BASELINE_EVIDENCE_TAG)
            .is_none()
    {
        return Err(ExecError::Record(
            "the record holds an unfinished irreversible PV grow intent without its paired \
             baseline evidence; inspect the record and release it before retrying"
                .to_owned(),
        ));
    }
    let intent_digest = plan.request_digest();
    let mut device = {
        let mut declare_lvm_intent = |attempt: &mut ExecutionAttempt| {
            session.declare_intent_placeholder(attempt, intent_digest, &intent)
        };
        super::filesystem::resolve_device_with_probe(
            platform,
            super::filesystem::DeviceResolution {
                target,
                expected_target: plan.identity(),
                expected_disk_rdev: probe.block_device_number(),
                partition,
                base: region.start(),
                len: region.len(),
                disk_probe: Some(probe.as_ref()),
            },
            attempt,
            &mut declare_lvm_intent,
        )?
    };

    // 设备绑定之后的动作先在闭块内完成并汇总结果；解绑已证成功后才允许提交清理记录。
    let body = (|| -> Result<_, ExecError> {
        // 缩 PV 前在边界重核已分配 extent 的末端：计划与执行之间的窗口里分配区可能
        // 长过新的 PV 尺寸，此前的计划结论不能替代这一次现场核对。
        if let Action::Shrink { bytes, .. } = &action {
            let dev = device.device().to_str().ok_or_else(|| {
                ExecError::InvalidPlan("the partition device path is not valid UTF-8".to_owned())
            })?;
            let allocated = lvm::pv_allocated_end_bytes(platform, dev).map_err(lvm_exec_error)?;
            shrink_allocated_check(allocated, *bytes)?;
        }

        let dev = device.device().to_str().ok_or_else(|| {
            ExecError::InvalidPlan("the partition device path is not valid UTF-8".to_owned())
        })?;
        // 接手记录里该不可逆步骤已带完成帧：说明工具已做过且写后核对与 barrier 已过，
        // 只做只读 verify 确认目标仍满足，然后走提交与清理收尾，绝不重跑写工具。
        if session.completed_irreversible(&intent) {
            verify_completed_lvm_action(platform, &action, dev, &session)?;
            // begin_irreversible 对盘上已有同意图只在本会话标记 registered，不落新帧；
            // 随后 commit 才能写入终态并删除记录文件。
            session.begin_irreversible(attempt, plan.request_digest(), &intent)?;
            let durable = super::write::sync_external_writer(platform, device.device())?;
            return Ok(durable);
        }
        // Grow 只有接手记录已带基线证据时才复用该基线续跑；非不可逆占位或首跑都先
        // 只读 pvs 取当前写前基线，再一次 `begin_irreversible_with_evidence` 把不可逆
        // 意图与基线证据帧放进同一次编码与落盘替换（原子同批，无两段窗口）。
        let (recorded_baseline, observed_before) = match &action {
            Action::Grow { .. } => match session.recorded_progress(PV_BASELINE_EVIDENCE_TAG) {
                Some(payload) => {
                    let baseline = decode_pv_baseline(payload)?;
                    session.begin_irreversible(attempt, plan.request_digest(), &intent)?;
                    (Some(baseline), None)
                }
                None => {
                    let before = pv_size_report(platform, dev).map_err(lvm_exec_error)?;
                    let evidence = encode_pv_baseline(&before);
                    session.begin_irreversible_with_evidence(
                        attempt,
                        plan.request_digest(),
                        &intent,
                        &evidence,
                    )?;
                    (None, Some(before))
                }
            },
            Action::Shrink { .. } => {
                session.begin_irreversible(attempt, plan.request_digest(), &intent)?;
                (None, None)
            }
        };

        // 不可逆意图与基线证据已落盘、pvresize/lvextend 尚未启动：再核一次目标与占用事实。
        super::preflight::recheck_content_step_before_spawn(
            platform,
            plan,
            super::preflight::SpawnRecheck {
                target,
                step_index,
                probe: probe.as_ref(),
                device: &device,
                region,
                phase,
            },
            &mut session,
            attempt,
        )?;

        let result = match &action {
            Action::Shrink { bytes, .. } => shrink_pv(platform, attempt, device.device(), *bytes),
            Action::Grow {
                old_bytes,
                new_bytes,
                lv_target,
                ..
            } => grow_chain(
                platform,
                &GrowRequest {
                    part_dev: device.device(),
                    old_bytes: *old_bytes,
                    target_bytes: *new_bytes,
                    lv_target: lv_target.clone(),
                    resumed,
                    recorded_baseline,
                    observed_before,
                },
                attempt,
            ),
        };
        if let Err(error) = result {
            return Err(lvm_exec_error(error));
        }
        let durable = super::write::sync_external_writer(platform, device.device())?;
        session.complete_irreversible(attempt, &durable)?;
        Ok(durable)
    })();
    match body {
        Ok(durable) => {
            if let Err(release) = device.release_loop(platform) {
                return Err(ExecError::WriteUncertain(format!(
                    "{release}; the LVM step finished on the target but the recovery record was \
                     kept uncommitted"
                )));
            }
            session.commit(attempt, &durable).settle()
        }
        Err(error) => match device.release_loop(platform) {
            Ok(()) => Err(error),
            Err(release) => Err(ExecError::WithContext {
                primary: Box::new(ExecError::WriteUncertain(release)),
                context: format!("the LVM step also failed before loop release: {error}"),
            }),
        },
    }
}

fn lvm_exec_error(error: LvmError) -> ExecError {
    ExecError::Io(error.to_string())
}

/// 运行会修改 PV/LVM 元数据的外部工具，并在解释结局前登记写暴露：
/// 已启动后非零退出或成功都属于已发出写；结局不确定登记写不确定。
fn write_tool_stdout<P: ToolRunner + ?Sized>(
    platform: &P,
    attempt: &mut ExecutionAttempt,
    program: diskedit_core::fs::Program,
    args: &[String],
) -> Result<String, LvmError> {
    tool_stdout_with(platform, program, args, &mut |outcome| match outcome {
        ToolOutcome::Indeterminate(_) => attempt.note_write_uncertain(),
        ToolOutcome::Succeeded | ToolOutcome::Failed(_) => attempt.note_write_issued(),
    })
}

/// 扩容方向的 PV 链：先让 PV 吸收全部新增空间，必要时再扩目标 LV。
/// 目标尺寸不进这里——吸收上限由 PV 报表自身推出，判据不依赖计划里的旧数字。
struct GrowRequest<'a> {
    part_dev: &'a Path,
    /// 扩容前的分区字节数；用来从计划增长推导至少应吸收的 extent 数。
    old_bytes: u64,
    /// 期望的新分区字节目标；表与内核已先行扩大时仍以此为目标判据。
    target_bytes: u64,
    /// 可选的目标 LV 路径与绝对目标字节数；已满足目标的重跑据此判定，不从当前 LV 尺寸反推。
    lv_target: Option<LvGrowTarget>,
    /// 本次执行是否在开始时接手了盘上既有记录；只作用于带记录基线的吸收能否跳过。
    resumed: bool,
    /// 从接手记录证据帧解出的施加前 PV 基线；仅接手记录且证据存在时存在。
    recorded_baseline: Option<PvSizeReport>,
    /// 在原子写入不可逆意图与基线证据前只读 pvs 取得的基线（同时作为 apply 前现场）；
    /// 复用记录基线时为 `None`，由 grow_chain 读一次当前现场。
    observed_before: Option<PvSizeReport>,
}

/// 只读核对已完成帧记录的 LVM 目标仍已满足；不调用 `pvresize`/`lvextend`。
fn verify_completed_lvm_action(
    platform: &dyn Platform,
    action: &Action,
    dev: &str,
    session: &RecordSession,
) -> Result<(), ExecError> {
    match action {
        Action::Shrink { bytes, .. } => {
            let report = pv_size_report(platform, dev).map_err(lvm_exec_error)?;
            if report.pv_size > *bytes {
                return Err(ExecError::Postcondition(format!(
                    "the recorded PV shrink completion is not confirmed on {dev}: pv_size is {} bytes, above target {bytes} bytes",
                    report.pv_size
                )));
            }
            Ok(())
        }
        Action::Grow {
            old_bytes,
            new_bytes,
            lv_target,
            ..
        } => {
            let current = pv_size_report(platform, dev).map_err(lvm_exec_error)?;
            match session.recorded_progress(PV_BASELINE_EVIDENCE_TAG) {
                Some(payload) => {
                    let baseline = decode_pv_baseline(payload)?;
                    verify_pv_absorption(dev, *old_bytes, *new_bytes, &baseline, &current)
                        .map_err(lvm_exec_error)?;
                }
                None => {
                    verify_pv_target_interval(dev, *new_bytes, &current).map_err(lvm_exec_error)?;
                }
            }
            if let Some(lv_target) = lv_target {
                if lv_target.target_bytes == 0 {
                    return Err(ExecError::InvalidPlan(
                        "the LV grow target size must be positive".to_owned(),
                    ));
                }
                let selection = select_lv(platform, dev, Some(lv_target.path.as_str()))
                    .map_err(lvm_exec_error)?;
                let state = lv_state(platform, dev, &selection.path).map_err(lvm_exec_error)?;
                if !growth_reached(state.size, lv_target.target_bytes) {
                    return Err(ExecError::Postcondition(format!(
                        "the recorded LV grow completion is not confirmed: LV {} is {} bytes, below target {} bytes",
                        selection.path, state.size, lv_target.target_bytes
                    )));
                }
            }
            Ok(())
        }
    }
}

/// 记录证据帧里"PV resize 施加前现场"的标签；载荷是五个大端 u64。
const PV_BASELINE_EVIDENCE_TAG: &[u8] = b"lvm-pv-baseline-v1:";
/// 证据载荷的字段数：dev_size、pv_size、pe_start、pv_pe_count、pv_pe_alloc_count。
const PV_BASELINE_FIELDS: usize = 5;

/// 把施加前 PV 现场编码成记录进度证据帧的载荷。
fn encode_pv_baseline(report: &PvSizeReport) -> Vec<u8> {
    let mut out = Vec::with_capacity(PV_BASELINE_EVIDENCE_TAG.len() + PV_BASELINE_FIELDS * 8);
    out.extend_from_slice(PV_BASELINE_EVIDENCE_TAG);
    for field in [
        report.dev_size,
        report.pv_size,
        report.pe_start,
        report.pv_pe_count,
        report.pv_pe_alloc_count,
    ] {
        out.extend_from_slice(&field.to_be_bytes());
    }
    out
}

/// 解码记录里的 PV 基线证据；任何截断、尾随字节或非法字段都按记录错误拒绝，
/// 绝不折成默认值继续判定。
fn decode_pv_baseline(payload: &[u8]) -> Result<PvSizeReport, ExecError> {
    let malformed = || {
        ExecError::Record(
            "the recorded PV baseline evidence is malformed; inspect the record and release it \
             before retrying"
                .to_owned(),
        )
    };
    if payload.len() != PV_BASELINE_FIELDS * 8 {
        return Err(malformed());
    }
    let mut fields = [0u64; PV_BASELINE_FIELDS];
    for (index, field) in fields.iter_mut().enumerate() {
        let at = index * 8;
        *field = u64::from_be_bytes(payload[at..at + 8].try_into().map_err(|_| malformed())?);
    }
    let [dev_size, pv_size, pe_start, pv_pe_count, pv_pe_alloc_count] = fields;
    if pv_pe_count == 0 || pv_size == 0 || pe_start == 0 {
        return Err(malformed());
    }
    Ok(PvSizeReport {
        dev_size,
        pv_size,
        pe_start,
        pv_pe_count,
        pv_pe_alloc_count,
    })
}

fn pv_extent(report: &PvSizeReport) -> Result<u64, LvmError> {
    let extent = report
        .pv_size
        .checked_div(report.pv_pe_count)
        .filter(|extent| *extent > 0)
        .ok_or_else(|| {
            LvmError::Failed(format!(
                "pvs reported {} bytes over {} extents; cannot judge the PV absorption",
                report.pv_size, report.pv_pe_count
            ))
        })?;
    if extent.checked_mul(report.pv_pe_count) != Some(report.pv_size) {
        return Err(LvmError::Failed(format!(
            "pvs reported pv_size {} bytes over {} extents, which is not a whole number of extents",
            report.pv_size, report.pv_pe_count
        )));
    }
    Ok(extent)
}

/// 从目标分区字节与已观测的 LVM 布局（pe_start、extent）换算可用 `pv_size` 边界。
///
/// 数据区从 `pe_start` 起，尾部还有与起始元数据同量级的预留副本；无法从 `pvs`
/// 读取精确尾部预留时，用 `pe_start` 作为保守预留上界：下界扣一个 `pe_start`
/// 的尾部预留，上界只按 extent 向下取整。真实值越界说明布局或设备尺寸不一致。
fn pv_usable_bounds(target_bytes: u64, pe_start: u64, extent: u64) -> Result<(u64, u64), LvmError> {
    let after_pe_start = target_bytes.checked_sub(pe_start).ok_or_else(|| {
        LvmError::Failed(format!(
            "target {target_bytes} bytes is smaller than pe_start {pe_start} bytes"
        ))
    })?;
    let max = (after_pe_start / extent) * extent;
    let after_tail_reserve = after_pe_start.saturating_sub(pe_start);
    let min = (after_tail_reserve / extent) * extent;
    Ok((min, max))
}

/// PV 未吸收时的补救指引：外部 loop 不属于本工具所有权，由操作者先停 VG 再分离后重跑。
const PV_ABSORPTION_REMEDY: &str = "if the PV is mapped by another user-side loop and the VG has active LVs, deactivate the VG first, \
     detach the user-side loop, and re-run the original command";

/// 本次 `apply` 之后的 PV 吸收证明，也是续跑时"目标已达成"的唯一判据。
///
/// 生产时序中表与内核可能已先把设备扩大到目标尺寸，PV resize 前的 `dev_size`
/// 本身不提供增量证据；因此以期望的新分区字节目标、`pe_start`/extent/尾部元数据
/// 取整边界为判据，并用施加前基线（`baseline`：首跑/续跑 apply 前现场，或记录
/// 证据帧保存的原始基线）的 `pv_size` 与计划增长推导本次至少应吸收的 extent 数。
/// 只复核当前 `pv_size` 落在边界内并不够：旧尺寸恰好落在新边界内时与已吸收不可
/// 区分，必须相对基线证明净增长达到计划要求的整数 extent。
fn verify_pv_absorption(
    device: &str,
    old_bytes: u64,
    target_bytes: u64,
    baseline: &PvSizeReport,
    after: &PvSizeReport,
) -> Result<(), LvmError> {
    if old_bytes > target_bytes {
        return Err(LvmError::Failed(format!(
            "{device} growth request targets {target_bytes} bytes below its original {old_bytes} bytes"
        )));
    }
    let extent = check_pv_layout_consistent(baseline, after)?;
    let (min_usable, max_usable) = pv_interval_bounds(device, target_bytes, after, extent)?;
    if after.pv_size > max_usable {
        return Err(LvmError::Failed(format!(
            "{device} reports pv_size {} bytes above the layout maximum {max_usable} for target \
             {target_bytes} bytes (pe_start {}, extent {extent})",
            after.pv_size, after.pe_start
        )));
    }
    if after.pv_size < baseline.pv_size {
        return Err(LvmError::Failed(format!(
            "{device} pv_size shrank from {} to {} bytes during a grow",
            baseline.pv_size, after.pv_size
        )));
    }
    if after.pv_size < min_usable {
        return Err(LvmError::Failed(format!(
            "{device} did not absorb the new partition size: pv_size {} bytes is below the \
             expected minimum {min_usable} for target {target_bytes} bytes (pe_start {}, extent \
             {extent}); {PV_ABSORPTION_REMEDY}",
            after.pv_size, after.pe_start
        )));
    }
    let growth = target_bytes - old_bytes;
    let required = (growth / extent) * extent;
    let expected_min = baseline.pv_size.checked_add(required).ok_or_else(|| {
        LvmError::Failed(format!(
            "{device} pv_size growth overflows: {} + {required}",
            baseline.pv_size
        ))
    })?;
    if after.pv_size < expected_min {
        return Err(LvmError::Failed(format!(
            "{device} did not absorb the grown partition: pv_size {} stayed at {} (needed \
             +{required} for {growth} new bytes, extent {extent}); {PV_ABSORPTION_REMEDY}",
            after.pv_size, baseline.pv_size
        )));
    }
    Ok(())
}

/// 布局一致性检查（`pe_start` 与 extent 不变），通过时返回当前 extent。
fn check_pv_layout_consistent(
    baseline: &PvSizeReport,
    after: &PvSizeReport,
) -> Result<u64, LvmError> {
    let extent = pv_extent(after)?;
    let baseline_extent = pv_extent(baseline)?;
    if baseline_extent != extent || baseline.pe_start != after.pe_start {
        return Err(LvmError::Failed(format!(
            "LVM layout changed across PV resize: pe_start {}->{} extent {}->{}; cannot prove \
             absorption without layout drift",
            baseline.pe_start, after.pe_start, baseline_extent, extent
        )));
    }
    Ok(extent)
}

/// 目标区间公共几何校验（`dev_size` 达目标、`pv_usable_bounds` 可求），返回 `(min, max)`。
/// `pv_size` 的范围比较由调用方按其判据执行，保证错误顺序与文案稳定。
fn pv_interval_bounds(
    device: &str,
    target_bytes: u64,
    after: &PvSizeReport,
    extent: u64,
) -> Result<(u64, u64), LvmError> {
    if after.dev_size != target_bytes {
        return Err(LvmError::Failed(format!(
            "{device} reports dev_size {} bytes after the PV resize, but the expected new partition \
             size is {target_bytes} bytes; cannot prove the device view reached the target",
            after.dev_size
        )));
    }
    pv_usable_bounds(target_bytes, after.pe_start, extent)
}

/// 目标区间判据：供已完成记录只读核对等无基线增量要求的检查使用，`pv_size` 落在
/// `[min_usable, max_usable]` 内且 `dev_size == target_bytes`。
fn verify_pv_target_interval(
    device: &str,
    target_bytes: u64,
    after: &PvSizeReport,
) -> Result<(), LvmError> {
    let extent = pv_extent(after)?;
    let (min_usable, max_usable) = pv_interval_bounds(device, target_bytes, after, extent)?;
    if after.pv_size > max_usable {
        return Err(LvmError::Failed(format!(
            "{device} reports pv_size {} bytes above the layout maximum {max_usable} for target {target_bytes} bytes",
            after.pv_size
        )));
    }
    if after.pv_size < min_usable {
        return Err(LvmError::Failed(format!(
            "{device} pv_size {} bytes is below the target interval minimum {min_usable} for target {target_bytes} bytes",
            after.pv_size
        )));
    }
    Ok(())
}

/// 扩展量折算的拒绝原因；文案由调用点补上设备与路径。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum GrowthRefusal {
    /// 增量不足一个 extent。
    BelowOneExtent { delta: u64, extent: u64 },
    /// 需要的 extent 超过 PV 的空闲数。
    ExceedsFree { want: u64, free: u64 },
}

/// 低于目标的剩余空间折算出的 extent 数；调用点只在剩余量大于零时进入。
fn growth_extents(
    remaining_bytes: u64,
    extent_bytes: u64,
    free: u64,
) -> Result<u64, GrowthRefusal> {
    let want = remaining_bytes / extent_bytes;
    if want == 0 {
        return Err(GrowthRefusal::BelowOneExtent {
            delta: remaining_bytes,
            extent: extent_bytes,
        });
    }
    if want > free {
        return Err(GrowthRefusal::ExceedsFree { want, free });
    }
    Ok(want)
}

/// 读回判定：LV 读到的尺寸必须达到计划目标，低于目标即未成功。
fn growth_reached(after: u64, target: u64) -> bool {
    after >= target
}

/// 收敛步骤的显式三态处置结论。
enum Disposition {
    /// 当前事实看似满足目标：仍由 `verify` 复核当前事实通过后才结束，不重复 `apply`。
    AlreadySatisfied,
    /// 需要执行 `apply`，随后读取 `after` 并调用 `verify`。
    NeedApply,
    /// 现场事实与基线/目标存在结构矛盾：直接失败关闭，绝不进入 `apply`。
    Incompatible(LvmError),
}

/// 可按目标状态收敛的 LVM 子步骤契约。
///
/// `disposition` 一次给出三态结论：`AlreadySatisfied` 也先经 `verify` 复核当前事实
/// 再返回；`NeedApply` 执行 `apply` 后读回写后事实并以同一 `verify` 校验；结构矛盾
/// `Incompatible` 直接失败关闭。PV 在 `Fresh`（首跑或占位接手，无记录基线）时一律
/// `apply`；在 `Recorded`（记录带基线证据）时先按记录基线核对布局一致性、不得跌破
/// 基线与不得超过目标布局上界，矛盾判 `Incompatible`，仅接手重跑（`allow_skip`）且
/// 当前事实相对记录基线已满足吸收证明时判 `AlreadySatisfied` 跳过 `apply`，其余
/// 情况一律 `apply`。LV 按步骤携带的绝对目标，已达标即跳过。
trait ConvergentStep {
    /// 从外部工具读回并用于判定的现场事实。
    type Facts;

    /// 当前事实的三态处置结论。
    fn disposition(&self, facts: &Self::Facts) -> Disposition;

    /// 施加本步骤的动作。
    fn apply(&self, facts: &Self::Facts, attempt: &mut ExecutionAttempt) -> Result<(), LvmError>;

    /// 校验 `after` 现场事实是否满足目标后条件；`AlreadySatisfied` 复核时以当前事实
    /// 同时作为 `before` 与 `after` 传入，实现只据目标/基线证明判 `after` 是否达标。
    fn verify(&self, before: &Self::Facts, after: &Self::Facts) -> Result<(), LvmError>;

    /// 读现场 → 判定 → 施加或复核 → 验收，返回收尾时的现场事实。
    fn converge(
        &self,
        attempt: &mut ExecutionAttempt,
        read: impl Fn() -> Result<Self::Facts, LvmError>,
    ) -> Result<Self::Facts, LvmError> {
        let before = read()?;
        self.converge_from(before, attempt, read)
    }

    /// 同 [`Self::converge`]，但首读现场已由调用方提供（避免重复读取）；
    /// `AlreadySatisfied` 分支同样调用 `self.verify(&before, &before)` 校验当前事实。
    fn converge_from(
        &self,
        before: Self::Facts,
        attempt: &mut ExecutionAttempt,
        read: impl Fn() -> Result<Self::Facts, LvmError>,
    ) -> Result<Self::Facts, LvmError> {
        match self.disposition(&before) {
            Disposition::AlreadySatisfied => {
                self.verify(&before, &before)?;
                Ok(before)
            }
            Disposition::NeedApply => {
                self.apply(&before, attempt)?;
                let after = read()?;
                self.verify(&before, &after)?;
                Ok(after)
            }
            Disposition::Incompatible(error) => Err(error),
        }
    }
}

/// PV 吸收验收的证明来源；由类型保证基线只在有基线模式里存在。
enum PvProof {
    /// 未启动执行（首跑或占位接手）：基线是本步 apply 前的 pvs 读数，一律 apply 并按基线+增量证明。
    Fresh(PvSizeReport),
    /// 接手记录且带原子写入的基线证据：续跑按基线判据，`allow_skip` 时允许凭证明跳过。
    Recorded {
        baseline: PvSizeReport,
        allow_skip: bool,
    },
}

/// PV 吸收阶段：以目标分区字节与观测到的 PV 布局推出目标边界，并按 `proof`
/// 对应判据证明吸收。
struct PvAbsorb<'a, P: ToolRunner + ?Sized> {
    platform: &'a P,
    dev: &'a str,
    old_bytes: u64,
    target_bytes: u64,
    proof: PvProof,
}

impl<P: ToolRunner + ?Sized> ConvergentStep for PvAbsorb<'_, P> {
    type Facts = PvSizeReport;

    fn disposition(&self, facts: &Self::Facts) -> Disposition {
        match &self.proof {
            PvProof::Fresh(_) => Disposition::NeedApply,
            PvProof::Recorded {
                baseline,
                allow_skip,
            } => {
                if let Err(error) = check_pv_layout_consistent(baseline, facts) {
                    return Disposition::Incompatible(error);
                }
                if facts.pv_size < baseline.pv_size {
                    return Disposition::Incompatible(LvmError::Failed(format!(
                        "{} pv_size shrank below the recorded baseline ({} < {} bytes) before apply; refusing to resize the PV",
                        self.dev, facts.pv_size, baseline.pv_size
                    )));
                }
                if let Ok(extent) = pv_extent(facts)
                    && let Ok((_, max_usable)) =
                        pv_interval_bounds(self.dev, self.target_bytes, facts, extent)
                    && facts.pv_size > max_usable
                {
                    return Disposition::Incompatible(LvmError::Failed(format!(
                        "{} pv_size {} bytes exceeds the target layout maximum for {} bytes; refusing blind apply",
                        self.dev, facts.pv_size, self.target_bytes
                    )));
                }
                if !allow_skip {
                    return Disposition::NeedApply;
                }
                match verify_pv_absorption(
                    self.dev,
                    self.old_bytes,
                    self.target_bytes,
                    baseline,
                    facts,
                ) {
                    Ok(()) => Disposition::AlreadySatisfied,
                    Err(_) => Disposition::NeedApply,
                }
            }
        }
    }

    fn apply(&self, _facts: &Self::Facts, attempt: &mut ExecutionAttempt) -> Result<(), LvmError> {
        write_tool_stdout(
            self.platform,
            attempt,
            LVM_PV_RESIZE.program,
            &["--".to_string(), self.dev.to_string()],
        )?;
        Ok(())
    }

    fn verify(&self, _before: &Self::Facts, after: &Self::Facts) -> Result<(), LvmError> {
        let baseline = match &self.proof {
            PvProof::Fresh(baseline) | PvProof::Recorded { baseline, .. } => baseline,
        };
        verify_pv_absorption(self.dev, self.old_bytes, self.target_bytes, baseline, after)
    }
}

/// LV 扩容阶段：目标字节数来自步骤携带的 `LvGrowTarget`，不从当前 LV
/// 尺寸反推；当前 LV 已达目标时直接跳过 `lvextend`。
struct LvExtend<'a, P: ToolRunner + ?Sized> {
    platform: &'a P,
    dev: &'a str,
    selection: &'a LvSelection,
    target_bytes: u64,
    /// 本次 PV 阶段收尾时的 PV 报表（含空闲 extent）。
    pv_report: &'a PvSizeReport,
}

impl<P: ToolRunner + ?Sized> ConvergentStep for LvExtend<'_, P> {
    type Facts = LvState;

    fn disposition(&self, facts: &Self::Facts) -> Disposition {
        if growth_reached(facts.size, self.target_bytes) {
            Disposition::AlreadySatisfied
        } else {
            Disposition::NeedApply
        }
    }

    fn apply(&self, facts: &Self::Facts, attempt: &mut ExecutionAttempt) -> Result<(), LvmError> {
        if self.selection.extent_bytes == 0 {
            return Err(LvmError::Failed(format!(
                "{} reports a zero extent size for {}; cannot convert the LV delta into extents",
                self.dev, self.selection.path
            )));
        }
        // 分配数大于总数说明 PV 报表自身矛盾；饱和成 0 会把"报表不可信"
        // 伪装成"没有空闲 extent"，这里按失败处理。
        let free = self
            .pv_report
            .pv_pe_count
            .checked_sub(self.pv_report.pv_pe_alloc_count)
            .ok_or_else(|| {
                LvmError::Failed(format!(
                    "{} reports {} allocated extents out of {} — the PV report contradicts itself, so the free extent count cannot be trusted",
                    self.dev, self.pv_report.pv_pe_alloc_count, self.pv_report.pv_pe_count
                ))
            })?;
        // `converge` 只在 `already_satisfied` 为假（当前 LV 低于目标）时进入
        // `apply`，因此差值必为正。
        let remaining = self.target_bytes - facts.size;
        let want = match growth_extents(remaining, self.selection.extent_bytes, free) {
            Ok(want) => want,
            Err(GrowthRefusal::BelowOneExtent { delta, extent }) => {
                return Err(LvmError::Failed(format!(
                    "added {delta} bytes, less than one extent ({extent} bytes) — LV left unchanged"
                )));
            }
            Err(GrowthRefusal::ExceedsFree { want, free }) => {
                return Err(LvmError::Failed(format!(
                    "added {} bytes = {want} extents of {} bytes, but {} has only {free} unallocated extent(s) — {} left unchanged",
                    remaining, self.selection.extent_bytes, self.dev, self.selection.path
                )));
            }
        };
        write_tool_stdout(
            self.platform,
            attempt,
            LVM_LV_EXTEND.program,
            &[
                "-l".to_string(),
                format!("+{want}"),
                "-r".to_string(),
                "--".to_string(),
                self.selection.path.clone(),
            ],
        )?;
        Ok(())
    }

    fn verify(&self, before: &Self::Facts, after: &Self::Facts) -> Result<(), LvmError> {
        if !growth_reached(after.size, self.target_bytes) {
            // 低于目标只可能发生在本次 `apply` 之后：跳过 apply 的路径已由
            // `disposition` 保证目标已成立。`before` 当时低于目标，本次
            // 下发的 extent 数由目标与 before 精确复原。
            let remaining = self.target_bytes.checked_sub(before.size).ok_or_else(|| {
                LvmError::Failed(format!(
                    "LV {} is at {} bytes, above the recorded target {} bytes",
                    self.selection.path, before.size, self.target_bytes
                ))
            })?;
            let want = remaining
                .checked_div(self.selection.extent_bytes)
                .ok_or_else(|| {
                    LvmError::Failed(format!(
                        "{} reports a zero extent size for {}; cannot verify the LV extent count",
                        self.dev, self.selection.path
                    ))
                })?;
            return Err(LvmError::Failed(format!(
                "lvextend -l +{want} reported success, but {} is {} bytes (expected at least {})",
                self.selection.path, after.size, self.target_bytes
            )));
        }
        Ok(())
    }
}

/// 执行 PV 链；`lv_target` 为 `Some` 时按其携带的绝对 LV 目标扩 LV 并回读其文件系统。
///
/// 每一段按目标状态收敛：带基线证据的接手续跑在相对基线满足吸收证明时跳过
/// `pvresize`；没有记录基线的执行（首跑或非不可逆占位接手）以施加前读到的 pvs
/// 为基线，一律 `apply` 并按 `baseline + required` 证明吸收。LV 达到绝对目标时跳过、
/// 低于目标时按剩余 extent 扩容；布局矛盾 `Incompatible` 一律在 apply 前拒绝。
fn grow_chain<P: ToolRunner + TargetIo + MountControl + ?Sized>(
    platform: &P,
    chain: &GrowRequest<'_>,
    attempt: &mut ExecutionAttempt,
) -> Result<(), LvmError> {
    let dev = chain.part_dev.to_str().ok_or_else(|| {
        LvmError::Failed("the partition device path is not valid UTF-8".to_string())
    })?;
    if chain.old_bytes > chain.target_bytes {
        return Err(LvmError::Failed(format!(
            "the PV growth target {} is smaller than the original {} bytes",
            chain.target_bytes, chain.old_bytes
        )));
    }
    if let Some(lv_target) = &chain.lv_target
        && lv_target.target_bytes == 0
    {
        return Err(LvmError::Failed(
            "the LV grow target size must be positive".to_owned(),
        ));
    }
    let selection = match &chain.lv_target {
        Some(lv_target) => Some(select_lv(platform, dev, Some(lv_target.path.as_str()))?),
        None => None,
    };
    // 新写意图的执行复用 execute_plan 写进原子证据帧的同一次 pvs 读数作为 before；
    // 复用记录基线的路径在链首读一次当前事实。proof 决定跳过与验收判据。
    let before = match chain.observed_before {
        Some(report) => report,
        None => pv_size_report(platform, dev)?,
    };
    let proof = match chain.recorded_baseline {
        Some(baseline) => PvProof::Recorded {
            baseline,
            allow_skip: chain.resumed,
        },
        None => PvProof::Fresh(before),
    };
    let absorb = PvAbsorb {
        platform,
        dev,
        old_bytes: chain.old_bytes,
        target_bytes: chain.target_bytes,
        proof,
    };
    let report = absorb.converge_from(before, attempt, || pv_size_report(platform, dev))?;
    let (Some(selection), Some(lv_target)) = (selection, &chain.lv_target) else {
        return Ok(());
    };
    let extend = LvExtend {
        platform,
        dev,
        selection: &selection,
        target_bytes: lv_target.target_bytes,
        pv_report: &report,
    };
    let grown = extend.converge(attempt, || lv_state(platform, dev, &selection.path))?;
    verify_grown_lv_filesystem(platform, &selection.path, grown.size)
}

/// `lvextend -r` 的写后核对：先按同一类型探针重新识别 LV 承载的文件系统，
/// 再按该族登记的尺寸探针核对它已长到 LV 的实际字节数。类型未知、没有尺寸
/// 探针、探针缺失或尺寸不匹配都不算成功。
fn verify_grown_lv_filesystem<P: ToolRunner + MountControl + ?Sized>(
    platform: &P,
    lv_path: &str,
    expected_bytes: u64,
) -> Result<(), LvmError> {
    let device = Path::new(lv_path);
    let token = readback::probe(platform, CONTENT_TYPE_READ, device).map_err(|error| {
        LvmError::Failed(format!(
            "lvextend -r reported success, but the filesystem type of {lv_path} could not be read back: {error}"
        ))
    })?;
    let kind = filesystem_from_type_token(&token).ok_or_else(|| {
        LvmError::Failed(format!(
            "lvextend -r reported success, but {lv_path} identifies as {token:?}, which is not a filesystem whose resized size can be read back"
        ))
    })?;
    let mounted = super::filesystem::size_probe_mount(platform, kind, device).map_err(|error| {
        LvmError::Failed(format!(
            "lvextend -r reported success, but the size of the {} filesystem on {lv_path} cannot be read back: {error}",
            kind.as_str()
        ))
    })?;
    super::filesystem::verify_size(
        platform,
        kind,
        device,
        mounted.as_deref(),
        expected_bytes,
        super::filesystem::SizeDirection::Grow,
    )
    .map_err(|error| {
        LvmError::Failed(format!(
            "lvextend -r reported success, but the {} filesystem on {lv_path} did not reach the expected {expected_bytes} bytes: {error}",
            kind.as_str()
        ))
    })
}

/// 缩容方向的 PV 链：把 PV 元数据缩到 `bytes` 字节（调用方先证明已分配 extent 都在其内）。
fn shrink_pv<P: ToolRunner + TargetIo + ?Sized>(
    platform: &P,
    attempt: &mut ExecutionAttempt,
    part_dev: &Path,
    bytes: u64,
) -> Result<(), LvmError> {
    let dev = part_dev.to_str().ok_or_else(|| {
        LvmError::Failed("the partition device path is not valid UTF-8".to_string())
    })?;
    write_tool_stdout(
        platform,
        attempt,
        LVM_PV_RESIZE.program,
        &[
            "--yes".to_string(),
            "--setphysicalvolumesize".to_string(),
            format!("{bytes}b"),
            "--".to_string(),
            dev.to_string(),
        ],
    )?;
    // 工具退 0 只说明它接受了请求；PV 元数据是否真的缩到目标以内，必须重读
    // `pvs` 的 pv_size 才能证明。读回失败或仍大于目标都不能宣布成功。
    let report = pv_size_report(platform, dev)?;
    if report.pv_size > bytes {
        return Err(LvmError::Failed(format!(
            "PV shrink: {dev} reports pv_size {} bytes, above the shrink target {bytes} bytes — the PV did not shrink",
            report.pv_size
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::execute::FailureKind;
    use diskedit_core::fs::{Program, ProgramKind};

    #[test]
    fn a_shrink_past_the_allocated_end_is_rejected() {
        let error =
            shrink_allocated_check(4_194_304, 1_048_576).expect_err("已分配末端超过目标必须拒绝");
        assert!(
            error
                .to_string()
                .contains("past the shrink target 1048576 bytes"),
            "实际错误：{error}"
        );
    }

    #[test]
    fn a_plan_with_two_lvm_steps_is_rejected_at_execution() {
        let region = Region::sized(0, 512).expect("区间");
        let shrink = Step::new(
            StepKind::LvmPvShrink {
                partition: 1,
                start_bytes: 0,
                bytes: 1024,
            },
            vec![region],
        );
        let grow = Step::new(
            StepKind::LvmGrowChain {
                partition: 1,
                start_bytes: 0,
                old_bytes: 512,
                new_bytes: 1024,
                lv_target: None,
            },
            vec![region],
        );
        let plan = ConfirmedPlan::for_test(
            crate::app::decide::ExecutionShape::LvmShrink,
            vec![shrink, grow],
        );
        assert!(
            super::super::single_step_index(&plan, "LVM", StepKind::is_lvm).is_err(),
            "两个 LVM 步骤必须在执行端取唯一一步时拒绝"
        );
    }

    #[test]
    fn a_shrink_covering_the_allocated_end_is_accepted() {
        shrink_allocated_check(4_194_304, 4_194_304).expect("目标等于已分配末端应成立");
        shrink_allocated_check(4_194_304, 8_388_608).expect("目标大于已分配末端应成立");
    }
    #[test]
    fn lvextend_r_verifies_inner_filesystem_type_and_size() {
        use crate::platform::testing::FakePlatform;
        use crate::platform::{ToolOutcome, ToolRun};
        let reply = |stdout: &str| ToolRun {
            outcome: ToolOutcome::Succeeded,
            stdout: stdout.to_owned(),
            stderr: String::new(),
        };
        let expected = 4096 * 25600;
        let platform = FakePlatform::with_replies(vec![
            reply("ext4\n"),
            reply("Block count: 25600\nBlock size: 4096\n"),
        ]);
        verify_grown_lv_filesystem(&platform, "/dev/vg0/data", expected)
            .expect("类型与尺寸都到位应通过");
        let calls = platform.calls.lock().unwrap();
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0].0, Program::from_kind(ProgramKind::Blkid));
        assert_eq!(
            calls[0].1,
            vec!["-p", "-o", "value", "-s", "TYPE", "--", "/dev/vg0/data"]
        );
        assert_eq!(calls[1].0, Program::from_kind(ProgramKind::Dumpe2fs));
        assert_eq!(
            calls[1].1,
            vec!["-h".to_owned(), "/dev/vg0/data".to_owned()]
        );

        let unknown = FakePlatform::with_replies(vec![reply("swap\n")]);
        let error = verify_grown_lv_filesystem(&unknown, "/dev/vg0/data", expected)
            .expect_err("未知内容不算成功");
        assert!(error.to_string().contains("swap"), "{error}");

        let no_probe = FakePlatform::with_replies(vec![reply("f2fs\n")]);
        let error = verify_grown_lv_filesystem(&no_probe, "/dev/vg0/data", expected)
            .expect_err("没有尺寸探针的族不算成功");
        assert!(
            error.to_string().contains("cannot be read back")
                || error.to_string().contains("no read-back size probe"),
            "{error}"
        );

        let short = FakePlatform::with_replies(vec![
            reply("ext4\n"),
            reply("Block count: 100\nBlock size: 1024\n"),
        ]);
        let error = verify_grown_lv_filesystem(&short, "/dev/vg0/data", expected)
            .expect_err("文件系统未长到期望尺寸不算成功");
        assert!(
            error.to_string().contains("did not reach")
                || error.to_string().contains("not the expected"),
            "{error}"
        );

        let failed_probe = FakePlatform::with_replies(vec![ToolRun {
            outcome: ToolOutcome::Failed(2),
            stdout: String::new(),
            stderr: String::new(),
        }]);
        let error = verify_grown_lv_filesystem(&failed_probe, "/dev/vg0/data", expected)
            .expect_err("类型探针失败不算成功");
        assert!(
            error.to_string().contains("could not be read back"),
            "{error}"
        );
    }

    #[test]
    fn lvextend_r_reads_xfs_size_from_its_mount_point() {
        use crate::platform::testing::FakePlatform;
        use crate::platform::{ToolOutcome, ToolRun};
        let reply = |stdout: &str| ToolRun {
            outcome: ToolOutcome::Succeeded,
            stdout: stdout.to_owned(),
            stderr: String::new(),
        };
        let expected = 4096 * 25600;
        let mut platform = FakePlatform::with_replies(vec![
            reply("xfs\n"),
            reply("data     bsize=4096 blocks=25600\n"),
        ]);
        platform.device_mount_point = Some(std::path::PathBuf::from("/mnt/lvdata"));
        verify_grown_lv_filesystem(&platform, "/dev/vg0/data", expected)
            .expect("XFS 尺寸经唯一挂载点回读");
        let calls = platform.calls.lock().unwrap();
        assert_eq!(calls[1].0, Program::from_kind(ProgramKind::XfsGrowfs));
        assert_eq!(calls[1].1, vec!["-n".to_owned(), "/mnt/lvdata".to_owned()]);

        let unmounted = FakePlatform::with_replies(vec![reply("xfs\n")]);
        let error = verify_grown_lv_filesystem(&unmounted, "/dev/vg0/data", expected)
            .expect_err("未挂载的 XFS 不能凭挂载点回读");
        assert!(error.to_string().contains("not mounted"), "{error}");
    }

    #[test]
    fn a_read_back_below_the_recorded_target_is_not_success() {
        // lvextend 报成功但读回尺寸低于计划目标：不能当成功，必须按未达成拒绝。
        assert!(!growth_reached(1023, 1024));
        assert!(growth_reached(1024, 1024));
        assert!(growth_reached(2048, 1024));
    }

    fn pv_platform(
        replies: Vec<crate::platform::ToolRun>,
    ) -> crate::platform::testing::FakePlatform {
        let mut platform = crate::platform::testing::FakePlatform::with_replies(replies);
        platform.device_match = crate::platform::DeviceMatch::Same;
        platform.with_occupancy(crate::platform::Occupancy::Idle)
    }

    fn pvs_row(dev_size: u64, pv_size: u64, pe_count: u64) -> String {
        format!("/dev/fake-pv|{dev_size}|{pv_size}|1048576|{pe_count}|0\n")
    }

    fn confirmed_pv_shrink(bytes: u64, target: &[u8]) -> ConfirmedPlan {
        assert_eq!(bytes, target.len() as u64);
        let region = Region::sized(0, bytes).expect("PV 完整授权区间");
        let step = Step::new(
            StepKind::LvmPvShrink {
                partition: 0,
                start_bytes: 0,
                bytes,
            },
            vec![region],
        );
        let stamp_region = Region::sized(0, 512).expect("表摘要区间");
        assert!(target.len() >= 512);
        let stamp =
            diskedit_core::table::TableSnapshot::from_parts(vec![stamp_region], &[&target[..512]]);
        let occupancy = crate::app::decide::OccupancySnapshot {
            scope: crate::app::decide::OccupancyScope::Target,
            occupancy: crate::platform::Occupancy::Idle,
            partition: None,
            extra_partitions: Vec::new(),
        };
        let context = crate::app::decide::WriteContext::new(
            stamp,
            occupancy,
            crate::app::decide::GeometryExpectation::NotApplicable(512),
        );
        let plan = crate::app::decide::Plan::write(
            vec![step],
            crate::platform::testing::IDENTITY
                .try_strong()
                .expect("强身份"),
            context,
        )
        .expect("LVM 计划可构造");
        let current = diskedit_core::evidence::Observation::known(
            crate::platform::testing::IDENTITY,
            diskedit_core::evidence::Source::new("test"),
        );
        crate::app::decide::confirm(plan, true, &current).expect("计划可确认")
    }

    fn confirmed_pv_grow(old_bytes: u64, target_bytes: u64, target: &[u8]) -> ConfirmedPlan {
        confirmed_pv_grow_scene(old_bytes, target_bytes, target, None)
    }

    fn confirmed_pv_grow_scene(
        old_bytes: u64,
        target_bytes: u64,
        target: &[u8],
        resumed_record: Option<&[u8]>,
    ) -> ConfirmedPlan {
        assert_eq!(target_bytes, target.len() as u64);
        let region = Region::sized(0, target_bytes).expect("PV 完整授权区间");
        let step = Step::new(
            StepKind::LvmGrowChain {
                partition: 0,
                start_bytes: 0,
                old_bytes,
                new_bytes: target_bytes,
                lv_target: None,
            },
            vec![region],
        );
        let stamp_region = Region::sized(0, 512).expect("表摘要区间");
        let stamp =
            diskedit_core::table::TableSnapshot::from_parts(vec![stamp_region], &[&target[..512]]);
        let occupancy = crate::app::decide::OccupancySnapshot {
            scope: crate::app::decide::OccupancyScope::Target,
            occupancy: crate::platform::Occupancy::Idle,
            partition: None,
            extra_partitions: Vec::new(),
        };
        let context = crate::app::decide::WriteContext::new(
            stamp,
            occupancy,
            crate::app::decide::GeometryExpectation::NotApplicable(512),
        );
        let plan = crate::app::decide::Plan::write(
            vec![step],
            crate::platform::testing::IDENTITY
                .try_strong()
                .expect("强身份"),
            context,
        )
        .expect("LVM 扩容计划可构造");
        let mut plan = plan;
        if let Some(record_bytes) = resumed_record {
            plan.mark_resumed_scene(record_bytes);
        }
        let current = diskedit_core::evidence::Observation::known(
            crate::platform::testing::IDENTITY,
            diskedit_core::evidence::Source::new("test"),
        );
        crate::app::decide::confirm(plan, true, &current).expect("计划可确认")
    }

    fn pv_execution_platform() -> crate::platform::testing::FakePlatform {
        let row = pvs_row(8_388_608, 8_388_608, 8);
        pv_platform(vec![
            tool(crate::platform::ToolOutcome::Succeeded, &row),
            tool(crate::platform::ToolOutcome::Succeeded, ""),
            tool(crate::platform::ToolOutcome::Succeeded, &row),
        ])
    }

    #[test]
    fn an_uncertain_intent_record_write_needs_recovery_without_touching_the_target() {
        let dev = if cfg!(windows) {
            "C:\\diskedit-lvm-test"
        } else {
            "/dev/memory"
        };
        let row = format!("{dev}|8388608|8388608|1048576|8|0\n");
        let mut platform = pv_platform(vec![
            tool(crate::platform::ToolOutcome::Succeeded, &row),
            tool(crate::platform::ToolOutcome::Succeeded, ""),
            tool(crate::platform::ToolOutcome::Succeeded, &row),
        ]);
        let target = vec![0u8; 8 << 20];
        platform.target = Some(std::sync::Arc::new(std::sync::Mutex::new(target.clone())));
        platform.path_kind = crate::platform::TargetKind::File;
        platform
            .fail_next_write_uncertain
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let plan = confirmed_pv_shrink(8_388_608, &target);

        let outcome = run(&platform, Path::new(dev), &plan);

        assert_eq!(
            outcome.state(),
            super::super::ExecutionState::NeedsRecovery,
            "{outcome:?}"
        );
        assert_eq!(outcome.failure(), Some(FailureKind::NeedsRecovery));
        assert_eq!(crate::app::report::exit::exit_of(&outcome), 5);
        let reason = outcome.reason().expect("不确定状态应带原因");
        assert!(reason.contains("final state is uncertain"), "{reason}");
        assert!(
            reason.contains("injected record directory sync failure"),
            "{reason}"
        );
        let files = platform.files.lock().unwrap();
        assert_eq!(files.len(), 1, "意图记录已落盘且必须保留");
        let decoded = diskedit_core::record::decode(files.values().next().expect("意图记录"))
            .expect("记录应可解码");
        assert_eq!(decoded.frames.len(), 1, "{:?}", decoded.frames);
        let frame = &decoded.frames[0];
        assert_eq!(frame.kind, diskedit_core::record::FrameKind::Intent);
        assert!(frame.irreversible, "{frame:?}");
        assert!(!frame.completed, "{frame:?}");
        drop(files);
        assert_eq!(platform.target_bytes(), target, "目标字节不得改变");
        let calls = platform.calls();
        assert_eq!(calls.len(), 1, "只应运行缩容前的只读报表：{calls:?}");
        assert_eq!(calls[0].0.kind(), diskedit_core::fs::ProgramKind::Pvs);
        assert!(!platform.events.lock().unwrap().contains(&"record-remove"));
    }

    #[test]
    fn lvm_completion_waits_for_the_target_barrier() {
        let mut platform = pv_execution_platform();
        let target = vec![0u8; 8 << 20];
        platform.target = Some(std::sync::Arc::new(std::sync::Mutex::new(target.clone())));
        platform.path_kind = crate::platform::TargetKind::File;
        let plan = confirmed_pv_shrink(8_388_608, &target);
        let mut attempt = crate::app::execute::attempt::ExecutionAttempt::for_test();
        execute_plan(&platform, Path::new("/dev/memory"), &plan, &mut attempt)
            .expect("LVM 阶段应成功");
        assert!(platform.barrier_calls() >= 1);
        let events = platform.events.lock().unwrap();
        let barrier = events
            .iter()
            .position(|event| *event == "target-barrier")
            .expect("LVM 工具成功后应同步目标");
        let completion = events
            .iter()
            .position(|event| *event == "completion-record")
            .expect("应写完成帧");
        assert!(barrier < completion, "{events:?}");
    }

    #[test]
    fn lvm_barrier_failure_leaves_the_operation_uncommitted() {
        let mut platform = pv_execution_platform();
        let target = vec![0u8; 8 << 20];
        platform.target = Some(std::sync::Arc::new(std::sync::Mutex::new(target.clone())));
        platform.path_kind = crate::platform::TargetKind::File;
        platform
            .fail_barrier_at
            .store(1, std::sync::atomic::Ordering::SeqCst);
        let plan = confirmed_pv_shrink(8_388_608, &target);
        let mut attempt = crate::app::execute::attempt::ExecutionAttempt::for_test();
        let error = execute_plan(&platform, Path::new("/dev/memory"), &plan, &mut attempt)
            .expect_err("目标同步失败必须阻止完成帧");
        assert!(
            attempt.exposure() >= crate::app::execute::attempt::Exposure::RecordDurable,
            "外部 LVM 动作已发生，必须按已写归档：{error}"
        );
        assert_eq!(platform.barrier_calls(), 1);
        let files = platform.files.lock().unwrap();
        assert_eq!(files.len(), 1, "意图记录应保留");
        let bytes = files.values().next().expect("意图记录");
        let decoded = diskedit_core::record::decode(bytes).expect("记录应可解码");
        assert!(
            decoded.frames.iter().all(|frame| !frame.completed),
            "不得写完成或提交帧：{:?}",
            decoded.frames
        );
        drop(files);
        let events = platform.events.lock().unwrap();
        assert!(!events.contains(&"record-remove"), "{events:?}");
    }

    fn tool(outcome: crate::platform::ToolOutcome, stdout: &str) -> crate::platform::ToolRun {
        crate::platform::ToolRun {
            outcome,
            stdout: stdout.to_owned(),
            stderr: String::new(),
        }
    }

    #[test]
    fn a_grow_chain_fails_when_the_device_was_already_grown_before_the_pv_resize_and_no_space_was_absorbed()
     {
        // 生产时序：表与内核已把分区/设备扩到 8 MiB，PV resize 运行前采到的
        // dev_size 已是新值。工具退 0 但 pv_size 仍是旧的 3 MiB，必须失败。
        let platform = pv_platform(vec![
            tool(
                crate::platform::ToolOutcome::Succeeded,
                &pvs_row(8_388_608, 3_145_728, 1),
            ),
            tool(crate::platform::ToolOutcome::Succeeded, ""),
            tool(
                crate::platform::ToolOutcome::Succeeded,
                &pvs_row(8_388_608, 3_145_728, 1),
            ),
        ]);
        let error = grow_chain(
            &platform,
            &GrowRequest {
                part_dev: Path::new("/dev/fake-pv"),
                old_bytes: 5_242_880,
                target_bytes: 8_388_608,
                lv_target: None,
                resumed: false,
                recorded_baseline: None,
                observed_before: None,
            },
            &mut crate::app::execute::attempt::ExecutionAttempt::for_test(),
        )
        .expect_err("表先行扩大后工具退 0 但 PV 未吸收也必须失败");
        assert!(error.to_string().contains("pv_size"), "{error}");
    }

    #[test]
    fn a_grow_chain_accepts_metadata_and_extent_rounding_at_the_boundary() {
        // 目标 9 MiB、pe_start 1 MiB、extent 1 MiB、尾部元数据预留 1 MiB：
        // 正常吸收后的 pv_size 是 7 MiB，比裸分区字节少两个 extent，不能误拒。
        let platform = pv_platform(vec![
            tool(
                crate::platform::ToolOutcome::Succeeded,
                &pvs_row(9_437_184, 7_340_032, 7),
            ),
            tool(crate::platform::ToolOutcome::Succeeded, ""),
            tool(
                crate::platform::ToolOutcome::Succeeded,
                &pvs_row(9_437_184, 7_340_032, 7),
            ),
        ]);
        grow_chain(
            &platform,
            &GrowRequest {
                part_dev: Path::new("/dev/fake-pv"),
                old_bytes: 9_437_184,
                target_bytes: 9_437_184,
                lv_target: None,
                resumed: false,
                recorded_baseline: None,
                observed_before: None,
            },
            &mut crate::app::execute::attempt::ExecutionAttempt::for_test(),
        )
        .expect("正常取整与尾部元数据预留应被接受");
        let calls = platform.calls();
        assert_eq!(calls.len(), 3, "首跑即使已在边界内也必须 apply：{calls:?}");
        assert_eq!(calls[1].0.kind(), ProgramKind::Pvresize);
    }

    #[test]
    fn a_grow_chain_judges_the_pv_size_not_the_device_size() {
        // 设备从 5242880 长到 8388608（+1 个 3145728 字节的 extent），pv_size
        // 却停在旧值 3145728：PV resize 没有吸收新空间，必须判失败。
        let platform = pv_platform(vec![
            tool(
                crate::platform::ToolOutcome::Succeeded,
                &pvs_row(5_242_880, 3_145_728, 1),
            ),
            tool(crate::platform::ToolOutcome::Succeeded, ""),
            tool(
                crate::platform::ToolOutcome::Succeeded,
                &pvs_row(8_388_608, 3_145_728, 1),
            ),
        ]);
        let error = grow_chain(
            &platform,
            &GrowRequest {
                part_dev: Path::new("/dev/fake-pv"),
                old_bytes: 5_242_880,
                target_bytes: 8_388_608,
                lv_target: None,
                resumed: false,
                recorded_baseline: None,
                observed_before: None,
            },
            &mut crate::app::execute::attempt::ExecutionAttempt::for_test(),
        )
        .expect_err("pv_size 没有随设备增长必须失败");
        assert!(error.to_string().contains("pv_size"), "{error}");
    }

    #[test]
    fn a_grow_chain_rejects_an_unchanged_pv_size_that_falls_inside_the_target_bounds() {
        // 目标 32.5 MiB、pe_start 1 MiB、extent 256 KiB：表与内核先把设备视图
        // 扩到目标的 32.5 MiB，施加前读到的 pv_size 是未吸收的 30.75 MiB，恰好
        // 落在目标可用边界 [30.5 MiB, 31.5 MiB] 内。首跑仍必须 apply；工具退 0
        // 但 pv_size 一分未涨，计划增长 512 KiB 后必须拒绝。
        let old_bytes = 33_554_432u64;
        let target_bytes = 34_078_720u64;
        let pv_size = 32_243_712u64;
        let pe_count = 123u64;
        let platform = pv_platform(vec![
            tool(
                crate::platform::ToolOutcome::Succeeded,
                &pvs_row(target_bytes, pv_size, pe_count),
            ),
            tool(crate::platform::ToolOutcome::Succeeded, ""),
            tool(
                crate::platform::ToolOutcome::Succeeded,
                &pvs_row(target_bytes, pv_size, pe_count),
            ),
        ]);
        let error = grow_chain(
            &platform,
            &GrowRequest {
                part_dev: Path::new("/dev/fake-pv"),
                old_bytes,
                target_bytes,
                lv_target: None,
                resumed: false,
                recorded_baseline: None,
                observed_before: None,
            },
            &mut crate::app::execute::attempt::ExecutionAttempt::for_test(),
        )
        .expect_err("pv_size 在目标边界内但未随增长增加时必须拒绝");
        assert!(
            error.to_string().contains("pv_size") && error.to_string().contains("did not absorb"),
            "{error}"
        );
        let calls = platform.calls();
        assert_eq!(calls.len(), 3, "首跑必须执行 pvresize：{calls:?}");
        assert_eq!(calls[1].0.kind(), ProgramKind::Pvresize);
    }

    #[test]
    fn a_first_run_grow_chain_rejects_a_pv_already_inside_the_target_bounds_without_absorption() {
        // 旧设备 37 MiB、pv_size 36 MiB、目标 41 MiB、pe_start 1 MiB、
        // extent 4 MiB：目标边界是 [36 MiB, 40 MiB]，表与内核先扩后，首跑当前
        // PV 已落在边界内。首跑仍必须 apply pvresize 并由 before + required
        // 证明本次吸收（需要 +4 MiB 到 40 MiB）；未吸收必须拒绝。
        let old_bytes = 37 << 20;
        let target_bytes = 41 << 20;
        let row = pvs_row(target_bytes, 36 << 20, 9);
        let platform = pv_platform(vec![
            tool(crate::platform::ToolOutcome::Succeeded, &row),
            tool(crate::platform::ToolOutcome::Succeeded, ""),
            tool(crate::platform::ToolOutcome::Succeeded, &row),
        ]);
        let error = grow_chain(
            &platform,
            &GrowRequest {
                part_dev: Path::new("/dev/fake-pv"),
                old_bytes,
                target_bytes,
                lv_target: None,
                resumed: false,
                recorded_baseline: None,
                observed_before: None,
            },
            &mut crate::app::execute::attempt::ExecutionAttempt::for_test(),
        )
        .expect_err("首跑即使当前 PV 已在目标边界内，也必须证明本次吸收");
        assert!(
            error.to_string().contains("did not absorb") && error.to_string().contains("pv_size"),
            "{error}"
        );
        let calls = platform.calls();
        assert_eq!(calls.len(), 3, "首跑必须调用 pvresize：{calls:?}");
        assert_eq!(calls[1].0.kind(), ProgramKind::Pvresize);
    }

    #[test]
    fn a_grow_chain_succeeds_only_when_the_pv_absorbed_the_resize() {
        // 同一 extent（3145728）：设备 +1 个 extent，pv_size 也从 1 个涨到
        // 2 个——比分区尺寸小出的部分是 pe_start 与 extent 尾数，不是未吸收。
        let platform = pv_platform(vec![
            tool(
                crate::platform::ToolOutcome::Succeeded,
                &pvs_row(5_242_880, 3_145_728, 1),
            ),
            tool(crate::platform::ToolOutcome::Succeeded, ""),
            tool(
                crate::platform::ToolOutcome::Succeeded,
                &pvs_row(8_388_608, 6_291_456, 2),
            ),
        ]);
        grow_chain(
            &platform,
            &GrowRequest {
                part_dev: Path::new("/dev/fake-pv"),
                old_bytes: 5_242_880,
                target_bytes: 8_388_608,
                lv_target: None,
                resumed: false,
                recorded_baseline: None,
                observed_before: None,
            },
            &mut crate::app::execute::attempt::ExecutionAttempt::for_test(),
        )
        .expect("pv_size 按增量吸收应成立");
    }

    #[test]
    fn a_tail_metadata_area_is_not_counted_as_an_unabsorbed_extent() {
        // 尾部还有一份 1 MiB 元数据副本：设备从 7340032 长到 9437184（+2 个
        // 1 MiB extent），pv_size 从 5 个涨到 7 个。用 `dev_size - pe_start`
        // 推上限会算出 8 个 extent 而误判失败；按增量只要求 +2 个。
        let platform = pv_platform(vec![
            tool(
                crate::platform::ToolOutcome::Succeeded,
                &pvs_row(7_340_032, 5_242_880, 5),
            ),
            tool(crate::platform::ToolOutcome::Succeeded, ""),
            tool(
                crate::platform::ToolOutcome::Succeeded,
                &pvs_row(9_437_184, 7_340_032, 7),
            ),
        ]);
        grow_chain(
            &platform,
            &GrowRequest {
                part_dev: Path::new("/dev/fake-pv"),
                old_bytes: 7_340_032,
                target_bytes: 9_437_184,
                lv_target: None,
                resumed: false,
                recorded_baseline: None,
                observed_before: None,
            },
            &mut crate::app::execute::attempt::ExecutionAttempt::for_test(),
        )
        .expect("尾部元数据预留不得判成未吸收");
    }

    /// 端到端续跑：首跑在写入完成帧前中断，PV 已吸收且记录带有施加前基线证据；
    /// 接手未完成记录重跑同一计划时按记录基线证明吸收，跳过 pvresize，不因
    /// before 增量假设失败。
    #[test]
    fn a_grow_chain_rerun_over_the_pending_record_converges_at_the_target_boundary() {
        let old_bytes = 5_242_880u64;
        let target_bytes = 8_388_608u64;
        let target = vec![0u8; target_bytes as usize];
        let plan = confirmed_pv_grow(old_bytes, target_bytes, &target);
        let absorbed = pvs_row(target_bytes, 6_291_456, 2);
        let mut platform = pv_platform(vec![
            tool(
                crate::platform::ToolOutcome::Succeeded,
                &pvs_row(target_bytes, 3_145_728, 1),
            ),
            tool(crate::platform::ToolOutcome::Succeeded, ""),
            tool(crate::platform::ToolOutcome::Succeeded, &absorbed),
        ]);
        platform.target = Some(std::sync::Arc::new(std::sync::Mutex::new(target.clone())));
        platform.path_kind = crate::platform::TargetKind::File;
        platform
            .fail_barrier_at
            .store(1, std::sync::atomic::Ordering::SeqCst);
        let mut attempt = crate::app::execute::attempt::ExecutionAttempt::for_test();
        execute_plan(&platform, Path::new("/dev/memory"), &plan, &mut attempt)
            .expect_err("首跑在写完成帧前失败，必须保留意图记录");
        let first_calls = platform.calls();
        assert_eq!(first_calls.len(), 3, "首跑执行了 pvresize：{first_calls:?}");
        assert_eq!(first_calls[1].0.kind(), ProgramKind::Pvresize);

        // 重跑：当前 PV 相对记录基线已满足吸收证明，只需读回一次复核；不得再次 pvresize。
        platform
            .replies
            .lock()
            .unwrap()
            .push_back(tool(crate::platform::ToolOutcome::Succeeded, &absorbed));
        platform
            .fail_barrier_at
            .store(0, std::sync::atomic::Ordering::SeqCst);
        let pending_bytes = platform
            .files
            .lock()
            .unwrap()
            .values()
            .next()
            .cloned()
            .expect("首跑留下未完成的意图记录");
        let resumed_plan =
            confirmed_pv_grow_scene(old_bytes, target_bytes, &target, Some(&pending_bytes));
        assert!(
            resumed_plan.resumed_scene(),
            "重跑计划须经准入标记为续跑现场"
        );
        let mut attempt = crate::app::execute::attempt::ExecutionAttempt::begin(&resumed_plan);
        execute_plan(
            &platform,
            Path::new("/dev/memory"),
            &resumed_plan,
            &mut attempt,
        )
        .expect("相对记录基线已吸收的重跑必须收敛成功");
        let calls = platform.calls();
        assert_eq!(calls.len(), 4, "重跑只应再读一次 pvs：{calls:?}");
        assert_eq!(calls[3].0.kind(), ProgramKind::Pvs);
        assert!(
            platform.files.lock().unwrap().is_empty(),
            "收敛完成后记录应已提交并清理"
        );
    }

    /// 接手续跑记录、记录带施加前基线且相对基线已吸收到目标：跳过 pvresize，
    /// 只用一次读回复核吸收证明。
    #[test]
    fn a_resumed_pv_absorb_skips_the_resize_when_absorption_is_proven_against_the_record() {
        let target = 9_437_184u64;
        // 旧设备 7 MiB、旧 pv_size 5 MiB；目标 9 MiB 的正常吸收结果是 7 MiB
        // （pe_start/extent 均为 1 MiB），相对基线净增 2 个 extent 正好覆盖增长。
        assert_ne!(
            5_242_880u64,
            target - 1_048_576,
            "不得用与旧值相同的边界下沿当已吸收样本"
        );
        let platform = pv_platform(vec![tool(
            crate::platform::ToolOutcome::Succeeded,
            &pvs_row(target, 7_340_032, 7),
        )]);
        grow_chain(
            &platform,
            &GrowRequest {
                part_dev: Path::new("/dev/fake-pv"),
                old_bytes: 7_340_032,
                target_bytes: target,
                lv_target: None,
                resumed: true,
                recorded_baseline: Some(PvSizeReport {
                    dev_size: 7_340_032,
                    pv_size: 5_242_880,
                    pe_start: 1_048_576,
                    pv_pe_count: 5,
                    pv_pe_alloc_count: 0,
                }),
                observed_before: None,
            },
            &mut crate::app::execute::attempt::ExecutionAttempt::for_test(),
        )
        .expect("相对记录基线已吸收目标必须收敛成功");
        let calls = platform.calls();
        assert_eq!(calls.len(), 1, "已满足时跳过 apply：{calls:?}");
        assert_eq!(calls[0].0.kind(), ProgramKind::Pvs);
    }

    /// 没有记录基线的执行以施加前 pvs 读数为基线，apply 后按基线增量证明验收。
    #[test]
    fn a_grow_without_recorded_baseline_proves_absorption_against_pre_apply_reading() {
        let platform = pv_platform(vec![
            tool(
                crate::platform::ToolOutcome::Succeeded,
                &pvs_row(5_242_880, 3_145_728, 1),
            ),
            tool(crate::platform::ToolOutcome::Succeeded, ""),
            tool(
                crate::platform::ToolOutcome::Succeeded,
                &pvs_row(8_388_608, 6_291_456, 2),
            ),
        ]);
        grow_chain(
            &platform,
            &GrowRequest {
                part_dev: Path::new("/dev/fake-pv"),
                old_bytes: 5_242_880,
                target_bytes: 8_388_608,
                lv_target: None,
                resumed: true,
                recorded_baseline: None,
                observed_before: None,
            },
            &mut crate::app::execute::attempt::ExecutionAttempt::for_test(),
        )
        .expect("续跑未满足目标仍应 apply 并收敛");
        let calls = platform.calls();
        assert_eq!(calls.len(), 3, "{calls:?}");
        assert_eq!(calls[1].0.kind(), ProgramKind::Pvresize);
    }

    /// 反例：旧设备 37 MiB、旧 pv_size 36 MiB、目标 41 MiB（4 MiB extent），
    /// 目标边界 [36 MiB, 40 MiB]。续跑当前 pv_size 仍是旧的 36 MiB——恰好落在
    /// 边界下沿——不能直接跳过；必须 apply pvresize，退 0 但一分未涨时拒绝。
    #[test]
    fn a_resumed_pv_absorb_reapplies_when_the_old_pv_size_only_falls_inside_the_bounds() {
        let (old_bytes, target, baseline) = (37u64 << 20, 41u64 << 20, 36u64 << 20);
        let unabsorbed = pvs_row(target, baseline, 9);
        let platform = pv_platform(vec![
            tool(crate::platform::ToolOutcome::Succeeded, &unabsorbed),
            tool(crate::platform::ToolOutcome::Succeeded, ""),
            tool(crate::platform::ToolOutcome::Succeeded, &unabsorbed),
        ]);
        let error = grow_chain(
            &platform,
            &GrowRequest {
                part_dev: Path::new("/dev/fake-pv"),
                old_bytes,
                target_bytes: target,
                lv_target: None,
                resumed: true,
                recorded_baseline: Some(baseline_report(target, baseline, 9)),
                observed_before: None,
            },
            &mut crate::app::execute::attempt::ExecutionAttempt::for_test(),
        )
        .expect_err("旧值落在新边界内但相对记录基线未增长时必须拒绝，不得直接跳过");
        assert!(
            error.to_string().contains("did not absorb") && error.to_string().contains("pv_size"),
            "{error}"
        );
        let calls = platform.calls();
        assert_eq!(calls.len(), 3, "必须 apply pvresize：{calls:?}");
        assert_eq!(calls[1].0.kind(), ProgramKind::Pvresize);

        // 同一反例下 pvresize 真正吸收到 40 MiB：按记录基线证明通过。
        let absorbed = 40u64 << 20;
        let platform = pv_platform(vec![
            tool(crate::platform::ToolOutcome::Succeeded, &unabsorbed),
            tool(crate::platform::ToolOutcome::Succeeded, ""),
            tool(
                crate::platform::ToolOutcome::Succeeded,
                &pvs_row(target, absorbed, 10),
            ),
        ]);
        grow_chain(
            &platform,
            &GrowRequest {
                part_dev: Path::new("/dev/fake-pv"),
                old_bytes,
                target_bytes: target,
                lv_target: None,
                resumed: true,
                recorded_baseline: Some(baseline_report(target, baseline, 9)),
                observed_before: None,
            },
            &mut crate::app::execute::attempt::ExecutionAttempt::for_test(),
        )
        .expect("apply 后相对记录基线吸收到 40 MiB 应成立");
        let calls = platform.calls();
        assert_eq!(calls.len(), 3, "{calls:?}");
        assert_eq!(calls[1].0.kind(), ProgramKind::Pvresize);
    }

    fn baseline_report(dev_size: u64, pv_size: u64, pv_pe_count: u64) -> PvSizeReport {
        PvSizeReport {
            dev_size,
            pv_size,
            pe_start: 1_048_576,
            pv_pe_count,
            pv_pe_alloc_count: 0,
        }
    }

    #[test]
    fn the_pv_absorption_predicate_requires_growth_over_the_recorded_baseline() {
        // 目标 32.5 MiB / pe_start 1 MiB / extent 256 KiB：边界 [30.5 MiB, 31.5 MiB]；
        // 旧分区 32 MiB，计划增长 512 KiB = 2 个 extent。
        let old_bytes = 33_554_432u64;
        let target = 34_078_720u64;
        let report = |dev_size: u64, pv_size: u64, pv_pe_count: u64| PvSizeReport {
            dev_size,
            pv_size,
            pe_start: 1_048_576,
            pv_pe_count,
            pv_pe_alloc_count: 0,
        };
        let baseline = report(target, 31_457_280, 120);
        // 123 个 extent：32,243,712 字节，相对 30 MiB 基线净增 3 个 extent，
        // 落在目标边界内并覆盖要求的 +2 个 extent。
        let absorbed = report(target, 32_243_712, 123);
        verify_pv_absorption("/dev/fake-pv", old_bytes, target, &baseline, &absorbed)
            .expect("相对基线已吸收应成立");
        // 同一当前值若被当作未增长的基线（旧尺寸恰好落在新边界内），不成立。
        let unabsorbed = verify_pv_absorption(
            "/dev/fake-pv",
            old_bytes,
            target,
            &report(target, 32_243_712, 123),
            &absorbed,
        )
        .expect_err("没有相对基线增长时不得判为已满足");
        assert!(
            unabsorbed.to_string().contains("did not absorb"),
            "{unabsorbed}"
        );
        // 121 个 extent：低于目标下界 31,981,568 字节。
        let below = verify_pv_absorption(
            "/dev/fake-pv",
            old_bytes,
            target,
            &baseline,
            &report(target, 31_719_424, 121),
        )
        .expect_err("低于目标下界必须拒绝");
        assert!(below.to_string().contains("did not absorb"), "{below}");
        // 设备视图没有到达目标分区尺寸。
        let short_device = verify_pv_absorption(
            "/dev/fake-pv",
            old_bytes,
            target,
            &baseline,
            &report(target - 512, 32_243_712, 123),
        )
        .expect_err("设备视图未到目标必须拒绝");
        assert!(
            short_device.to_string().contains("dev_size"),
            "{short_device}"
        );
    }

    #[test]
    fn unabsorbed_pv_reports_loop_remedy_and_keeps_exit_five() {
        let old_bytes = 33_554_432u64;
        let target = 34_078_720u64;
        let report = |dev_size: u64, pv_size: u64, pv_pe_count: u64| PvSizeReport {
            dev_size,
            pv_size,
            pe_start: 1_048_576,
            pv_pe_count,
            pv_pe_alloc_count: 0,
        };
        let baseline = report(target, 31_457_280, 120);
        let unabsorbed = verify_pv_absorption(
            "/dev/fake-pv",
            old_bytes,
            target,
            &report(target, 32_243_712, 123),
            &report(target, 32_243_712, 123),
        )
        .expect_err("基线等于当前值且未净增长时必须判为未吸收");
        let below = verify_pv_absorption(
            "/dev/fake-pv",
            old_bytes,
            target,
            &baseline,
            &report(target, 31_719_424, 121),
        )
        .expect_err("低于目标下界必须判为未吸收");

        for error in [unabsorbed, below] {
            let text = error.to_string();
            assert!(text.contains("did not absorb"), "{text}");
            assert!(
                text.contains("deactivate the VG") && text.contains("detach the user-side loop"),
                "PV 未吸收失败必须给出停用 VG 与分离用户侧 loop 的补救提示：{text}"
            );
            assert!(
                text.contains("re-run"),
                "PV 未吸收失败必须提示补救后重跑：{text}"
            );
            let mut attempt = ExecutionAttempt::for_test();
            attempt.note_write_issued();
            let outcome = attempt.fail(lvm_exec_error(error));
            assert_eq!(
                outcome.state(),
                crate::app::execute::ExecutionState::NeedsRecovery,
                "已发出 PV 写后的未吸收失败必须归档为待恢复：{outcome:?}"
            );
            assert_eq!(
                outcome.failure(),
                Some(crate::app::execute::FailureKind::NeedsRecovery),
                "待恢复失败类别必须保持 NeedsRecovery：{outcome:?}"
            );
            assert_eq!(
                crate::app::report::exit::exit_of(&outcome),
                crate::app::report::exit::PARTIAL,
                "补救提示不得把待恢复退出码拉离 5：{outcome:?}"
            );
        }
    }

    #[test]
    fn pv_baseline_evidence_round_trips_and_rejects_malformed_payloads() {
        let baseline = baseline_report(41 << 20, 36 << 20, 9);
        let encoded = encode_pv_baseline(&baseline);
        assert!(encoded.starts_with(PV_BASELINE_EVIDENCE_TAG));
        let payload = &encoded[PV_BASELINE_EVIDENCE_TAG.len()..];
        assert_eq!(decode_pv_baseline(payload).expect("应可解码"), baseline);
        assert!(decode_pv_baseline(&payload[..payload.len() - 1]).is_err());
        let mut trailing = payload.to_vec();
        trailing.push(0);
        assert!(decode_pv_baseline(&trailing).is_err());
        let mut zero_extents = payload.to_vec();
        zero_extents[24..32].copy_from_slice(&0u64.to_be_bytes());
        assert!(decode_pv_baseline(&zero_extents).is_err());
    }

    /// 端到端反例：首跑读出基线 36 MiB 并落证据，pvresize 退 0 但未吸收（记录保留）；
    /// 重跑接手同一记录时旧值仍恰好落在新边界 [36 MiB, 40 MiB] 内，不得直接跳过
    /// 报成功：必须再次 apply pvresize，未吸收则拒绝并保留记录，真正吸收后才提交清理。
    #[test]
    fn a_resumed_grow_chain_does_not_commit_an_in_bounds_unabsorbed_pv() {
        let (old_bytes, target, baseline) = (37u64 << 20, 41u64 << 20, 36u64 << 20);
        let target_bytes_vec = vec![0u8; target as usize];
        let plan = confirmed_pv_grow(old_bytes, target, &target_bytes_vec);
        let unabsorbed = pvs_row(target, baseline, 9);
        let absorbed = pvs_row(target, 40 << 20, 10);
        let mut platform = pv_platform(vec![
            tool(crate::platform::ToolOutcome::Succeeded, &unabsorbed),
            tool(crate::platform::ToolOutcome::Succeeded, ""),
            tool(crate::platform::ToolOutcome::Succeeded, &unabsorbed),
        ]);
        platform.target = Some(std::sync::Arc::new(std::sync::Mutex::new(target_bytes_vec)));
        platform.path_kind = crate::platform::TargetKind::File;

        let mut attempt = crate::app::execute::attempt::ExecutionAttempt::for_test();
        let first = execute_plan(&platform, Path::new("/dev/memory"), &plan, &mut attempt)
            .expect_err("首跑 pvresize 退 0 但未吸收必须拒绝");
        assert!(first.to_string().contains("did not absorb"), "{first}");
        assert_eq!(
            platform.files.lock().unwrap().len(),
            1,
            "首跑失败必须保留记录"
        );

        // 重跑一：接手记录，旧值落在目标边界内但相对记录基线未吸收，必须 apply 并拒绝。
        platform.replies.lock().unwrap().extend([
            tool(crate::platform::ToolOutcome::Succeeded, &unabsorbed),
            tool(crate::platform::ToolOutcome::Succeeded, ""),
            tool(crate::platform::ToolOutcome::Succeeded, &unabsorbed),
        ]);
        let mut attempt = crate::app::execute::attempt::ExecutionAttempt::for_test();
        let second = execute_plan(&platform, Path::new("/dev/memory"), &plan, &mut attempt)
            .expect_err("续跑旧值落界但未吸收必须拒绝，不得直接 Committed");
        assert!(second.to_string().contains("did not absorb"), "{second}");
        let calls = platform.calls();
        assert_eq!(
            calls
                .iter()
                .filter(|(program, _)| program.kind() == ProgramKind::Pvresize)
                .count(),
            2,
            "续跑必须再次 apply pvresize，而不是跳过：{calls:?}"
        );
        assert_eq!(
            platform.files.lock().unwrap().len(),
            1,
            "拒绝后记录必须保留"
        );

        // 重跑二：这次 pvresize 真正吸收到 40 MiB，相对记录基线证明通过并清理记录。
        platform.replies.lock().unwrap().extend([
            tool(crate::platform::ToolOutcome::Succeeded, &unabsorbed),
            tool(crate::platform::ToolOutcome::Succeeded, ""),
            tool(crate::platform::ToolOutcome::Succeeded, &absorbed),
        ]);
        let mut attempt = crate::app::execute::attempt::ExecutionAttempt::for_test();
        execute_plan(&platform, Path::new("/dev/memory"), &plan, &mut attempt)
            .expect("相对记录基线吸收到目标后应收敛成功");
        assert!(
            platform.files.lock().unwrap().is_empty(),
            "吸收证明成立后记录应已提交并清理"
        );
    }

    #[test]
    fn an_lv_extend_uses_the_step_target_and_skips_an_already_reached_lv() {
        use crate::app::lvm::{LvSelection, LvState};
        use crate::platform::testing::FakePlatform;

        let extent = 1_048_576u64;
        let selection = LvSelection {
            path: "/dev/vg0/data".to_owned(),
            extent_bytes: extent,
            size: 6 << 20,
            content: diskedit_core::fs::FsKind::Ext,
        };
        let pv_report = PvSizeReport {
            dev_size: 10 << 20,
            pv_size: 8 << 20,
            pe_start: 1_048_576,
            pv_pe_count: 8,
            pv_pe_alloc_count: 5,
        };
        let state = |size: u64| LvState {
            name: "data".to_owned(),
            vg: "vg0".to_owned(),
            size,
            active: true,
        };
        let target = 8 << 20;
        let reached = state(target);
        let empty = FakePlatform::with_replies(Vec::new());
        let step = LvExtend {
            platform: &empty,
            dev: "/dev/fake-pv",
            selection: &selection,
            target_bytes: target,
            pv_report: &pv_report,
        };
        assert!(matches!(
            step.disposition(&reached),
            Disposition::AlreadySatisfied
        ));
        step.verify(&reached, &reached)
            .expect("目标边界成立即复核通过");
        let stayed = step.converge_from(
            reached,
            &mut crate::app::execute::attempt::ExecutionAttempt::for_test(),
            || unreachable!("已达标跳过路径不得再读现场或施加"),
        );
        assert_eq!(stayed.map(|s| s.size), Ok(target));
        assert!(empty.calls().is_empty(), "跳过路径不得下发工具调用");

        // 未达到目标时按“目标 - 当前 LV 尺寸”的剩余量折算 extent，而不是从现状反推目标。
        let platform =
            FakePlatform::with_replies(vec![tool(crate::platform::ToolOutcome::Succeeded, "")]);
        let step = LvExtend {
            platform: &platform,
            dev: "/dev/fake-pv",
            selection: &selection,
            target_bytes: target,
            pv_report: &pv_report,
        };
        step.apply(
            &state(6 << 20),
            &mut crate::app::execute::attempt::ExecutionAttempt::for_test(),
        )
        .expect("应调用 lvextend");
        let calls = platform.calls();
        assert_eq!(calls.len(), 1, "{calls:?}");
        assert_eq!(calls[0].0.kind(), ProgramKind::Lvextend);
        assert_eq!(calls[0].1, vec!["-l", "+2", "-r", "--", "/dev/vg0/data"]);
        let error = step
            .verify(&state(6 << 20), &state(7 << 20))
            .expect_err("低于目标不算成功");
        assert_eq!(
            error.to_string(),
            "lvextend -l +2 reported success, but /dev/vg0/data is 7340032 bytes \
             (expected at least 8388608)"
        );

        // 剩余量不足一个 extent：通过真实入口拒绝，不下发 lvextend。
        let platform = FakePlatform::with_replies(Vec::new());
        let step = LvExtend {
            platform: &platform,
            dev: "/dev/fake-pv",
            selection: &selection,
            target_bytes: target,
            pv_report: &pv_report,
        };
        let error = step
            .apply(
                &state(target - 512),
                &mut crate::app::execute::attempt::ExecutionAttempt::for_test(),
            )
            .expect_err("剩余不足一个 extent 必须拒绝");
        assert_eq!(
            error.to_string(),
            "added 512 bytes, less than one extent (1048576 bytes) — LV left unchanged"
        );
        assert!(platform.calls().is_empty());

        // 需要的 extent 超过空闲数：同样在真实入口拒绝且不调用工具。
        let crowded = PvSizeReport {
            pv_pe_alloc_count: 7,
            ..pv_report
        };
        let platform = FakePlatform::with_replies(Vec::new());
        let step = LvExtend {
            platform: &platform,
            dev: "/dev/fake-pv",
            selection: &selection,
            target_bytes: target,
            pv_report: &crowded,
        };
        let error = step
            .apply(
                &state(6 << 20),
                &mut crate::app::execute::attempt::ExecutionAttempt::for_test(),
            )
            .expect_err("超过空闲 extent 必须拒绝");
        assert_eq!(
            error.to_string(),
            "added 2097152 bytes = 2 extents of 1048576 bytes, but /dev/fake-pv has only 1 \
             unallocated extent(s) — /dev/vg0/data left unchanged"
        );
        assert!(platform.calls().is_empty());
    }

    #[test]
    fn a_shrink_reads_the_pv_size_back_before_reporting_success() {
        let too_large = pv_platform(vec![
            tool(crate::platform::ToolOutcome::Succeeded, ""),
            tool(
                crate::platform::ToolOutcome::Succeeded,
                &pvs_row(8_388_608, 5_242_880, 2),
            ),
        ]);
        let error = shrink_pv(
            &too_large,
            &mut crate::app::execute::attempt::ExecutionAttempt::for_test(),
            Path::new("/dev/fake-pv"),
            4_194_304,
        )
        .expect_err("写工具退 0 但 pv_size 仍大于目标必须失败");
        assert!(error.to_string().contains("did not shrink"), "{error}");

        let read_back_failed = pv_platform(vec![
            tool(crate::platform::ToolOutcome::Succeeded, ""),
            tool(crate::platform::ToolOutcome::Failed(1), ""),
        ]);
        assert!(
            shrink_pv(
                &read_back_failed,
                &mut crate::app::execute::attempt::ExecutionAttempt::for_test(),
                Path::new("/dev/fake-pv"),
                4_194_304
            )
            .is_err(),
            "读回失败不得当作成功"
        );

        let shrunk = pv_platform(vec![
            tool(crate::platform::ToolOutcome::Succeeded, ""),
            tool(
                crate::platform::ToolOutcome::Succeeded,
                &pvs_row(8_388_608, 4_194_304, 2),
            ),
        ]);
        shrink_pv(
            &shrunk,
            &mut crate::app::execute::attempt::ExecutionAttempt::for_test(),
            Path::new("/dev/fake-pv"),
            4_194_304,
        )
        .expect("pv_size 不超过目标应成立");
    }

    #[test]
    fn a_grow_without_recorded_baseline_applies_even_when_pv_is_already_in_interval() {
        // pe_start 1 MiB、extent 4 MiB、目标 41 MiB 的区间为 [36, 40] MiB；当前 pv_size
        // 已是 40 MiB（落在区间内且高于旧容量上界）。没有记录基线时不得凭区间跳过
        // apply，必须以施加前读数为基线证明净吸收。
        let old_bytes = 37u64 << 20;
        let target_bytes = 41u64 << 20;
        let before = baseline_report(target_bytes, 40u64 << 20, 10);
        let platform = pv_platform(vec![
            tool(crate::platform::ToolOutcome::Succeeded, ""),
            tool(
                crate::platform::ToolOutcome::Succeeded,
                &pvs_row(target_bytes, 40u64 << 20, 10),
            ),
        ]);
        let error = grow_chain(
            &platform,
            &GrowRequest {
                part_dev: Path::new("/dev/fake-pv"),
                old_bytes,
                target_bytes,
                lv_target: None,
                resumed: true,
                recorded_baseline: None,
                observed_before: Some(before),
            },
            &mut crate::app::execute::attempt::ExecutionAttempt::for_test(),
        )
        .expect_err("区间内的旧 pv_size 不能替代相对本次基线的吸收证明");
        assert!(error.to_string().contains("did not absorb"), "{error}");
        let calls = platform.calls();
        assert_eq!(calls.len(), 2, "{calls:?}");
        assert_eq!(calls[0].0.kind(), ProgramKind::Pvresize);
    }

    #[test]
    fn pv_layout_contradictions_are_incompatible_and_never_enter_apply() {
        let target_bytes = 8_388_608u64;
        let baseline = pv_size_report(
            &pv_platform(vec![tool(
                crate::platform::ToolOutcome::Succeeded,
                &pvs_row(target_bytes, 3_145_728, 1),
            )]),
            "/dev/fake-pv",
        )
        .expect("基线报表");

        // pe_start 变化（第二行以 pe_start=2MiB 表达）。
        let shifted_pe_start = "/dev/fake-pv|8388608|6291456|2097152|3|0\n".to_owned();
        let shrink_pv_size = pvs_row(target_bytes, 1_048_576, 1);
        for (case, row) in [
            ("pe_start 漂移", shifted_pe_start),
            ("pv_size 跌破基线", shrink_pv_size),
            ("extent 非整除矛盾", pvs_row(target_bytes, 6_291_457, 2)),
        ] {
            let platform = pv_platform(vec![tool(crate::platform::ToolOutcome::Succeeded, &row)]);
            let absorb = PvAbsorb {
                platform: &platform,
                dev: "/dev/fake-pv",
                old_bytes: 5_242_880,
                target_bytes,
                proof: PvProof::Recorded {
                    baseline,
                    allow_skip: true,
                },
            };
            let result = absorb.converge(
                &mut crate::app::execute::attempt::ExecutionAttempt::for_test(),
                || pv_size_report(&platform, "/dev/fake-pv"),
            );
            assert!(result.is_err(), "{case}: 矛盾必须失败关闭");
            let calls = platform.calls();
            assert_eq!(
                calls.len(),
                1,
                "{case}: 只应有首读 pvs，绝不进入 apply：{calls:?}"
            );
            assert_eq!(calls[0].0.kind(), ProgramKind::Pvs);
        }

        let direct = absorb_check_disposition_incompatible(&baseline, target_bytes);
        assert!(direct, "pe_start 漂移直接判 Incompatible");
    }

    fn absorb_check_disposition_incompatible(baseline: &PvSizeReport, target_bytes: u64) -> bool {
        let platform = pv_platform(Vec::new());
        let facts = PvSizeReport {
            dev_size: target_bytes,
            pv_size: 6_291_456,
            pe_start: baseline.pe_start + 1_048_576,
            pv_pe_count: 3,
            pv_pe_alloc_count: 0,
        };
        let absorb = PvAbsorb {
            platform: &platform,
            dev: "/dev/fake-pv",
            old_bytes: 5_242_880,
            target_bytes,
            proof: PvProof::Recorded {
                baseline: *baseline,
                allow_skip: true,
            },
        };
        matches!(absorb.disposition(&facts), Disposition::Incompatible(_))
    }

    #[test]
    fn fresh_grow_persists_intent_and_baseline_in_one_atomic_record() {
        let old_bytes = 5_242_880u64;
        let target_bytes = 8_388_608u64;
        let target = vec![0u8; target_bytes as usize];
        let plan = confirmed_pv_grow(old_bytes, target_bytes, &target);
        let mut platform = pv_platform(vec![
            tool(
                crate::platform::ToolOutcome::Succeeded,
                &pvs_row(target_bytes, 3_145_728, 1),
            ),
            tool(crate::platform::ToolOutcome::Succeeded, ""),
            tool(
                crate::platform::ToolOutcome::Succeeded,
                &pvs_row(target_bytes, 6_291_456, 2),
            ),
        ]);
        platform.target = Some(std::sync::Arc::new(std::sync::Mutex::new(target.clone())));
        platform.path_kind = crate::platform::TargetKind::File;
        platform
            .fail_barrier_at
            .store(1, std::sync::atomic::Ordering::SeqCst);
        let mut attempt = crate::app::execute::attempt::ExecutionAttempt::for_test();
        execute_plan(&platform, Path::new("/dev/memory"), &plan, &mut attempt)
            .expect_err("目标同步失败时记录留在盘上");

        // 生产 execute_plan 路径：意图帧与基线证据帧同批一次写入，不做事后补写。
        let writes = platform
            .events
            .lock()
            .unwrap()
            .iter()
            .filter(|event| {
                matches!(
                    **event,
                    "record-write" | "completion-record" | "commit-record"
                )
            })
            .count();
        assert_eq!(
            writes,
            1,
            "意图与基线证据必须只产生一次记录写入：{:?}",
            platform.events.lock().unwrap()
        );

        let pending_bytes = platform
            .files
            .lock()
            .unwrap()
            .values()
            .next()
            .cloned()
            .expect("盘上有未完成记录");
        let decoded = diskedit_core::record::decode(&pending_bytes).expect("记录可解码");
        assert_eq!(decoded.frames.len(), 2, "只有意图帧与基线证据帧");
        assert_eq!(
            decoded.frames[0].kind,
            diskedit_core::record::FrameKind::Intent
        );
        assert!(!decoded.frames[0].completed);
        assert_eq!(
            decoded.frames[1].kind,
            diskedit_core::record::FrameKind::Progress
        );
        assert!(!decoded.frames[1].completed);
        let payload = decoded.frames[1]
            .intent
            .strip_prefix(PV_BASELINE_EVIDENCE_TAG)
            .expect("证据带基线标签");
        let baseline = decode_pv_baseline(payload).expect("基线证据可解码");
        assert_eq!(baseline.pv_size, 3_145_728);
        assert_eq!(baseline.dev_size, target_bytes);
        assert_eq!(baseline.pe_start, 1_048_576);
    }

    #[test]
    fn completed_irreversible_record_verifies_read_only_and_commits_cleanup() {
        let old_bytes = 5_242_880u64;
        let target_bytes = 8_388_608u64;
        let target = vec![0u8; target_bytes as usize];
        let plan = confirmed_pv_grow(old_bytes, target_bytes, &target);
        let absorbed = pvs_row(target_bytes, 6_291_456, 2);
        let mut platform = pv_platform(vec![
            tool(
                crate::platform::ToolOutcome::Succeeded,
                &pvs_row(target_bytes, 3_145_728, 1),
            ),
            tool(crate::platform::ToolOutcome::Succeeded, ""),
            tool(crate::platform::ToolOutcome::Succeeded, &absorbed),
        ]);
        platform.target = Some(std::sync::Arc::new(std::sync::Mutex::new(target.clone())));
        platform.path_kind = crate::platform::TargetKind::File;
        // 首跑在 remove_record 清理阶段注入失败：完成帧已落盘但记录仍在。
        platform
            .fail_next_remove
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let mut attempt = crate::app::execute::attempt::ExecutionAttempt::for_test();
        execute_plan(&platform, Path::new("/dev/memory"), &plan, &mut attempt)
            .expect_err("记录删除失败时首跑报错但留下带完成帧的记录");
        let (record_path, committed_bytes) = platform
            .files
            .lock()
            .unwrap()
            .iter()
            .next()
            .map(|(k, v)| (k.clone(), v.clone()))
            .expect("完成帧记录仍在盘上");
        // 截去 commit 阶段写入的终态 Committed 帧，模拟“完成帧已落盘、commit 前断电”现场。
        let decoded_committed = diskedit_core::record::decode(&committed_bytes).expect("可解码");
        let mut frames = decoded_committed.frames;
        assert_eq!(
            frames.last().map(|f| f.kind),
            Some(diskedit_core::record::FrameKind::Committed)
        );
        frames.pop();
        let pending_bytes = diskedit_core::record::encode(&decoded_committed.body, &frames)
            .expect("无终态帧记录可编码");
        platform
            .files
            .lock()
            .unwrap()
            .insert(record_path, pending_bytes.clone());
        assert!(
            diskedit_core::record::decode(&pending_bytes)
                .expect("可解码")
                .frames
                .last()
                .is_some_and(|frame| frame.completed),
            "盘上记录已带完成帧"
        );
        platform.calls.lock().unwrap().clear();

        // 正例：当前 PV 仍满足吸收 -> 只读 pvs 核对后直接提交清理，绝不重跑 pvresize。
        platform
            .replies
            .lock()
            .unwrap()
            .push_back(tool(crate::platform::ToolOutcome::Succeeded, &absorbed));
        let resumed_plan =
            confirmed_pv_grow_scene(old_bytes, target_bytes, &target, Some(&pending_bytes));
        let mut attempt = crate::app::execute::attempt::ExecutionAttempt::begin(&resumed_plan);
        execute_plan(
            &platform,
            Path::new("/dev/memory"),
            &resumed_plan,
            &mut attempt,
        )
        .expect("完成帧记录经只读核对满足后应提交清理成功");
        assert!(platform.files.lock().unwrap().is_empty(), "记录应被清理");
        let calls = platform.calls();
        assert_eq!(calls.len(), 1, "只应做一次只读 pvs 核对：{calls:?}");
        assert_eq!(calls[0].0.kind(), ProgramKind::Pvs);

        // 反例：当前 PV 不满足吸收 -> 只读核对失败，保留记录待恢复且不重跑工具。
        let mut attempt2 = crate::app::execute::attempt::ExecutionAttempt::for_test();
        // 重造一份带完成帧的记录到 files 中用于反例：重跑首跑逻辑再注入删除失败。
        let mut platform2 = pv_platform(vec![
            tool(
                crate::platform::ToolOutcome::Succeeded,
                &pvs_row(target_bytes, 3_145_728, 1),
            ),
            tool(crate::platform::ToolOutcome::Succeeded, ""),
            tool(crate::platform::ToolOutcome::Succeeded, &absorbed),
            tool(
                crate::platform::ToolOutcome::Succeeded,
                &pvs_row(target_bytes, 3_145_728, 1),
            ),
        ]);
        platform2.target = Some(std::sync::Arc::new(std::sync::Mutex::new(target.clone())));
        platform2.path_kind = crate::platform::TargetKind::File;
        platform2
            .fail_next_remove
            .store(true, std::sync::atomic::Ordering::SeqCst);
        execute_plan(&platform2, Path::new("/dev/memory"), &plan, &mut attempt2)
            .expect_err("首跑注入删除失败");
        let (key2, raw2) = platform2
            .files
            .lock()
            .unwrap()
            .iter()
            .next()
            .map(|(k, v)| (k.clone(), v.clone()))
            .expect("完成帧记录");
        let decoded2 = diskedit_core::record::decode(&raw2).expect("可解码");
        let mut frames2 = decoded2.frames;
        frames2.pop();
        let bytes2 = diskedit_core::record::encode(&decoded2.body, &frames2).expect("可编码");
        platform2.files.lock().unwrap().insert(key2, bytes2.clone());
        let resumed2 = confirmed_pv_grow_scene(old_bytes, target_bytes, &target, Some(&bytes2));
        let mut attempt3 = crate::app::execute::attempt::ExecutionAttempt::begin(&resumed2);
        let err = execute_plan(
            &platform2,
            Path::new("/dev/memory"),
            &resumed2,
            &mut attempt3,
        );
        assert!(err.is_err(), "目标未满足时不得按完成帧收尾成功");
        assert!(
            !platform2.files.lock().unwrap().is_empty(),
            "只读核对失败必须保留记录待恢复"
        );
        let calls2 = platform2.calls();
        assert_eq!(
            calls2
                .iter()
                .filter(|c| c.0.kind() == ProgramKind::Pvresize)
                .count(),
            1,
            "反例重跑绝不再次 pvresize（总 pvresize 次数停在首跑 1 次）：{calls2:?}"
        );
    }

    #[test]
    fn an_unpaired_irreversible_grow_intent_is_refused_before_tools_or_baseline_reads() {
        use crate::platform::testing::IDENTITY;
        let old_bytes = 5_242_880u64;
        let target_bytes = 8_388_608u64;
        let target = vec![0u8; target_bytes as usize];
        let plan0 = confirmed_pv_grow(old_bytes, target_bytes, &target);
        let intent = plan0
            .bound_stage_intent(0, LVM_INTENT)
            .expect("绑定意图可构造");
        let mut platform = pv_platform(Vec::new());
        platform.target = Some(std::sync::Arc::new(std::sync::Mutex::new(target.clone())));
        platform.path_kind = crate::platform::TargetKind::File;
        let mut setup_attempt = crate::app::execute::attempt::ExecutionAttempt::for_test();
        let mut setup_session =
            RecordSession::prepare(&platform, IDENTITY, target_bytes, &mut setup_attempt)
                .expect("准备写记录会话");
        setup_session
            .begin_irreversible(&mut setup_attempt, plan0.request_digest(), &intent)
            .expect("写入无基线不可逆意图");
        drop(setup_session);
        let record_path = platform
            .files
            .lock()
            .unwrap()
            .keys()
            .next()
            .cloned()
            .expect("记录已写入");
        let unpaired = platform.files.lock().unwrap()[&record_path].clone();
        let resumed = confirmed_pv_grow_scene(old_bytes, target_bytes, &target, Some(&unpaired));
        platform.calls.lock().unwrap().clear();

        let mut attempt = crate::app::execute::attempt::ExecutionAttempt::begin(&resumed);
        let error = execute_plan(&platform, Path::new("/dev/memory"), &resumed, &mut attempt)
            .expect_err("缺配对基线的不可逆 PV 扩容意图必须失败关闭");
        assert!(matches!(error, ExecError::Record(_)), "{error:?}");
        assert!(
            platform.calls.lock().unwrap().is_empty(),
            "拒绝前不得运行任何外部工具：{:?}",
            platform.calls.lock().unwrap()
        );
        assert_eq!(
            platform.files.lock().unwrap().get(&record_path),
            Some(&unpaired),
            "拒绝后原记录逐字节保留"
        );
        assert_eq!(platform.target_bytes(), target, "目标字节不得改动");
    }

    #[test]
    fn lv_grow_target_zero_target_is_refused_before_any_tool() {
        let platform = pv_platform(Vec::new());
        let error = grow_chain(
            &platform,
            &GrowRequest {
                part_dev: Path::new("/dev/fake-pv"),
                old_bytes: 5 << 20,
                target_bytes: 9 << 20,
                lv_target: Some(LvGrowTarget {
                    path: "vg0/data".to_owned(),
                    target_bytes: 0,
                }),
                resumed: false,
                recorded_baseline: None,
                observed_before: None,
            },
            &mut crate::app::execute::attempt::ExecutionAttempt::for_test(),
        )
        .expect_err("零 LV 目标必须在执行层拒绝");
        assert!(error.to_string().contains("must be positive"), "{error}");
        assert!(platform.calls().is_empty(), "拒绝前不得运行任何工具");
    }

    #[test]
    fn external_lvm_write_tools_advance_attempt_exposure() {
        use crate::platform::{DeviceMatch, IndeterminateReason, ToolOutcome};
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let target_bytes = 8u64 << 20;
        let target_vec = vec![0u8; target_bytes as usize];

        for (case_name, outcome, expected) in [
            (
                "pvresize zero exit without absorption",
                ToolOutcome::Succeeded,
                crate::app::execute::attempt::Exposure::WriteIssued,
            ),
            (
                "pvresize failed",
                ToolOutcome::Failed(1),
                crate::app::execute::attempt::Exposure::WriteIssued,
            ),
            (
                "pvresize indeterminate",
                ToolOutcome::Indeterminate(IndeterminateReason::Signaled),
                crate::app::execute::attempt::Exposure::WriteUncertain,
            ),
        ] {
            let mut platform = pv_platform(Vec::new());
            platform.device_match = DeviceMatch::Same;
            platform.path_kind = crate::platform::TargetKind::File;
            platform.target = Some(Arc::new(std::sync::Mutex::new(target_vec.clone())));
            let out = outcome.clone();
            platform.run_hook = Some(Arc::new(move |program, _args| {
                let kind = program.kind();
                if kind == ProgramKind::Pvs {
                    Some(tool(
                        ToolOutcome::Succeeded,
                        &pvs_row(8_388_608, 3_145_728, 1),
                    ))
                } else if kind == ProgramKind::Pvresize {
                    Some(tool(out.clone(), ""))
                } else {
                    None
                }
            }));
            let plan = confirmed_pv_grow(5_242_880, target_bytes, &target_vec);
            let mut attempt = crate::app::execute::attempt::ExecutionAttempt::for_test();
            execute_plan(&platform, Path::new("/dev/memory"), &plan, &mut attempt)
                .expect_err("PV 未吸收或工具失败必须报错");
            assert_eq!(
                attempt.exposure(),
                expected,
                "{case_name}: 外部写工具发出后暴露不得停在 RecordDurable"
            );
        }

        for (outcome, expected) in [
            (
                ToolOutcome::Failed(1),
                crate::app::execute::attempt::Exposure::WriteIssued,
            ),
            (
                ToolOutcome::Indeterminate(IndeterminateReason::TimedOut),
                crate::app::execute::attempt::Exposure::WriteUncertain,
            ),
        ] {
            let shrink_bytes = 4u64 << 20;
            let shrink_vec = vec![0u8; shrink_bytes as usize];
            let mut platform = pv_platform(Vec::new());
            platform.device_match = DeviceMatch::Same;
            platform.path_kind = crate::platform::TargetKind::File;
            platform.target = Some(Arc::new(std::sync::Mutex::new(shrink_vec.clone())));
            let out = outcome.clone();
            platform.run_hook = Some(Arc::new(move |program, _args| {
                let kind = program.kind();
                if kind == ProgramKind::Pvs {
                    Some(tool(
                        ToolOutcome::Succeeded,
                        &pvs_row(4_194_304, 4_194_304, 4),
                    ))
                } else if kind == ProgramKind::Pvresize {
                    Some(tool(out.clone(), ""))
                } else {
                    None
                }
            }));
            let plan = confirmed_pv_shrink(shrink_bytes, &shrink_vec);
            let mut attempt = crate::app::execute::attempt::ExecutionAttempt::for_test();
            execute_plan(&platform, Path::new("/dev/memory"), &plan, &mut attempt)
                .expect_err("缩 PV 工具失败必须报错");
            assert_eq!(
                attempt.exposure(),
                expected,
                "shrink_pv 工具发出后暴露必须按结局推进"
            );
        }

        let lvextend_lv_size = 4u64 << 20;
        let mut lv_platform = pv_platform(Vec::new());
        lv_platform.device_match = DeviceMatch::Same;
        lv_platform.path_kind = crate::platform::TargetKind::File;
        let lv_target = 20u64 << 20;
        let lv_vec = vec![0u8; lv_target as usize];
        lv_platform.target = Some(Arc::new(std::sync::Mutex::new(lv_vec.clone())));
        let pvs_reads = Arc::new(AtomicUsize::new(0));
        lv_platform.run_hook = Some(Arc::new(move |program, args| {
            let has = |needle: &str| args.iter().any(|a| a.contains(needle));
            let kind = program.kind();
            if kind == ProgramKind::Pvs && has("reportformat") {
                Some(tool(
                    ToolOutcome::Succeeded,
                    "{\"report\":[{\"pv\":[{\"pv_name\":\"/dev/fake-pv\",\"vg_name\":\"vg0\"}]}]}",
                ))
            } else if kind == ProgramKind::Pvs {
                let read_index = pvs_reads.fetch_add(1, Ordering::SeqCst);
                let row = if read_index == 0 {
                    pvs_row(20_971_520, 8_388_608, 2)
                } else {
                    pvs_row(20_971_520, 16_777_216, 4)
                };
                Some(tool(ToolOutcome::Succeeded, &row))
            } else if kind == ProgramKind::Vgs {
                Some(tool(
                    ToolOutcome::Succeeded,
                    "{\"report\":[{\"vg\":[{\"vg_extent_size\":\"4194304\"}]}]}",
                ))
            } else if kind == ProgramKind::Lvs && has("devices") {
                Some(tool(
                    ToolOutcome::Succeeded,
                    "{\"report\":[{\"lv\":[{\"lv_name\":\"data\",\"lv_path\":\"/dev/vg0/data\",\"devices\":\"/dev/fake-pv(0)\"}]}]}",
                ))
            } else if kind == ProgramKind::Lvs {
                Some(tool(
                    ToolOutcome::Succeeded,
                    &format!("data|vg0|/dev/vg0/data|{lvextend_lv_size}|-wi-ao----\n"),
                ))
            } else if kind == ProgramKind::Blkid {
                Some(tool(ToolOutcome::Succeeded, "ext4\n"))
            } else if kind == ProgramKind::Pvresize {
                Some(tool(ToolOutcome::Succeeded, ""))
            } else if kind == ProgramKind::Lvextend {
                Some(tool(
                    ToolOutcome::Indeterminate(IndeterminateReason::TimedOut),
                    "",
                ))
            } else {
                None
            }
        }));
        let step = Step::new(
            StepKind::LvmGrowChain {
                partition: 0,
                start_bytes: 0,
                old_bytes: 12_582_912,
                new_bytes: lv_target,
                lv_target: Some(LvGrowTarget {
                    path: "data".to_owned(),
                    target_bytes: 12_582_912,
                }),
            },
            vec![Region::sized(0, lv_target).expect("区间")],
        );
        let stamp_region = Region::sized(0, 512).expect("表摘要区间");
        let stamp =
            diskedit_core::table::TableSnapshot::from_parts(vec![stamp_region], &[&lv_vec[..512]]);
        let occupancy = crate::app::decide::OccupancySnapshot {
            scope: crate::app::decide::OccupancyScope::Target,
            occupancy: crate::platform::Occupancy::Idle,
            partition: None,
            extra_partitions: Vec::new(),
        };
        let context = crate::app::decide::WriteContext::new(
            stamp,
            occupancy,
            crate::app::decide::GeometryExpectation::NotApplicable(512),
        );
        let plan = crate::app::decide::Plan::write(
            vec![step],
            crate::platform::testing::IDENTITY
                .try_strong()
                .expect("强身份"),
            context,
        )
        .expect("LVM LV 计划可构造");
        let current = diskedit_core::evidence::Observation::known(
            crate::platform::testing::IDENTITY,
            diskedit_core::evidence::Source::new("test"),
        );
        let plan = crate::app::decide::confirm(plan, true, &current).expect("计划可确认");
        let mut attempt = crate::app::execute::attempt::ExecutionAttempt::for_test();
        execute_plan(&lv_platform, Path::new("/dev/memory"), &plan, &mut attempt)
            .expect_err("lvextend 结局不明必须报错");
        assert_eq!(
            attempt.exposure(),
            crate::app::execute::attempt::Exposure::WriteUncertain,
            "lvextend Indeterminate 必须推进写不确定暴露"
        );
    }

    #[test]
    fn target_interval_predicate_and_fresh_disposition_stay_distinct() {
        // pe_start 1 MiB、extent 4 MiB、目标 49 MiB 的可用区间为 [44 MiB, 48 MiB]。
        let old_bytes = 37u64 << 20;
        let target_bytes = 41u64 << 20;
        let below = baseline_report(49u64 << 20, 36u64 << 20, 9);
        let in_interval = baseline_report(49u64 << 20, 44u64 << 20, 11);
        let above = baseline_report(49u64 << 20, 52u64 << 20, 13);
        assert!(verify_pv_target_interval("/dev/fake-pv", 49u64 << 20, &in_interval).is_ok());
        let err = verify_pv_target_interval("/dev/fake-pv", 49u64 << 20, &below)
            .expect_err("低于目标区间下限必须拒绝");
        assert!(
            err.to_string()
                .contains("below the target interval minimum"),
            "{err}"
        );
        assert!(verify_pv_target_interval("/dev/fake-pv", 49u64 << 20, &above).is_err());

        let probe_platform = pv_platform(Vec::new());
        let absorb = PvAbsorb {
            platform: &probe_platform,
            dev: "/dev/fake-pv",
            old_bytes: 33u64 << 20,
            target_bytes: 49u64 << 20,
            proof: PvProof::Fresh(below),
        };
        assert!(
            matches!(absorb.disposition(&in_interval), Disposition::NeedApply),
            "Fresh 证明在区间内也必须 NeedApply"
        );

        // 非不可逆占位/首跑走 Fresh：以观测到的写前基线（36 MiB）证明吸收到 40 MiB。
        let baseline = baseline_report(target_bytes, 36u64 << 20, 9);
        let platform = pv_platform(vec![
            tool(crate::platform::ToolOutcome::Succeeded, ""),
            tool(
                crate::platform::ToolOutcome::Succeeded,
                &pvs_row(target_bytes, 40u64 << 20, 10),
            ),
        ]);
        grow_chain(
            &platform,
            &GrowRequest {
                part_dev: Path::new("/dev/fake-pv"),
                old_bytes,
                target_bytes,
                lv_target: None,
                resumed: true,
                recorded_baseline: None,
                observed_before: Some(baseline),
            },
            &mut crate::app::execute::attempt::ExecutionAttempt::for_test(),
        )
        .expect("按观测基线吸收到目标后应成功");
        let calls = platform.calls();
        assert_eq!(calls.len(), 2, "{calls:?}");
        assert_eq!(calls[0].0.kind(), ProgramKind::Pvresize);
    }

    #[test]
    fn an_already_satisfied_disposition_still_verifies_current_facts() {
        struct PretendSatisfied;

        impl ConvergentStep for PretendSatisfied {
            type Facts = u64;

            fn disposition(&self, _facts: &u64) -> Disposition {
                Disposition::AlreadySatisfied
            }

            fn apply(&self, _facts: &u64, _attempt: &mut ExecutionAttempt) -> Result<(), LvmError> {
                unreachable!("AlreadySatisfied 分支不得调用 apply")
            }

            fn verify(&self, _before: &u64, after: &u64) -> Result<(), LvmError> {
                if *after == 42 {
                    Ok(())
                } else {
                    Err(LvmError::Failed(format!(
                        "facts {after} do not meet target 42"
                    )))
                }
            }
        }

        let step = PretendSatisfied;
        let mut attempt = crate::app::execute::attempt::ExecutionAttempt::for_test();
        let error = step
            .converge_from(7, &mut attempt, || {
                unreachable!("AlreadySatisfied 分支不调用读回闭包")
            })
            .expect_err("disposition 判已满足但 verify 不通过时必须失败");
        assert!(
            error.to_string().contains("do not meet target 42"),
            "{error}"
        );

        let ok = step
            .converge_from(42, &mut attempt, || {
                unreachable!("AlreadySatisfied 分支不调用读回闭包")
            })
            .expect("verify 认可当前事实时 AlreadySatisfied 正常返回");
        assert_eq!(ok, 42);
    }
}
