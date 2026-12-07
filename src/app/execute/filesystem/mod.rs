//! 文件系统步骤的执行：经外部工具改写分区内容。
//!
//! 这类步骤没有原像、不可回滚，因此先落一条不可逆意图记录，再动目标字节；
//! 工具退出或中断之后，记录保留在原处交给恢复流程。镜像经 loop 绑定成块设备，
//! 整盘经分区节点寻址，上层只看"设备路径"。

use std::path::{Path, PathBuf};

use diskedit_core::fs::{ContentKind, FsKind, MkfsKind};
use diskedit_core::region::Region;

use super::transaction::RecordSession;
use super::{ExecError, FailureKind, Outcome, WriteChannel};
use crate::app::decide::{ConfirmedPlan, PropertyValue, Step, StepKind};
use crate::app::observe::ContentProperty;
use crate::platform::{LoopBinding, MountControl, Platform, TargetIo, TargetKind};

/// 意图记录里的固定标签：一次文件系统改写。
const FS_INTENT: &[u8] = b"filesystem";
/// 残留签名的擦除半径。
const ERASE_RADIUS: u64 = 32 << 20;
/// 擦除点的上限。
const ERASE_COUNT: u64 = 512;
/// 每个擦除点覆盖的字节数。
const SIGNATURE_SITE_BYTES: u64 = 512 << 10;
/// 分区末尾保护的擦除窗口。
const ERASE_WINDOW_BYTES: u64 = 1 << 30;
/// 单次擦除写入的字节数。
const WIPE_CHUNK: usize = 1 << 20;

mod mkfs;
mod online;
mod property;
mod resize;
mod swap;
mod verify;
mod wipe;

#[cfg(test)]
mod testing;

use mkfs::mkfs_invocation;
use online::execute_online;
use property::{
    no_readback_error, read_uuid, readback_available, set_property, uuid_read_invocation,
};
use resize::{grow, run_checked, shrink};
use swap::rebuild as rebuild_swap;
use wipe::erase_ranges;
use wipe::wipe as wipe_bytes;

pub(super) use online::{execute_online_step, verify_online};
pub(super) use swap::preflight_swap;

pub fn run(platform: &dyn Platform, target: &Path, plan: &ConfirmedPlan) -> Outcome {
    match execute_plan(platform, target, plan) {
        Ok(()) => Outcome::completed(),
        Err((error, touched)) => failure(error, touched),
    }
}

/// 执行一份只含在线扩容步骤的计划。
///
/// 在线形态直接在用户已有的挂载上运行工具，不写分区表、不登记原像、不卸载挂载；
/// 工具启动前仍经记录会话落不可逆意图帧。工具一旦启动，目标字节就可能已经改变，
/// 失败按"已写、待恢复"报告。
pub fn run_online(platform: &dyn Platform, plan: &ConfirmedPlan) -> Outcome {
    match execute_online(platform, plan) {
        Ok(()) => Outcome::completed(),
        Err((error, started)) => {
            if started {
                Outcome::needs_recovery(error.to_string())
            } else {
                failure(error, false)
            }
        }
    }
}

enum FsAction {
    Make {
        partition: u32,
        filesystem: MkfsKind,
        label: Option<String>,
    },
    Grow {
        partition: u32,
        filesystem: FsKind,
        /// 文件系统应长到的字节数（分区容量）。
        bytes: u64,
    },
    Shrink {
        partition: u32,
        filesystem: FsKind,
        bytes: u64,
    },
    RebuildSwap {
        partition: u32,
        start_bytes: u64,
    },
    Set {
        partition: u32,
        property: ContentProperty,
        value: PropertyValue,
        content: ContentKind,
    },
}

impl FsAction {
    fn partition(&self) -> u32 {
        match self {
            Self::Make { partition, .. }
            | Self::Grow { partition, .. }
            | Self::Shrink { partition, .. }
            | Self::RebuildSwap { partition, .. }
            | Self::Set { partition, .. } => *partition,
        }
    }
}

