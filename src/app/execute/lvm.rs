//! LVM PV 链的执行：经记录意图包围执行 PV resize，必要时再扩 LV。
//!
//! 链改的是目标上的元数据，没有可回滚原像，因此与文件系统步骤同一套约束：先落一条
//! 不可逆意图记录，再动字节。镜像经 loop 绑定分区区间，整盘经分区节点寻址。

use std::path::Path;

use diskedit_core::region::Region;

use super::transaction::RecordSession;
use super::{ExecError, FailureKind, Outcome};
use crate::app::decide::{ConfirmedPlan, Step, StepKind};
use crate::app::lvm::{self, GrowChain, LvmError};
use crate::platform::Platform;

/// 意图记录里的固定标签：一次 PV 元数据改写。
const LVM_INTENT: &[u8] = b"lvm-pv";

/// 执行一份只含 LVM 步骤的计划。
pub fn run(platform: &dyn Platform, target: &Path, plan: &ConfirmedPlan) -> Outcome {
    match execute_plan(platform, target, plan) {
        Ok(()) => Outcome::completed(),
        Err((error, started)) => {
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

fn action(steps: &[Step]) -> Result<(Action, Region), ExecError> {
    // 锁内复核：计划成形处已拒绝多个 LVM 步骤，执行端再核一遍，不取首个静默忽略其余。
    let lvm: Vec<&Step> = steps.iter().filter(|step| step.kind.is_lvm()).collect();
    if lvm.len() > 1 {
        return Err(ExecError::InvalidPlan(
            "the plan carries more than one LVM step".to_owned(),
        ));
    }
    let Some(first) = lvm.first().copied() else {
        return Err(ExecError::InvalidPlan(
            "the plan has no LVM step".to_owned(),
        ));
    };
    let action = match &first.kind {
        StepKind::LvmPvShrink {
            partition, bytes, ..
        } => Some(Action::Shrink {
            partition: *partition,
            bytes: *bytes,
        }),
        StepKind::LvmGrowChain {
            partition,
            old_bytes,
            new_bytes,
            grow_lv,
            lv,
            ..
        } => Some(Action::Grow {
            partition: *partition,
            old_bytes: *old_bytes,
            new_bytes: *new_bytes,
            grow_lv: *grow_lv,
            lv: lv.clone(),
        }),
        StepKind::Inspect
        | StepKind::Check { .. }
        | StepKind::ListRecords
        | StepKind::VerifyRecord { .. }
        | StepKind::ScanRecords
        | StepKind::WriteTable { .. }
        | StepKind::AddPartition { .. }
        | StepKind::DeletePartition { .. }
        | StepKind::ResizePartition { .. }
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
        | StepKind::RecoverRecords { .. } => None,
    };
    if let Some(action) = action {
        let region =
            first.regions.first().copied().ok_or_else(|| {
                ExecError::InvalidPlan("the LVM step declares no region".to_owned())
            })?;
        return Ok((action, region));
    }
    Err(ExecError::InvalidPlan(
        "the plan has no LVM step".to_owned(),
    ))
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
    let (action, region) = action(plan.steps()).map_err(|error| (error, false))?;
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
    super::filesystem::check_identity(platform, target, plan).map_err(|error| (error, false))?;
    let probe = platform
        .open_target_read_only(target)
        .map_err(|error| (ExecError::from(error), false))?;
    let total_bytes = probe.len();
    let mut session = RecordSession::prepare(platform, plan.identity(), total_bytes)
        .map_err(|error| (error, false))?;
    super::filesystem::check_identity(platform, target, plan).map_err(|error| (error, false))?;
    // 快照类判据只在首个写目标字节之前成立：复合计划里表先被计划自己改写后，
    // 后续的 LVM 步看到的不再是计划前的表。
    let step_index = plan
        .steps()
        .iter()
        .position(|step| step.kind.is_lvm())
        .ok_or_else(|| {
            (
                ExecError::InvalidPlan("the plan has no LVM step".to_owned()),
                false,
            )
        })?;
    if super::preflight::first_target_write(plan.steps()) == Some(step_index) {
        super::preflight::gate(platform, target, plan, probe.as_ref(), None)
            .map_err(|error| (error, false))?;
    }

    let partition = match &action {
        Action::Shrink { partition, .. } | Action::Grow { partition, .. } => *partition,
    };
    let device = super::filesystem::resolve_device(
        platform,
        target,
        partition,
        region.start(),
        region.len(),
    )
    .map_err(|error| (error, false))?;

    // 缩 PV 前在边界重核已分配 extent 的末端：计划与执行之间的窗口里分配区可能
    // 长过新的 PV 尺寸，此前的计划结论不能替代这一次现场核对。
    if let Action::Shrink { bytes, .. } = &action {
        let dev = device.device().to_str().ok_or_else(|| {
            (
                ExecError::InvalidPlan("the partition device path is not valid UTF-8".to_owned()),
                false,
            )
        })?;
        let allocated = lvm::pv_allocated_end_bytes(platform, dev)
            .map_err(|error| (lvm_exec_error(error), false))?;
        shrink_allocated_check(allocated, *bytes).map_err(|error| (error, false))?;
    }

    session
        .begin_irreversible(plan.request_digest(), LVM_INTENT)
        .map_err(|error| (error, false))?;

    let result = match &action {
        Action::Shrink { bytes, .. } => lvm::shrink_pv(platform, device.device(), *bytes),
        Action::Grow {
            old_bytes,
            new_bytes,
            grow_lv,
            lv,
            ..
        } => lvm::grow_chain(
            platform,
            &GrowChain {
                part_dev: device.device(),
                expected_bytes: *new_bytes,
                delta_bytes: new_bytes - old_bytes,
                grow_lv: *grow_lv,
                want_lv: lv.as_deref(),
            },
        ),
    };
    if let Err(error) = result {
        return Err((lvm_exec_error(error), true));
    }
    session
        .complete_irreversible()
        .map_err(|error| (error, true))?;
    session.commit().map_err(|error| (error, true))?;
    Ok(())
}

fn lvm_exec_error(error: LvmError) -> ExecError {
    ExecError::Io(error.to_string())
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
        assert!(
            action(&[shrink, grow]).is_err(),
            "两个 LVM 步骤必须在执行端复核拒绝"
        );
    }

    #[test]
    fn a_shrink_covering_the_allocated_end_is_accepted() {
        shrink_allocated_check(4_194_304, 4_194_304).expect("目标等于已分配末端应成立");
        shrink_allocated_check(4_194_304, 8_388_608).expect("目标大于已分配末端应成立");
    }
}
