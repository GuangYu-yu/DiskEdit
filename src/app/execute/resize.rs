//! `resize` 的执行：把一次扩缩拆成相邻的写阶段 —— 搬迁、分区表、文件系统与 PV。
//!
//! 阶段顺序由本模块排定：离线扩容走「搬迁（含表提交）→ 文件系统 → PV」，没有搬迁
//! 时先写表；离线收缩先让 PV 与文件系统让出尾部，最后写表；在线路径见
//! [`run_online`] 与 [`run_pv_online`]。每个阶段各自准备自己的记录会话（分区表、
//! 文件系统与 PV 用 `RecordSession`，搬迁用 `RelocateSession`），并在自己成功时
//! 提交、删除该阶段的记录：阶段之间没有共享事务，前一阶段提交后盘上的改动已不可
//! 逆，后一阶段失败只能按"已写"报告。
//!
//! 表阶段中断留下的未收尾记录仍持有表写原像。收缩重跑时，先执行的 PV 或文件系统
//! 阶段会拒绝接管这条记录，需先 `undo` 或 `replay` 结清表阶段。

use std::path::Path;

use super::{ExecError, Outcome, failure};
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
/// 挂载与整盘身份在首个阶段的记录会话与续跑判定之后复核（扩容随表阶段的会话、
/// 收缩随在线文件系统步的会话），已接手续跑记录时复核失败按续跑口径归档。表提交
/// 后用 `BLKPG_RESIZE_PARTITION` 按分区同步内核视图（整盘重读在分区被占用时返回
/// `EBUSY`）；最后在用户已有的挂载上扩文件系统。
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
/// 并回读确认后才落完成帧，在线改动因此与离线改动一样带有可恢复的记录。
// accepted-residual: D-ONLINE
// 外部工具没有可回滚的原像：恢复时只能提示人工复核。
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
    let shrink = plan
        .steps()
        .iter()
        .any(|step| matches!(step.kind, StepKind::ShrinkFilesystemOnline { .. }));
    // 挂载/身份复核不在任何记录会话之前：盘上有续跑记录时，复核失败必须按续跑
    // 口径归档，不能报"未写"。收缩的首个会话在在线文件系统步里（`execute_online_step`
    // 内部在 prepare 之后复核挂载与身份），扩容的首个会话在表阶段里，复核以回调
    // 注入到它的会话与续跑判定之后。
    if shrink {
        // 收缩：先让文件系统让出尾部（写前重验闸在 `execute_online_step` 内、记录
        // 会话之后才过），再写表并同步内核视图。
        let step = online_step(plan)?;
        super::filesystem::execute_online_step(platform, plan, step)?;
        super::table::execute_plan(platform, &disk, plan, false, None)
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
    // 表阶段：提交记录，但不重读整盘（在线路径随后按分区增量同步）；挂载点仍指向
    // 同一分区、整盘身份未变的复核排在会话之后。
    super::table::execute_plan(
        platform,
        &disk,
        plan,
        false,
        Some(&|| super::filesystem::verify_online(platform, plan)),
    )?;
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
    if let Some(note) = super::table::execute_plan(platform, &disk, plan, false, None)? {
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
                | StepKind::SetProperty { .. }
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
    let relocated = plan.steps().iter().any(|step| {
        matches!(
            step.kind,
            StepKind::MovePartition { .. } | StepKind::CopyPartition { .. }
        )
    });
    // 搬迁只在扩容里成立：它先搬数据再提交表，而收缩必须先把文件系统缩到新边界。
    // 两种动作同现的计划自相矛盾，拒绝而不是按任一种顺序执行。
    if relocated && shrink {
        return Err((
            ExecError::InvalidPlan(
                "the plan both relocates data and shrinks the filesystem; relocation is only \
                 valid together with a grow"
                    .to_owned(),
            ),
            false,
        ));
    }
    // swap 重建依赖旧首部身份；读取失败必须发生在任何搬迁或表提交之前。
    if has_fs {
        super::filesystem::preflight_swap(platform, target, plan)
            .map_err(|error| (error, false))?;
    }
    let mut touched = false;
    let relocation_sync = if relocated {
        Some(stage(
            super::relocate::run_plan(platform, target, plan),
            &mut touched,
        )?)
    } else {
        None
    };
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
            super::table::execute_plan(platform, target, plan, true, None),
            &mut touched,
        )
    } else {
        // 扩容：先提交分区表，再扩 PV / 文件系统。
        let unsynced = match relocation_sync {
            Some(note) => note,
            None => stage(
                super::table::execute_plan(platform, target, plan, true, None),
                &mut touched,
            )?,
        };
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
