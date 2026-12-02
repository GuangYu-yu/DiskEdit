//! 执行层唯一的写前重验闸。
//!
//! 判定几何、占用与表摘要都取自锁前快照；从判定到真正写目标字节之间目标可能被
//! 外部改动。所有执行器（文件系统、表、resize、relocate、mkfs 路径）都在首个写
//! 目标字节的步骤之前调用 [`gate`]，按同一份判据重新核对一遍：
//!
//! - 身份：从已打开的句柄取设备/文件标识，与计划身份比较，不再按路径 `stat`；
//! - 占用：按计划记录的探测范围重探整盘与受影响分区，`Unknown` 或与快照不符即拒绝；
//! - 表摘要：重读计划取样的表区字节重算摘要，与计划携带的摘要逐字节比较；
//! - 几何：resize/relocate 重读分区表，核对受影响分区的起点与长度。
//!
//! 任一项不成立都返回结构化 [`ExecError`]，调用方在尚未写过目标字节的位置归档。

use std::path::Path;

use diskedit_core::evidence::{Generation, Observation, Source};
use diskedit_core::fingerprint::Fingerprint;

use super::ExecError;
use crate::app::decide::ConfirmedPlan;
use crate::app::decide::{Access, OccupancyScope, Step, StepKind};
use crate::app::observe::new::stamp_of;
use crate::app::observe::table;
use crate::app::observe::{PartitionUsageFacts, Probe};
use crate::platform::{Occupancy, Platform, PlatformError, TargetHandle};

/// 写前重验通过后铸造的凭据。
///
/// 只有 [`gate`] 能铸造；字段私有，类型不实现 `Clone` 与 `Copy`。写通道开启必须
/// 收下它，证明这次写入走过持锁后的身份、占用、摘要与几何复核。身份与计划摘要
/// 由闸从已确认计划取出，通道不另外接受调用方传入的同名参数。
pub struct GatePass {
    identity: Fingerprint,
}

impl GatePass {
    fn issue(plan: &ConfirmedPlan) -> Self {
        Self {
            identity: plan.identity(),
        }
    }

    /// 闸复核过的目标身份。
    pub(crate) fn identity(&self) -> Fingerprint {
        self.identity
    }
}

#[cfg(test)]
impl GatePass {
    /// 测试用凭据：只供通道边界单测构造，生产路径一律走 [`gate`] 铸造。
    pub(crate) fn for_test() -> Self {
        Self {
            identity: Fingerprint::strong([0x42; 32]),
        }
    }
}

/// 写前重验的统一入口。
///
/// 调用点必须是本次执行里"即将写目标字节"的那一步之前；`sector_size` 是计划
/// 换算表区摘要所用的逻辑块大小，`None` 时从句柄的内核事实解析。
pub(super) fn gate(
    platform: &dyn Platform,
    target: &Path,
    plan: &ConfirmedPlan,
    handle: &dyn TargetHandle,
    sector_size: Option<u64>,
) -> Result<GatePass, ExecError> {
    verify_identity(plan, handle)?;
    verify_occupancy(platform, target, plan)?;
    verify_stamp(plan, handle, sector_size)?;
    verify_geometry(plan, handle, sector_size)?;
    Ok(GatePass::issue(plan))
}

/// 计划里首个写目标字节的步骤号。
///
/// 快照类判据（摘要与几何）只在这一步之前有意义：复合计划（例如先写表再扩
/// 文件系统）后续步骤看到的是计划自己刚写下的表，不能拿它和计划前的快照再比。
pub(super) fn first_target_write(steps: &[Step]) -> Option<usize> {
    steps
        .iter()
        .position(|step| step.access() == Access::WritesTarget)
}

/// 句柄自证身份必须与计划身份相符。
///
/// 观测能自证设备事实时按事实比对；观测自证不了（或平台给不出句柄身份）时，只有
/// 受控声明身份接受，其余按目标已变拒绝。
fn verify_identity(plan: &ConfirmedPlan, handle: &dyn TargetHandle) -> Result<(), ExecError> {
    let planned = plan.identity();
    let observed = match handle.identity() {
        Ok(observed) => observed,
        // 平台拿不到句柄身份时显式报不支持；计划是受控声明身份时按同一目标放行。
        Err(PlatformError::NotSupported(why)) => {
            if planned.accepts(None) {
                return Ok(());
            }
            return Err(ExecError::Unsupported(why));
        }
        Err(error) => {
            return Err(ExecError::IdentityChanged(format!(
                "the open handle cannot attest the target identity: {error}"
            )));
        }
    };
    // 执行期的重探代次必须不早于判定所用观测；早于下限的读数按"目标已变"处理。
    let floor = plan.identity_generation();
    let attested = Observation::known(
        observed,
        Source::new("target.handle"),
        Generation::new(floor.get().saturating_add(1)),
    )
    .require_generation(floor);
    let Observation::Known {
        value: observed, ..
    } = attested
    else {
        return Err(ExecError::IdentityChanged(
            "the handle identity predates the observation the plan was made on".to_owned(),
        ));
    };
    if planned.accepts(Some(observed)) {
        return Ok(());
    }
    Err(ExecError::IdentityChanged(
        "the open handle is not the object the plan was made for".to_owned(),
    ))
}

