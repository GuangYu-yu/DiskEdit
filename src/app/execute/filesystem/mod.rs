//! 文件系统步骤的执行：经外部工具改写分区内容。
//!
//! 这类步骤没有原像、不可回滚，因此先落一条不可逆意图记录，再动目标字节；
//! 工具退出或中断之后，记录保留在原处交给恢复流程。镜像经 loop 绑定成块设备，
//! 整盘经分区节点寻址，上层只看"设备路径"。

use std::path::{Path, PathBuf};

use diskedit_core::fs::{ContentKind, FsKind, MkfsKind, catalog, mkfs_invocation, path_operand};
use diskedit_core::region::Region;

use super::failure;
use super::transaction::RecordSession;
use super::{ExecError, Outcome, WriteChannel};
use crate::app::decide::{ConfirmedPlan, PropertyValue, StepKind};
use crate::app::observe::ContentProperty;
use crate::app::readback::{self, ReadbackError};
use crate::app::recovery::FS_INTENT;
use crate::platform::{LoopBinding, MountControl, Platform, TargetHandle, TargetIo, TargetKind};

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

mod online;
mod property;
mod resize;
mod swap;
mod verify;
mod wipe;

#[cfg(test)]
mod testing;

use online::execute_online;
use property::{
    execute_property, prepare_property, read_uuid, readback_available, uuid_read_invocation,
    verify_label,
};
use resize::{grow, run_checked, shrink};
use swap::rebuild as rebuild_swap;
use wipe::erase_ranges;
use wipe::wipe as wipe_bytes;

