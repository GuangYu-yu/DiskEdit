//! LVM PV 链的执行：经记录意图包围 PV resize，必要时再扩 LV。
//!
//! 写链函数私有于本模块；共享 `app::lvm` 只提供只读查询与选择。链改的是目标上的
//! 元数据，没有可回滚原像，因此先落不可逆意图记录，再动外部工具。

use std::path::Path;

use diskedit_core::region::Region;

use super::transaction::RecordSession;
use super::{ExecError, FailureKind, Outcome};
use crate::app::decide::{ConfirmedPlan, Step, StepKind};
use crate::app::lvm::{self, LvmError, lv_state, pv_size_report, select_lv, tool_stdout};
use crate::app::recovery::LVM_INTENT;
use crate::platform::{Platform, TargetIo, ToolRunner};
use diskedit_core::fs::{LVM_LV_EXTEND, LVM_PV_RESIZE};

/// 执行一份只含 LVM 步骤的计划。
pub fn run(platform: &dyn Platform, target: &Path, plan: &ConfirmedPlan) -> Outcome {
    match execute_plan(platform, target, plan) {
        Ok(()) => Outcome::completed(),
        Err((error, started)) => {
            if matches!(error, ExecError::KernelUnsynced(_))
                || super::classify(&error) == FailureKind::NeedsRecovery
            {
                return super::failure(error, started);
            }
            if started {
                Outcome::needs_recovery(error.to_string())
            } else {
                Outcome::unwritten(FailureKind::FailedBeforeWrite, error.to_string())
            }
        }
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
        grow_lv: bool,
        lv: Option<String>,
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
            grow_lv,
            lv,
            ..
        } => Action::Grow {
            partition: *partition,
            old_bytes: *old_bytes,
            new_bytes: *new_bytes,
            grow_lv: *grow_lv,
            lv: lv.clone(),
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
) -> Result<(), (ExecError, bool)> {
    let step_index = super::single_step_index(plan, "LVM", StepKind::is_lvm)?;
    let (action, region) = action(&plan.steps()[step_index]).map_err(|error| (error, false))?;
    // 决策层只产出变大的 PV 尺寸；new < old 说明计划自相矛盾。差值不能按 0 处理
    // 后照常放大/改写 PV 元数据——那会把 PV 静默缩小。
    if let Action::Grow {
        old_bytes,
        new_bytes,
        ..
    } = &action
        && new_bytes < old_bytes
    {
        return Err((
            ExecError::InvalidPlan(format!(
                "the grow target {new_bytes} bytes is smaller than the recorded PV size {old_bytes} bytes"
            )),
            false,
        ));
    }
    super::filesystem::ensure_block_capability(platform, target).map_err(|error| (error, false))?;
    let probe = platform
        .open_target_read_only(target)
        .map_err(|error| (ExecError::from(error), false))?;
    super::preflight::verify_identity(plan, probe.as_ref()).map_err(|error| (error, false))?;
    let total_bytes = probe.len();
    let mut session = RecordSession::prepare_for_plan(platform, plan, total_bytes)
        .map_err(|error| (error, false))?;
    // 续跑读到的记录来自上一次可能已经动过目标的执行。`resumed()` 只在这里取值：
    // 本会话随后会写下自己的不可逆意图帧，而这之后它对新会话同样为真。
    let continued = session.resumed();
    // `prepare` 之后、目标字节写下之前的失败出口只有这一个：本次没写目标字节，
    // 但盘上的续跑记录说明上一次运行可能已经动过它，这时不能再报"目标未改"。
    let fail = |error: ExecError| (error, continued);
    super::preflight::verify_identity(plan, probe.as_ref()).map_err(fail)?;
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
    )
    .map_err(fail)?;

    let partition = match &action {
        Action::Shrink { partition, .. } | Action::Grow { partition, .. } => *partition,
    };
    let device = super::filesystem::resolve_device_with_probe(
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
    )
    .map_err(fail)?;

    // 缩 PV 前在边界重核已分配 extent 的末端：计划与执行之间的窗口里分配区可能
    // 长过新的 PV 尺寸，此前的计划结论不能替代这一次现场核对。
    if let Action::Shrink { bytes, .. } = &action {
        let dev = device.device().to_str().ok_or_else(|| {
            fail(ExecError::InvalidPlan(
                "the partition device path is not valid UTF-8".to_owned(),
            ))
        })?;
        let allocated = lvm::pv_allocated_end_bytes(platform, dev)
            .map_err(|error| fail(lvm_exec_error(error)))?;
        shrink_allocated_check(allocated, *bytes).map_err(fail)?;
    }

    let intent = plan.bound_stage_intent(step_index, LVM_INTENT);
    session
        .begin_irreversible(plan.request_digest(), &intent)
        .map_err(fail)?;
    // 不可逆意图帧已经落盘：此后任何失败都有一条待恢复记录留在盘上，不能报"未写"。
    let written = |error: ExecError| (error, true);
    if session.irreversible_completed() {
        return Err(written(ExecError::Record(
            "the recorded LVM action already completed; inspect the target and release the record"
                .to_owned(),
        )));
    }

    let result = match &action {
        Action::Shrink { bytes, .. } => shrink_pv(platform, device.device(), *bytes),
        Action::Grow {
            old_bytes,
            new_bytes,
            grow_lv,
            lv,
            ..
        } => grow_chain(
            platform,
            &GrowRequest {
                part_dev: device.device(),
                delta_bytes: new_bytes - old_bytes,
                expected_pv_bytes: (new_bytes == old_bytes).then_some(*new_bytes),
                grow_lv: *grow_lv,
                want_lv: lv.as_deref(),
            },
        ),
    };
    if let Err(error) = result {
        return Err(written(lvm_exec_error(error)));
    }
    let durable = super::write::sync_external_writer(platform, device.device()).map_err(written)?;
    session.complete_irreversible(&durable).map_err(written)?;
    session.commit(&durable).into_exec(true)?;
    Ok(())
}

