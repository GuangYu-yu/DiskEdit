//! 在线扩缩：在用户已有的挂载上运行工具，并复核挂载与身份。
//!
//! 本模块只处理在线路径；离线尺寸回读在 [`super::verify`]，搬迁与顺序执行在
//! [`super::resize`]。

use std::path::Path;

use diskedit_core::fs::{ContentKind, FsKind, OnlineGrow, Program, online_grow, profile};

use super::resize::btrfs_size;
use super::verify::{SizeDirection, verify_size};
use super::*;
use crate::app::decide::{ConfirmedPlan, Step, StepKind};
use crate::platform::{MountControl, Platform, ToolOutcome};

pub(super) struct Online<'a> {
    pub(super) mount_point: &'a Path,
    pub(super) device: &'a Path,
    pub(super) disk: &'a Path,
    pub(super) partition: u32,
    pub(super) filesystem: FsKind,
    pub(super) bytes: u64,
    /// 收缩方向：必须在写表之前执行。
    pub(super) shrink: bool,
}

pub(super) fn execute_online(
    platform: &dyn Platform,
    plan: &ConfirmedPlan,
) -> Result<(), (ExecError, bool)> {
    let step = single_online_step(plan.steps()).map_err(|error| (error, false))?;
    let online = online_facts(step).map_err(|error| (error, false))?;
    // 在线步骤直接改写挂载分区上的字节：工具启动之前过同一道写前重验闸。
    let probe = platform
        .open_target_read_only(online.disk)
        .map_err(|error| (ExecError::from(error), false))?;
    let _pass =
        crate::app::execute::preflight::gate(platform, online.disk, plan, probe.as_ref(), None)
            .map_err(|error| (error, false))?;
    execute_online_step(platform, plan, step)
}

/// 在任何写盘之前复核在线步骤的挂载与整盘身份。
///
/// 在线几何调整先写表、后扩文件系统，两步都要落在同一个已挂载分区上，因此在写表
/// 之前先调用它一次；执行文件系统步前 `execute_online_step` 会再复核一次。
pub(crate) fn verify_online(
    platform: &dyn Platform,
    plan: &ConfirmedPlan,
) -> Result<(), ExecError> {
    let step = online_step(plan.steps())?;
    let online = online_facts(step)?;
    confirm_mount(platform, &online)?;
    check_identity(platform, online.disk, plan)
}

/// 执行一个已确认计划里的在线步骤；调用方负责保证表阶段已成功。
pub(crate) fn execute_online_step(
    platform: &dyn Platform,
    plan: &ConfirmedPlan,
    step: &Step,
) -> Result<(), (ExecError, bool)> {
    let online = online_facts(step).map_err(|error| (error, false))?;
    confirm_mount(platform, &online).map_err(|error| (error, false))?;
    check_identity(platform, online.disk, plan).map_err(|error| (error, false))?;

    match online_invocation(&online) {
        Some((program, args)) if platform.tool_available(program) => {
            run_online_native(platform, &online, program, &args)
        }
        // 在线能力表给出了程序，本机却没有：交给载体，载体也不接受时按不支持报告。
        Some(_) => run_online_carrier(platform, &online),
        // 在线能力表说这个内容没有在线方式：直接按表给出的理由拒绝，不去试探载体。
        None => Err((ExecError::Unsupported(online_refusal(&online)), false)),
    }
}

/// 计划里的在线步骤；必须恰好一个。
pub(super) fn online_step(steps: &[Step]) -> Result<&Step, ExecError> {
    let mut found = steps.iter().filter(|step| {
        matches!(
            step.kind,
            StepKind::GrowFilesystemOnline { .. } | StepKind::ShrinkFilesystemOnline { .. }
        )
    });
    let step = found
        .next()
        .ok_or_else(|| ExecError::InvalidPlan("the plan has no online step".to_owned()))?;
    if found.next().is_some() {
        return Err(ExecError::InvalidPlan(
            "a plan may hold only one online step".to_owned(),
        ));
    }
    Ok(step)
}