/// 计划携带的表摘要必须与此刻的表区字节一致。
///
/// 摘要优先取计划字段；只带写表步骤的计划（例如直接构造的测试计划）回退到该步骤
/// 记录的写前摘要，两个来源在判定层是同一个值。
fn verify_stamp(
    plan: &ConfirmedPlan,
    handle: &dyn TargetHandle,
    sector_size: Option<u64>,
) -> Result<(), ExecError> {
    let Some(expected) = expected_stamp(plan) else {
        return Ok(());
    };
    let sector_size = sector_size
        .or_else(|| handle.resolved_sector_size())
        .ok_or_else(|| {
            ExecError::IdentityChanged("the target no longer reports a sector size".to_owned())
        })?;
    let current = stamp_of(handle, handle.len(), sector_size).map_err(|error| {
        ExecError::IdentityChanged(format!("the partition table cannot be read: {error}"))
    })?;
    if current != expected {
        return Err(ExecError::IdentityChanged(
            "the target bytes changed after the plan was made".to_owned(),
        ));
    }
    Ok(())
}

/// 计划要核对的写前摘要。
fn expected_stamp(plan: &ConfirmedPlan) -> Option<[u8; 32]> {
    plan.stamp().or_else(|| {
        // 只带写表步骤的计划（直接构造的测试计划）没有计划级摘要，回退到该步骤
        // 记录的写前摘要；两个来源在判定层是同一个值。
        plan.steps().iter().find_map(|step| match &step.kind {
            StepKind::WriteTable { stamp, .. } => Some(*stamp),
            StepKind::Inspect
            | StepKind::Check { .. }
            | StepKind::ListRecords
            | StepKind::VerifyRecord { .. }
            | StepKind::ScanRecords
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
            | StepKind::LvmPvShrink { .. }
            | StepKind::LvmGrowChain { .. }
            | StepKind::CopyPartition { .. }
            | StepKind::MovePartition { .. }
            | StepKind::RefreshKernelView { .. }
            | StepKind::RecoverRecords { .. } => None,
        })
    })
}

/// 重读分区表，逐个核对计划记录的受影响分区起点与长度。
fn verify_geometry(
    plan: &ConfirmedPlan,
    handle: &dyn TargetHandle,
    sector_size: Option<u64>,
) -> Result<(), ExecError> {
    if plan.geometry().is_empty() {
        return Ok(());
    }
    let view = table::observe(handle, None, handle.sector_size())?;
    let sector_size = view
        .sector_size()
        .or(sector_size)
        .or_else(|| handle.resolved_sector_size())
        .ok_or_else(|| {
            ExecError::IdentityChanged("the target no longer reports a sector size".to_owned())
        })?;
    for expected in plan.geometry() {
        let found = view.find(expected.number).ok_or_else(|| {
            ExecError::IdentityChanged(format!(
                "partition {} is no longer in the partition table",
                expected.number
            ))
        })?;
        let bytes = expected
            .sectors
            .checked_mul(sector_size)
            .ok_or_else(|| ExecError::InvalidPlan("the planned geometry overflows".to_owned()))?;
        if found.first_lba != expected.start_lba || found.bytes != bytes {
            return Err(ExecError::IdentityChanged(format!(
                "partition {} moved or changed size after planning",
                expected.number
            )));
        }
    }
    Ok(())
}