fn lvm_exec_error(error: LvmError) -> ExecError {
    ExecError::Io(error.to_string())
}

/// 扩容方向的 PV 链：先让 PV 吸收全部新增空间，必要时再扩目标 LV。
/// 目标尺寸不进这里——吸收上限由 PV 报表自身推出，判据不依赖计划里的旧数字。
struct GrowRequest<'a> {
    part_dev: &'a Path,
    delta_bytes: u64,
    /// 内容-only 续跑没有“本次设备增量”，改用请求分区边界核对 PV 已吸收空间。
    expected_pv_bytes: Option<u64>,
    grow_lv: bool,
    want_lv: Option<&'a str>,
}

/// 扩展量折算的拒绝原因；文案由调用点补上设备与路径。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum GrowthRefusal {
    /// 已带新尺寸但仍有空闲 extent：中断窗口没有落盘依据可判断原计划量。
    AlreadyCarriesSize { free: u64 },
    /// 增量不足一个 extent。
    BelowOneExtent { delta: u64, extent: u64 },
    /// 需要的 extent 超过 PV 的空闲数。
    ExceedsFree { want: u64, free: u64 },
}

/// 本次增量折算出的 extent 数；`Ok(None)` 表示不需要再扩。
fn growth_extents(
    delta_bytes: u64,
    extent_bytes: u64,
    free: u64,
) -> Result<Option<u64>, GrowthRefusal> {
    if delta_bytes == 0 {
        return if free == 0 {
            Ok(None)
        } else {
            Err(GrowthRefusal::AlreadyCarriesSize { free })
        };
    }
    let want = delta_bytes / extent_bytes;
    if want == 0 {
        return Err(GrowthRefusal::BelowOneExtent {
            delta: delta_bytes,
            extent: extent_bytes,
        });
    }
    if want > free {
        return Err(GrowthRefusal::ExceedsFree { want, free });
    }
    Ok(Some(want))
}

/// 读回判定：LV 读到的尺寸必须达到计划目标，低于目标即未成功。
fn growth_reached(after: u64, target: u64) -> bool {
    after >= target
}

