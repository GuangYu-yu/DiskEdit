//! 离线扩缩：按族运行工具序列，并在挂载形态下管理临时挂载。
//!
//! 尺寸判据在 [`super::verify`]；swap 前提在 [`super::swap`]。

use crate::app::decide::admission::usage::UsageReading;
use crate::app::execute::ExecError;
use crate::app::execute::attempt::ExecutionAttempt;

use std::path::Path;

use diskedit_core::fs::{
    ContentKind, FsKind, MOUNT_STEP, MountNeed, Program, ShrinkPrecondition, Step, UMOUNT_STEP,
    Verb, catalog, path_operand,
};

use super::verify::{SizeDirection, ToolDisposition, run_outcome, verify_size};
use crate::platform::{
    Launched, Platform, ToolRun, ToolRunner, remove_empty_directory_best_effort,
};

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
    attempt: &mut ExecutionAttempt,
) -> Result<(), ExecError> {
    let profile = profile_for(kind);
    let Some(steps) = profile.support(Verb::Grow).steps() else {
        return Err(ExecError::InvalidPlan(
            "this filesystem has no grow program".to_owned(),
        ));
    };
    if profile.mount != MountNeed::Never {
        return run_while_mounted(
            platform,
            device,
            steps,
            bytes,
            Some((kind, bytes, SizeDirection::Grow)),
            attempt,
        );
    }
    for step in steps {
        let args = step_args(*step, device, None, bytes)?;
        run_checked(platform, step.program, &args, attempt)?;
    }
    // 有只读探针的族回读核对；没有探针的族（如 F2fs）维持以工具退出码为结果，
    // 这条事实只在档案的 `size_readback` 里登记一次。
    if profile.size_readback.is_probe() {
        verify_size(platform, kind, device, None, bytes, SizeDirection::Grow)?;
    }
    Ok(())
}