/// 按计划记录的探测范围重探占用，任何 `Unknown` 或与快照不符都拒绝。
///
/// 与判定层同一套三态语义：`Unknown` 不能当作空闲；只有重探结论与快照逐项相等
/// 才继续。分区挂载、swap 与分区设备占用一并复核。
fn verify_occupancy(
    platform: &dyn Platform,
    target: &Path,
    plan: &ConfirmedPlan,
) -> Result<(), ExecError> {
    let Some(snapshot) = plan.occupancy() else {
        return Ok(());
    };
    let observed = reprobe(platform, target, snapshot.scope.clone()).map_err(|error| {
        ExecError::IdentityChanged(format!("the target's usage could not be probed: {error}"))
    })?;
    if matches!(observed, Occupancy::Unknown { .. }) {
        return Err(ExecError::IdentityChanged(format!(
            "the target's usage is unknown: {}",
            usage_summary(&observed)
        )));
    }
    if observed != snapshot.occupancy {
        return Err(ExecError::IdentityChanged(format!(
            "the target's usage changed after planning: {}, now {}",
            usage_summary(&snapshot.occupancy),
            usage_summary(&observed)
        )));
    }
    let Some(partition) = &snapshot.partition else {
        return Ok(());
    };
    match partition {
        // 镜像分区没有设备节点：按计划记录的偏移重读内容，口径与观测期一致。
        PartitionUsageFacts::ImageContent {
            number,
            offset,
            occupancy: planned,
        } => {
            let occupancy = Probe::from_result(
                platform.content_occupancy_at(target, *offset),
                "the partition content usage",
            );
            if inner_unknown(&occupancy) {
                return Err(ExecError::IdentityChanged(format!(
                    "partition #{number} content usage is unknown before the write"
                )));
            }
            if occupancy != *planned {
                return Err(ExecError::IdentityChanged(format!(
                    "partition #{number} content usage changed after planning"
                )));
            }
            Ok(())
        }
        // 设备分区：挂载、swap、设备占用三项都按计划重探。
        PartitionUsageFacts::Device {
            number,
            mount: planned_mount,
            swap_active: planned_swap,
            occupancy: planned_occupancy,
        } => {
            let mount = Probe::from_result(
                platform.partition_mount(target, *number),
                "the partition mount state",
            );
            let swap_active = Probe::from_result(
                platform.swap_active(target, *number),
                "the partition swap state",
            );
            let occupancy = Probe::from_result(
                platform
                    .partition_device(target, *number)
                    .and_then(|device| platform.occupancy(&device)),
                "the partition usage",
            );
            if is_unknown(&mount) || is_unknown(&swap_active) || inner_unknown(&occupancy) {
                return Err(ExecError::IdentityChanged(format!(
                    "partition #{number} usage is unknown before the write"
                )));
            }
            if mount != *planned_mount {
                return Err(ExecError::IdentityChanged(format!(
                    "partition #{number} mount changed after planning"
                )));
            }
            if swap_active != *planned_swap {
                return Err(ExecError::IdentityChanged(format!(
                    "partition #{number} swap usage changed after planning"
                )));
            }
            if occupancy != *planned_occupancy {
                return Err(ExecError::IdentityChanged(format!(
                    "partition #{number} usage changed after planning"
                )));
            }
            Ok(())
        }
    }
}

fn is_unknown<T>(probe: &Probe<T>) -> bool {
    matches!(probe, Probe::Unknown { .. })
}

fn inner_unknown(probe: &Probe<Occupancy>) -> bool {
    match probe {
        Probe::Unknown { .. } => true,
        Probe::Known(Occupancy::Unknown { .. }) => true,
        Probe::Known(Occupancy::Idle | Occupancy::Used { .. }) => false,
        Probe::Known(Occupancy::MultiDeviceBtrfsMember { .. }) => false,
    }
}

/// 按计划记录的占用范围重新探测整目标占用。
fn reprobe(
    platform: &dyn Platform,
    target: &Path,
    scope: OccupancyScope,
) -> crate::platform::PlatformResult<Occupancy> {
    match scope {
        OccupancyScope::Target => platform.occupancy(target),
        OccupancyScope::TargetLvm => platform.occupancy_for_lvm(target),
        OccupancyScope::TargetThenPartition { number } => {
            let base = platform.occupancy_for_lvm(target)?;
            if !matches!(base, Occupancy::Idle) {
                return Ok(base);
            }
            let device = platform.partition_device(target, number)?;
            platform.occupancy(&device)
        }
    }
}

fn usage_summary(occupancy: &Occupancy) -> String {
    match occupancy {
        Occupancy::Idle => "idle".to_owned(),
        Occupancy::Used { evidence } => format!("in use ({evidence})"),
        Occupancy::MultiDeviceBtrfsMember { evidence } => {
            format!("multi-device btrfs member ({evidence})")
        }
        Occupancy::Unknown { why } => format!("unknown ({why})"),
    }
}