/// 执行 PV 链；`grow_lv` 为真时按本次增量折算 extent 并扩 LV。
fn grow_chain<P: ToolRunner + TargetIo + ?Sized>(
    platform: &P,
    chain: &GrowRequest<'_>,
) -> Result<(), LvmError> {
    let dev = chain.part_dev.to_str().ok_or_else(|| {
        LvmError::Failed("the partition device path is not valid UTF-8".to_string())
    })?;
    let selection = if chain.grow_lv {
        Some(select_lv(platform, dev, chain.want_lv)?)
    } else {
        None
    };
    let before = pv_size_report(platform, dev)?;
    tool_stdout(
        platform,
        LVM_PV_RESIZE.program,
        &["--".to_string(), dev.to_string()],
    )?;
    let report = pv_size_report(platform, dev)?;
    // 吸收判据只看这次设备增长：数据区从 `pe_start` 起，尾部可能还有一份固定
    // 大小的元数据副本，用 `dev_size - pe_start` 推上限会把这份预留误判成
    // "没吸收"。改按增量：设备长出 N 个 extent，`pv_size` 至少要多出
    // `floor(增量 / extent) × extent`。拿不到合法 extent 说明报表自相矛盾，
    // 按失败处理而不是猜一个上限。
    let Some(extent) = report
        .pv_size
        .checked_div(report.pv_pe_count)
        .filter(|extent| *extent != 0)
    else {
        return Err(LvmError::Failed(format!(
            "{dev} reports {} extents over {} bytes — the PV report contradicts itself, so the absorbable size cannot be derived",
            report.pv_pe_count, report.pv_size
        )));
    };
    if let Some(target) = chain.expected_pv_bytes {
        let available = report.pv_size;
        if available < target && target - available >= extent {
            return Err(LvmError::Failed(format!(
                "PV resize: {dev} reports pv_size {} bytes after the table was already at the \
                 requested {target}-byte boundary — the PV did not absorb the remaining space",
                report.pv_size
            )));
        }
    } else {
        let grown_bytes = report.dev_size.saturating_sub(before.dev_size);
        let required = grown_bytes / extent * extent;
        if report.pv_size < before.pv_size.saturating_add(required) {
            return Err(LvmError::Failed(format!(
                "PV resize: {dev} grew from {} to {} bytes but reports pv_size {} bytes, below the {} bytes it must gain over the previous {} bytes — the PV did not absorb the resize",
                before.dev_size, report.dev_size, report.pv_size, required, before.pv_size
            )));
        }
    }
    let Some(selection) = selection else {
        return Ok(());
    };
    // 分配数大于总数说明 PV 报表自身矛盾；饱和成 0 会把"报表不可信"伪装成
    // "没有空闲 extent"，这里按失败处理。
    let free = report.pv_pe_count.checked_sub(report.pv_pe_alloc_count).ok_or_else(|| {
        LvmError::Failed(format!(
            "{dev} reports {} allocated extents out of {} — the PV report contradicts itself, so the free extent count cannot be trusted",
            report.pv_pe_alloc_count, report.pv_pe_count
        ))
    })?;
    let want = match growth_extents(chain.delta_bytes, selection.extent_bytes, free) {
        Ok(Some(want)) => want,
        Ok(None) => return Ok(()),
        Err(GrowthRefusal::AlreadyCarriesSize { free }) => {
            return Err(LvmError::Failed(format!(
                "{dev} already carries its new size, so this run has no amount to add, while {free} extent(s) on it are unallocated — the amount an interrupted resize meant for {} is not recorded on disk, and extending by whatever is free would also take space nobody asked for. If the LV is already the size you want, nothing is missing; otherwise extend it explicitly (lvextend -l +<N> -r {}) and rerun to confirm",
                selection.path, selection.path
            )));
        }
        Err(GrowthRefusal::BelowOneExtent { delta, extent }) => {
            return Err(LvmError::Failed(format!(
                "added {delta} bytes, less than one extent ({extent} bytes) — LV left unchanged"
            )));
        }
        Err(GrowthRefusal::ExceedsFree { want, free }) => {
            return Err(LvmError::Failed(format!(
                "added {} bytes = {want} extents of {} bytes, but {dev} has only {free} unallocated extent(s) — {} left unchanged",
                chain.delta_bytes, selection.extent_bytes, selection.path
            )));
        }
    };
    tool_stdout(
        platform,
        LVM_LV_EXTEND.program,
        &[
            "-l".to_string(),
            format!("+{want}"),
            "-r".to_string(),
            "--".to_string(),
            selection.path.clone(),
        ],
    )?;
    let after = lv_state(platform, dev, &selection.path)?;
    let grown = want.checked_mul(selection.extent_bytes).ok_or_else(|| {
        LvmError::Failed("the requested LV growth overflows the address space".to_string())
    })?;
    let target = selection.size.checked_add(grown).ok_or_else(|| {
        LvmError::Failed("the recorded LV target size overflows the address space".to_string())
    })?;
    if !growth_reached(after.size, target) {
        return Err(LvmError::Failed(format!(
            "lvextend -l +{want} reported success, but {} is {} bytes (expected at least {target})",
            selection.path, after.size
        )));
    }
    Ok(())
}

