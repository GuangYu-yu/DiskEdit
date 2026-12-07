//! `resize` 的执行：把一次扩缩拆成两个相邻事务 —— 文件系统阶段与分区表阶段。
//!
//! 扩容先写表、后扩文件系统；收缩先缩文件系统、后写表。每个阶段各自
//! 走既有的写事务：表阶段登记原像、可回滚；文件系统阶段落一条不可回滚意图。
//! 两阶段之间中断时，盘面仍是自洽的（文件系统不大于分区），重跑即可完成剩余阶段。

use std::path::Path;

use super::{ExecError, FailureKind, Outcome};
use crate::app::decide::{ConfirmedPlan, StepKind};
use crate::platform::Platform;

/// 执行一份含文件系统步骤与表写步骤的 `resize` 计划。
pub fn run(platform: &dyn Platform, target: &Path, plan: &ConfirmedPlan) -> Outcome {
    match execute(platform, target, plan) {
        Ok(Some(why)) => Outcome::committed_unsynced(why),
        Ok(None) => Outcome::completed(),
        Err((error, touched)) => failure(error, touched),
    }
}

/// 执行一份已挂载分区的在线 `resize` 计划：写表 → 内核视图 → 扩文件系统。
///
/// 写表之前复核挂载与整盘身份；表提交后用 `BLKPG_RESIZE_PARTITION` 按分区同步内核
/// 视图（整盘重读在分区被占用时返回 `EBUSY`）；最后在用户已有的挂载上扩文件系统。
pub fn run_online(platform: &dyn Platform, plan: &ConfirmedPlan) -> Outcome {
    match execute_online(platform, plan) {
        Ok(None) => Outcome::completed(),
        Ok(Some(why)) => Outcome::committed_unsynced(why),
        Err((error, touched)) => failure(error, touched),
    }
}

/// 在线扩缩：写表 → 内核视图 → 扩文件系统，或收缩时先让文件系统让出尾部。
///
/// 在线文件系统步骤同样经记录会话登记：外部工具启动前落不可逆意图帧，工具返回
/// 并回读确认后才落完成帧，因此在线改动和离线改动一样带有可恢复的记录。
// accepted-residual: D-ONLINE
// 外部工具没有可回滚的原像：记录只承载意图与完成状态，恢复时只能提示人工复核。
fn execute_online(
    platform: &dyn Platform,
    plan: &ConfirmedPlan,
) -> Result<Option<String>, (ExecError, bool)> {
    let refresh = plan
        .steps()
        .iter()
        .find(|step| matches!(step.kind, StepKind::RefreshKernelView { .. }))
        .ok_or_else(|| {
            (
                ExecError::InvalidPlan("the online plan has no kernel view step".to_owned()),
                false,
            )
        })?;
    let StepKind::RefreshKernelView {
        disk,
        partition,
        start_bytes,
        bytes,
    } = &refresh.kind
    else {
        unreachable!("按 RefreshKernelView 选出");
    };
    let (disk, partition, start_bytes, bytes) = (disk.clone(), *partition, *start_bytes, *bytes);
    let probe = platform
        .open_target_read_only(&disk)
        .map_err(|error| (ExecError::from(error), false))?;
    // 收缩路径会先动文件系统字节；首个写步骤之前先过同一道写前重验闸。
    let _pass = super::preflight::gate(platform, &disk, plan, probe.as_ref(), sector_size_of(plan))
        .map_err(|error| (error, false))?;
    let shrink = plan
        .steps()
        .iter()
        .any(|step| matches!(step.kind, StepKind::ShrinkFilesystemOnline { .. }));
    // 写表之前复核：挂载点仍指向同一分区，整盘身份未变。
    super::filesystem::verify_online(platform, plan).map_err(|error| (error, false))?;
    if shrink {
        // 收缩：先让文件系统让出尾部，再写表并同步内核视图。
        let step = online_step(plan)?;
        super::filesystem::execute_online_step(platform, plan, step)?;
        super::table::execute_plan(platform, &disk, plan, false)
            .map_err(|(error, _)| (error, true))?;
        if let Err(error) =
            platform.resize_partition_live(&disk, partition, start_bytes, bytes, plan.identity())
        {
            return Ok(Some(format!(
                "partition table written but kernel sync failed: {error}"
            )));
        }
        return Ok(None);
    }
    // 表阶段：提交记录，但不重读整盘（在线路径随后按分区增量同步）。
    super::table::execute_plan(platform, &disk, plan, false)?;
    if let Err(error) =
        platform.resize_partition_live(&disk, partition, start_bytes, bytes, plan.identity())
    {
        return Ok(Some(format!(
            "partition table written but kernel sync failed: {error}"
        )));
    }
    let step = online_step(plan)?;
    match super::filesystem::execute_online_step(platform, plan, step) {
        Ok(()) => Ok(None),
        // 表已提交；文件系统步的任何失败都只能按"已写、待恢复"报告。
        Err((error, _started)) => Err((error, true)),
    }
}

