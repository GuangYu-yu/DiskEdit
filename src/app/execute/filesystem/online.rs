//! 在线扩缩：在用户已有的挂载上运行工具，并复核挂载与身份。
//!
//! 本模块只处理在线路径；离线尺寸回读在 [`super::verify`]，搬迁与顺序执行在
//! [`super::resize`]。

use super::{check_identity, target_sector_size};
use crate::app::execute::ExecError;
use crate::app::execute::transaction::RecordSession;
use crate::app::observe::records::hex16;

use std::path::Path;

use diskedit_core::fingerprint::Fingerprint;
use diskedit_core::fs::{ContentKind, FsKind, OnlineGrow, Program, online_grow, profile};

use super::resize::btrfs_size;
use super::verify::{SizeDirection, verify_size};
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
///
/// 外部工具启动即可能改写挂载分区上的字节，因此先把一条不可逆意图帧落盘：
/// 意图里写明目标身份、目标字节数与即将运行的步骤/工具。工具返回且回读确认
/// 之后才追加完成帧并提交记录；工具没能启动时撤回这条刚写下的意图，工具已经
/// 启动后的任何失败都把意图留在原处交给恢复流程。
pub(crate) fn execute_online_step(
    platform: &dyn Platform,
    plan: &ConfirmedPlan,
    step: &Step,
) -> Result<(), (ExecError, bool)> {
    let online = online_facts(step).map_err(|error| (error, false))?;
    confirm_mount(platform, &online).map_err(|error| (error, false))?;
    check_identity(platform, online.disk, plan).map_err(|error| (error, false))?;

    let Some((program, args)) = online_invocation(&online) else {
        // 在线能力表说这个内容没有在线方式：直接按表给出的理由拒绝，不去试探载体，
        // 也不会启动任何工具，因此不需要写下意图帧。
        return Err((ExecError::Unsupported(online_refusal(&online)), false));
    };
    let (native, tool) = if platform.tool_available(program) {
        (
            true,
            format!("{} {}", platform.tool_name(program), args.join(" ")),
        )
    } else {
        (false, "vm-carrier".to_owned())
    };
    let intent = online_intent(plan.identity(), &online, &tool);
    let probe = platform
        .open_target_read_only(online.disk)
        .map_err(|error| (ExecError::from(error), false))?;
    let total_bytes = probe.len();
    drop(probe);
    let mut session = RecordSession::prepare(platform, plan.identity(), total_bytes)
        .map_err(|error| (error, false))?;
    session
        .begin_irreversible(plan.request_digest(), &intent)
        .map_err(|error| (error, false))?;

    let result = if native {
        run_online_native(platform, &online, program, &args)
    } else {
        run_online_carrier(platform, &online)
    };
    match result {
        Ok(()) => {
            session
                .complete_irreversible()
                .map_err(|error| (error, true))?;
            session.commit().into_exec(true)?;
            Ok(())
        }
        Err((error, started)) => {
            if !started {
                // 工具没能启动：证明目标字节未变，撤回本次刚写下的意图帧。
                session.discard_unstarted().map_err(|cleanup| {
                    (
                        ExecError::Record(format!(
                            "{error}; the intent record could not be removed after the online \
                             tool did not start: {cleanup}"
                        )),
                        false,
                    )
                })?;
            }
            Err((error, started))
        }
    }
}

/// 在线扩缩在记录里的不可逆意图：目标身份、目标字节数、方向与步骤/工具。
///
/// 记录体同样携带身份与长度代次；意图帧再写一份完整描述，让单独一帧就能说明
/// 将要对谁、改多大、用哪个工具动手。
fn online_intent(identity: Fingerprint, online: &Online<'_>, tool: &str) -> Vec<u8> {
    let direction = if online.shrink { "shrink" } else { "grow" };
    format!(
        "online-filesystem-resize\ntarget={}\nbytes={}\ndirection={}\nfilesystem={}\n\
         partition={}\nmount={}\ndevice={}\ntool={}\n",
        hex16(identity),
        online.bytes,
        direction,
        online.filesystem.as_str(),
        online.partition,
        online.mount_point.display(),
        online.device.display(),
        tool,
    )
    .into_bytes()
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
        | Program::Ntfsinfo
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

#[cfg(test)]
mod tests {
    use std::path::Path;

    use diskedit_core::fs::{ContentKind, FsKind, Program, online_grow, profile};

    use super::*;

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
}
