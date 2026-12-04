//! 文件系统步骤的执行：经外部工具改写分区内容。
//!
//! 这类步骤没有原像、不可回滚，因此先落一条不可逆意图记录，再动目标字节；
//! 工具退出或中断之后，记录保留在原处交给恢复流程。镜像经 loop 绑定成块设备，
//! 整盘经分区节点寻址，上层只看"设备路径"。

use std::path::{Path, PathBuf};

use diskedit_core::fs::{
    ContentKind, FsKind, LabelParse, MkfsKind, OnlineGrow, Program, online_grow, profile,
};
use diskedit_core::region::Region;

use super::transaction::RecordSession;
use super::{ExecError, FailureKind, Outcome, WriteChannel};
use crate::app::decide::{ConfirmedPlan, PropertyValue, Step, StepKind};
use crate::app::observe::ContentProperty;
use crate::platform::{
    LoopBinding, MountControl, Occupancy, Platform, TargetIo, TargetKind, ToolOutcome, ToolRun,
    ToolRunner, remove_empty_directory_best_effort,
};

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

/// 执行一份只含文件系统步骤的计划。
pub fn run(platform: &dyn Platform, target: &Path, plan: &ConfirmedPlan) -> Outcome {
    match execute_plan(platform, target, plan) {
        Ok(()) => Outcome::completed(),
        Err((error, touched)) => failure(error, touched),
    }
}

/// 执行一份只含在线扩容步骤的计划。
///
/// 在线形态直接在用户已有的挂载上运行工具，不写分区表、不登记原像、不卸载挂载。
/// 工具一旦启动，目标字节就可能已经改变，失败按"已写、待恢复"报告。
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

/// 在线扩缩的现场事实。
struct Online<'a> {
    mount_point: &'a Path,
    device: &'a Path,
    disk: &'a Path,
    partition: u32,
    filesystem: FsKind,
    bytes: u64,
    /// 收缩方向：必须在写表之前执行。
    shrink: bool,
}

fn execute_online(platform: &dyn Platform, plan: &ConfirmedPlan) -> Result<(), (ExecError, bool)> {
    let step = single_online_step(plan.steps()).map_err(|error| (error, false))?;
    let online = online_facts(step).map_err(|error| (error, false))?;
    // 在线步骤直接改写挂载分区上的字节：工具启动之前过同一道写前重验闸。
    let probe = platform
        .open_target_read_only(online.disk)
        .map_err(|error| (ExecError::from(error), false))?;
    let _pass = super::preflight::gate(platform, online.disk, plan, probe.as_ref(), None)
        .map_err(|error| (error, false))?;
    execute_online_step(platform, plan, step)
}

/// 在任何写盘之前复核在线步骤的挂载与整盘身份。
///
/// 在线几何调整先写表、后扩文件系统，两步都要落在同一个已挂载分区上，因此在写表
/// 之前先调用它一次；执行文件系统步前 `execute_online_step` 会再复核一次。
pub(super) fn verify_online(
    platform: &dyn Platform,
    plan: &ConfirmedPlan,
) -> Result<(), ExecError> {
    let step = online_step(plan.steps())?;
    let online = online_facts(step)?;
    confirm_mount(platform, &online)?;
    check_identity(platform, online.disk, plan)
}

