//! 离线扩缩：按族运行工具序列，并在挂载形态下管理临时挂载。
//!
//! 尺寸判据在 [`super::verify`]；swap 前提在 [`super::swap`]。

use crate::app::decide::admission::usage::UsageReading;
use crate::app::execute::ExecError;

use std::path::Path;

use diskedit_core::fs::{
    ContentKind, FsKind, MOUNT_STEP, MountNeed, Program, ShrinkPrecondition, Step, UMOUNT_STEP,
    Verb, catalog, path_operand,
};

use super::verify::{SizeDirection, ToolDisposition, run_outcome, verify_size};
use crate::platform::{Platform, ToolRun, ToolRunner, remove_empty_directory_best_effort};

fn profile_for(kind: FsKind) -> catalog::Profile {
    catalog::profile(ContentKind::Filesystem(kind))
}

/// 把步骤模板代入操作数；参数来源不是模板的步骤不属于本路径。
pub(super) fn step_args(
    step: Step,
    device: &Path,
    mount_point: Option<&Path>,
    bytes: u64,
) -> Result<Vec<String>, ExecError> {
    let device = path_operand(device).map_err(|error| ExecError::InvalidPlan(error.to_string()))?;
    let mount = mount_point
        .map(path_operand)
        .transpose()
        .map_err(|error| ExecError::InvalidPlan(error.to_string()))?;
    step.expand(Some(&device), mount.as_deref(), bytes)
        .map_err(|error| ExecError::InvalidPlan(error.to_string()))?
        .ok_or_else(|| {
            ExecError::InvalidPlan(
                "this step's arguments are supplied by a dedicated executor, not the resize path"
                    .to_owned(),
            )
        })
}

pub(super) fn grow(
    platform: &dyn Platform,
    kind: FsKind,
    device: &Path,
    bytes: u64,
) -> Result<(), (ExecError, bool)> {
    let profile = profile_for(kind);
    let Some(steps) = profile.support(Verb::Grow).steps() else {
        return Err((
            ExecError::InvalidPlan("this filesystem has no grow program".to_owned()),
            false,
        ));
    };
    if profile.mount != MountNeed::Never {
        return run_while_mounted(
            platform,
            device,
            steps,
            bytes,
            Some((kind, bytes, SizeDirection::Grow)),
        );
    }
    let mut touched = false;
    for step in steps {
        let args = step_args(*step, device, None, bytes).map_err(|error| (error, touched))?;
        match run_checked(platform, step.program, &args) {
            Ok(_) => touched = true,
            Err((error, spawned)) => {
                return Err((error, touched || spawned));
            }
        }
    }
    // 有只读探针的族回读核对；没有探针的族（如 F2fs）维持以工具退出码为结果，
    // 这条事实只在档案的 `size_readback` 里登记一次。
    if profile.size_readback.is_probe() {
        verify_size(platform, kind, device, None, bytes, SizeDirection::Grow)
            .map_err(|error| (error, touched))?;
    }
    Ok(())
}

/// 收缩文件系统到指定字节数；只覆盖可离线收缩的族。
pub(super) fn shrink(
    platform: &dyn Platform,
    kind: FsKind,
    device: &Path,
    bytes: u64,
) -> Result<(), (ExecError, bool)> {
    let profile = profile_for(kind);
    let Some(steps) = profile.support(Verb::Shrink).steps() else {
        return Err((
            ExecError::InvalidPlan("this filesystem has no offline shrink program".to_owned()),
            false,
        ));
    };
    // 多设备 btrfs 收缩不受支持：任何成员设备都不能单独改小。占用证据在挂载前
    // 由目标自己的 superblock 给出，所以未挂载也能拒绝，且不写任何字节。
    if profile.shrink_occupancy == ShrinkPrecondition::IdleOnly {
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
                    ExecError::UsageUnknown(format!("cannot shrink this btrfs filesystem: {why}")),
                    false,
                ));
            }
        }
    }
    if profile.mount != MountNeed::Never {
        return run_while_mounted(
            platform,
            device,
            steps,
            bytes,
            Some((kind, bytes, SizeDirection::Shrink)),
        );
    }
    let mut touched = false;
    for step in steps {
        let args = step_args(*step, device, None, bytes).map_err(|error| (error, touched))?;
        match run_checked(platform, step.program, &args) {
            Ok(_) => touched = true,
            Err((error, spawned)) => return Err((error, touched || spawned)),
        }
    }
    // 与扩容共用同一判据：档案登记了只读探针才回读核对，没有探针的族以工具
    // 退出码为结果。
    if profile.size_readback.is_probe() {
        verify_size(platform, kind, device, None, bytes, SizeDirection::Shrink)
            .map_err(|error| (error, true))?;
    }
    Ok(())
}