/// 首个写目标字节的步骤号由执行层统一的写前重验组件负责；这里只保留文件系统
/// 动作到块设备视图的映射。
pub(super) fn execute_plan(
    platform: &dyn Platform,
    target: &Path,
    plan: &ConfirmedPlan,
) -> Result<(), (ExecError, bool)> {
    let (step_index, action, region) = fs_action(plan.steps()).map_err(|error| (error, false))?;
    ensure_block_capability(platform, target).map_err(|error| (error, false))?;
    let probe = platform
        .open_target_read_only(target)
        .map_err(|error| (ExecError::from(error), false))?;
    let total_bytes = probe.len();
    let mut session = RecordSession::prepare(platform, plan.identity(), total_bytes)
        .map_err(|error| (error, false))?;
    // 快照类判据只在首个写目标字节之前成立：复合计划里表先被计划自己改写后，
    // 后续步骤看到的不再是计划前的表。
    let pass = if super::preflight::first_target_write(plan.steps()) == Some(step_index) {
        Some(
            super::preflight::gate(platform, target, plan, probe.as_ref(), None)
                .map_err(|error| (error, false))?,
        )
    } else {
        None
    };

    let device = resolve_device(
        platform,
        target,
        action.partition(),
        region.start(),
        region.len(),
    )
    .map_err(|error| (error, false))?;

    // UUID 生成需要写前值；只读回读发生在任何写入与不可逆记录之前，读失败即
    // "尚未动过目标"。
    let before = match &action {
        FsAction::Set {
            property: ContentProperty::Uuid,
            value: PropertyValue::Generate,
            content,
            ..
        } if uuid_read_invocation(*content, device.device()).is_some() => {
            Some(read_uuid(platform, *content, device.device()).map_err(|error| (error, false))?)
        }
        FsAction::Make { .. }
        | FsAction::Grow { .. }
        | FsAction::Shrink { .. }
        | FsAction::RebuildSwap { .. }
        | FsAction::Set { .. } => None,
    };

    // 属性写入必须先有读回出口：缺了就在落不可逆记录之前拒绝，既不调用写工具，
    // 也不留下一条需要恢复的记录。`set_property` 内部还有同一判据作为调用边界。
    if let FsAction::Set {
        property, content, ..
    } = &action
        && !readback_available(*property, *content, device.device())
    {
        return Err((no_readback_error(*property, *content), false));
    }

    session
        .begin_irreversible(plan.request_digest(), FS_INTENT)
        .map_err(|error| (error, false))?;

    match &action {
        FsAction::Make {
            filesystem, label, ..
        } => {
            let sector_size =
                target_sector_size(platform, target).map_err(|error| (error, false))?;
            let ranges = erase_ranges(region.len(), sector_size)
                .map_err(|why| (ExecError::InvalidPlan(why), false))?;
            {
                let mut handle = platform
                    .open_target(device.device())
                    .map_err(|error| (ExecError::from(error), false))?;
                let declared = [Region::sized(0, region.len()).map_err(|_| {
                    (
                        ExecError::InvalidPlan(
                            "the partition region is not constructible".to_owned(),
                        ),
                        false,
                    )
                })?];
                let step_number = u64::try_from(step_index).expect("步骤号可表示");
                let token = session
                    .token(step_number, &declared)
                    .map_err(|error| (error, true))?;
                let pass = pass.as_ref().ok_or_else(|| {
                    (
                        ExecError::InvalidPlan(
                            "the gate pass has not been minted for the first target-write step"
                                .to_owned(),
                        ),
                        false,
                    )
                })?;
                let mut channel = WriteChannel::new(
                    handle.as_mut(),
                    pass,
                    session.id(),
                    session.bound_identity(),
                    token,
                    step_number,
                    &declared,
                )
                .map_err(|error| (error, true))?;
                wipe_bytes(&mut channel, &ranges).map_err(|error| (error, true))?;
                channel.barrier().map_err(|error| (error, true))?;
            }
            let (program, mut args) =
                mkfs_invocation(*filesystem, label.as_deref()).ok_or_else(|| {
                    (
                        ExecError::InvalidPlan(
                            "this content kind has no volume to create".to_owned(),
                        ),
                        true,
                    )
                })?;
            args.push(device.device().display().to_string());
            run_checked(platform, program, &args)
                .map(|_| ())
                .map_err(|(error, _)| (error, true))?;
        }
        FsAction::Grow {
            filesystem, bytes, ..
        } => {
            grow(platform, *filesystem, device.device(), *bytes)?;
        }
        FsAction::Shrink {
            filesystem, bytes, ..
        } => {
            shrink(platform, *filesystem, device.device(), *bytes)?;
        }
        FsAction::RebuildSwap { start_bytes, .. } => {
            rebuild_swap(platform, target, *start_bytes, device.device())?;
        }
        FsAction::Set {
            property,
            value,
            content,
            ..
        } => {
            set_property(
                platform,
                device.device(),
                *property,
                value,
                *content,
                before.as_deref(),
            )?;
        }
    }

    session
        .complete_irreversible()
        .map_err(|error| (error, true))?;
    session.commit().into_exec(true)?;
    Ok(())
}