/// 执行一个已确认计划里的在线步骤；调用方负责保证表阶段已成功。
pub(super) fn execute_online_step(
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
fn online_step(steps: &[Step]) -> Result<&Step, ExecError> {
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
fn online_facts(step: &Step) -> Result<Online<'_>, ExecError> {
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
fn single_online_step(steps: &[Step]) -> Result<&Step, ExecError> {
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
fn confirm_mount<P: MountControl + ?Sized>(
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
fn online_invocation(online: &Online<'_>) -> Option<(Program, Vec<String>)> {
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
fn online_refusal(online: &Online<'_>) -> String {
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
fn run_online_native(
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
fn verify_online_size(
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

/// 尺寸核对的方向：扩容要求到得了目标，收缩要求不超过目标。
#[derive(Clone, Copy, PartialEq, Eq)]
enum SizeDirection {
    Grow,
    Shrink,
}

/// 尺寸判据的唯一入口：按文件系统族运行只读探针，并按方向核对目标字节数。
///
/// `probe_path` 是探针要读的对象：XFS 的 `-n` 读挂载点，其余族读设备。
/// 没有只读探针的族返回 [`ExecError::Unsupported`]，绝不凭工具退出码当作成功。
fn verify_size(
    platform: &dyn Platform,
    kind: FsKind,
    probe_path: &Path,
    expected: u64,
    direction: SizeDirection,
) -> Result<(), ExecError> {
    let path = probe_path.display().to_string();
    match kind {
        FsKind::Ext => {
            let run = probe(platform, Program::Dumpe2fs, &["-h".to_owned(), path])?;
            verify_ext_size(&run, expected)
        }
        FsKind::Ntfs => {
            let run = probe(
                platform,
                Program::Ntfsresize,
                &["--info".to_owned(), "--force".to_owned(), path],
            )?;
            verify_ntfs_size(&run, expected, direction)
        }
        FsKind::Btrfs => {
            let run = probe(
                platform,
                Program::Btrfs,
                &[
                    "inspect-internal".to_owned(),
                    "dump-super".to_owned(),
                    "-f".to_owned(),
                    path,
                ],
            )?;
            verify_btrfs_size(&run, expected, direction == SizeDirection::Shrink)
        }
        FsKind::Xfs => {
            let run = probe(platform, Program::XfsGrowfs, &["-n".to_owned(), path])?;
            verify_xfs_size(&run, expected)
        }
        FsKind::Squashfs
        | FsKind::Erofs
        | FsKind::F2fs
        | FsKind::Exfat
        | FsKind::Vfat
        | FsKind::HfsPlus
        | FsKind::Apfs
        | FsKind::Bcachefs
        | FsKind::Jfs
        | FsKind::Reiserfs
        | FsKind::Udf => Err(ExecError::Unsupported(format!(
            "no read-back size probe is available for {}",
            kind.as_str()
        ))),
    }
}

/// 运行一次只读探针；退出码非零即按"探针失败"报错，不解析半截输出。
fn probe<P: ToolRunner + ?Sized>(
    platform: &P,
    program: Program,
    args: &[String],
) -> Result<ToolRun, ExecError> {
    let run = platform
        .run(program, args, crate::platform::TOOL_DEADLINE)
        .map_err(ExecError::from)?;
    if run.succeeded() {
        return Ok(run);
    }
    Err(ExecError::Postcondition(format!(
        "{} {}: {}",
        platform.tool_name(program),
        run.outcome_text(),
        run.stderr.trim()
    )))
}

/// 本机没有在线工具时交给虚拟机载体；没有载体就按"不支持"拒绝，而不是照常尝试。
fn run_online_carrier(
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

/// 一步文件系统动作。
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
                wipe(&mut channel, &ranges).map_err(|error| (error, true))?;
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
            // 先读旧首部再调工具：UUID 与卷标可能被 fstab/resume 引用，重建必须原样
            // 传回去。读不出来就停在这里，不调用工具，也不生成一个新的随机身份。
            let identity = read_swap_identity(platform, target, *start_bytes)
                .map_err(|error| (error, true))?;
            let mut args = swap_invocation(&identity);
            args.push(device.device().display().to_string());
            run_checked(platform, Program::Mkswap, &args)
                .map(|_| ())
                .map_err(|(error, _)| (error, true))?;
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

/// 换区重建之前从旧首部读出的身份。
///
/// swap 内容可弃，但 UUID 与卷标可能被 fstab/resume 引用：重建必须保住它们，
/// 读不出来时在动表之前停止，而不是悄悄换成随机值。
#[derive(Debug, PartialEq, Eq)]
struct SwapIdentity {
    uuid: Option<String>,
    label: Option<String>,
}

/// 写表之前复核旧 swap 首部可读，避免"表已改、重建身份丢了"。
pub(super) fn preflight_swap(
    platform: &dyn Platform,
    target: &Path,
    plan: &ConfirmedPlan,
) -> Result<(), ExecError> {
    let Some(step) = plan
        .steps()
        .iter()
        .find(|step| matches!(step.kind, StepKind::RebuildSwap { .. }))
    else {
        return Ok(());
    };
    let StepKind::RebuildSwap { start_bytes, .. } = &step.kind else {
        unreachable!("按 RebuildSwap 选出");
    };
    read_swap_identity(platform, target, *start_bytes).map(|_| ())
}

/// 旧 swap 首部的 UUID 与卷标：`info` 区固定偏移，与页大小无关
/// （内核 `union swap_header`：sws_uuid @1036、sws_volume @1052）。
fn read_swap_identity<P: TargetIo + ?Sized>(
    platform: &P,
    target: &Path,
    start_bytes: u64,
) -> Result<SwapIdentity, ExecError> {
    const UUID_OFFSET: u64 = 1036;
    const FIELD: usize = 16;
    let uuid_at = start_bytes
        .checked_add(UUID_OFFSET)
        .ok_or_else(|| ExecError::InvalidPlan("the swap header offset overflows".to_owned()))?;
    let handle = platform
        .open_target_read_only(target)
        .map_err(ExecError::from)?;
    let mut fields = [0u8; FIELD * 2];
    let read = handle
        .read_at(uuid_at, &mut fields)
        .map_err(ExecError::from)?;
    if read != fields.len() {
        return Err(ExecError::Io(
            "the old swap header could not be read in full; the partition was not reformatted"
                .to_owned(),
        ));
    }
    parse_swap_identity(&fields)
}

/// 首部 32 字节 → 身份：UUID 全零即未设置；卷标截到首个 NUL，空串即没有。
fn parse_swap_identity(fields: &[u8; 32]) -> Result<SwapIdentity, ExecError> {
    const FIELD: usize = 16;
    let uuid = &fields[..FIELD];
    let uuid = uuid.iter().any(|byte| *byte != 0).then(|| {
        let hex: String = uuid.iter().map(|byte| format!("{byte:02x}")).collect();
        format!(
            "{}-{}-{}-{}-{}",
            &hex[0..8],
            &hex[8..12],
            &hex[12..16],
            &hex[16..20],
            &hex[20..32]
        )
    });
    let label = &fields[FIELD..];
    let label = &label[..label.iter().position(|byte| *byte == 0).unwrap_or(FIELD)];
    let label = if label.is_empty() {
        None
    } else {
        Some(
            std::str::from_utf8(label)
                .map_err(|_| {
                    ExecError::Io(
                        "the old swap volume label is not valid UTF-8; a rebuild would rewrite it \
                         as different bytes"
                            .to_owned(),
                    )
                })?
                .to_owned(),
        )
    };
    Ok(SwapIdentity { uuid, label })
}

/// 换区重建工具的前半段参数；设备由调用方追加。
fn swap_invocation(identity: &SwapIdentity) -> Vec<String> {
    let mut args = Vec::new();
    if let Some(uuid) = &identity.uuid {
        args.push("-U".to_owned());
        args.push(uuid.clone());
    }
    if let Some(label) = &identity.label {
        args.push("-L".to_owned());
        args.push(label.clone());
    }
    args
}

/// 建卷所需的外部程序与固定参数；设备路径由调用方追加。
fn mkfs_invocation(kind: MkfsKind, label: Option<&str>) -> Option<(Program, Vec<String>)> {
    let (program, force, ext, label_flag) = match kind {
        MkfsKind::Ext2 => (Program::Mke2fs, false, Some("ext2"), "-L"),
        MkfsKind::Ext3 => (Program::Mke2fs, false, Some("ext3"), "-L"),
        MkfsKind::Ext4 => (Program::Mke2fs, false, Some("ext4"), "-L"),
        MkfsKind::Xfs => (Program::MkfsXfs, true, None, "-L"),
        MkfsKind::Btrfs => (Program::MkfsBtrfs, true, None, "-L"),
        MkfsKind::F2fs => (Program::MkfsF2fs, true, None, "-l"),
        MkfsKind::Vfat => (Program::MkfsVfat, false, None, "-n"),
        MkfsKind::Exfat => (Program::MkfsExfat, false, None, "-L"),
        MkfsKind::Ntfs => (Program::MkfsNtfs, false, None, "-L"),
        MkfsKind::Swap => (Program::Mkswap, false, None, "-L"),
        MkfsKind::Lvm2Pv => return None,
    };
    let mut args = Vec::new();
    if force {
        args.push("-f".to_owned());
    }
    if let Some(ext) = ext {
        args.push("-t".to_owned());
        args.push(ext.to_owned());
    }
    if let Some(label) = label {
        args.push(label_flag.to_owned());
        args.push(label.to_owned());
    }
    Some((program, args))
}

/// btrfs 的 resize 只接受带单位的大小；按 KiB 向下取整，确保不超过目标分区。
fn btrfs_size(bytes: u64) -> String {
    format!("{}k", bytes / 1024)
}

/// 扩容的固定程序序列；挂载点形态另加临时挂载。
enum GrowPlan {
    InPlace(Vec<(Program, Vec<String>)>),
    Mounted(Vec<(Program, Vec<String>)>),
}

fn grow_plan(kind: FsKind) -> Option<GrowPlan> {
    let ops = match kind {
        FsKind::Ext => vec![
            (Program::E2fsck, vec!["-fp".to_owned()]),
            (Program::Resize2fs, Vec::new()),
        ],
        FsKind::Ntfs => vec![(Program::Ntfsresize, vec!["-f".to_owned(), "-f".to_owned()])],
        FsKind::F2fs => vec![
            (Program::FsckF2fs, Vec::new()),
            (Program::ResizeF2fs, Vec::new()),
        ],
        // vfat 不在此列：FAT 扩容器在带偏移的分区设备视图上会断言崩溃，档案表按不支持拒绝。
        FsKind::Xfs => return Some(GrowPlan::Mounted(vec![(Program::XfsGrowfs, Vec::new())])),
        FsKind::Btrfs => {
            return Some(GrowPlan::Mounted(vec![(
                Program::Btrfs,
                vec![
                    "filesystem".to_owned(),
                    "resize".to_owned(),
                    "max".to_owned(),
                ],
            )]));
        }
        FsKind::Squashfs
        | FsKind::Erofs
        | FsKind::Vfat
        | FsKind::Exfat
        | FsKind::HfsPlus
        | FsKind::Apfs
        | FsKind::Bcachefs
        | FsKind::Jfs
        | FsKind::Reiserfs
        | FsKind::Udf => return None,
    };
    Some(GrowPlan::InPlace(ops))
}

pub(super) fn grow(
    platform: &dyn Platform,
    kind: FsKind,
    device: &Path,
    bytes: u64,
) -> Result<(), (ExecError, bool)> {
    let plan = grow_plan(kind).ok_or_else(|| {
        (
            ExecError::InvalidPlan("this filesystem has no grow program".to_owned()),
            false,
        )
    })?;
    match plan {
        GrowPlan::InPlace(ops) => {
            let mut touched = false;
            for (program, mut args) in ops {
                args.push(device.display().to_string());
                match run_checked(platform, program, &args) {
                    Ok(_) => touched = true,
                    Err((error, spawned)) => {
                        return Err((error, touched || spawned));
                    }
                }
            }
            // 有只读探针的家族回读核对；F2fs 在档案表里没有探针，维持以工具退出码
            // 为结果，不在执行层臆造一条命令。
            if matches!(kind, FsKind::Ext | FsKind::Ntfs) {
                verify_size(platform, kind, device, bytes, SizeDirection::Grow)
                    .map_err(|error| (error, touched))?;
            }
            Ok(())
        }
        GrowPlan::Mounted(ops) => run_while_mounted(
            platform,
            device,
            &ops,
            Some((kind, bytes, SizeDirection::Grow)),
        ),
    }
}

/// 收缩文件系统到指定字节数；只覆盖可离线收缩的族。
pub(super) fn shrink(
    platform: &dyn Platform,
    kind: FsKind,
    device: &Path,
    bytes: u64,
) -> Result<(), (ExecError, bool)> {
    let dev = device.display().to_string();
    match kind {
        FsKind::Ext => {
            // 尺寸后缀 `s` 以 512 字节扇区计。
            let sectors = bytes / 512;
            run_sequence(
                platform,
                &[
                    (Program::E2fsck, vec!["-fp".to_owned(), dev.clone()]),
                    (Program::Resize2fs, vec![dev.clone(), format!("{sectors}s")]),
                ],
            )?;
            verify_size(platform, kind, device, bytes, SizeDirection::Shrink)
                .map_err(|error| (error, true))
        }
        FsKind::Ntfs => {
            run_sequence(
                platform,
                &[(
                    Program::Ntfsresize,
                    vec!["-f".to_owned(), "--size".to_owned(), bytes.to_string(), dev],
                )],
            )?;
            verify_size(platform, kind, device, bytes, SizeDirection::Shrink)
                .map_err(|error| (error, true))
        }
        // 多设备 btrfs 收缩不受支持：任何成员设备都不能单独改小。占用证据在挂载前
        // 由目标自己的 superblock 给出，所以未挂载也能拒绝，且不写任何字节。
        FsKind::Btrfs => {
            let evidence = match platform
                .occupancy(device)
                .map_err(|error| (ExecError::from(error), false))?
            {
                Occupancy::Used { evidence } => {
                    return Err((
                        ExecError::Occupied(format!(
                            "the btrfs filesystem is in use: {evidence}; unmount it first"
                        )),
                        false,
                    ));
                }
                Occupancy::MultiDeviceBtrfsMember { evidence } => Some(evidence),
                Occupancy::Idle => None,
                // Unknown 不是空闲：无法证明安全时按拒绝处理，不能让"没看到占用"
                // 冒充"没有占用"。
                Occupancy::Unknown { why } => {
                    return Err((
                        ExecError::UsageUnknown(format!(
                            "cannot shrink this btrfs filesystem: {why}"
                        )),
                        false,
                    ));
                }
            };
            if let Some(evidence) = evidence {
                return Err((
                    ExecError::Unsupported(format!(
                        "cannot shrink this btrfs filesystem: {evidence}"
                    )),
                    false,
                ));
            }
            run_while_mounted(
                platform,
                device,
                &[(
                    Program::Btrfs,
                    vec![
                        "filesystem".to_owned(),
                        "resize".to_owned(),
                        btrfs_size(bytes),
                    ],
                )],
                Some((kind, bytes, SizeDirection::Shrink)),
            )
        }
        FsKind::Xfs
        | FsKind::F2fs
        | FsKind::Vfat
        | FsKind::Squashfs
        | FsKind::Erofs
        | FsKind::Exfat
        | FsKind::HfsPlus
        | FsKind::Apfs
        | FsKind::Bcachefs
        | FsKind::Jfs
        | FsKind::Reiserfs
        | FsKind::Udf => Err((
            ExecError::InvalidPlan("this filesystem has no offline shrink program".to_owned()),
            false,
        )),
    }
}

/// 顺序运行外部工具；返回最后一次成功的运行，供调用方做尺寸回读。
fn run_sequence(
    platform: &dyn Platform,
    ops: &[(Program, Vec<String>)],
) -> Result<Option<(Program, ToolRun)>, (ExecError, bool)> {
    let mut touched = false;
    let mut last = None;
    for (program, args) in ops {
        match run_checked(platform, *program, args) {
            Ok(run) => {
                touched = true;
                last = Some((*program, run));
            }
            Err((error, spawned)) => return Err((error, touched || spawned)),
        }
    }
    Ok(last)
}

/// 临时挂载后运行外部工具，再卸载；扩容与收缩共用。
///
/// `verify` 给出家族、目标字节数与方向：挂载期间的核对（XFS 的 `-n` 读挂载点）
/// 必须在卸载之前完成；失败按"已写、待恢复"报告，但仍然先卸载。
/// 临时目录的属主收敛由平台端口完成。
fn run_while_mounted(
    platform: &dyn Platform,
    device: &Path,
    ops: &[(Program, Vec<String>)],
    verify: Option<(FsKind, u64, SizeDirection)>,
) -> Result<(), (ExecError, bool)> {
    let mount_point = platform
        .temporary_directory("mount")
        .map_err(|error| (ExecError::from(error), false))?;
    platform
        .restrict_directory(&mount_point)
        .map_err(|error| (ExecError::from(error), false))?;
    let mount_args = [
        device.display().to_string(),
        mount_point.display().to_string(),
    ];
    let mounted = platform.run(Program::Mount, &mount_args, crate::platform::TOOL_DEADLINE);
    let mount_error = match mounted {
        Ok(run) if run.succeeded() => None,
        Ok(run) => Some(ExecError::Postcondition(format!(
            "mount {}: {}",
            run.outcome_text(),
            run.stderr.trim()
        ))),
        Err(error) => Some(ExecError::from(error)),
    };
    if let Some(error) = mount_error {
        remove_empty_directory_best_effort(platform, &mount_point);
        return Err((error, false));
    }

    let mut touched = false;
    let mut failure = None;
    for (program, args) in ops {
        let mut args = args.clone();
        args.push(mount_point.display().to_string());
        match run_checked(platform, *program, &args) {
            Ok(_) => touched = true,
            Err((error, spawned)) => {
                touched |= spawned;
                failure = Some(error);
                break;
            }
        }
    }
    // 挂载期间的核对必须在卸载之前做；失败的核对算"工具已写过"。
    if failure.is_none()
        && let Some((kind, bytes, direction)) = verify
    {
        let probe = if kind == FsKind::Xfs {
            mount_point.as_path()
        } else {
            device
        };
        if let Err(error) = verify_size(platform, kind, probe, bytes, direction) {
            touched = true;
            failure = Some(error);
        }
    }

    let unmount = platform.run(
        Program::Umount,
        &[mount_point.display().to_string()],
        crate::platform::TOOL_DEADLINE,
    );
    let unmount_error = match unmount {
        Ok(run) if run.succeeded() => None,
        Ok(run) => Some(ExecError::Postcondition(format!(
            "umount {}: {}",
            run.outcome_text(),
            run.stderr.trim()
        ))),
        Err(error) => Some(ExecError::from(error)),
    };
    if unmount_error.is_none() {
        remove_empty_directory_best_effort(platform, &mount_point);
    }
    if let Some(error) = failure {
        return Err((error, touched));
    }
    if let Some(error) = unmount_error {
        return Err((error, touched));
    }
    Ok(())
}

/// 运行一个写类工具；令牌是"本步原像已落盘"的唯一凭据，调用点无法跳过登记。
///
/// 文件系统检查工具的退出码 1/2 表示"检查出问题并已修复"（例如脏 ext），那是成功而不是
/// 失败；修复本身已写目标，后续步骤若失败，调用方按"已写过"归入部分完成。
pub(super) fn run_checked<P: ToolRunner + ?Sized>(
    platform: &P,
    program: Program,
    args: &[String],
) -> Result<ToolRun, (ExecError, bool)> {
    match run_outcome(
        program,
        platform.run(program, args, crate::platform::TOOL_DEADLINE),
    ) {
        ToolDisposition::Done(run) => Ok(run),
        // 进程跑过、结局已知或不可知：目标可能已被改动，进恢复流程。
        ToolDisposition::Failed(run) | ToolDisposition::Indeterminate(run) => Err((
            ExecError::Postcondition(format!(
                "{} {}: {}",
                platform.tool_name(program),
                run.outcome_text(),
                run.stderr.trim()
            )),
            true,
        )),
        // 进程根本没启动：目标一个字节都没动。
        ToolDisposition::NotStarted(error) => Err((ExecError::from(error), false)),
    }
}

/// 外部工具一次运行的可观察结局。
///
/// 这是"是否达成预期"的语义层：进程退出码先由平台层判成三态结局，再叠加各程序
/// 自己的成功码政策（如检查器的 1、2 表示已修复）。关键是"没跑起来"与"跑过但
/// 结局不可知"必须分开：前者可以直接报未改动，后者可能已经写了一半，只有它能
/// 进入恢复流程。
enum ToolDisposition {
    /// 启动并达成预期（检查器的"已修复"也算）。
    Done(ToolRun),
    /// 启动并退出非零且不是可接受的成功码。
    Failed(ToolRun),
    /// 没有启动，工具不可用或无法执行。
    NotStarted(crate::platform::PlatformError),
    /// 启动了但结局不可知（被信号终止、超时或等待失败）。
    Indeterminate(ToolRun),
}

/// 该程序的退出码是否表示成功。检查器的 1 与 2 是"已修复/已修复需重启"，
/// 校验通过的命令在脏文件系统上会给出这两个码。
fn exit_is_clean(program: Program, code: i32) -> bool {
    if let Program::E2fsck = program {
        return (0..=2).contains(&code);
    }
    code == 0
}

fn run_outcome(
    program: Program,
    result: crate::platform::PlatformResult<ToolRun>,
) -> ToolDisposition {
    match result {
        Err(error) => ToolDisposition::NotStarted(error),
        Ok(run) => match run.outcome {
            ToolOutcome::Succeeded => ToolDisposition::Done(run),
            ToolOutcome::Failed(code) if exit_is_clean(program, code) => ToolDisposition::Done(run),
            ToolOutcome::Failed(_) => ToolDisposition::Failed(run),
            ToolOutcome::Indeterminate(_) => ToolDisposition::Indeterminate(run),
        },
    }
}

/// 从文件系统尺寸探针的输出读块数与块大小。
fn ext_geometry(stdout: &str) -> Option<(u64, u64)> {
    let mut count = None;
    let mut size = None;
    for line in stdout.lines() {
        if let Some(rest) = line.strip_prefix("Block count:") {
            count = rest.split_whitespace().next().and_then(|t| t.parse().ok());
        } else if let Some(rest) = line.strip_prefix("Block size:") {
            size = rest.split_whitespace().next().and_then(|t| t.parse().ok());
        }
    }
    count.zip(size)
}

/// 回读核对：文件系统必须长到目标字节数（按块的整数倍对齐）。
fn verify_ext_size(run: &ToolRun, expected: u64) -> Result<(), ExecError> {
    let (count, size) = ext_geometry(&run.stdout).ok_or_else(|| {
        ExecError::Postcondition("the filesystem probe did not report the geometry".to_owned())
    })?;
    let total = count
        .checked_mul(size)
        .ok_or_else(|| ExecError::Postcondition("the filesystem geometry overflows".to_owned()))?;
    if total > expected || expected - total >= size {
        return Err(ExecError::Postcondition(format!(
            "the filesystem is {total} bytes, not the expected {expected} bytes rounded to its {size}-byte blocks"
        )));
    }
    Ok(())
}

/// XFS 只读几何探针输出的 `data` 行：`bsize=N blocks=M`。内部日志落在数据区内，
/// 因此数据区块数乘块大小就是文件系统覆盖的字节数。
fn verify_xfs_size(run: &ToolRun, expected: u64) -> Result<(), ExecError> {
    let (blocks, block_size) = xfs_geometry(&run.stdout).ok_or_else(|| {
        ExecError::Postcondition("the XFS probe did not report the data geometry".to_owned())
    })?;
    let total = blocks
        .checked_mul(block_size)
        .ok_or_else(|| ExecError::Postcondition("the filesystem geometry overflows".to_owned()))?;
    if total > expected || expected - total >= block_size {
        return Err(ExecError::Postcondition(format!(
            "the filesystem is {total} bytes, not the expected {expected} bytes rounded to its \
             {block_size}-byte blocks"
        )));
    }
    Ok(())
}

fn xfs_geometry(text: &str) -> Option<(u64, u64)> {
    text.lines().find_map(|line| {
        let mut tokens = line.split_whitespace();
        if tokens.next()? != "data" {
            return None;
        }
        let mut blocks = None;
        let mut block_size = None;
        for token in tokens {
            if let Some(value) = token.strip_prefix("blocks=") {
                blocks = value.trim_end_matches(',').parse().ok();
            }
            if let Some(value) = token.strip_prefix("bsize=") {
                block_size = value.trim_end_matches(',').parse().ok();
            }
        }
        Some((blocks?, block_size?))
    })
}

/// btrfs 超级块里的 `total_bytes` 与 `sectorsize`：前者是文件系统总尺寸、后者是放置单元。
/// 扩容要求 `total_bytes` 落在 `[expected - sectorsize, expected]` 内；收缩只要求不大于
/// `expected`（内核可能缩到比请求更小的可用尺寸）。解析失败不猜默认值。
fn verify_btrfs_size(run: &ToolRun, expected: u64, shrink: bool) -> Result<(), ExecError> {
    let total = leading_field(&run.stdout, "total_bytes").ok_or_else(|| {
        ExecError::Postcondition("the btrfs superblock probe did not report total_bytes".to_owned())
    })?;
    let unit = leading_field(&run.stdout, "sectorsize").ok_or_else(|| {
        ExecError::Postcondition("the btrfs superblock probe did not report sectorsize".to_owned())
    })?;
    let unit = unit.max(1);
    if shrink {
        if total > expected {
            return Err(ExecError::Postcondition(format!(
                "the filesystem is still {total} bytes, more than the requested {expected} bytes"
            )));
        }
        return Ok(());
    }
    if total > expected || expected - total >= unit {
        return Err(ExecError::Postcondition(format!(
            "the filesystem is {total} bytes, not the expected {expected} bytes rounded to its {unit}-byte sectors"
        )));
    }
    Ok(())
}

/// `dump-super` 输出的行首字段：只接受行首的 `name` 加空白再加十进制数。
/// 不带行首锚定会同时命中 `dev_item.total_bytes` 与备份超级块的同名字段。
fn leading_field(text: &str, name: &str) -> Option<u64> {
    text.lines().find_map(|line| {
        let rest = line.strip_prefix(name)?;
        let first = rest.chars().next()?;
        if !first.is_ascii_whitespace() {
            return None;
        }
        rest.split_whitespace().next()?.parse().ok()
    })
}

/// NTFS 的对称回读：只读卷信息探针的 `Current volume size` 必须到位。
///
/// 收缩要求不大于请求值（工具可能缩到略小于请求的可用尺寸）；扩容要求不小于
/// 目标并落在卷的分配单元内，避免"工具退 0 而卷还是旧的"被当作成功。
fn verify_ntfs_size(
    run: &ToolRun,
    expected: u64,
    direction: SizeDirection,
) -> Result<(), ExecError> {
    let total = ntfs_current_size(&run.stdout).ok_or_else(|| {
        ExecError::Postcondition(
            "the ntfs info probe did not report \"Current volume size\"".to_owned(),
        )
    })?;
    if direction == SizeDirection::Shrink {
        if total > expected {
            return Err(ExecError::Postcondition(format!(
                "the filesystem is still {total} bytes, more than the requested {expected} bytes"
            )));
        }
        return Ok(());
    }
    let unit = ntfs_cluster_size(&run.stdout).ok_or_else(|| {
        ExecError::Postcondition(
            "the ntfs info probe did not report \"Cluster size\"; the grow target cannot be \
             verified against the volume's allocation unit"
                .to_owned(),
        )
    })?;
    if unit == 0 {
        return Err(ExecError::Postcondition(
            "the ntfs info probe reported a zero cluster size".to_owned(),
        ));
    }
    if total > expected || expected - total >= unit {
        return Err(ExecError::Postcondition(format!(
            "the filesystem is {total} bytes, not the expected {expected} bytes rounded to its \
             {unit}-byte clusters"
        )));
    }
    Ok(())
}

/// 卷信息探针的 `Current volume size: <bytes> bytes (...)` 行取值。
fn ntfs_current_size(text: &str) -> Option<u64> {
    text.lines().find_map(|line| {
        let rest = line.trim().strip_prefix("Current volume size:")?;
        rest.split_whitespace().next()?.parse().ok()
    })
}

/// 卷信息探针的 `Cluster size : <bytes> bytes` 行取值；缺失时不猜默认值。
fn ntfs_cluster_size(text: &str) -> Option<u64> {
    text.lines().find_map(|line| {
        let (name, rest) = line.trim().split_once(':')?;
        if name.trim() != "Cluster size" {
            return None;
        }
        rest.split_whitespace().next()?.parse().ok()
    })
}

/// 经唯一写通道把擦除区间的字节清零并落盘。
fn wipe(channel: &mut WriteChannel<'_>, ranges: &[(u64, u64)]) -> Result<(), ExecError> {
    let zeros = vec![0u8; WIPE_CHUNK];
    for &(offset, len) in ranges {
        let mut at = 0;
        while at < len {
            let take = (len - at).min(WIPE_CHUNK as u64);
            let region = Region::sized(offset + at, take).map_err(|_| {
                ExecError::InvalidPlan("an erase range does not fit the partition".to_owned())
            })?;
            channel.write(region, &zeros[..take as usize])?;
            at += take;
        }
        channel.barrier()?;
    }
    Ok(())
}

/// 建卷前要擦掉的残留签名区间；起点与长度按扇区对齐，末点保护分区末尾。
fn erase_ranges(part_len: u64, sector_size: u64) -> Result<Vec<(u64, u64)>, String> {
    if part_len == 0 {
        return Err("the partition holds no bytes to format".to_owned());
    }
    let unit = sector_size.max(1);
    let count = ERASE_COUNT.min(part_len / ERASE_RADIUS);
    let site = ceil_to_unit(SIGNATURE_SITE_BYTES, unit).min(part_len);
    let mut ranges = Vec::new();
    for index in 0..count {
        let offset = floor_to_unit(part_len.saturating_mul(index) / count, unit);
        let len = site.min(part_len - offset);
        if len > 0 {
            ranges.push((offset, len));
        }
    }
    let window = ceil_to_unit(ERASE_WINDOW_BYTES, unit);
    let tail_start = floor_to_unit(part_len.saturating_sub(window), unit);
    let tail_len = part_len - tail_start;
    if !ranges
        .iter()
        .any(|&(offset, len)| offset == tail_start && len == tail_len)
    {
        ranges.push((tail_start, tail_len));
    }
    Ok(ranges)
}

fn floor_to_unit(value: u64, unit: u64) -> u64 {
    value / unit * unit
}

fn ceil_to_unit(value: u64, unit: u64) -> u64 {
    value.div_ceil(unit).saturating_mul(unit)
}

/// 写一次内容属性：按内容与请求形态选工具，写入后按档案登记的回读出口核对。
///
/// 工具退 0 不等于写了盘：卷标写后用同族读回命令读出目标上的实际标签并与请求值比对；
/// UUID 同样读回比对（显式值相等，生成值与写前不同）。回读程序、旗标与解析策略全部来自
/// 档案；回读失败、输出解析不出或比对不一致，都按事后条件不成立交回，不宣布成功。
fn set_property(
    platform: &dyn Platform,
    device: &Path,
    property: ContentProperty,
    value: &PropertyValue,
    content: ContentKind,
    before: Option<&str>,
) -> Result<(), (ExecError, bool)> {
    let (program, args) = attr_invocation(property, value, content, device).ok_or_else(|| {
        (
            ExecError::InvalidPlan(
                "this content kind and request form have no attribute tool".to_owned(),
            ),
            true,
        )
    })?;
    run_checked(platform, program, &args)
        .map(|_| ())
        .map_err(|(error, _)| (error, true))?;
    if property == ContentProperty::Label {
        verify_label(platform, device, content, value)?;
        return Ok(());
    }
    let Some((read_program, read_args)) = uuid_read_invocation(content, device) else {
        return Ok(());
    };
    let run = platform
        .run(read_program, &read_args, crate::platform::TOOL_DEADLINE)
        .map_err(|error| (ExecError::from(error), true))?;
    let shown = run.outcome_text();
    let after = match run.outcome {
        ToolOutcome::Succeeded => uuid_from_output(content, &run.stdout).ok_or_else(|| {
            (
                ExecError::Postcondition(format!(
                    "{} printed no uuid in its output",
                    platform.tool_name(read_program)
                )),
                true,
            )
        })?,
        ToolOutcome::Failed(_) | ToolOutcome::Indeterminate(_) => {
            return Err((
                ExecError::Postcondition(format!(
                    "{} {shown} while reading the uuid back: {}",
                    platform.tool_name(read_program),
                    run.stderr.trim()
                )),
                true,
            ));
        }
    };
    uuid_verdict(value, before, &after).map_err(|why| {
        (
            ExecError::Postcondition(format!("uuid readback failed: {why}")),
            true,
        )
    })
}

/// 卷标写后核对：走档案登记的同族读回命令，读出目标上的实际标签并与请求值比对。
fn verify_label<P: ToolRunner + ?Sized>(
    platform: &P,
    device: &Path,
    content: ContentKind,
    value: &PropertyValue,
) -> Result<(), (ExecError, bool)> {
    let PropertyValue::Text(want) = value else {
        return Err((
            ExecError::InvalidPlan("a label cannot be generated".to_owned()),
            true,
        ));
    };
    let Some((read_program, read_args, parse)) = label_read_invocation(content, device) else {
        return Err((
            ExecError::InvalidPlan(
                "this content kind has no label read-back registered".to_owned(),
            ),
            true,
        ));
    };
    let run = platform
        .run(read_program, &read_args, crate::platform::TOOL_DEADLINE)
        .map_err(|error| (ExecError::from(error), true))?;
    match run.outcome {
        ToolOutcome::Succeeded => {}
        ToolOutcome::Failed(_) | ToolOutcome::Indeterminate(_) => {
            return Err((
                ExecError::Postcondition(format!(
                    "{} {} while reading the label back: {}",
                    platform.tool_name(read_program),
                    run.outcome_text(),
                    run.stderr.trim()
                )),
                true,
            ));
        }
    }
    let Some(after) = label_from_output(parse, &run.stdout) else {
        return Err((
            ExecError::Postcondition(format!(
                "{} printed no parseable label; the written value cannot be confirmed",
                platform.tool_name(read_program)
            )),
            true,
        ));
    };
    if after.trim() != want.trim() {
        return Err((
            ExecError::Postcondition(format!(
                "label read back {after:?}, expected {want:?}; the write was not confirmed"
            )),
            true,
        ));
    }
    Ok(())
}

/// 卷标回读命令：程序、固定旗标与解析策略取自档案，设备节点追加在末尾。
fn label_read_invocation(
    content: ContentKind,
    device: &Path,
) -> Option<(Program, Vec<String>, LabelParse)> {
    let (program, flags, parse) = profile(content).label_readback.verified()?;
    let mut args: Vec<String> = flags.iter().map(|flag| flag.to_string()).collect();
    args.push(device.display().to_string());
    Some((program, args, parse))
}

/// 回读输出的唯一解释处：按登记的解析策略取卷标；取不回为 `None`。
fn label_from_output(parse: LabelParse, text: &str) -> Option<String> {
    match parse {
        LabelParse::Labelled { prefix } => {
            let prefix_lower = prefix.to_ascii_lowercase();
            let line = text
                .lines()
                .find(|line| line.trim().to_ascii_lowercase().starts_with(&prefix_lower))?;
            let rest = line.trim().get(prefix.len()..).unwrap_or("").trim();
            Some(label_text(rest))
        }
        LabelParse::RawLine => {
            let first = text.lines().find_map(|line| {
                let trimmed = line.trim();
                (!trimmed.is_empty()).then(|| label_text(trimmed))
            });
            // 原始行工具空标签就是空白输出；找不到非空行按空标签交回，比对阶段再判一致与否。
            Some(first.unwrap_or_default())
        }
    }
}

/// 裁掉工具输出里的引号与空白；引号闭合后多出的字段（如同行的 uuid）不属于卷标；
/// `<none>`/`none` 归一为空标签。
fn label_text(value: &str) -> String {
    let value = value.trim();
    let stripped = if let Some(inner) = value.strip_prefix('"') {
        inner.split_once('"').map_or(inner, |(label, _)| label)
    } else if let Some(inner) = value.strip_prefix('\'') {
        inner.split_once('\'').map_or(inner, |(label, _)| label)
    } else {
        value
    };
    let stripped = stripped.trim();
    if stripped == "<none>" || stripped.eq_ignore_ascii_case("none") {
        String::new()
    } else {
        stripped.to_owned()
    }
}

/// 属性写入的完整命令行（含设备）。卷标与 UUID 的写法在各工具里不同。
fn attr_invocation(
    property: ContentProperty,
    value: &PropertyValue,
    content: ContentKind,
    device: &Path,
) -> Option<(Program, Vec<String>)> {
    let dev = device.display().to_string();
    let text = match value {
        PropertyValue::Text(text) => Some(text.clone()),
        PropertyValue::Generate => None,
    };
    match property {
        ContentProperty::Label => {
            let label = text?;
            Some(match content {
                ContentKind::Filesystem(FsKind::Ext) => {
                    (Program::Tune2fs, vec!["-L".into(), label, dev])
                }
                ContentKind::Filesystem(FsKind::Xfs) => {
                    (Program::XfsAdmin, vec!["-L".into(), label, dev])
                }
                ContentKind::Filesystem(FsKind::Btrfs) => (
                    Program::Btrfs,
                    vec!["filesystem".into(), "label".into(), dev, label],
                ),
                ContentKind::Filesystem(FsKind::Ntfs) => (Program::Ntfslabel, vec![dev, label]),
                ContentKind::Filesystem(FsKind::Vfat) => (Program::Fatlabel, vec![dev, label]),
                ContentKind::Filesystem(FsKind::Exfat) => (Program::Exfatlabel, vec![dev, label]),
                ContentKind::Swap => (Program::Swaplabel, vec!["-L".into(), label, dev]),
                ContentKind::Filesystem(_)
                | ContentKind::Lvm2Pv
                | ContentKind::Luks
                | ContentKind::BitLocker
                | ContentKind::Unknown => return None,
            })
        }
        ContentProperty::Uuid => Some(match (content, value) {
            (ContentKind::Filesystem(FsKind::Ext), PropertyValue::Text(uuid)) => {
                (Program::Tune2fs, vec!["-U".into(), uuid.clone(), dev])
            }
            (ContentKind::Filesystem(FsKind::Ext), PropertyValue::Generate) => {
                (Program::Tune2fs, vec!["-U".into(), "random".into(), dev])
            }
            (ContentKind::Filesystem(FsKind::Xfs), PropertyValue::Text(uuid)) => {
                (Program::XfsAdmin, vec!["-U".into(), uuid.clone(), dev])
            }
            (ContentKind::Filesystem(FsKind::Xfs), PropertyValue::Generate) => {
                (Program::XfsAdmin, vec!["-U".into(), "generate".into(), dev])
            }
            (ContentKind::Filesystem(FsKind::Btrfs), PropertyValue::Text(uuid)) => (
                Program::Btrfstune,
                vec!["-f".into(), "-U".into(), uuid.clone(), dev],
            ),
            (ContentKind::Filesystem(FsKind::Btrfs), PropertyValue::Generate) => {
                (Program::Btrfstune, vec!["-f".into(), "-u".into(), dev])
            }
            (ContentKind::Swap, PropertyValue::Text(uuid)) => {
                (Program::Swaplabel, vec!["-U".into(), uuid.clone(), dev])
            }
            (ContentKind::Filesystem(FsKind::Ntfs), PropertyValue::Generate) => {
                (Program::Ntfslabel, vec!["--new-serial".into(), dev])
            }
            (ContentKind::Filesystem(_), PropertyValue::Text(_) | PropertyValue::Generate)
            | (ContentKind::Swap, PropertyValue::Generate)
            | (ContentKind::Lvm2Pv, _)
            | (ContentKind::Luks, _)
            | (ContentKind::BitLocker, _)
            | (ContentKind::Unknown, _) => return None,
        }),
    }
}

/// UUID 回读命令；ntfs 的 serial 没有回读出口，返回 `None`。
fn uuid_read_invocation(kind: ContentKind, device: &Path) -> Option<(Program, Vec<String>)> {
    let dev = device.display().to_string();
    match kind {
        ContentKind::Filesystem(FsKind::Ext) => Some((Program::Tune2fs, vec!["-l".into(), dev])),
        ContentKind::Filesystem(FsKind::Xfs) => Some((Program::XfsAdmin, vec!["-u".into(), dev])),
        ContentKind::Filesystem(FsKind::Btrfs) => Some((
            Program::Btrfs,
            vec!["filesystem".into(), "show".into(), dev],
        )),
        ContentKind::Swap => Some((Program::Swaplabel, vec![dev])),
        ContentKind::Filesystem(_)
        | ContentKind::Lvm2Pv
        | ContentKind::Luks
        | ContentKind::BitLocker
        | ContentKind::Unknown => None,
    }
}

/// 只读回读一次 UUID；读失败发生在任何写入之前，按"未动过目标"返回。
fn read_uuid<P: ToolRunner + ?Sized>(
    platform: &P,
    kind: ContentKind,
    device: &Path,
) -> Result<String, ExecError> {
    let (program, args) = uuid_read_invocation(kind, device).ok_or_else(|| {
        ExecError::InvalidPlan("this content kind has no uuid readback".to_owned())
    })?;
    let run = platform
        .run(program, &args, crate::platform::TOOL_DEADLINE)
        .map_err(ExecError::from)?;
    match run.outcome {
        ToolOutcome::Succeeded => uuid_from_output(kind, &run.stdout).ok_or_else(|| {
            ExecError::Io(format!(
                "{} {} printed no uuid in its output",
                platform.tool_name(program),
                args.join(" ")
            ))
        }),
        ToolOutcome::Failed(_) | ToolOutcome::Indeterminate(_) => Err(ExecError::Io(format!(
            "{} {} {} while reading the uuid",
            platform.tool_name(program),
            args.join(" "),
            run.outcome_text()
        ))),
    }
}

/// 从回读输出里取 UUID 文本。
fn uuid_from_output(kind: ContentKind, text: &str) -> Option<String> {
    let raw = match kind {
        ContentKind::Filesystem(FsKind::Ext) => labelled_line(text, "Filesystem UUID:")?.to_owned(),
        ContentKind::Filesystem(FsKind::Xfs) => labelled_line(text, "UUID =")?.to_owned(),
        ContentKind::Swap => labelled_line(text, "UUID:")?.to_owned(),
        ContentKind::Filesystem(FsKind::Btrfs) => {
            let at = text.find("uuid:")?;
            text[at + "uuid:".len()..]
                .split_whitespace()
                .next()?
                .to_string()
        }
        ContentKind::Filesystem(_)
        | ContentKind::Lvm2Pv
        | ContentKind::Luks
        | ContentKind::BitLocker
        | ContentKind::Unknown => return None,
    };
    let value = raw.trim();
    (!value.is_empty()).then(|| normalize_uuid(value))
}

/// UUID 的比较方式：去掉分隔符与大括号、转小写。写入期望值与回读值都经它。
fn normalize_uuid(text: &str) -> String {
    text.chars()
        .filter(|c| !matches!(c, '-' | '{' | '}'))
        .flat_map(char::to_lowercase)
        .collect()
}

fn labelled_line<'a>(text: &'a str, prefix: &str) -> Option<&'a str> {
    text.lines()
        .find_map(|line| line.trim().strip_prefix(prefix))
        .map(str::trim)
}

/// 回读判定：显式值要求相等，生成值要求与写前不同。
fn uuid_verdict(value: &PropertyValue, before: Option<&str>, after: &str) -> Result<(), String> {
    match value {
        PropertyValue::Text(want) => {
            if normalize_uuid(after) == normalize_uuid(want) {
                Ok(())
            } else {
                Err(format!("expected {want}, read back {after}"))
            }
        }
        PropertyValue::Generate => {
            if before.is_some_and(|old| normalize_uuid(old) == normalize_uuid(after)) {
                Err(format!("it is still {after}, the value did not change"))
            } else {
                Ok(())
            }
        }
    }
}

fn failure(error: ExecError, touched: bool) -> Outcome {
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
    use std::collections::VecDeque;
    use std::sync::Mutex;

    use super::*;
    use crate::platform::{
        IndeterminateReason, LoopBinding, Occupancy, PlatformError, PlatformResult, RecordEntry,
        StateLock, TargetHandle, TargetKind,
    };

    /// 只回答外部工具调用的平台替身：尺寸核对只走只读探针，其余端口不应被调用。
    #[derive(Default)]
    struct Probe {
        replies: Mutex<VecDeque<ToolRun>>,
        calls: Mutex<Vec<(Program, Vec<String>)>>,
        occupancy: Mutex<Option<Occupancy>>,
    }

    impl Probe {
        fn with(stdout: &str) -> Self {
            Self {
                replies: Mutex::new(VecDeque::from([ToolRun {
                    outcome: ToolOutcome::Succeeded,
                    stdout: stdout.to_owned(),
                    stderr: String::new(),
                }])),
                calls: Mutex::new(Vec::new()),
                occupancy: Mutex::new(None),
            }
        }

        fn calls(&self) -> Vec<(Program, Vec<String>)> {
            self.calls.lock().unwrap().clone()
        }
    }

    impl crate::platform::RecordStore for Probe {
        fn state_root(&self) -> Option<std::path::PathBuf> {
            None
        }

        fn is_directory(&self, _path: &Path) -> bool {
            false
        }

        fn list_record_entries(
            &self,
            _root: &Path,
            _name: &str,
        ) -> PlatformResult<Vec<std::path::PathBuf>> {
            Ok(Vec::new())
        }

        fn read_record(&self, _path: &Path) -> PlatformResult<RecordEntry> {
            Ok(RecordEntry::Absent)
        }

        fn write_record(&self, _path: &Path, _bytes: &[u8]) -> PlatformResult<()> {
            Ok(())
        }

        fn append_record(&self, _path: &Path, _bytes: &[u8]) -> PlatformResult<()> {
            Ok(())
        }

        fn remove_record(&self, _path: &Path) -> PlatformResult<()> {
            Ok(())
        }

        fn rename_record(&self, _from: &Path, _to: &Path) -> PlatformResult<()> {
            Ok(())
        }

        fn lock_state(&self, _path: &Path) -> PlatformResult<Box<dyn StateLock>> {
            Err(PlatformError::not_supported("no lock in this test"))
        }
    }

    impl crate::platform::ToolRunner for Probe {
        fn check_arguments(&self, _program: diskedit_core::fs::Program) -> &'static [&'static str] {
            &[]
        }

        fn run(
            &self,
            program: Program,
            args: &[String],
            _deadline: std::time::Duration,
        ) -> PlatformResult<ToolRun> {
            self.calls.lock().unwrap().push((program, args.to_vec()));
            self.replies
                .lock()
                .unwrap()
                .pop_front()
                .ok_or_else(|| PlatformError::parse("unexpected probe"))
        }

        fn tool_available(&self, _program: Program) -> bool {
            true
        }

        fn tool_name(&self, _program: Program) -> &'static str {
            "probe"
        }

        fn entropy(&self, len: usize) -> PlatformResult<Vec<u8>> {
            Ok(vec![0u8; len])
        }
    }

    impl crate::platform::TargetIo for Probe {
        fn open_target(&self, _path: &Path) -> PlatformResult<Box<dyn TargetHandle>> {
            Err(PlatformError::not_supported("no target in this test"))
        }

        fn open_target_read_only(&self, _path: &Path) -> PlatformResult<Box<dyn TargetHandle>> {
            Err(PlatformError::not_supported("no target in this test"))
        }

        fn path_kind(&self, _path: &Path) -> TargetKind {
            TargetKind::Other
        }

        fn is_partition_node(&self, _path: &Path) -> bool {
            false
        }

        fn identity(
            &self,
            _path: &Path,
        ) -> PlatformResult<diskedit_core::fingerprint::Fingerprint> {
            Err(PlatformError::not_supported("no identity in this test"))
        }

        fn open_target_direct(
            &self,
            path: &Path,
        ) -> crate::platform::PlatformResult<Box<dyn crate::platform::TargetHandle>> {
            self.open_target(path)
        }

        fn compare_devices(
            &self,
            _target: &Path,
            _reported: &Path,
        ) -> crate::platform::DeviceMatch {
            crate::platform::DeviceMatch::Unknown(
                "this host cannot compare device identities".to_owned(),
            )
        }
    }

    impl crate::platform::OccupancyProbe for Probe {
        fn occupancy(&self, _path: &Path) -> PlatformResult<Occupancy> {
            Ok(self
                .occupancy
                .lock()
                .unwrap()
                .clone()
                .unwrap_or(Occupancy::Idle))
        }

        fn content_occupancy_at(&self, _path: &Path, _offset: u64) -> PlatformResult<Occupancy> {
            Ok(Occupancy::Idle)
        }

        fn minimum_content_bytes(
            &self,
            _path: &Path,
        ) -> crate::platform::PlatformResult<Option<u64>> {
            Ok(None)
        }
    }

    impl crate::platform::MountControl for Probe {
        fn bind_loop(&self, _path: &Path, _offset: u64, _len: u64) -> PlatformResult<LoopBinding> {
            Err(PlatformError::not_supported("no loop in this test"))
        }

        fn partition_device(
            &self,
            _disk: &Path,
            _number: u32,
        ) -> PlatformResult<std::path::PathBuf> {
            Err(PlatformError::not_supported("no partitions in this test"))
        }

        fn filesystem_ready(&self, _path: &Path) -> bool {
            false
        }

        fn mount_facts(
            &self,
            _path: &Path,
        ) -> crate::platform::PlatformResult<crate::platform::MountFacts> {
            Err(crate::platform::PlatformError::not_supported(
                "this host does not resolve mount points",
            ))
        }

        fn partition_mount(
            &self,
            _disk: &Path,
            _partition: u32,
        ) -> crate::platform::PlatformResult<crate::platform::PartitionMount> {
            Err(crate::platform::PlatformError::not_supported(
                "this host does not resolve partition mounts",
            ))
        }

        fn swap_active(
            &self,
            _disk: &Path,
            _partition: u32,
        ) -> crate::platform::PlatformResult<bool> {
            Err(crate::platform::PlatformError::not_supported(
                "this host does not report active swap",
            ))
        }

        fn resize_partition_live(
            &self,
            _disk: &Path,
            _partition: u32,
            _start_bytes: u64,
            _len_bytes: u64,
            _expected: diskedit_core::fingerprint::Fingerprint,
        ) -> crate::platform::PlatformResult<()> {
            Err(crate::platform::PlatformError::not_supported(
                "this host cannot resize a partition in the kernel view",
            ))
        }
    }

    impl crate::platform::CarrierHost for Probe {
        fn create_directory_all(&self, _path: &Path) -> PlatformResult<()> {
            Ok(())
        }

        fn remove_directory(&self, _path: &Path) -> PlatformResult<()> {
            Ok(())
        }

        fn remove_directory_tree(&self, _path: &Path) -> PlatformResult<()> {
            Ok(())
        }

        fn temporary_directory(&self, _tag: &str) -> PlatformResult<std::path::PathBuf> {
            Err(PlatformError::not_supported("no temp in this test"))
        }

        fn restrict_directory(&self, _path: &Path) -> PlatformResult<()> {
            // 测试替身不落盘，没有目录位可收敛。
            Ok(())
        }

        fn carrier(
            &self,
        ) -> crate::platform::PlatformResult<Option<Box<dyn crate::platform::Carrier>>> {
            Ok(None)
        }
    }

    impl Platform for Probe {}

    fn geometry(blocks: u64, size: u64) -> String {
        format!("Block count: {blocks}\nBlock size: {size}\n")
    }

    #[test]
    fn size_checks_run_the_family_probe_and_enforce_the_direction() {
        let device = Path::new("target-with-prefix");

        let ext = Probe::with(&geometry(100, 1024));
        assert!(verify_size(&ext, FsKind::Ext, device, 100 * 1024, SizeDirection::Grow).is_ok());
        assert_eq!(
            ext.calls(),
            vec![(
                Program::Dumpe2fs,
                vec!["-h".to_owned(), "target-with-prefix".to_owned()]
            )]
        );

        let short = Probe::with(&geometry(100, 1024));
        assert!(
            verify_size(
                &short,
                FsKind::Ext,
                device,
                100 * 1024 + 1024,
                SizeDirection::Grow
            )
            .is_err()
        );

        let ntfs = Probe::with(
            "Current volume size: 104857600 bytes (105 MB)\nCluster size               : 4096 bytes\n",
        );
        assert!(
            verify_size(
                &ntfs,
                FsKind::Ntfs,
                device,
                104_857_600,
                SizeDirection::Grow
            )
            .is_ok()
        );
        assert_eq!(ntfs.calls()[0].0, Program::Ntfsresize);

        let btrfs = Probe::with("sectorsize             4096\ntotal_bytes            104857600\n");
        assert!(
            verify_size(
                &btrfs,
                FsKind::Btrfs,
                device,
                104_857_600,
                SizeDirection::Shrink
            )
            .is_ok()
        );
        assert_eq!(btrfs.calls()[0].0, Program::Btrfs);

        let mount = Path::new("/mnt");
        let xfs = Probe::with("data     bsize=4096 blocks=25600\n");
        assert!(verify_size(&xfs, FsKind::Xfs, mount, 4096 * 25600, SizeDirection::Grow).is_ok());
        assert_eq!(
            xfs.calls(),
            vec![(Program::XfsGrowfs, vec!["-n".to_owned(), "/mnt".to_owned()])]
        );
    }

    #[test]
    fn a_family_without_a_probe_is_unsupported_not_success() {
        let probe = Probe::default();
        let error = verify_size(
            &probe,
            FsKind::F2fs,
            Path::new("target-with-prefix"),
            1 << 20,
            SizeDirection::Grow,
        )
        .expect_err("没有探针必须报错");
        assert!(matches!(error, ExecError::Unsupported(_)), "{error:?}");
        assert!(probe.calls().is_empty(), "没有探针时不得调用工具");
    }

    fn args_of(kind: MkfsKind, label: Option<&str>) -> (Program, Vec<String>) {
        mkfs_invocation(kind, label).expect("家庭有建卷程序")
    }

    #[test]
    fn mkfs_arguments_follow_the_family() {
        assert_eq!(
            args_of(MkfsKind::Ext4, None),
            (Program::Mke2fs, vec!["-t".to_owned(), "ext4".to_owned()])
        );
        assert_eq!(
            args_of(MkfsKind::Xfs, None),
            (Program::MkfsXfs, vec!["-f".to_owned()])
        );
        assert_eq!(
            args_of(MkfsKind::Btrfs, None),
            (Program::MkfsBtrfs, vec!["-f".to_owned()])
        );
        assert_eq!(
            args_of(MkfsKind::F2fs, Some("data")),
            (
                Program::MkfsF2fs,
                vec!["-f".to_owned(), "-l".to_owned(), "data".to_owned()]
            )
        );
        assert_eq!(
            args_of(MkfsKind::Vfat, Some("BOOT")),
            (Program::MkfsVfat, vec!["-n".to_owned(), "BOOT".to_owned()])
        );
    }

    #[test]
    fn lvm_mkfs_has_no_tool() {
        assert!(mkfs_invocation(MkfsKind::Lvm2Pv, None).is_none());
    }

    #[test]
    fn ntfs_shrink_readback_requires_current_volume_size() {
        let run = ToolRun {
            outcome: ToolOutcome::Succeeded,
            stdout: "Current volume size: 104857600 bytes (105 MB)\n".to_owned(),
            stderr: String::new(),
        };
        assert!(
            verify_ntfs_size(&run, 104_857_600, SizeDirection::Shrink).is_ok(),
            "恰好相等应通过"
        );
        assert!(
            verify_ntfs_size(&run, 104_857_599, SizeDirection::Shrink).is_err(),
            "卷仍大于请求值应拒绝"
        );
        let missing = ToolRun {
            outcome: ToolOutcome::Succeeded,
            stdout: "Volume: data\n".to_owned(),
            stderr: String::new(),
        };
        assert!(
            verify_ntfs_size(&missing, 104_857_600, SizeDirection::Shrink).is_err(),
            "字段缺失必须拒绝而不猜"
        );
    }

    #[test]
    fn ntfs_grow_readback_requires_the_volume_to_reach_the_partition() {
        let run = ToolRun {
            outcome: ToolOutcome::Succeeded,
            stdout: "Current volume size: 104857600 bytes (105 MB)\n\
                     Cluster size               : 4096 bytes\n"
                .to_owned(),
            stderr: String::new(),
        };
        assert!(
            verify_ntfs_size(&run, 104_857_600, SizeDirection::Grow).is_ok(),
            "长到分区末尾应通过"
        );
        assert!(
            verify_ntfs_size(&run, 104_857_600 + 2048, SizeDirection::Grow).is_ok(),
            "落在分配单元内应通过"
        );
        assert!(
            verify_ntfs_size(&run, 104_857_600 + 4096, SizeDirection::Grow).is_err(),
            "仍短一个分配单元应拒绝"
        );
        assert!(
            verify_ntfs_size(&run, 104_857_599, SizeDirection::Grow).is_err(),
            "卷大于目标应拒绝"
        );
    }

    #[test]
    fn erase_ranges_protect_both_ends() {
        let ranges = erase_ranges(64 << 20, 512).expect("区间");
        assert_eq!(ranges.first().map(|range| range.0), Some(0));
        assert_eq!(ranges.last().map(|range| range.0 + range.1), Some(64 << 20));
        for &(offset, len) in &ranges {
            assert_eq!(offset % 512, 0);
            assert!(offset + len <= 64 << 20);
        }
    }

    /// 一个在线步骤的现场事实；路径都是常量，生命周期足够跑完用例。
    fn online_step_facts(filesystem: FsKind, shrink: bool) -> Online<'static> {
        Online {
            mount_point: Path::new("/mnt"),
            device: Path::new("dev0"),
            disk: Path::new("disk0"),
            partition: 1,
            filesystem,
            bytes: 64 << 20,
            shrink,
        }
    }

    #[test]
    fn online_capabilities_come_from_the_matrix_not_a_second_table() {
        for filesystem in FsKind::ALL {
            let kind = ContentKind::Filesystem(filesystem);
            let grow = online_step_facts(filesystem, false);
            match (online_grow(kind).program(), online_invocation(&grow)) {
                (Some(expected), Some((program, _))) => {
                    assert_eq!(program, expected, "{filesystem:?} 的程序必须来自档案表")
                }
                (None, None) => assert!(
                    online_grow(kind).reason().is_some(),
                    "{filesystem:?} 没有在线程序时必须带理由"
                ),
                (expected, got) => {
                    panic!("{filesystem:?} 的执行能力与档案表不一致：表 {expected:?}，执行 {got:?}")
                }
            }
            let shrink = online_step_facts(filesystem, true);
            let shrink_expected =
                filesystem == FsKind::Btrfs && profile(kind).shrink.is_supported();
            assert_eq!(
                online_invocation(&shrink).is_some(),
                shrink_expected,
                "{filesystem:?} 的在线收缩只由档案表同时允许时成立"
            );
        }
    }

    #[test]
    fn online_grow_hands_the_tool_the_device_or_the_mount_point_it_asks_for() {
        let ext =
            online_invocation(&online_step_facts(FsKind::Ext, false)).expect("ext 有在线扩容");
        assert_eq!(ext.0, Program::Resize2fs);
        assert_eq!(ext.1, vec!["dev0".to_owned()]);

        let xfs =
            online_invocation(&online_step_facts(FsKind::Xfs, false)).expect("xfs 有在线扩容");
        assert_eq!(xfs.0, Program::XfsGrowfs);
        assert_eq!(xfs.1, vec!["/mnt".to_owned()]);

        let btrfs =
            online_invocation(&online_step_facts(FsKind::Btrfs, false)).expect("btrfs 有在线扩容");
        assert_eq!(
            btrfs.1,
            vec![
                "filesystem".to_owned(),
                "resize".to_owned(),
                "max".to_owned(),
                "/mnt".to_owned()
            ]
        );

        let shrink = online_invocation(&online_step_facts(FsKind::Btrfs, true))
            .expect("挂载中的 btrfs 可以收缩");
        assert_eq!(
            shrink.1,
            vec![
                "filesystem".to_owned(),
                "resize".to_owned(),
                "65536k".to_owned(),
                "/mnt".to_owned()
            ]
        );

        // 档案表判为不支持的内容不给出程序，并按表里的原话拒绝。
        for filesystem in [FsKind::Ntfs, FsKind::F2fs, FsKind::Vfat] {
            let facts = online_step_facts(filesystem, false);
            assert!(
                online_invocation(&facts).is_none(),
                "{filesystem:?} 不得凭空得到在线程序"
            );
            assert!(
                online_refusal(&facts).len() > 20,
                "{filesystem:?} 的拒绝理由过短"
            );
        }
    }

    #[test]
    fn grow_programs_are_fixed_per_family() {
        let ext = grow_plan(FsKind::Ext).expect("ext 扩容");
        match ext {
            GrowPlan::InPlace(ops) => {
                assert_eq!(ops[0].0, Program::E2fsck);
                assert_eq!(ops[0].1, vec!["-fp".to_owned()]);
                assert_eq!(ops[1].0, Program::Resize2fs);
            }
            GrowPlan::Mounted(_) => panic!("ext 不挂载扩容"),
        }
        match grow_plan(FsKind::Btrfs).expect("btrfs 扩容") {
            GrowPlan::Mounted(ops) => {
                assert_eq!(ops[0].0, Program::Btrfs);
                assert_eq!(
                    ops[0].1,
                    vec![
                        "filesystem".to_owned(),
                        "resize".to_owned(),
                        "max".to_owned()
                    ]
                );
            }
            GrowPlan::InPlace(_) => panic!("btrfs 经挂载扩容"),
        }
        assert!(grow_plan(FsKind::Vfat).is_none());
        assert!(grow_plan(FsKind::Squashfs).is_none());
    }

    #[test]
    fn erase_window_never_exceeds_the_partition() {
        let ranges = erase_ranges(4096, 512).expect("区间");
        assert_eq!(ranges, vec![(0, 4096)]);
        assert!(erase_ranges(0, 512).is_err());
    }

    #[test]
    fn units_round_as_expected() {
        assert_eq!(floor_to_unit(4097, 512), 4096);
        assert_eq!(ceil_to_unit(4097, 512), 4608);
        assert_eq!(SIGNATURE_SITE_BYTES % 1024, 0);
    }

    #[test]
    fn write_class_programs_are_named_and_bounded_by_the_token() {
        use diskedit_core::fs::Access;
        // 执行器只经 Program 身份调用外部工具。写类工具都带写令牌参数，且文件系统
        // 改写后以尺寸探针回读核对；只读探针不改变目标。
        assert_eq!(Program::Dumpe2fs.access(), Access::ReadOnly);
        for program in [Program::E2fsck, Program::Resize2fs, Program::Mke2fs] {
            assert_eq!(
                program.access(),
                Access::WritesTarget,
                "{program:?} 写目标，必须在写令牌包围下执行"
            );
        }
        let filled = ToolRun {
            outcome: ToolOutcome::Succeeded,
            stdout: "Block count:   16\nBlock size:    512\n".to_owned(),
            stderr: String::new(),
        };
        assert!(verify_ext_size(&filled, 16 * 512).is_ok());
    }

    #[test]
    fn a_tool_without_an_exit_status_is_indeterminate() {
        use crate::platform::PlatformError;

        let done = ToolRun {
            outcome: ToolOutcome::Succeeded,
            stdout: String::new(),
            stderr: String::new(),
        };
        assert!(matches!(
            run_outcome(Program::Resize2fs, Ok(done.clone())),
            ToolDisposition::Done(_)
        ));

        let failed = ToolRun {
            outcome: ToolOutcome::Failed(1),
            ..done.clone()
        };
        assert!(matches!(
            run_outcome(Program::Resize2fs, Ok(failed)),
            ToolDisposition::Failed(_)
        ));

        let signalled = ToolRun {
            outcome: ToolOutcome::Indeterminate(IndeterminateReason::Signaled),
            ..done
        };
        assert!(matches!(
            run_outcome(Program::Resize2fs, Ok(signalled)),
            ToolDisposition::Indeterminate(_)
        ));

        assert!(matches!(
            run_outcome(
                Program::Resize2fs,
                Err(PlatformError::not_supported("no tool"))
            ),
            ToolDisposition::NotStarted(_)
        ));
    }

    #[test]
    fn a_repaired_filesystem_is_a_success_and_a_later_failure_is_partial() {
        // 脏 ext 上检查器会报 1（已修复）；那是成功，修复本身已写目标。
        let repaired = ToolRun {
            outcome: ToolOutcome::Failed(1),
            stdout: String::new(),
            stderr: String::new(),
        };
        assert!(matches!(
            run_outcome(Program::E2fsck, Ok(repaired)),
            ToolDisposition::Done(_)
        ));
        // 4 表示存在未修复的错误：不得当作修复成功。
        let uncorrected = ToolRun {
            outcome: ToolOutcome::Failed(4),
            stdout: String::new(),
            stderr: String::new(),
        };
        assert!(matches!(
            run_outcome(Program::E2fsck, Ok(uncorrected)),
            ToolDisposition::Failed(_)
        ));
        assert!(exit_is_clean(Program::E2fsck, 2));
        assert!(!exit_is_clean(Program::Resize2fs, 1));
    }

    #[test]
    fn the_size_readback_accepts_only_a_filled_filesystem() {
        let filled = ToolRun {
            outcome: ToolOutcome::Succeeded,
            stdout: "Block count:              12288\nBlock size:               4096\n".to_owned(),
            stderr: String::new(),
        };
        assert!(verify_ext_size(&filled, 12288 * 4096).is_ok());
        // 比目标小了一整块以上：没有长满。
        assert!(verify_ext_size(&filled, 12288 * 4096 + 4096).is_err());
        // 超出目标：不得接受。
        assert!(verify_ext_size(&filled, 12288 * 4096 - 4096).is_err());
        // 输出里没有几何：无法核对，按错误交回。
        let silent = ToolRun {
            outcome: ToolOutcome::Succeeded,
            stdout: String::new(),
            stderr: String::new(),
        };
        assert!(verify_ext_size(&silent, 4096).is_err());
    }

    #[test]
    fn a_btrfs_shrink_only_requires_the_filesystem_to_fit() {
        let superblock = ToolRun {
            outcome: ToolOutcome::Succeeded,
            stdout: "total_bytes\t\t  104857600\nsectorsize\t\t\t4096\n".to_owned(),
            stderr: String::new(),
        };
        // 收缩：只要不大于请求值就成立，内核可能缩到更小的可用尺寸。
        assert!(verify_btrfs_size(&superblock, 104857600, true).is_ok());
        assert!(verify_btrfs_size(&superblock, 209715200, true).is_ok());
        // 仍比请求值大：分区不能缩进去。
        assert!(verify_btrfs_size(&superblock, 52428800, true).is_err());
        // 扩容：必须覆盖到区间末端（允许最后一个 sectorsize 内的取整）。
        assert!(verify_btrfs_size(&superblock, 104857600, false).is_ok());
        assert!(verify_btrfs_size(&superblock, 104857600 + 4095, false).is_ok());
        assert!(verify_btrfs_size(&superblock, 104857600 + 4096, false).is_err());
        assert!(verify_btrfs_size(&superblock, 104857600 - 4096, false).is_err());
        // 输出里没有超级块字段：无法核对，按错误交回。
        let silent = ToolRun {
            outcome: ToolOutcome::Succeeded,
            stdout: String::new(),
            stderr: String::new(),
        };
        assert!(verify_btrfs_size(&silent, 104857600, true).is_err());
    }

    #[test]
    fn a_used_btrfs_shrink_is_refused_as_occupied() {
        let platform = Probe::default();
        *platform.occupancy.lock().unwrap() = Some(Occupancy::Used {
            evidence: "mounted at /mnt".to_owned(),
        });
        let (error, touched) = shrink(
            &platform,
            FsKind::Btrfs,
            Path::new("fixture-partition"),
            1 << 20,
        )
        .expect_err("使用中的 btrfs 不能收缩");
        assert!(!touched, "占用拒绝不得声称写过字节");
        assert!(matches!(error, ExecError::Occupied(_)), "{error:?}");
        assert!(error.to_string().contains("unmount"), "{error}");
        assert_eq!(
            failure(error, false).failure(),
            Some(FailureKind::Refused),
            "占用必须按拒绝映射，而不是不支持"
        );
    }

    #[test]
    fn an_unknown_btrfs_usage_is_refused_as_occupancy_unknown() {
        let platform = Probe::default();
        *platform.occupancy.lock().unwrap() = Some(Occupancy::Unknown {
            why: "the holders could not be read".to_owned(),
        });
        let (error, touched) = shrink(
            &platform,
            FsKind::Btrfs,
            Path::new("fixture-partition"),
            1 << 20,
        )
        .expect_err("占用未知的 btrfs 不能收缩");
        assert!(!touched, "占用未知不得声称写过字节");
        assert!(matches!(error, ExecError::UsageUnknown(_)), "{error:?}");
        assert_eq!(
            failure(error, false).failure(),
            Some(FailureKind::Refused),
            "占用未知必须按拒绝映射，与判定/预检一致"
        );
    }

    #[test]
    fn an_xfs_grow_is_verified_by_the_data_geometry() {
        // 真实探针输出形态：data 行给出块大小与块数。
        let probe = ToolRun {
            outcome: ToolOutcome::Succeeded,
            stdout: "meta-data=loop0p1              isize=512    agcount=5, agsize=20480 blks\n\
                     data     =                       bsize=4096   blocks=102139, imaxpct=25\n\
                     naming   =version 2              bsize=4096   ascii-ci=0, ftype=1\n\
                     log      =internal log           bsize=4096   blocks=16384, version=2\n"
                .to_owned(),
            stderr: String::new(),
        };
        let total = 102139 * 4096;
        assert!(verify_xfs_size(&probe, total).is_ok());
        // 分区末尾最多差一个块：仍算长到位。
        assert!(verify_xfs_size(&probe, total + 4095).is_ok());
        assert!(verify_xfs_size(&probe, total + 4096).is_err());
        assert!(verify_xfs_size(&probe, total - 4096).is_err());
        // 输出里没有 data 行：不能凭工具退出码当作成功。
        let silent = ToolRun {
            outcome: ToolOutcome::Succeeded,
            stdout: String::new(),
            stderr: String::new(),
        };
        assert!(verify_xfs_size(&silent, total).is_err());
        assert!(xfs_geometry("log =internal log bsize=4096 blocks=16384").is_none());
    }

    #[test]
    fn swap_rebuild_keeps_the_old_uuid_and_label() {
        let mut fields = [0u8; 32];
        for (at, byte) in fields.iter_mut().take(16).enumerate() {
            *byte = u8::try_from(at).expect("下标可表示");
        }
        fields[16..21].copy_from_slice(b"SWAPL");
        let identity = parse_swap_identity(&fields).expect("首部可解析");
        assert_eq!(
            identity.uuid.as_deref(),
            Some("00010203-0405-0607-0809-0a0b0c0d0e0f")
        );
        assert_eq!(identity.label.as_deref(), Some("SWAPL"));
        assert_eq!(
            swap_invocation(&identity),
            vec![
                "-U".to_owned(),
                "00010203-0405-0607-0809-0a0b0c0d0e0f".to_owned(),
                "-L".to_owned(),
                "SWAPL".to_owned()
            ]
        );
        // 全零首部：没有 UUID 也没有卷标，重建会生成新的，不传任何标志。
        let blank = parse_swap_identity(&[0u8; 32]).expect("全零首部可解析");
        assert_eq!(
            blank,
            SwapIdentity {
                uuid: None,
                label: None
            }
        );
        assert!(swap_invocation(&blank).is_empty());
    }

    #[test]
    fn a_non_utf8_swap_label_is_refused_instead_of_being_rewritten() {
        let mut fields = [0u8; 32];
        fields[16] = 0xff;
        assert!(parse_swap_identity(&fields).is_err());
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

    #[test]
    fn label_commands_follow_each_family() {
        let device = Path::new("fake1");
        let label = PropertyValue::Text("LABEL".to_owned());
        for (kind, program, args) in [
            (
                ContentKind::Filesystem(FsKind::Ext),
                Program::Tune2fs,
                vec!["-L", "LABEL", "fake1"],
            ),
            (
                ContentKind::Filesystem(FsKind::Xfs),
                Program::XfsAdmin,
                vec!["-L", "LABEL", "fake1"],
            ),
            (
                ContentKind::Filesystem(FsKind::Btrfs),
                Program::Btrfs,
                vec!["filesystem", "label", "fake1", "LABEL"],
            ),
            (
                ContentKind::Filesystem(FsKind::Ntfs),
                Program::Ntfslabel,
                vec!["fake1", "LABEL"],
            ),
            (
                ContentKind::Filesystem(FsKind::Vfat),
                Program::Fatlabel,
                vec!["fake1", "LABEL"],
            ),
            (
                ContentKind::Filesystem(FsKind::Exfat),
                Program::Exfatlabel,
                vec!["fake1", "LABEL"],
            ),
            (
                ContentKind::Swap,
                Program::Swaplabel,
                vec!["-L", "LABEL", "fake1"],
            ),
        ] {
            let (got_program, got_args) =
                attr_invocation(ContentProperty::Label, &label, kind, device).expect("有工具");
            assert_eq!(got_program, program, "{kind:?}");
            assert_eq!(got_args, args, "{kind:?}");
        }
        // 非文本形态写不了卷标。
        assert!(
            attr_invocation(
                ContentProperty::Label,
                &PropertyValue::Generate,
                ContentKind::Filesystem(FsKind::Ext),
                device
            )
            .is_none()
        );
    }

    #[test]
    fn label_readback_invocation_follows_the_archive() {
        let device = Path::new("fake1");
        for (kind, program, args) in [
            (
                ContentKind::Filesystem(FsKind::Ext),
                Program::Tune2fs,
                vec!["-l", "fake1"],
            ),
            (
                ContentKind::Filesystem(FsKind::Xfs),
                Program::XfsAdmin,
                vec!["-l", "fake1"],
            ),
            (
                ContentKind::Filesystem(FsKind::Btrfs),
                Program::Btrfs,
                vec!["filesystem", "show", "fake1"],
            ),
            (
                ContentKind::Filesystem(FsKind::Ntfs),
                Program::Ntfslabel,
                vec!["fake1"],
            ),
            (
                ContentKind::Filesystem(FsKind::Vfat),
                Program::Fatlabel,
                vec!["fake1"],
            ),
            (
                ContentKind::Filesystem(FsKind::Exfat),
                Program::Exfatlabel,
                vec!["fake1"],
            ),
            (ContentKind::Swap, Program::Swaplabel, vec!["fake1"]),
        ] {
            let (got_program, got_args, _) =
                label_read_invocation(kind, device).expect("档案登记了回读出口");
            assert_eq!(got_program, program, "{kind:?}");
            assert_eq!(got_args, args, "{kind:?}");
        }
        assert!(label_read_invocation(ContentKind::Unknown, device).is_none());
    }

    #[test]
    fn label_output_is_parsed_per_the_registered_strategy() {
        let device = Path::new("fake1");
        let cases = [
            (
                ContentKind::Filesystem(FsKind::Ext),
                "Filesystem volume name:   DATA\n",
                "DATA",
            ),
            (
                ContentKind::Filesystem(FsKind::Xfs),
                "label = \"DATA\"\n",
                "DATA",
            ),
            (
                ContentKind::Filesystem(FsKind::Btrfs),
                "Label: \"DATA\"  uuid: 12345678-0000-4000-8000-000000000000\n",
                "DATA",
            ),
            (ContentKind::Filesystem(FsKind::Ntfs), "DATA\n", "DATA"),
            (ContentKind::Filesystem(FsKind::Vfat), "DATA\n", "DATA"),
            (
                ContentKind::Filesystem(FsKind::Exfat),
                "exfatprogs version : 1.2.2\nlabel: DATA\n",
                "DATA",
            ),
            (ContentKind::Swap, "LABEL: SWAP\n", "SWAP"),
        ];
        for (kind, stdout, expected) in cases {
            let (_, _, parse) = label_read_invocation(kind, device).expect("档案登记了回读出口");
            assert_eq!(
                label_from_output(parse, stdout),
                Some(expected.to_owned()),
                "{kind:?}"
            );
        }
        // 原始行工具的空标签就是空白输出；空串归一为空标签。
        let (_, _, ntfs_parse) =
            label_read_invocation(ContentKind::Filesystem(FsKind::Ntfs), device).expect("");
        assert_eq!(label_from_output(ntfs_parse, ""), Some(String::new()));
        // 空标签工具回 `<none>`，归一为空串；输出里找不到登记的前缀则解析不出。
        let (_, _, ext_parse) =
            label_read_invocation(ContentKind::Filesystem(FsKind::Ext), device).expect("");
        assert_eq!(
            label_from_output(ext_parse, "Filesystem volume name:   <none>\n"),
            Some(String::new())
        );
        assert_eq!(label_from_output(ext_parse, "noise\n"), None);
    }

    fn label_probe(replies: Vec<ToolRun>) -> Probe {
        Probe {
            replies: Mutex::new(VecDeque::from(replies)),
            calls: Mutex::new(Vec::new()),
            occupancy: Mutex::new(None),
        }
    }

    fn tool_run(outcome: ToolOutcome, stdout: &str) -> ToolRun {
        ToolRun {
            outcome,
            stdout: stdout.to_owned(),
            stderr: String::new(),
        }
    }

    #[test]
    fn set_label_is_confirmed_by_a_read_back_matching_value() {
        let probe = label_probe(vec![
            tool_run(ToolOutcome::Succeeded, ""),
            tool_run(ToolOutcome::Succeeded, "Filesystem volume name:   DATA\n"),
        ]);
        let result = set_property(
            &probe,
            Path::new("fake1"),
            ContentProperty::Label,
            &PropertyValue::Text("DATA".to_owned()),
            ContentKind::Filesystem(FsKind::Ext),
            None,
        );
        assert!(result.is_ok(), "{result:?}");
        let calls = probe.calls();
        assert_eq!(calls.len(), 2, "写后必须再回读一次");
        assert_eq!(calls[0].0, Program::Tune2fs);
        assert_eq!(calls[0].1, vec!["-L", "DATA", "fake1"]);
        assert_eq!(calls[1].0, Program::Tune2fs);
        assert_eq!(calls[1].1, vec!["-l", "fake1"]);
    }

    #[test]
    fn a_label_write_whose_read_back_disagrees_is_refused() {
        let probe = label_probe(vec![
            tool_run(ToolOutcome::Succeeded, ""),
            tool_run(ToolOutcome::Succeeded, "Filesystem volume name:   OLD\n"),
        ]);
        let result = set_property(
            &probe,
            Path::new("fake1"),
            ContentProperty::Label,
            &PropertyValue::Text("DATA".to_owned()),
            ContentKind::Filesystem(FsKind::Ext),
            None,
        );
        assert!(matches!(result, Err((ExecError::Postcondition(_), true))));
        assert_eq!(probe.calls().len(), 2, "不一致也要走写完回读");
    }

    #[test]
    fn an_unparseable_label_read_back_is_not_a_success() {
        let probe = label_probe(vec![
            tool_run(ToolOutcome::Succeeded, ""),
            tool_run(ToolOutcome::Succeeded, "completely unrecognized output\n"),
        ]);
        let result = set_property(
            &probe,
            Path::new("fake1"),
            ContentProperty::Label,
            &PropertyValue::Text("DATA".to_owned()),
            ContentKind::Filesystem(FsKind::Ext),
            None,
        );
        assert!(matches!(result, Err((ExecError::Postcondition(_), true))));
    }

    #[test]
    fn a_label_read_back_with_a_failed_exit_is_refused() {
        let probe = label_probe(vec![
            tool_run(ToolOutcome::Succeeded, ""),
            tool_run(ToolOutcome::Failed(2), "still old label\n"),
        ]);
        let result = set_property(
            &probe,
            Path::new("fake1"),
            ContentProperty::Label,
            &PropertyValue::Text("DATA".to_owned()),
            ContentKind::Filesystem(FsKind::Ext),
            None,
        );
        assert!(matches!(result, Err((ExecError::Postcondition(_), true))));
    }

    #[test]
    fn uuid_commands_follow_each_request_form() {
        let device = Path::new("fake1");
        let uuid = PropertyValue::Text("00010203-0405-0607-0809-0a0b0c0d0e0f".to_owned());
        let generate = PropertyValue::Generate;
        for (kind, value, program, args) in [
            (
                ContentKind::Filesystem(FsKind::Ext),
                &uuid,
                Program::Tune2fs,
                vec!["-U", "00010203-0405-0607-0809-0a0b0c0d0e0f", "fake1"],
            ),
            (
                ContentKind::Filesystem(FsKind::Ext),
                &generate,
                Program::Tune2fs,
                vec!["-U", "random", "fake1"],
            ),
            (
                ContentKind::Filesystem(FsKind::Xfs),
                &generate,
                Program::XfsAdmin,
                vec!["-U", "generate", "fake1"],
            ),
            (
                ContentKind::Filesystem(FsKind::Btrfs),
                &generate,
                Program::Btrfstune,
                vec!["-f", "-u", "fake1"],
            ),
            (
                ContentKind::Swap,
                &uuid,
                Program::Swaplabel,
                vec!["-U", "00010203-0405-0607-0809-0a0b0c0d0e0f", "fake1"],
            ),
            (
                ContentKind::Filesystem(FsKind::Ntfs),
                &generate,
                Program::Ntfslabel,
                vec!["--new-serial", "fake1"],
            ),
        ] {
            let (got_program, got_args) =
                attr_invocation(ContentProperty::Uuid, value, kind, device).expect("有工具");
            assert_eq!(got_program, program, "{kind:?}");
            assert_eq!(got_args, args, "{kind:?}");
        }
        // ntfs 的显式值、swap 的生成形式都没有工具：绝不静默降级。
        assert!(
            attr_invocation(
                ContentProperty::Uuid,
                &uuid,
                ContentKind::Filesystem(FsKind::Ntfs),
                device
            )
            .is_none()
        );
        assert!(
            attr_invocation(ContentProperty::Uuid, &generate, ContentKind::Swap, device).is_none()
        );
    }

    #[test]
    fn uuids_are_read_back_from_each_tool_output() {
        let ext = "Filesystem UUID: 4d4f4e4b-0000-4000-8000-000000000000\n";
        assert_eq!(
            uuid_from_output(ContentKind::Filesystem(FsKind::Ext), ext).as_deref(),
            Some("4d4f4e4b000040008000000000000000")
        );
        let xfs = "name = fake1\nUUID = 4d4f4e4b-0000-4000-8000-000000000000\n";
        assert_eq!(
            uuid_from_output(ContentKind::Filesystem(FsKind::Xfs), xfs).as_deref(),
            Some("4d4f4e4b000040008000000000000000")
        );
        let swap = "LABEL: SWAP\nUUID: 4d4f4e4b-0000-4000-8000-000000000000\n";
        assert_eq!(
            uuid_from_output(ContentKind::Swap, swap).as_deref(),
            Some("4d4f4e4b000040008000000000000000")
        );
        let btrfs = "\tdevid    1 size 100MiB used 5MiB path fake1\n\tuuid: 4d4f4e4b-0000-4000-8000-000000000000\n";
        assert_eq!(
            uuid_from_output(ContentKind::Filesystem(FsKind::Btrfs), btrfs).as_deref(),
            Some("4d4f4e4b000040008000000000000000")
        );
        assert!(uuid_from_output(ContentKind::Filesystem(FsKind::Ntfs), "").is_none());
    }

    /// 挂载临时目录替身：记录临时目录是否被清理，按队列回答 mount/umount。
    struct MountDir {
        inner: Probe,
        replies: Mutex<VecDeque<ToolRun>>,
        removed: Mutex<Vec<PathBuf>>,
        temp: PathBuf,
    }

    impl MountDir {
        fn new(temp: PathBuf, replies: Vec<ToolRun>) -> Self {
            Self {
                inner: Probe::default(),
                replies: Mutex::new(VecDeque::from(replies)),
                removed: Mutex::new(Vec::new()),
                temp,
            }
        }

        fn removed(&self) -> Vec<PathBuf> {
            self.removed.lock().unwrap().clone()
        }
    }

    impl crate::platform::RecordStore for MountDir {
        fn state_root(&self) -> Option<PathBuf> {
            self.inner.state_root()
        }

        fn is_directory(&self, _path: &Path) -> bool {
            false
        }

        fn list_record_entries(&self, root: &Path, name: &str) -> PlatformResult<Vec<PathBuf>> {
            self.inner.list_record_entries(root, name)
        }

        fn read_record(&self, path: &Path) -> PlatformResult<RecordEntry> {
            self.inner.read_record(path)
        }

        fn write_record(&self, path: &Path, bytes: &[u8]) -> PlatformResult<()> {
            self.inner.write_record(path, bytes)
        }

        fn append_record(&self, path: &Path, bytes: &[u8]) -> PlatformResult<()> {
            self.inner.append_record(path, bytes)
        }

        fn remove_record(&self, path: &Path) -> PlatformResult<()> {
            self.inner.remove_record(path)
        }

        fn rename_record(&self, from: &Path, to: &Path) -> PlatformResult<()> {
            self.inner.rename_record(from, to)
        }

        fn lock_state(&self, path: &Path) -> PlatformResult<Box<dyn StateLock>> {
            self.inner.lock_state(path)
        }
    }

    impl crate::platform::ToolRunner for MountDir {
        fn check_arguments(&self, _program: diskedit_core::fs::Program) -> &'static [&'static str] {
            &[]
        }

        fn run(
            &self,
            program: Program,
            args: &[String],
            _deadline: std::time::Duration,
        ) -> PlatformResult<ToolRun> {
            self.inner
                .calls
                .lock()
                .unwrap()
                .push((program, args.to_vec()));
            self.replies
                .lock()
                .unwrap()
                .pop_front()
                .ok_or_else(|| PlatformError::parse("unexpected mount/umount probe"))
        }

        fn tool_available(&self, _program: Program) -> bool {
            true
        }

        fn tool_name(&self, program: Program) -> &'static str {
            self.inner.tool_name(program)
        }

        fn entropy(&self, len: usize) -> PlatformResult<Vec<u8>> {
            self.inner.entropy(len)
        }
    }

    impl crate::platform::TargetIo for MountDir {
        fn open_target(&self, path: &Path) -> PlatformResult<Box<dyn TargetHandle>> {
            self.inner.open_target(path)
        }

        fn open_target_read_only(&self, path: &Path) -> PlatformResult<Box<dyn TargetHandle>> {
            self.inner.open_target_read_only(path)
        }

        fn path_kind(&self, path: &Path) -> TargetKind {
            self.inner.path_kind(path)
        }

        fn is_partition_node(&self, _path: &Path) -> bool {
            false
        }

        fn identity(&self, path: &Path) -> PlatformResult<diskedit_core::fingerprint::Fingerprint> {
            self.inner.identity(path)
        }

        fn open_target_direct(
            &self,
            path: &Path,
        ) -> crate::platform::PlatformResult<Box<dyn crate::platform::TargetHandle>> {
            self.open_target(path)
        }

        fn compare_devices(
            &self,
            _target: &Path,
            _reported: &Path,
        ) -> crate::platform::DeviceMatch {
            crate::platform::DeviceMatch::Unknown(
                "this host cannot compare device identities".to_owned(),
            )
        }
    }

    impl crate::platform::OccupancyProbe for MountDir {
        fn occupancy(&self, path: &Path) -> PlatformResult<Occupancy> {
            self.inner.occupancy(path)
        }

        fn content_occupancy_at(&self, path: &Path, offset: u64) -> PlatformResult<Occupancy> {
            self.inner.content_occupancy_at(path, offset)
        }

        fn minimum_content_bytes(
            &self,
            _path: &Path,
        ) -> crate::platform::PlatformResult<Option<u64>> {
            Ok(None)
        }
    }

    impl crate::platform::MountControl for MountDir {
        fn bind_loop(&self, path: &Path, offset: u64, len: u64) -> PlatformResult<LoopBinding> {
            self.inner.bind_loop(path, offset, len)
        }

        fn partition_device(&self, disk: &Path, number: u32) -> PlatformResult<PathBuf> {
            self.inner.partition_device(disk, number)
        }

        fn filesystem_ready(&self, _path: &Path) -> bool {
            false
        }

        fn mount_facts(
            &self,
            _path: &Path,
        ) -> crate::platform::PlatformResult<crate::platform::MountFacts> {
            Err(crate::platform::PlatformError::not_supported(
                "this host does not resolve mount points",
            ))
        }

        fn partition_mount(
            &self,
            _disk: &Path,
            _partition: u32,
        ) -> crate::platform::PlatformResult<crate::platform::PartitionMount> {
            Err(crate::platform::PlatformError::not_supported(
                "this host does not resolve partition mounts",
            ))
        }

        fn swap_active(
            &self,
            _disk: &Path,
            _partition: u32,
        ) -> crate::platform::PlatformResult<bool> {
            Err(crate::platform::PlatformError::not_supported(
                "this host does not report active swap",
            ))
        }

        fn resize_partition_live(
            &self,
            _disk: &Path,
            _partition: u32,
            _start_bytes: u64,
            _len_bytes: u64,
            _expected: diskedit_core::fingerprint::Fingerprint,
        ) -> crate::platform::PlatformResult<()> {
            Err(crate::platform::PlatformError::not_supported(
                "this host cannot resize a partition in the kernel view",
            ))
        }
    }

    impl crate::platform::CarrierHost for MountDir {
        fn create_directory_all(&self, path: &Path) -> PlatformResult<()> {
            self.inner.create_directory_all(path)
        }

        fn remove_directory(&self, path: &Path) -> PlatformResult<()> {
            self.removed.lock().unwrap().push(path.to_owned());
            Ok(())
        }

        fn remove_directory_tree(&self, path: &Path) -> PlatformResult<()> {
            self.removed.lock().unwrap().push(path.to_owned());
            Ok(())
        }

        fn temporary_directory(&self, _tag: &str) -> PlatformResult<PathBuf> {
            Ok(self.temp.clone())
        }

        fn restrict_directory(&self, path: &Path) -> PlatformResult<()> {
            self.inner.restrict_directory(path)
        }

        fn carrier(
            &self,
        ) -> crate::platform::PlatformResult<Option<Box<dyn crate::platform::Carrier>>> {
            Ok(None)
        }
    }

    impl Platform for MountDir {}

    fn ok_run() -> ToolRun {
        ToolRun {
            outcome: ToolOutcome::Succeeded,
            stdout: String::new(),
            stderr: String::new(),
        }
    }

    fn fail_run() -> ToolRun {
        ToolRun {
            outcome: ToolOutcome::Failed(1),
            stdout: String::new(),
            stderr: "device busy".to_owned(),
        }
    }

    #[test]
    fn unmount_failure_leaves_the_mount_temp_dir_in_place() {
        let temp = PathBuf::from("target/fixtures/r14-mount-fail");
        let fake = MountDir::new(temp, vec![ok_run(), fail_run()]);
        assert!(run_while_mounted(&fake, Path::new("fixture-disk"), &[], None).is_err());
        assert!(
            fake.removed().is_empty(),
            "卸载失败时临时目录必须保留，不得删除"
        );
    }

    #[test]
    fn unmount_success_removes_the_mount_temp_dir() {
        let temp = PathBuf::from("target/fixtures/r14-mount-ok");
        let fake = MountDir::new(temp.clone(), vec![ok_run(), ok_run()]);
        assert!(run_while_mounted(&fake, Path::new("fixture-disk"), &[], None).is_ok());
        assert_eq!(fake.removed(), vec![temp]);
    }

    #[test]
    fn uuid_verdict_separates_explicit_from_generated() {
        let want = PropertyValue::Text("4d4f4e4b-0000-4000-8000-000000000000".to_owned());
        // 大小写与分隔符差异不算不同。
        assert!(uuid_verdict(&want, None, "4D4F4E4B000040008000000000000000").is_ok());
        assert!(uuid_verdict(&want, None, "11111111-1111-4111-8111-111111111111").is_err());
        // 生成值必须真的变了："工具退 0 但没写"在这里失败。
        assert!(
            uuid_verdict(
                &PropertyValue::Generate,
                Some("4d4f4e4b-0000-4000-8000-000000000000"),
                "4d4f4e4b-0000-4000-8000-000000000000"
            )
            .is_err()
        );
        assert!(
            uuid_verdict(
                &PropertyValue::Generate,
                Some("4d4f4e4b-0000-4000-8000-000000000000"),
                "11111111-1111-4111-8111-111111111111"
            )
            .is_ok()
        );
    }
}