/// 执行一份"在线 PV 几何"计划：写表 → 按分区同步内核视图 → 让 PV 吸收新空间。
///
/// PV 分区被 device-mapper 持有，整盘重读会 `EBUSY`，所以表提交后按分区同步内核视图；
/// 内核视图未同步时不动 PV，避免"PV 比内核分区还大"的中间态。PV 链在表与内核视图
/// 都就位后才跑，任一失败都按持久状态归档。
pub fn run_pv_online(platform: &dyn Platform, plan: &ConfirmedPlan) -> Outcome {
    match execute_pv_online(platform, plan) {
        Ok(None) => Outcome::completed(),
        Ok(Some(why)) => Outcome::committed_unsynced(why),
        Err((error, touched)) => failure(error, touched),
    }
}

fn execute_pv_online(
    platform: &dyn Platform,
    plan: &ConfirmedPlan,
) -> Result<Option<String>, (ExecError, bool)> {
    let refresh = plan
        .steps()
        .iter()
        .find(|step| matches!(step.kind, StepKind::RefreshKernelView { .. }))
        .ok_or_else(|| {
            (
                ExecError::InvalidPlan("the online PV plan has no kernel view step".to_owned()),
                false,
            )
        })?;
    let StepKind::RefreshKernelView {
        disk,
        partition,
        start_bytes,
        bytes,
    } = &refresh.kind
    else {
        unreachable!("按 RefreshKernelView 选出");
    };
    let (disk, partition, start_bytes, bytes) = (disk.clone(), *partition, *start_bytes, *bytes);
    // 表阶段：提交记录，但不整盘重读（PV 被占用，整盘 `BLKRRPART` 只会 `EBUSY`）。
    if let Some(note) = super::table::execute_plan(platform, &disk, plan, false)? {
        return Ok(Some(note));
    }
    if let Err(error) =
        platform.resize_partition_live(&disk, partition, start_bytes, bytes, plan.identity())
    {
        return Ok(Some(format!(
            "partition table written but kernel sync failed: {error}"
        )));
    }
    // 表与内核视图都就位后再扩 PV；失败即"表与视图已达成、PV 未跟上"。
    super::lvm::execute_plan(platform, &disk, plan)?;
    Ok(None)
}

