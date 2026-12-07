//! 离线扩缩：按族运行工具序列，并在挂载形态下管理临时挂载。
//!
//! 尺寸判据在 [`super::verify`]；swap 前提在 [`super::swap`]。

use crate::app::decide::admission::usage::UsageReading;
use crate::app::execute::ExecError;

use std::path::Path;

use diskedit_core::fs::{FsKind, Program};

use super::verify::{SizeDirection, ToolDisposition, run_outcome, verify_size};
use crate::platform::{Platform, ToolRun, ToolRunner, remove_empty_directory_best_effort};

pub(super) fn btrfs_size(bytes: u64) -> String {
    format!("{}k", bytes / 1024)
}

/// 扩容的固定程序序列；挂载点形态另加临时挂载。
pub(super) enum GrowPlan {
    InPlace(Vec<(Program, Vec<String>)>),
    Mounted(Vec<(Program, Vec<String>)>),
}

pub(super) fn grow_plan(kind: FsKind) -> Option<GrowPlan> {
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
            let occupancy = platform
                .occupancy(device)
                .map_err(|error| (ExecError::from(error), false))?;
            match UsageReading::of(&occupancy) {
                UsageReading::Idle => {}
                UsageReading::Occupied(evidence) => {
                    return Err((
                        ExecError::Occupied(format!(
                            "the btrfs filesystem is in use: {evidence}; unmount it first"
                        )),
                        false,
                    ));
                }
                UsageReading::MultiDeviceMember(evidence) => {
                    return Err((
                        ExecError::Unsupported(format!(
                            "cannot shrink this btrfs filesystem: {evidence}"
                        )),
                        false,
                    ));
                }
                // Unknown 不是空闲：无法证明安全时按拒绝处理，不能让"没看到占用"
                // 冒充"没有占用"。
                UsageReading::Unknown(why) => {
                    return Err((
                        ExecError::UsageUnknown(format!(
                            "cannot shrink this btrfs filesystem: {why}"
                        )),
                        false,
                    ));
                }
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

pub(super) fn run_sequence(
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
pub(super) fn run_while_mounted(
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

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    use diskedit_core::fs::{FsKind, Program};

    use super::super::failure;
    use super::super::testing::{Probe, fail_run, ok_run};
    use super::*;
    use crate::app::execute::{ExecError, FailureKind};
    use crate::platform::Occupancy;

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
}