/// 收缩文件系统到指定字节数；只覆盖可离线收缩的族。
pub(super) fn shrink(
    platform: &dyn Platform,
    kind: FsKind,
    device: &Path,
    bytes: u64,
    attempt: &mut ExecutionAttempt,
) -> Result<(), ExecError> {
    let profile = profile_for(kind);
    let Some(steps) = profile.support(Verb::Shrink).steps() else {
        return Err(ExecError::InvalidPlan(
            "this filesystem has no offline shrink program".to_owned(),
        ));
    };
    // 多设备 btrfs 收缩不受支持：任何成员设备都不能单独改小。占用证据在挂载前
    // 由目标自己的 superblock 给出，所以未挂载也能拒绝，且不写任何字节。
    if profile.shrink_occupancy == ShrinkPrecondition::IdleOnly {
        let occupancy = platform.occupancy(device).map_err(ExecError::from)?;
        match UsageReading::of(&occupancy) {
            UsageReading::Idle => {}
            UsageReading::Occupied(evidence) => {
                return Err(ExecError::Occupied(format!(
                    "the btrfs filesystem is in use: {evidence}; unmount it first"
                )));
            }
            UsageReading::MultiDeviceMember(evidence) => {
                return Err(ExecError::Unsupported(format!(
                    "cannot shrink this btrfs filesystem: {evidence}"
                )));
            }
            // Unknown 不是空闲：无法证明安全时按拒绝处理，不能让"没看到占用"
            // 冒充"没有占用"。
            UsageReading::Unknown(why) => {
                return Err(ExecError::UsageUnknown(format!(
                    "cannot shrink this btrfs filesystem: {why}"
                )));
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
            attempt,
        );
    }
    for step in steps {
        let args = step_args(*step, device, None, bytes)?;
        run_checked(platform, step.program, &args, attempt)?;
    }
    // 与扩容共用同一判据：档案登记了只读探针才回读核对，没有探针的族只看工具退出码。
    if profile.size_readback.is_probe() {
        verify_size(platform, kind, device, None, bytes, SizeDirection::Shrink)?;
    }
    Ok(())
}

/// 临时挂载前确认目标当前未被挂载：已有挂载（含上次中断遗留挂载）不叠挂第二次，
/// 挂载表探测失败也不能把“不知道是否已挂载”当成未挂载而盲目挂载。
fn ensure_target_not_mounted(
    mount_point: Result<Option<std::path::PathBuf>, crate::platform::PlatformError>,
    device: &Path,
) -> Result<(), ExecError> {
    match mount_point {
        Err(error) => Err(ExecError::from(error)),
        Ok(Some(existing)) => Err(ExecError::Occupied(format!(
            "the filesystem on {} is already mounted at {}; unmount it before this offline resize so DiskEdit does not stack a second mount or unmount a mount it does not own",
            device.display(),
            existing.display()
        ))),
        Ok(None) => Ok(()),
    }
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
    attempt: &mut ExecutionAttempt,
) -> Result<(), ExecError> {
    ensure_target_not_mounted(platform.device_mount_point(device), device)?;
    let mount_point = platform
        .temporary_directory("mount")
        .map_err(ExecError::from)?;
    let mount_args = [
        path_operand(device).map_err(|error| ExecError::InvalidPlan(error.to_string()))?,
        path_operand(&mount_point).map_err(|error| ExecError::InvalidPlan(error.to_string()))?,
    ];
    let mounted = platform.run(
        MOUNT_STEP.program,
        &mount_args,
        crate::platform::TOOL_DEADLINE,
    );
    match mounted {
        Launched::Started(run) if run.succeeded() => {}
        Launched::Started(run) => {
            // 子进程已启动：挂载可能已经建立，保留目录供检查与人工卸载，不按空目录删除。
            return Err(ExecError::WithContext {
                primary: Box::new(ExecError::Postcondition(format!(
                    "mount {}: {}",
                    run.outcome_text(),
                    run.stderr.trim()
                ))),
                context: format!(
                    "the mount point was retained at {} because the filesystem may still be mounted \
                     there; inspect the mount table and unmount it if present",
                    mount_point.display()
                ),
            });
        }
        Launched::Unstarted(error) => {
            remove_empty_directory_best_effort(platform, &mount_point);
            return Err(ExecError::from(error));
        }
    }

    let mut failure = None;
    for step in steps {
        let args = match step_args(*step, device, Some(mount_point.as_path()), bytes) {
            Ok(args) => args,
            Err(error) => {
                failure = Some(error);
                break;
            }
        };
        match run_checked(platform, step.program, &args, attempt) {
            Ok(_) => {}
            Err(error) => {
                failure = Some(error);
                break;
            }
        }
    }
    // 挂载期间的核对必须在卸载之前做。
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
        failure = Some(error);
    }

    let unmount = match path_operand(&mount_point) {
        Ok(arg) => Some(platform.run(UMOUNT_STEP.program, &[arg], crate::platform::TOOL_DEADLINE)),
        Err(_) => None,
    };
    let unmount_error = match unmount {
        Some(Launched::Started(run)) if run.succeeded() => None,
        Some(Launched::Started(run)) => Some(ExecError::Postcondition(format!(
            "umount {}: {}",
            run.outcome_text(),
            run.stderr.trim()
        ))),
        Some(Launched::Unstarted(error)) => Some(ExecError::from(error)),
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
        return Err(error);
    }
    if let Some(error) = unmount_error {
        return Err(ExecError::WithContext {
            primary: Box::new(error),
            context: format!("the mount point was retained at {}", mount_point.display()),
        });
    }
    Ok(())
}