/// 块设备目标需要块层能力（分区视图、内核重读、挂载）。
///
/// 普通文件经 loop 得到分区视图，不受限；块设备目标在缺能力且无载体时按
/// "不支持"拒绝，而不是照常执行再得到内核 `EPERM`。
pub(super) fn ensure_block_capability<P: TargetIo + MountControl + ?Sized>(
    platform: &P,
    target: &Path,
) -> Result<(), ExecError> {
    match capability_refusal(
        platform.path_kind(target),
        platform.filesystem_ready(target),
    ) {
        Some(error) => Err(error),
        None => Ok(()),
    }
}

/// 纯判据：文件目标不需要块层能力；块设备目标按探测结果决定。
fn capability_refusal(kind: TargetKind, ready: bool) -> Option<ExecError> {
    if kind == TargetKind::BlockDevice && !ready {
        return Some(ExecError::Unsupported(
            "this host cannot adjust a block device's partition view (missing CAP_SYS_ADMIN) and \
             no VM carrier is configured; make DISKEDIT_VM_BUNDLE available or run on a host with \
             the capability"
                .to_owned(),
        ));
    }
    None
}

pub(super) fn check_identity<P: TargetIo + ?Sized>(
    platform: &P,
    target: &Path,
    plan: &ConfirmedPlan,
) -> Result<(), ExecError> {
    if super::identity_still_matches(platform, target, plan.identity()) {
        Ok(())
    } else {
        Err(ExecError::IdentityChanged(
            "the target is no longer the object the plan was made for".to_owned(),
        ))
    }
}