pub(super) use online::{execute_online_step, online_base_intent, verify_online};
pub(super) use swap::preflight_swap;
pub(super) use verify::{SizeDirection, size_probe_mount, verify_size};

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
        Err((error, touched)) => failure(error, touched),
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
    let (step_index, action, region) = fs_action(plan)?;
    ensure_block_capability(platform, target).map_err(|error| (error, false))?;
    let probe = platform
        .open_target_read_only(target)
        .map_err(|error| (ExecError::from(error), false))?;
    let total_bytes = probe.len();
    let mut session = RecordSession::prepare_for_plan(platform, target, plan, total_bytes)
        .map_err(|error| (error, false))?;
    // 续跑读到的记录来自上一次可能已经动过目标的执行。`resumed()` 只在这里取值：
    // 本会话随后会写下自己的不可逆意图帧，而这之后它对新会话同样为真。
    let continued = session.resumed();
    // `prepare` 之后、目标字节写下之前的失败出口只有这一个：本次没写目标字节，
    // 但盘上的续跑记录说明上一次运行可能已经动过它，这时不能再报"目标未改"。
    let fail = |error: ExecError| (error, continued);
    // 每个文件系统阶段在启动工具或直接擦除前都复核身份与占用；表已提交时
    // 只做内容阶段检查，不拿旧表摘要和旧偏移误判自己的写入。
    let phase = super::preflight::phase_for_step(plan, step_index);
    let pass = super::preflight::gate_for_step(
        platform,
        target,
        plan,
        step_index,
        probe.as_ref(),
        None,
        phase,
    )
    .map_err(fail)?;

    let device = resolve_device_with_probe(
        platform,
        DeviceResolution {
            target,
            expected_target: plan.identity(),
            expected_disk_rdev: probe.block_device_number(),
            partition: action.partition(),
            base: region.start(),
            len: region.len(),
            disk_probe: Some(probe.as_ref()),
        },
    )
    .map_err(fail)?;

    path_operand(device.device())
        .map_err(|error| fail(ExecError::InvalidPlan(error.to_string())))?;
    // UUID 生成需要写前值；只读回读发生在任何写入与不可逆记录之前，读失败即本次
    // 没有动过目标字节（盘上若有续跑记录仍按记录报告）。
    let before = match &action {
        FsAction::Set {
            property: ContentProperty::Uuid,
            value: PropertyValue::Generate,
            content,
            ..
        } => {
            let has_read = uuid_read_invocation(*content, device.device())
                .map_err(|error| fail(ExecError::InvalidPlan(error.to_string())))?
                .is_some();
            if has_read {
                Some(read_uuid(platform, *content, device.device()).map_err(fail)?)
            } else {
                None
            }
        }
        FsAction::Make { .. }
        | FsAction::Grow { .. }
        | FsAction::Shrink { .. }
        | FsAction::RebuildSwap { .. }
        | FsAction::Set { .. } => None,
    };

    // 属性写入的读回出口与完整命令行必须在落不可逆记录之前确定：缺读回出口或
    // 命令不成立都在这里拒绝，既不调用写工具，也不留下一条需要恢复的记录。
    let set_invocation = match &action {
        FsAction::Set {
            property,
            value,
            content,
            ..
        } => Some(
            prepare_property(*property, value, *content, device.device())
                .map_err(|(error, _)| fail(error))?,
        ),
        FsAction::Make { .. }
        | FsAction::Grow { .. }
        | FsAction::Shrink { .. }
        | FsAction::RebuildSwap { .. } => None,
    };

    let make_invocation = match &action {
        FsAction::Make {
            filesystem, label, ..
        } => {
            let (program, mut args) =
                mkfs_invocation(*filesystem, label.as_deref()).ok_or_else(|| {
                    fail(ExecError::InvalidPlan(
                        "this content kind has no volume to create".to_owned(),
                    ))
                })?;
            let target = path_operand(device.device())
                .map_err(|error| fail(ExecError::InvalidPlan(error.to_string())))?;
            args.push(target);
            let sector_size = super::preflight::planned_sector_size(plan).map_err(fail)?;
            let ranges = erase_ranges(region.len(), sector_size)
                .map_err(|why| fail(ExecError::InvalidPlan(why)))?;
            Some(((program, args), ranges))
        }
        FsAction::Grow { .. }
        | FsAction::Shrink { .. }
        | FsAction::RebuildSwap { .. }
        | FsAction::Set { .. } => None,
    };

    // 建卷的内容类型回读命令也必须在写前准备：缺探针或操作数不成立时不擦除、
    // 不调用建卷工具，也不落不可逆记录。
    let make_type_probe = match &action {
        FsAction::Make { filesystem, .. } => {
            let (probe_program, probe_args) = readback::prepare(
                catalog::profile(filesystem.content()).type_readback,
                device.device(),
            )
            .map_err(|error| match error {
                ReadbackError::NoProbe(reason) => fail(ExecError::Unsupported(format!(
                    "{} has no content-type read-back probe: {reason}",
                    filesystem.as_str()
                ))),
                ReadbackError::Operand(reason) => fail(ExecError::InvalidPlan(reason)),
                ReadbackError::ToolMissing { name, .. } => fail(ExecError::Unsupported(format!(
                    "content-type read-back probe {name} is not available"
                ))),
                ReadbackError::Failed(reason) => fail(ExecError::InvalidPlan(reason)),
            })?;
            if !platform.tool_available(probe_program) {
                return Err(fail(ExecError::Unsupported(format!(
                    "{} content-type read-back probe {} is not available; refusing filesystem creation before erasing",
                    filesystem.as_str(),
                    platform.tool_name(probe_program)
                ))));
            }
            Some((probe_program, probe_args))
        }
        FsAction::Grow { .. }
        | FsAction::Shrink { .. }
        | FsAction::RebuildSwap { .. }
        | FsAction::Set { .. } => None,
    };

    let intent = plan
        .bound_stage_intent(step_index, FS_INTENT)
        .map_err(|why| fail(ExecError::InvalidPlan(why)))?;
    session
        .begin_irreversible(plan.request_digest(), &intent)
        .map_err(fail)?;
    // 不可逆意图帧已经落盘：此后任何失败都有一条待恢复记录留在盘上，不能报"未写"。
    let written = |error: ExecError| (error, true);
    if session.irreversible_completed() {
        return Err(written(ExecError::Record(
            "the recorded filesystem action already completed; inspect the target and release the record"
                .to_owned(),
        )));
    }

    match &action {
        FsAction::Make {
            filesystem, label, ..
        } => {
            let ((program, args), ranges) = make_invocation.ok_or_else(|| {
                written(ExecError::InvalidPlan(
                    "the mkfs action has no invocation".to_owned(),
                ))
            })?;
            {
                let mut handle = platform
                    .open_target(device.device())
                    .map_err(|error| written(ExecError::from(error)))?;
                let declared = [Region::sized(0, region.len()).map_err(|_| {
                    written(ExecError::InvalidPlan(
                        "the partition region is not constructible".to_owned(),
                    ))
                })?];
                let step_number = u64::try_from(step_index).expect("步骤号可表示");
                let token = session.token(step_number, &declared).map_err(written)?;
                let mut channel = WriteChannel::new(
                    handle.as_mut(),
                    &pass,
                    session.id(),
                    session.bound_identity(),
                    token,
                    step_number,
                    &declared,
                )
                .map_err(written)?;
                wipe_bytes(&mut channel, &ranges).map_err(written)?;
                channel.finish().map_err(written)?;
            }
            run_checked(platform, program, &args)
                .map(|_| ())
                .map_err(|(error, _)| written(error))?;
            let (probe_program, probe_args) = make_type_probe.ok_or_else(|| {
                written(ExecError::InvalidPlan(
                    "the mkfs action has no prepared content-type probe".to_owned(),
                ))
            })?;
            let actual_type = readback::run(platform, probe_program, &probe_args)
                .map_err(|error| written(ExecError::Postcondition(error.to_string())))?;
            let expected_type = filesystem.type_token();
            if actual_type != expected_type {
                return Err(written(ExecError::Postcondition(format!(
                    "filesystem creation reported success but the target identifies as {actual_type:?}, expected {expected_type:?} for {}",
                    filesystem.as_str()
                ))));
            }
            // 请求带卷标且该内容有已验证的回读出口时，工具退 0 之后还要从目标读回
            // 卷标逐字比对，才算建卷成功；没有回读出口的族（如 F2fs）维持退出码判据。
            if let Some(label) = label
                && readback_available(
                    ContentProperty::Label,
                    filesystem.content(),
                    device.device(),
                )
            {
                verify_label(
                    platform,
                    device.device(),
                    filesystem.content(),
                    &PropertyValue::Text(label.clone()),
                )
                .map_err(|(error, _)| written(error))?;
            }
        }
        // 工具没启动只说明本次没动目标字节；不可逆意图帧已经落盘，续跑记录说明上一次
        // 运行也可能已经动过它，两种情形都不能再报"目标字节未改变"。
        FsAction::Grow {
            filesystem, bytes, ..
        } => {
            grow(platform, *filesystem, device.device(), *bytes)
                .map_err(|(error, _)| written(error))?;
        }
        FsAction::Shrink {
            filesystem, bytes, ..
        } => {
            shrink(platform, *filesystem, device.device(), *bytes)
                .map_err(|(error, _)| written(error))?;
        }
        FsAction::RebuildSwap { start_bytes, .. } => {
            rebuild_swap(platform, target, *start_bytes, device.device())
                .map_err(|(error, _)| written(error))?;
        }
        FsAction::Set {
            property,
            value,
            content,
            ..
        } => {
            let invocation = set_invocation.ok_or_else(|| {
                written(ExecError::InvalidPlan(
                    "the property action has no prepared invocation".to_owned(),
                ))
            })?;
            execute_property(
                platform,
                device.device(),
                *property,
                value,
                *content,
                before.as_deref(),
                invocation,
            )
            .map_err(|(error, _)| written(error))?;
        }
    }

    let durable = super::write::sync_external_writer(platform, device.device()).map_err(written)?;
    session.complete_irreversible(&durable).map_err(written)?;
    session.commit(&durable).into_exec(true)?;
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