/// 计划换算表区摘要所用的逻辑块大小；没有写表步骤时交给句柄解析。
fn sector_size_of(plan: &ConfirmedPlan) -> Option<u64> {
    plan.steps().iter().find_map(|step| match &step.kind {
        StepKind::WriteTable { segment_size, .. } => Some(*segment_size),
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
}

/// 计划里的在线文件系统步骤；必须恰好一个。
fn online_step(plan: &ConfirmedPlan) -> Result<&crate::app::decide::Step, (ExecError, bool)> {
    let mut found = plan.steps().iter().filter(|step| {
        matches!(
            step.kind,
            StepKind::GrowFilesystemOnline { .. } | StepKind::ShrinkFilesystemOnline { .. }
        )
    });
    let step = found.next().ok_or_else(|| {
        (
            ExecError::InvalidPlan("the online plan has no filesystem step".to_owned()),
            true,
        )
    })?;
    if found.next().is_some() {
        return Err((
            ExecError::InvalidPlan(
                "the online plan holds more than one filesystem step".to_owned(),
            ),
            true,
        ));
    }
    Ok(step)
}

fn execute(
    platform: &dyn Platform,
    target: &Path,
    plan: &ConfirmedPlan,
) -> Result<Option<String>, (ExecError, bool)> {
    let has_fs = plan.steps().iter().any(|step| {
        matches!(
            step.kind,
            StepKind::MakeFilesystem { .. }
                | StepKind::GrowFilesystem { .. }
                | StepKind::ShrinkFilesystem { .. }
                | StepKind::RebuildSwap { .. }
        )
    });
    let has_lvm = plan.steps().iter().any(|step| {
        matches!(
            step.kind,
            StepKind::LvmPvShrink { .. } | StepKind::LvmGrowChain { .. }
        )
    });
    let shrink = plan.steps().iter().any(|step| {
        matches!(
            step.kind,
            StepKind::ShrinkFilesystem { .. } | StepKind::LvmPvShrink { .. }
        )
    });
    // 收缩路径的 LVM/PV 步骤先于表写；在第一个写目标字节的阶段之前过闸。
    let probe = platform
        .open_target_read_only(target)
        .map_err(|error| (ExecError::from(error), false))?;
    let _pass =
        super::preflight::gate(platform, target, plan, probe.as_ref(), sector_size_of(plan))
            .map_err(|error| (error, false))?;
    let mut touched = false;
    if shrink {
        // 收缩：PV / 文件系统先缩，成功后才改表。前一段成功即已在盘上留下不可逆
        // 改动，后一段的失败必须按"已写"报告，不能把手势退回"未写"。
        if has_lvm {
            stage(
                super::lvm::execute_plan(platform, target, plan),
                &mut touched,
            )?;
        }
        if has_fs {
            stage(
                super::filesystem::execute_plan(platform, target, plan),
                &mut touched,
            )?;
        }
        stage(
            super::table::execute_plan(platform, target, plan, true),
            &mut touched,
        )
    } else {
        // swap 重建的身份取自旧首部：读不出来时在写表之前停下，不留下"表已扩、
        // 重建身份丢了"的待恢复状态。
        if has_fs {
            super::filesystem::preflight_swap(platform, target, plan)
                .map_err(|error| (error, false))?;
        }
        // 扩容：先提交分区表，再扩 PV / 文件系统。
        let unsynced = stage(
            super::table::execute_plan(platform, target, plan, true),
            &mut touched,
        )?;
        if has_fs {
            stage(
                super::filesystem::execute_plan(platform, target, plan),
                &mut touched,
            )?;
        }
        if has_lvm {
            stage(
                super::lvm::execute_plan(platform, target, plan),
                &mut touched,
            )?;
        }
        Ok(unsynced)
    }
}

/// 串联一个写阶段：成功后把"已写"记为真，失败时把本阶段的"已写"与前序阶段合并。
///
/// 阶段返回值里的布尔只描述该阶段自己写过没有；串联处必须累计，否则后一阶段在
/// 写任何字节之前失败时，前一阶段已落盘的不可逆改动会被报成"未写"。
fn stage<T>(
    result: Result<T, (ExecError, bool)>,
    touched: &mut bool,
) -> Result<T, (ExecError, bool)> {
    match result {
        Ok(value) => {
            *touched = true;
            Ok(value)
        }
        Err((error, wrote)) => Err((error, *touched || wrote)),
    }
}

/// 把执行错误归档为可报告的终态。
fn failure(error: ExecError, touched: bool) -> Outcome {
    if touched {
        return Outcome::needs_recovery(error.to_string());
    }
    let kind = match &error {
        ExecError::Unsupported(_) => FailureKind::Unsupported,
        ExecError::Record(_)
        | ExecError::IdentityChanged(_)
        | ExecError::InvalidPlan(_)
        | ExecError::Occupied(_)
        | ExecError::UsageUnknown(_) => FailureKind::Refused,
        ExecError::Platform(_) | ExecError::Io(_) => FailureKind::FailedBeforeWrite,
        ExecError::Postcondition(_) | ExecError::Injected(_) => FailureKind::Internal,
    };
    Outcome::unwritten(kind, error.to_string())
}