/// 缩容方向的 PV 链：把 PV 元数据缩到 `bytes` 字节（调用方先证明已分配 extent 都在其内）。
fn shrink_pv<P: ToolRunner + TargetIo + ?Sized>(
    platform: &P,
    part_dev: &Path,
    bytes: u64,
) -> Result<(), LvmError> {
    let dev = part_dev.to_str().ok_or_else(|| {
        LvmError::Failed("the partition device path is not valid UTF-8".to_string())
    })?;
    tool_stdout(
        platform,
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
                grow_lv: false,
                lv: None,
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
    fn growth_extent_plan_separates_the_guards_from_the_messages() {
        // 已带新尺寸且没有空闲 extent：没有要补的量，正常结束。
        assert_eq!(growth_extents(0, 4 << 20, 0), Ok(None));
        // 已带新尺寸但仍有空闲 extent：不自动再扩，交人工确认。
        assert_eq!(
            growth_extents(0, 4 << 20, 3),
            Err(GrowthRefusal::AlreadyCarriesSize { free: 3 })
        );
        // 增量不足一个 extent 与超过空闲数各自拒绝。
        assert_eq!(
            growth_extents(1, 4 << 20, 10),
            Err(GrowthRefusal::BelowOneExtent {
                delta: 1,
                extent: 4 << 20
            })
        );
        assert_eq!(
            growth_extents(9 << 20, 4 << 20, 1),
            Err(GrowthRefusal::ExceedsFree { want: 2, free: 1 })
        );
        assert_eq!(growth_extents(8 << 20, 4 << 20, 2), Ok(Some(2)));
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
        platform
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
            crate::app::decide::GeometryExpectation::NotApplicable,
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
        execute_plan(&platform, Path::new("/dev/memory"), &plan).expect("LVM 阶段应成功");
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
        let (error, wrote) = execute_plan(&platform, Path::new("/dev/memory"), &plan)
            .expect_err("目标同步失败必须阻止完成帧");
        assert!(wrote, "外部 LVM 动作已发生，必须按已写归档：{error}");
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
    fn a_grow_chain_judges_the_pv_size_not_the_device_size() {
        // 设备从 5242880 长到 8388608（+1 个 3145728 字节的 extent），pv_size
        // 却停在旧值 3145728：pvresize 没有吸收新空间，必须判失败。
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
                delta_bytes: 0,
                expected_pv_bytes: None,
                grow_lv: false,
                want_lv: None,
            },
        )
        .expect_err("pv_size 没有随设备增长必须失败");
        assert!(error.to_string().contains("pv_size"), "{error}");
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
                delta_bytes: 0,
                expected_pv_bytes: None,
                grow_lv: false,
                want_lv: None,
            },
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
                delta_bytes: 0,
                expected_pv_bytes: None,
                grow_lv: false,
                want_lv: None,
            },
        )
        .expect("尾部元数据预留不得判成未吸收");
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
        let error = shrink_pv(&too_large, Path::new("/dev/fake-pv"), 4_194_304)
            .expect_err("写工具退 0 但 pv_size 仍大于目标必须失败");
        assert!(error.to_string().contains("did not shrink"), "{error}");

        let read_back_failed = pv_platform(vec![
            tool(crate::platform::ToolOutcome::Succeeded, ""),
            tool(crate::platform::ToolOutcome::Failed(1), ""),
        ]);
        assert!(
            shrink_pv(&read_back_failed, Path::new("/dev/fake-pv"), 4_194_304).is_err(),
            "读回失败不得当作成功"
        );

        let shrunk = pv_platform(vec![
            tool(crate::platform::ToolOutcome::Succeeded, ""),
            tool(
                crate::platform::ToolOutcome::Succeeded,
                &pvs_row(8_388_608, 4_194_304, 2),
            ),
        ]);
        shrink_pv(&shrunk, Path::new("/dev/fake-pv"), 4_194_304).expect("pv_size 不超过目标应成立");
    }
}
