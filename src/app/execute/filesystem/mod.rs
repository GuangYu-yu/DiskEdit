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

use mkfs::mkfs_invocation;
use online::execute_online;
use property::{read_uuid, set_property, uuid_read_invocation};
use resize::{grow, run_checked, shrink};
use swap::rebuild as rebuild_swap;
use verify::ToolDisposition;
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

/// 换区重建之前从旧首部读出的身份。
///
/// swap 内容可弃，但 UUID 与卷标可能被 fstab/resume 引用：重建必须保住它们，
/// 读不出来时在动表之前停止，而不是悄悄换成随机值。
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
    use super::online::*;
    use super::property::*;
    use super::resize::*;
    use super::swap::*;
    use super::verify::*;
    use super::wipe::*;
    use super::*;
    use crate::platform::{IndeterminateReason, Occupancy, TargetKind, ToolOutcome, ToolRun};
    use diskedit_core::fs::{FsKind, Program, online_grow, profile};

    /// 只回答外部工具调用的平台替身；尺寸核对只走只读探针，其余端口不应被调用。
    type Probe = crate::platform::testing::FakePlatform;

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
        Probe::with_replies(replies)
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
        let fake = Probe::with_temp_dir(temp, vec![ok_run(), fail_run()]);
        assert!(run_while_mounted(&fake, Path::new("fixture-disk"), &[], None).is_err());
        assert!(
            fake.removed().is_empty(),
            "卸载失败时临时目录必须保留，不得删除"
        );
    }

    #[test]
    fn unmount_success_removes_the_mount_temp_dir() {
        let temp = PathBuf::from("target/fixtures/r14-mount-ok");
        let fake = Probe::with_temp_dir(temp.clone(), vec![ok_run(), ok_run()]);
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