/// 运行一个写类工具；工具一旦启动，目标字节就可能已经改变，由执行尝试记账。
///
/// 文件系统检查工具的退出码 1/2 表示"检查出问题并已修复"（例如脏 ext），那是成功而不是
/// 失败；修复本身已写目标，后续步骤若失败，调用方按"已写过"归入部分完成。
pub(super) fn run_checked<P: ToolRunner + ?Sized>(
    platform: &P,
    program: Program,
    args: &[String],
    attempt: &mut ExecutionAttempt,
) -> Result<ToolRun, ExecError> {
    match run_outcome(
        program,
        platform.run(program, args, crate::platform::TOOL_DEADLINE),
    ) {
        ToolDisposition::Done(run) => {
            attempt.note_write_issued();
            Ok(run)
        }
        // 明确非零退出属于已发出写；结局不确定属于写不确定：两者都进恢复流程。
        ToolDisposition::Failed(run) => {
            attempt.note_write_issued();
            Err(ExecError::Postcondition(format!(
                "{} {}: {}",
                platform.tool_name(program),
                run.outcome_text(),
                run.stderr.trim()
            )))
        }
        ToolDisposition::Indeterminate(run) => {
            attempt.note_write_uncertain();
            Err(ExecError::Postcondition(format!(
                "{} {}: {}",
                platform.tool_name(program),
                run.outcome_text(),
                run.stderr.trim()
            )))
        }
        // 进程根本没启动：目标一个字节都没动。
        ToolDisposition::NotStarted(error) => Err(ExecError::from(error)),
    }
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    use diskedit_core::fs::{ContentKind, FsKind, Program, ProgramKind, Verb};

    use super::super::testing::{Probe, fail_run, ok_run};
    use super::*;
    use crate::app::execute::attempt::Exposure;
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
    fn temporary_mount_refuses_existing_mount_or_unreadable_mount_table() {
        // 纯分支：已挂载、查询失败均失败关闭，未挂载放行。
        assert!(ensure_target_not_mounted(Ok(None), Path::new("dev")).is_ok());
        assert!(matches!(
            ensure_target_not_mounted(Ok(Some(PathBuf::from("/mnt/leftover"))), Path::new("dev")),
            Err(ExecError::Occupied(_))
        ));
        assert!(
            ensure_target_not_mounted(
                Err(crate::platform::PlatformError::parse(
                    "mount table unreadable"
                )),
                Path::new("dev")
            )
            .is_err()
        );

        // 走真实临时挂载路径：目标已有遗留挂载时一次 mount/umount 都不下发。
        let platform = Probe {
            device_mount_point: Some(PathBuf::from("/mnt/leftover")),
            ..Probe::default()
        };
        let steps = catalog::profile(ContentKind::Filesystem(FsKind::Xfs))
            .support(Verb::Grow)
            .steps()
            .expect("XFS 支持扩容步骤");
        let mut attempt = ExecutionAttempt::for_test();
        let error = run_while_mounted(
            &platform,
            Path::new("dev"),
            steps,
            8 << 20,
            None,
            &mut attempt,
        )
        .expect_err("已有挂载不得叠挂第二次");
        assert!(matches!(error, ExecError::Occupied(_)), "{error:?}");
        assert_eq!(attempt.exposure(), Exposure::BeforeWrite);
        assert!(
            platform.calls().is_empty(),
            "不应对遗留挂载叠挂或卸载：{:?}",
            platform.calls()
        );
    }

    #[test]
    fn a_used_btrfs_shrink_is_refused_as_occupied() {
        let platform = Probe::default();
        *platform.occupancy.lock().unwrap() = Some(Occupancy::Used {
            evidence: "mounted at /mnt".to_owned(),
        });
        let mut attempt = ExecutionAttempt::for_test();
        let error = shrink(
            &platform,
            FsKind::Btrfs,
            Path::new("fixture-partition"),
            1 << 20,
            &mut attempt,
        )
        .expect_err("使用中的 btrfs 不能收缩");
        assert_eq!(
            attempt.exposure(),
            Exposure::BeforeWrite,
            "占用拒绝不得声称写过字节"
        );
        assert!(matches!(error, ExecError::Occupied(_)), "{error:?}");
        assert!(error.to_string().contains("unmount"), "{error}");
        assert_eq!(
            attempt.fail(error).failure(),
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
        let mut attempt = ExecutionAttempt::for_test();
        let error = shrink(
            &platform,
            FsKind::Btrfs,
            Path::new("fixture-partition"),
            1 << 20,
            &mut attempt,
        )
        .expect_err("占用未知的 btrfs 不能收缩");
        assert_eq!(
            attempt.exposure(),
            Exposure::BeforeWrite,
            "占用未知不得声称写过字节"
        );
        assert!(matches!(error, ExecError::UsageUnknown(_)), "{error:?}");
        assert_eq!(
            attempt.fail(error).failure(),
            Some(FailureKind::Refused),
            "占用未知必须按拒绝映射，与判定/预检一致"
        );
    }

    #[test]
    fn unmount_failure_leaves_the_mount_temp_dir_in_place() {
        let temp = PathBuf::from("target/fixtures/mount-fail");
        let fake = Probe::with_temp_dir(temp.clone(), vec![ok_run(), fail_run()]);
        let mut attempt = ExecutionAttempt::for_test();
        let error = run_while_mounted(&fake, Path::new("fixture-disk"), &[], 0, None, &mut attempt)
            .expect_err("卸载失败必须报错");
        assert!(
            fake.removed().is_empty(),
            "卸载失败时临时目录必须保留，不得删除"
        );
        let message = error.to_string();
        assert!(
            message.contains("the mount point was retained"),
            "卸载失败必须明确说明挂载点已保留：{message}"
        );
        assert!(
            message.contains(&temp.display().to_string()),
            "卸载失败必须附上保留目录的路径：{message}"
        );
        assert_eq!(
            attempt.fail(error).failure(),
            Some(FailureKind::Internal),
            "纯卸载失败的 WithContext 必须保持 Postcondition 主错误的分类"
        );
    }

    #[test]
    fn mount_started_failure_keeps_directory_and_reports_its_path() {
        let temp = PathBuf::from("target/fixtures/mount-start-nonzero");
        let fake = Probe::with_temp_dir(temp.clone(), vec![fail_run()]);
        let mut attempt = ExecutionAttempt::for_test();
        let error = run_while_mounted(&fake, Path::new("fixture-disk"), &[], 0, None, &mut attempt)
            .expect_err("mount 非零退出必须失败");
        assert!(
            fake.removed().is_empty(),
            "mount 已启动且失败时不得删除可能仍挂载的目录：{:?}",
            fake.removed()
        );
        let message = error.to_string();
        assert!(
            message.contains(&temp.display().to_string()),
            "mount 失败错误必须包含保留的挂载点路径：{message}"
        );
        assert_eq!(
            attempt.fail(error).failure(),
            Some(FailureKind::Internal),
            "mount Started 失败的分类必须保持 Postcondition 主错误类别"
        );
    }

    #[test]
    fn mount_indeterminate_keeps_directory_and_reports_its_path() {
        let temp = PathBuf::from("target/fixtures/mount-indeterminate");
        let fake = Probe::with_temp_dir(
            temp.clone(),
            vec![super::super::testing::tool_run(
                crate::platform::ToolOutcome::Indeterminate(
                    crate::platform::IndeterminateReason::TimedOut,
                ),
                "",
            )],
        );
        let mut attempt = ExecutionAttempt::for_test();
        let error = run_while_mounted(&fake, Path::new("fixture-disk"), &[], 0, None, &mut attempt)
            .expect_err("mount 结局不明必须失败");
        assert!(
            fake.removed().is_empty(),
            "mount 结局不明时不得删除可能仍挂载的目录：{:?}",
            fake.removed()
        );
        let message = error.to_string();
        assert!(
            message.contains(&temp.display().to_string()),
            "mount 结局不明错误必须包含保留的挂载点路径：{message}"
        );
        assert_eq!(
            attempt.fail(error).failure(),
            Some(FailureKind::Internal),
            "mount Indeterminate 的分类必须保持 Postcondition 主错误类别"
        );
    }

    #[test]
    fn mount_unstarted_removes_empty_directory_and_keeps_unstarted_error() {
        let temp = PathBuf::from("target/fixtures/mount-unstarted");
        let fake = Probe::with_temp_dir(temp.clone(), Vec::new());
        fake.tool_spawn_errors.lock().unwrap().push_back(
            crate::platform::PlatformError::not_supported("mount is unavailable"),
        );
        let mut attempt = ExecutionAttempt::for_test();
        let error = run_while_mounted(&fake, Path::new("fixture-disk"), &[], 0, None, &mut attempt)
            .expect_err("mount 未启动必须失败");
        assert_eq!(
            fake.removed(),
            vec![temp],
            "mount 可证明未启动时必须清理空挂载目录"
        );
        assert!(
            matches!(error, ExecError::Platform(_)),
            "mount 未启动必须保持原端口错误映射：{error:?}"
        );
        assert_eq!(attempt.exposure(), Exposure::BeforeWrite);
    }

    #[test]
    fn a_step_failure_keeps_the_primary_error_and_appends_unmount_failure() {
        let temp = PathBuf::from("target/fixtures/mount-and-step-fail");
        let fake = Probe::with_temp_dir(temp, vec![ok_run(), fail_run(), fail_run()]);
        let steps = [Step::caller(Program::from_kind(ProgramKind::Resize2fs))];
        let mut attempt = ExecutionAttempt::for_test();
        let error = run_while_mounted(
            &fake,
            Path::new("fixture-disk"),
            &steps,
            0,
            None,
            &mut attempt,
        )
        .expect_err("步骤与卸载都失败");
        let message = error.to_string();
        assert!(message.contains("device busy"), "保留步骤错误：{message}");
        assert!(message.contains("additionally unmount failed"), "{message}");
        assert!(message.contains("mount point was retained"), "{message}");
    }

    #[test]
    fn indeterminate_resize_tool_advances_attempt_to_write_uncertain() {
        let platform = Probe::with_replies(vec![super::super::testing::tool_run(
            crate::platform::ToolOutcome::Indeterminate(
                crate::platform::IndeterminateReason::TimedOut,
            ),
            "",
        )]);
        let mut attempt = ExecutionAttempt::for_test();
        let error = run_checked(
            &platform,
            Program::from_kind(ProgramKind::Resize2fs),
            &["/dev/fake".to_owned()],
            &mut attempt,
        )
        .expect_err("Indeterminate 工具结局按失败返回");
        assert!(matches!(error, ExecError::Postcondition(_)), "{error:?}");
        assert_eq!(
            attempt.exposure(),
            Exposure::WriteUncertain,
            "工具结局不确定时必须记写不确定暴露"
        );
    }

    #[test]
    fn failed_resize_tool_records_write_issued_not_uncertain() {
        let platform = Probe::with_replies(vec![fail_run()]);
        let mut attempt = ExecutionAttempt::for_test();
        run_checked(
            &platform,
            Program::from_kind(ProgramKind::Resize2fs),
            &["/dev/fake".to_owned()],
            &mut attempt,
        )
        .expect_err("非零退出工具按失败返回");
        assert_eq!(attempt.exposure(), Exposure::WriteIssued);
    }

    #[test]
    fn unmount_success_removes_the_mount_temp_dir() {
        let temp = PathBuf::from("target/fixtures/mount-ok");
        let fake = Probe::with_temp_dir(temp.clone(), vec![ok_run(), ok_run()]);
        let mut attempt = ExecutionAttempt::for_test();
        assert!(
            run_while_mounted(&fake, Path::new("fixture-disk"), &[], 0, None, &mut attempt,)
                .is_ok()
        );
        assert_eq!(fake.removed(), vec![temp]);
    }
}