/// 计划里的文件系统步骤、步骤号与它声明的区间。
fn fs_action(steps: &[Step]) -> Result<(usize, FsAction, Region), ExecError> {
    for (index, step) in steps.iter().enumerate() {
        let action = match &step.kind {
            StepKind::MakeFilesystem {
                partition,
                filesystem,
                label,
            } => Some(FsAction::Make {
                partition: *partition,
                filesystem: *filesystem,
                label: label.clone(),
            }),
            StepKind::GrowFilesystem {
                partition,
                filesystem,
                bytes,
            } => Some(FsAction::Grow {
                partition: *partition,
                filesystem: *filesystem,
                bytes: *bytes,
            }),
            StepKind::ShrinkFilesystem {
                partition,
                filesystem,
                bytes,
            } => Some(FsAction::Shrink {
                partition: *partition,
                filesystem: *filesystem,
                bytes: *bytes,
            }),
            StepKind::RebuildSwap {
                partition,
                start_bytes,
                ..
            } => Some(FsAction::RebuildSwap {
                partition: *partition,
                start_bytes: *start_bytes,
            }),
            StepKind::SetProperty {
                partition,
                property,
                value,
                content,
            } => Some(FsAction::Set {
                partition: *partition,
                property: *property,
                value: value.clone(),
                content: *content,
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
            | StepKind::GrowFilesystemOnline { .. }
            | StepKind::ShrinkFilesystemOnline { .. }
            | StepKind::CopyPartition { .. }
            | StepKind::LvmPvShrink { .. }
            | StepKind::LvmGrowChain { .. }
            | StepKind::MovePartition { .. }
            | StepKind::RefreshKernelView { .. }
            | StepKind::RecoverRecords { .. } => None,
        };
        if let Some(action) = action {
            let region = step.regions.first().copied().ok_or_else(|| {
                ExecError::InvalidPlan("the filesystem step declares no region".to_owned())
            })?;
            return Ok((index, action, region));
        }
    }
    Err(ExecError::InvalidPlan(
        "the plan has no filesystem step".to_owned(),
    ))
}

/// 一步文件系统动作对应的块设备视图。
pub(super) struct Device {
    binding: Option<LoopBinding>,
    path: Option<PathBuf>,
}

impl Device {
    pub(super) fn device(&self) -> &Path {
        match (&self.binding, &self.path) {
            (Some(binding), _) => binding.device(),
            (None, Some(path)) => path,
            (None, None) => Path::new(""),
        }
    }
}

pub(super) fn resolve_device<P: TargetIo + MountControl + ?Sized>(
    platform: &P,
    target: &Path,
    partition: u32,
    base: u64,
    len: u64,
) -> Result<Device, ExecError> {
    match platform.path_kind(target) {
        // superfloppy：没有分区可偏移，工具直接作用在镜像文件上（e2fsprogs 一类接受
        // 常规文件）。有分区时仍经 loop 得到带偏移的块设备视图。
        TargetKind::File if partition == 0 && base == 0 => Ok(Device {
            binding: None,
            path: Some(target.to_path_buf()),
        }),
        TargetKind::File => Ok(Device {
            binding: Some(
                platform
                    .bind_loop(target, base, len)
                    .map_err(ExecError::from)?,
            ),
            path: None,
        }),
        TargetKind::BlockDevice => Ok(Device {
            binding: None,
            path: Some(
                platform
                    .partition_device(target, partition)
                    .map_err(ExecError::from)?,
            ),
        }),
        TargetKind::Other => Err(ExecError::InvalidPlan(
            "the target is neither an image nor a block device".to_owned(),
        )),
    }
}

pub(super) fn target_sector_size<P: TargetIo + ?Sized>(
    platform: &P,
    target: &Path,
) -> Result<u64, ExecError> {
    let handle = platform
        .open_target_read_only(target)
        .map_err(ExecError::from)?;
    handle.resolved_sector_size().ok_or_else(|| {
        ExecError::Unsupported(
            "the target's logical sector size is not reported; refusing to assume one".to_owned(),
        )
    })
}

/// 把执行错误归入终态：已碰过目标就报告待恢复，否则按错误类别报告未写。
pub(super) fn failure(error: ExecError, touched: bool) -> Outcome {
    if touched {
        return Outcome::needs_recovery(error.to_string());
    }
    match &error {
        ExecError::Unsupported(_) => {
            Outcome::unwritten(FailureKind::Unsupported, error.to_string())
        }
        ExecError::Record(_)
        | ExecError::IdentityChanged(_)
        | ExecError::InvalidPlan(_)
        | ExecError::Occupied(_)
        | ExecError::UsageUnknown(_) => Outcome::unwritten(FailureKind::Refused, error.to_string()),
        ExecError::Platform(_) | ExecError::Io(_) => {
            Outcome::unwritten(FailureKind::FailedBeforeWrite, error.to_string())
        }
        ExecError::Postcondition(_) | ExecError::Injected(_) => {
            Outcome::unwritten(FailureKind::Internal, error.to_string())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::execute::ExecError;
    use crate::platform::TargetKind;

    #[test]
    fn a_block_device_without_the_capability_is_refused_as_unsupported() {
        // 普通文件经 loop 得到分区视图，不需要块层能力。
        assert!(capability_refusal(TargetKind::File, false).is_none());
        // 块设备缺能力且无载体：按不支持拒绝，而不是照常执行再得到 EPERM。
        assert!(matches!(
            capability_refusal(TargetKind::BlockDevice, false),
            Some(ExecError::Unsupported(_))
        ));
        // 有能力时放行。
        assert!(capability_refusal(TargetKind::BlockDevice, true).is_none());
    }
}