/// 临时挂载后运行外部工具，再卸载；扩容与收缩共用。
///
/// `verify` 给出家族、目标字节数与方向：挂载期间的核对（XFS 的 `-n` 读挂载点）
/// 必须在卸载之前完成；失败按"已写、待恢复"报告，但仍然先卸载。
/// 临时目录的属主隔离由平台端口 [`crate::platform::HostEnvironment::temporary_directory`]
/// 在建立时保证。
pub(super) fn run_while_mounted(
    platform: &dyn Platform,
    device: &Path,
    steps: &[Step],
    bytes: u64,
    verify: Option<(FsKind, u64, SizeDirection)>,
) -> Result<(), (ExecError, bool)> {
    let mount_point = platform
        .temporary_directory("mount")
        .map_err(|error| (ExecError::from(error), false))?;
    let mount_args = [
        path_operand(device).map_err(|error| (ExecError::InvalidPlan(error.to_string()), false))?,
        path_operand(&mount_point)
            .map_err(|error| (ExecError::InvalidPlan(error.to_string()), false))?,
    ];
    let mounted = platform.run(
        MOUNT_STEP.program,
        &mount_args,
        crate::platform::TOOL_DEADLINE,
    );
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
    for step in steps {
        let args = match step_args(*step, device, Some(mount_point.as_path()), bytes) {
            Ok(args) => args,
            Err(error) => {
                failure = Some(error);
                break;
            }
        };
        match run_checked(platform, step.program, &args) {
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
        && profile_for(kind).size_readback.is_probe()
        && let Err(error) = verify_size(
            platform,
            kind,
            device,
            Some(mount_point.as_path()),
            bytes,
            direction,
        )
    {
        touched = true;
        failure = Some(error);
    }

    let unmount = match path_operand(&mount_point) {
        Ok(arg) => Some(platform.run(UMOUNT_STEP.program, &[arg], crate::platform::TOOL_DEADLINE)),
        Err(_) => None,
    };
    let unmount_error = match unmount {
        Some(Ok(run)) if run.succeeded() => None,
        Some(Ok(run)) => Some(ExecError::Postcondition(format!(
            "umount {}: {}",
            run.outcome_text(),
            run.stderr.trim()
        ))),
        Some(Err(error)) => Some(ExecError::from(error)),
        None => Some(ExecError::InvalidPlan(
            "the temporary mount point cannot be turned into a safe umount operand".to_owned(),
        )),
    };
    if unmount_error.is_none() {
        remove_empty_directory_best_effort(platform, &mount_point);
    }
    if let Some(error) = failure {
        let error = match unmount_error {
            Some(unmount) => ExecError::WithContext {
                primary: Box::new(error),
                context: format!(
                    "additionally unmount failed: {unmount}; the mount point was retained at {}",
                    mount_point.display()
                ),
            },
            None => error,
        };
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

    use diskedit_core::fs::{ContentKind, FsKind, Program, ProgramKind, Verb};

    use super::super::failure;
    use super::super::testing::{Probe, fail_run, ok_run};
    use super::*;
    use crate::app::execute::{ExecError, FailureKind};
    use crate::platform::Occupancy;

    #[test]
    fn resize_sequences_are_expanded_from_the_catalog() {
        let ext = profile_for(FsKind::Ext);
        let steps = ext.support(Verb::Grow).steps().expect("ext 扩容");
        assert_eq!(steps[0].program, Program::from_kind(ProgramKind::E2fsck));
        assert_eq!(
            step_args(steps[0], Path::new("dev"), None, 1 << 20).expect("参数"),
            vec!["-fp".to_owned(), "dev".to_owned()]
        );
        assert_eq!(steps[1].program, Program::from_kind(ProgramKind::Resize2fs));
        let shrink = ext.support(Verb::Shrink).steps().expect("ext 收缩");
        assert_eq!(
            step_args(shrink[1], Path::new("dev"), None, 1 << 20).expect("参数"),
            vec!["dev".to_owned(), "2048s".to_owned()]
        );

        let btrfs = profile_for(FsKind::Btrfs);
        let steps = btrfs.support(Verb::Grow).steps().expect("btrfs 扩容");
        assert_eq!(steps[0].program, Program::from_kind(ProgramKind::Btrfs));
        assert_eq!(
            step_args(steps[0], Path::new("dev"), Some(Path::new("/mnt")), 1 << 20).expect("参数"),
            vec![
                "filesystem".to_owned(),
                "resize".to_owned(),
                "max".to_owned(),
                "/mnt".to_owned()
            ]
        );
        assert!(
            catalog::profile(ContentKind::Filesystem(FsKind::Vfat))
                .support(Verb::Grow)
                .steps()
                .is_none()
        );
        assert!(
            catalog::profile(ContentKind::Filesystem(FsKind::Squashfs))
                .support(Verb::Grow)
                .steps()
                .is_none()
        );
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
        let temp = PathBuf::from("target/fixtures/mount-fail");
        let fake = Probe::with_temp_dir(temp, vec![ok_run(), fail_run()]);
        assert!(run_while_mounted(&fake, Path::new("fixture-disk"), &[], 0, None).is_err());
        assert!(
            fake.removed().is_empty(),
            "卸载失败时临时目录必须保留，不得删除"
        );
    }

    #[test]
    fn a_step_failure_keeps_the_primary_error_and_appends_unmount_failure() {
        let temp = PathBuf::from("target/fixtures/mount-and-step-fail");
        let fake = Probe::with_temp_dir(temp, vec![ok_run(), fail_run(), fail_run()]);
        let steps = [Step::caller(Program::from_kind(ProgramKind::Resize2fs))];
        let (error, _touched) =
            run_while_mounted(&fake, Path::new("fixture-disk"), &steps, 0, None)
                .expect_err("步骤与卸载都失败");
        let message = error.to_string();
        assert!(message.contains("device busy"), "保留步骤错误：{message}");
        assert!(message.contains("additionally unmount failed"), "{message}");
        assert!(message.contains("mount point was retained"), "{message}");
    }

    #[test]
    fn unmount_success_removes_the_mount_temp_dir() {
        let temp = PathBuf::from("target/fixtures/mount-ok");
        let fake = Probe::with_temp_dir(temp.clone(), vec![ok_run(), ok_run()]);
        assert!(run_while_mounted(&fake, Path::new("fixture-disk"), &[], 0, None).is_ok());
        assert_eq!(fake.removed(), vec![temp]);
    }
}