/// 计划里唯一的文件系统步骤、步骤号与它声明的区间。
fn fs_action(plan: &ConfirmedPlan) -> Result<(usize, FsAction, Region), (ExecError, bool)> {
    let index = super::single_step_index(plan, "filesystem/content action", |kind| {
        matches!(
            kind,
            StepKind::MakeFilesystem { .. }
                | StepKind::GrowFilesystem { .. }
                | StepKind::ShrinkFilesystem { .. }
                | StepKind::RebuildSwap { .. }
                | StepKind::SetProperty { .. }
        )
    })?;
    let step = &plan.steps()[index];
    let action = match &step.kind {
        StepKind::MakeFilesystem {
            partition,
            filesystem,
            label,
        } => FsAction::Make {
            partition: *partition,
            filesystem: *filesystem,
            label: label.clone(),
        },
        StepKind::GrowFilesystem {
            partition,
            filesystem,
            bytes,
        } => FsAction::Grow {
            partition: *partition,
            filesystem: *filesystem,
            bytes: *bytes,
        },
        StepKind::ShrinkFilesystem {
            partition,
            filesystem,
            bytes,
        } => FsAction::Shrink {
            partition: *partition,
            filesystem: *filesystem,
            bytes: *bytes,
        },
        StepKind::RebuildSwap {
            partition,
            start_bytes,
            ..
        } => FsAction::RebuildSwap {
            partition: *partition,
            start_bytes: *start_bytes,
        },
        StepKind::SetProperty {
            partition,
            property,
            value,
            content,
        } => FsAction::Set {
            partition: *partition,
            property: *property,
            value: value.clone(),
            content: *content,
        },
        StepKind::Inspect
        | StepKind::Check { .. }
        | StepKind::ListRecords
        | StepKind::VerifyRecord { .. }
        | StepKind::ScanRecords
        | StepKind::WriteTable { .. }
        | StepKind::GrowFilesystemOnline { .. }
        | StepKind::ShrinkFilesystemOnline { .. }
        | StepKind::CopyPartition { .. }
        | StepKind::LvmPvShrink { .. }
        | StepKind::LvmGrowChain { .. }
        | StepKind::MovePartition { .. }
        | StepKind::RefreshKernelView { .. }
        | StepKind::RecoverRecords { .. } => {
            return Err((
                ExecError::InvalidPlan(
                    "the filesystem action index does not point to a content step".to_owned(),
                ),
                false,
            ));
        }
    };
    let region = step.regions.first().copied().ok_or_else(|| {
        (
            ExecError::InvalidPlan("the filesystem step declares no region".to_owned()),
            false,
        )
    })?;
    Ok((index, action, region))
}