/// 在线步骤的现场事实。
pub(super) fn online_facts(step: &Step) -> Result<Online<'_>, ExecError> {
    match &step.kind {
        StepKind::GrowFilesystemOnline {
            mount_point,
            device,
            disk,
            partition,
            filesystem,
            bytes,
        } => Ok(Online {
            mount_point,
            device,
            disk,
            partition: *partition,
            filesystem: *filesystem,
            bytes: *bytes,
            shrink: false,
        }),
        StepKind::ShrinkFilesystemOnline {
            mount_point,
            device,
            disk,
            partition,
            filesystem,
            bytes,
        } => Ok(Online {
            mount_point,
            device,
            disk,
            partition: *partition,
            filesystem: *filesystem,
            bytes: *bytes,
            shrink: true,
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
        | StepKind::LvmPvShrink { .. }
        | StepKind::LvmGrowChain { .. }
        | StepKind::CopyPartition { .. }
        | StepKind::MovePartition { .. }
        | StepKind::RefreshKernelView { .. }
        | StepKind::RecoverRecords { .. } => Err(ExecError::InvalidPlan(
            "the step is not an online filesystem resize".to_owned(),
        )),
    }
}

/// 计划里必须恰好有一个在线步骤。
pub(super) fn single_online_step(steps: &[Step]) -> Result<&Step, ExecError> {
    let mut found = steps.iter().filter(|step| {
        matches!(
            step.kind,
            StepKind::GrowFilesystemOnline { .. } | StepKind::ShrinkFilesystemOnline { .. }
        )
    });
    let step = found
        .next()
        .ok_or_else(|| ExecError::InvalidPlan("the plan has no online step".to_owned()))?;
    if steps.len() != 1 || found.next().is_some() {
        return Err(ExecError::InvalidPlan(
            "an online plan must contain exactly one online step".to_owned(),
        ));
    }
    Ok(step)
}

/// 挂载点必须仍指向计划确认时的同一个分区。
pub(super) fn confirm_mount<P: MountControl + ?Sized>(
    platform: &P,
    online: &Online<'_>,
) -> Result<(), ExecError> {
    use crate::platform::MountFacts;
    match platform
        .mount_facts(online.mount_point)
        .map_err(ExecError::from)?
    {
        MountFacts::Mounted {
            device,
            disk,
            partition,
            ..
        } if device == online.device && disk == online.disk && partition == online.partition => {
            Ok(())
        }
        MountFacts::Mounted { .. }
        | MountFacts::NotMounted
        | MountFacts::NotPartition { .. }
        | MountFacts::Ambiguous
        | MountFacts::Unmapped { .. } => Err(ExecError::IdentityChanged(
            "the mount point no longer resolves to the confirmed partition".to_owned(),
        )),
    }
}

/// 在线扩缩用的程序与参数。
///
/// 程序身份取自档案表的在线列，本函数只决定它拿设备还是挂载点、以及各工具自己的
/// 参数形态；档案表说没有在线方式时返回 `None`，不在执行层另留一份能力判断。
pub(super) fn online_invocation(online: &Online<'_>) -> Option<(Program, Vec<String>)> {
    let mount = online.mount_point.display().to_string();
    let device = online.device.display().to_string();
    let kind = ContentKind::Filesystem(online.filesystem);
    if online.shrink {
        // 在线收缩要求档案允许收缩，且该内容的在线形态本身以挂载点为参数。
        if !profile(kind).shrink.is_supported() {
            return None;
        }
        return match online_grow(kind) {
            OnlineGrow::MountPoint(Program::Btrfs) => Some((
                Program::Btrfs,
                vec![
                    "filesystem".to_owned(),
                    "resize".to_owned(),
                    btrfs_size(online.bytes),
                    mount,
                ],
            )),
            OnlineGrow::Device(_) | OnlineGrow::MountPoint(_) | OnlineGrow::Unsupported(_) => None,
        };
    }
    let program = online_grow(kind).program()?;
    let args = match program {
        Program::Resize2fs => vec![device],
        Program::XfsGrowfs => vec![mount],
        Program::Btrfs => vec![
            "filesystem".to_owned(),
            "resize".to_owned(),
            "max".to_owned(),
            mount,
        ],
        // 档案表给出的程序在这里还没有参数形态：返回 `None` 让执行按不支持停下，
        // 而不是猜一份 argv。
        Program::E2fsck
        | Program::Dumpe2fs
        | Program::Mke2fs
        | Program::Tune2fs
        | Program::Ntfsresize
        | Program::Ntfsfix
        | Program::Ntfslabel
        | Program::FsckF2fs
        | Program::ResizeF2fs
        | Program::XfsRepair
        | Program::XfsAdmin
        | Program::Btrfstune
        | Program::Fatresize
        | Program::Fatlabel
        | Program::FsckVfat
        | Program::Exfatlabel
        | Program::FsckExfat
        | Program::Mkswap
        | Program::Swaplabel
        | Program::Pvs
        | Program::Lvs
        | Program::Vgs
        | Program::Pvresize
        | Program::Lvextend
        | Program::MkfsVfat
        | Program::MkfsExfat
        | Program::MkfsNtfs
        | Program::MkfsXfs
        | Program::MkfsBtrfs
        | Program::MkfsF2fs
        | Program::Mount
        | Program::Umount
        | Program::Losetup
        | Program::Sfdisk
        | Program::Partx
        | Program::Blkid => return None,
    };
    Some((program, args))
}

/// 在线形态被拒绝的理由；与档案表保持同一句话。
pub(super) fn online_refusal(online: &Online<'_>) -> String {
    let kind = ContentKind::Filesystem(online.filesystem);
    if online.shrink && !profile(kind).shrink.is_supported() {
        return format!(
            "{} cannot shrink in place; shrink it offline and rerun",
            online.filesystem.as_str()
        );
    }
    online_grow(kind)
        .reason()
        .map(str::to_owned)
        .unwrap_or_else(|| {
            format!(
                "{} has no online resize form in this build",
                online.filesystem.as_str()
            )
        })
}

/// 本机执行在线扩容：工具运行一次，随后回读尺寸确认真的长到分区末尾。
pub(super) fn run_online_native(
    platform: &dyn Platform,
    online: &Online<'_>,
    program: Program,
    args: &[String],
) -> Result<(), (ExecError, bool)> {
    match platform.run(program, args, crate::platform::TOOL_DEADLINE) {
        Err(error) => Err((ExecError::from(error), false)),
        Ok(run) => match run.outcome {
            ToolOutcome::Succeeded => verify_online_size(platform, online),
            ToolOutcome::Failed(_) | ToolOutcome::Indeterminate(_) => Err((
                ExecError::Postcondition(format!(
                    "{} {}: {}",
                    platform.tool_name(program),
                    run.outcome_text(),
                    run.stderr.trim()
                )),
                true,
            )),
        },
    }
}

/// 在线扩缩之后回读：有只读探针的家族必须真的到位，其余族按"已写、待恢复"
/// 报告，而不是凭工具退出码当作成功。
pub(super) fn verify_online_size(
    platform: &dyn Platform,
    online: &Online<'_>,
) -> Result<(), (ExecError, bool)> {
    let probe = if online.filesystem == FsKind::Xfs {
        online.mount_point
    } else {
        online.device
    };
    let direction = if online.shrink {
        SizeDirection::Shrink
    } else {
        SizeDirection::Grow
    };
    verify_size(platform, online.filesystem, probe, online.bytes, direction)
        .map_err(|error| (error, true))
}
/// 本机没有在线工具时交给虚拟机载体；没有载体就按"不支持"拒绝，而不是照常尝试。
pub(super) fn run_online_carrier(
    platform: &dyn Platform,
    online: &Online<'_>,
) -> Result<(), (ExecError, bool)> {
    use crate::platform::{OnlineRequest, PlatformError};
    if online.shrink {
        return Err((
            ExecError::Unsupported(
                "online shrink needs the local btrfs tool; the VM carrier only grows".to_owned(),
            ),
            false,
        ));
    }
    let carrier = platform
        .carrier()
        .map_err(|error| (ExecError::from(error), false))?;
    let Some(carrier) = carrier else {
        return Err((
            ExecError::Unsupported(format!(
                "no online grow tool for {} is available and no VM carrier is configured; install \
                 the filesystem tools or set DISKEDIT_VM_BUNDLE",
                online.filesystem.as_str()
            )),
            false,
        ));
    };
    let sector_size = target_sector_size(platform, online.disk).map_err(|error| (error, false))?;
    let request = OnlineRequest {
        mount_point: online.mount_point.to_path_buf(),
        device: online.device.to_path_buf(),
        disk: online.disk.to_path_buf(),
        partition: online.partition,
        filesystem: online.filesystem,
        bytes: online.bytes,
        sector_size,
    };
    match carrier.online_grow(&request) {
        Ok(report) => match (report.blocks, report.block_size) {
            (Some(blocks), Some(block_size)) => {
                let total = blocks.saturating_mul(block_size);
                if total > online.bytes || online.bytes - total >= block_size {
                    return Err((
                        ExecError::Postcondition(format!(
                            "the guest reports a {total}-byte filesystem, not the expected {} bytes",
                            online.bytes
                        )),
                        true,
                    ));
                }
                Ok(())
            }
            _ => Err((
                ExecError::Postcondition(
                    "the guest gave no filesystem geometry after the online grow".to_owned(),
                ),
                true,
            )),
        },
        Err(PlatformError::NotSupported(why)) => Err((ExecError::Unsupported(why), false)),
        // 来宾已经启动过：目标可能已被改动，按"已写、待恢复"报告。
        Err(error) => Err((ExecError::Postcondition(error.to_string()), true)),
    }
}