/// 已在 `resolve_device` 时点核验的一步文件系统动作设备视图。
///
/// 外部工具仍按 `device()` 路径打开节点；内核对象可能在核验后被替换，因此这里
/// 不声称消除路径重开的 TOCTOU。现实边界是：先核对已打开节点的 rdev 与内核
/// 几何，再立即登记意图并 spawn；调用方不得改用另一个未核验路径。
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

/// 解析一步内容动作设备所需的目标身份、授权区间与可选整盘探针。
pub(super) struct DeviceResolution<'a> {
    pub(super) target: &'a Path,
    pub(super) expected_target: diskedit_core::fingerprint::Fingerprint,
    pub(super) expected_disk_rdev: Option<u64>,
    pub(super) partition: u32,
    pub(super) base: u64,
    pub(super) len: u64,
    pub(super) disk_probe: Option<&'a dyn TargetHandle>,
}

#[cfg(test)]
pub(super) fn resolve_device<P: TargetIo + MountControl + ?Sized>(
    platform: &P,
    target: &Path,
    expected_target: diskedit_core::fingerprint::Fingerprint,
    expected_disk_rdev: Option<u64>,
    partition: u32,
    base: u64,
    len: u64,
) -> Result<Device, ExecError> {
    resolve_device_with_probe(
        platform,
        DeviceResolution {
            target,
            expected_target,
            expected_disk_rdev,
            partition,
            base,
            len,
            disk_probe: None,
        },
    )
}

/// `disk_probe` 是写前闸已经打开的整盘句柄。块设备 superfloppy 必须用它证明
/// rdev 与整盘长度，不能再按 `/dev/sda0` 拼出一个不存在的分区节点。
pub(super) fn resolve_device_with_probe<P: TargetIo + MountControl + ?Sized>(
    platform: &P,
    resolution: DeviceResolution<'_>,
) -> Result<Device, ExecError> {
    let DeviceResolution {
        target,
        expected_target,
        expected_disk_rdev,
        partition,
        base,
        len,
        disk_probe,
    } = resolution;
    if partition != 0 {
        if base == 0 || len == 0 {
            return Err(ExecError::InvalidPlan(format!(
                "partition #{partition} content range is [{base}, +{len}); refusing to expose offset 0 or an empty range to a content tool"
            )));
        }
        let end = base.checked_add(len).ok_or_else(|| {
            ExecError::InvalidPlan("the partition content range overflows".to_owned())
        })?;
        if let Some(probe) = disk_probe
            && end > probe.len()
        {
            return Err(ExecError::InvalidPlan(format!(
                "partition #{partition} content range ends at byte {end}, beyond the {}-byte target",
                probe.len()
            )));
        }
    } else if base != 0 {
        return Err(ExecError::InvalidPlan(
            "whole-target partition 0 content range must start at offset 0".to_owned(),
        ));
    }
    match platform.path_kind(target) {
        // superfloppy：没有分区可偏移，工具直接作用在镜像文件上（e2fsprogs 一类接受
        // 常规文件）。有分区时仍经 loop 得到带偏移的块设备视图。
        TargetKind::File if partition == 0 && base == 0 => {
            // superfloppy 没有 loop 映射可核对；重新打开目标并从句柄 fstat
            // 取得身份，要求它与 gate/计划授权的是同一 dev+inode+长度对象。
            let handle = platform
                .open_target_read_only(target)
                .map_err(ExecError::from)?;
            let observed = handle.identity().map_err(ExecError::from)?;
            if !expected_target.accepts(Some(observed)) {
                return Err(ExecError::IdentityChanged(format!(
                    "{target:?} is not the same file object authorized by the write gate"
                )));
            }
            // partition=0/base=0 表示整个文件，而不是一个可忽略 len 的子区间。
            // 工具直接接收该文件路径；若授权区间较短，必须用带 sizelimit 的 loop，
            // 不能把整个文件交给工具后假装仍受 regions 限制。
            let file_len = handle.len();
            if len != file_len {
                return Err(ExecError::InvalidPlan(format!(
                    "the superfloppy content step authorizes {len} bytes at offset 0, but the opened file is {file_len} bytes; \
                     refusing to expose the whole file to a content tool"
                )));
            }
            Ok(Device {
                binding: None,
                path: Some(target.to_path_buf()),
            })
        }
        TargetKind::File => {
            let binding = platform
                .bind_loop(target, base, len)
                .map_err(ExecError::from)?;
            platform
                .verify_loop_binding(&binding, target, expected_target, base, len)
                .map_err(ExecError::from)?;
            Ok(Device {
                binding: Some(binding),
                path: None,
            })
        }
        TargetKind::BlockDevice if partition == 0 && base == 0 => {
            let probe = disk_probe.ok_or_else(|| {
                ExecError::InvalidPlan(
                    "whole-disk superfloppy access requires the opened target handle".to_owned(),
                )
            })?;
            let observed_rdev = probe.block_device_number().ok_or_else(|| {
                ExecError::IdentityChanged(format!(
                    "the opened whole disk {target:?} provides no rdev; refusing superfloppy access"
                ))
            })?;
            if expected_disk_rdev != Some(observed_rdev) {
                return Err(ExecError::IdentityChanged(format!(
                    "{target:?} is not the same authorized whole-disk device"
                )));
            }
            // 严格端口语义要求无法确认拓扑时 Err，不能把探测失败当作整盘。
            if platform
                .partition_node_probe_handle(probe)
                .map_err(ExecError::from)?
            {
                return Err(ExecError::IdentityChanged(format!(
                    "{target:?} resolves to a partition, not the authorized whole disk"
                )));
            }
            // gate 之后按路径重开一次，防止 resolve 时路径已指向另一设备。
            // 这仍不保证外部工具随后第三次打开的是同一路径对象。
            let reopened = platform
                .open_target_read_only(target)
                .map_err(ExecError::from)?;
            let path_rdev = reopened.block_device_number().ok_or_else(|| {
                ExecError::IdentityChanged(format!(
                    "the reopened whole disk {target:?} provides no rdev"
                ))
            })?;
            if path_rdev != observed_rdev {
                return Err(ExecError::IdentityChanged(format!(
                    "{target:?} changed device after the write gate"
                )));
            }
            if platform
                .partition_node_probe_handle(reopened.as_ref())
                .map_err(ExecError::from)?
            {
                return Err(ExecError::IdentityChanged(format!(
                    "the reopened {target:?} is a partition, not the authorized whole disk"
                )));
            }
            let disk_len = reopened.len();
            if len != disk_len {
                return Err(ExecError::InvalidPlan(format!(
                    "the superfloppy content step authorizes {len} bytes at offset 0, but the opened whole disk is {disk_len} bytes; \
                     refusing to expose a different device range to a content tool"
                )));
            }
            Ok(Device {
                binding: None,
                path: Some(target.to_path_buf()),
            })
        }
        TargetKind::BlockDevice => Ok(Device {
            binding: None,
            path: Some(
                platform
                    .open_verified_partition(target, expected_disk_rdev, partition, base, len)
                    .map_err(ExecError::from)?,
            ),
        }),
        TargetKind::Other => Err(ExecError::InvalidPlan(
            "the target is neither an image nor a block device".to_owned(),
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::execute::ExecError;
    use crate::platform::TargetKind;
    use crate::platform::testing::{FakePlatform, IDENTITY};

    fn fingerprint() -> diskedit_core::fingerprint::Fingerprint {
        IDENTITY
    }

    #[test]
    fn file_superfloppy_rejects_a_authorized_subrange_before_any_tool() {
        let platform = FakePlatform::with_target(vec![0u8; 4096]);
        let error = resolve_device(
            &platform,
            Path::new("image"),
            fingerprint(),
            None,
            0,
            0,
            512,
        )
        .err()
        .expect("短 region 不能换得整个文件路径");
        assert!(matches!(error, ExecError::InvalidPlan(_)), "{error:?}");
        assert!(platform.calls().is_empty());
    }

    #[test]
    fn file_superfloppy_accepts_only_the_whole_file_length() {
        let platform = FakePlatform::with_target(vec![0u8; 4096]);
        let device = resolve_device(
            &platform,
            Path::new("image"),
            fingerprint(),
            None,
            0,
            0,
            4096,
        )
        .expect("整个文件仍是合法 superfloppy");
        assert_eq!(device.device(), Path::new("image"));
    }

    #[test]
    fn block_superfloppy_uses_the_whole_disk_and_never_partition_zero() {
        let mut platform = FakePlatform::with_target(vec![0u8; 4096]);
        platform.path_kind = TargetKind::BlockDevice;
        platform.block_rdev = Some(8 << 8);
        let probe = platform
            .open_target_read_only(Path::new("/dev/sda"))
            .expect("整盘句柄");
        let device = resolve_device_with_probe(
            &platform,
            DeviceResolution {
                target: Path::new("/dev/sda"),
                expected_target: fingerprint(),
                expected_disk_rdev: Some(8 << 8),
                partition: 0,
                base: 0,
                len: 4096,
                disk_probe: Some(probe.as_ref()),
            },
        )
        .expect("0 号 superfloppy 应直接使用已验证整盘");
        assert_eq!(device.device(), Path::new("/dev/sda"));
        assert!(
            platform
                .partition_verification_calls
                .lock()
                .unwrap()
                .is_empty(),
            "不得寻找或验证 sda0"
        );
    }

    #[test]
    fn block_superfloppy_rejects_length_rdev_and_partition_topology_mismatches() {
        for (len, rdev, is_partition) in [
            (512, Some(8 << 8), false),
            (4096, None, false),
            (4096, Some(9 << 8), false),
            (4096, Some(8 << 8), true),
        ] {
            let mut platform = FakePlatform::with_target(vec![0u8; 4096]);
            platform.path_kind = TargetKind::BlockDevice;
            platform.block_rdev = rdev;
            platform.handle_is_partition = is_partition;
            let probe = platform
                .open_target_read_only(Path::new("/dev/sda"))
                .expect("句柄");
            let result = resolve_device_with_probe(
                &platform,
                DeviceResolution {
                    target: Path::new("/dev/sda"),
                    expected_target: fingerprint(),
                    expected_disk_rdev: Some(8 << 8),
                    partition: 0,
                    base: 0,
                    len,
                    disk_probe: Some(probe.as_ref()),
                },
            );
            assert!(
                result.is_err(),
                "必须拒绝 len={len} rdev={rdev:?} partition={is_partition}"
            );
            assert!(platform.calls().is_empty());
        }
    }

    #[test]
    fn block_partition_one_keeps_strict_partition_verification() {
        let mut platform = FakePlatform::with_target(vec![0u8; 4096]);
        platform.path_kind = TargetKind::BlockDevice;
        *platform.verified_partition.lock().unwrap() = Some((1, 2048, 1024));
        let device = resolve_device(
            &platform,
            Path::new("/dev/sda"),
            fingerprint(),
            Some(8 << 8),
            1,
            2048,
            1024,
        )
        .expect("1 号分区继续走严格验证");
        assert_eq!(device.device(), Path::new("/dev/sda1"));
        assert_eq!(
            platform
                .partition_verification_calls
                .lock()
                .unwrap()
                .as_slice(),
            &[(1, 2048, 1024)]
        );
    }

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
