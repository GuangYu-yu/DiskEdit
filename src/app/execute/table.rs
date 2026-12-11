//! 整表写入的唯一执行器：核对表区未变、登记原像、经写通道落表、回读并提交记录。
//!
//! 所有落成 `WriteTable` 步骤的命令（建表与表改动）走同一条路径：判定层给出
//! 写段，这里只负责把段安全地落到独占句柄上。身份在持锁后重新核对，表区摘要与
//! 计划里的一致才允许写。任何中途失败都按"是否已写目标字节"归档为未写或待恢复。

use std::path::Path;

use super::digest::{Digest, digest, read_region};
use super::transaction::RecordSession;
use super::{ExecError, Outcome, WriteChannel, failure};
use crate::app::decide::plan::step::TableSegment;
use crate::app::decide::{ConfirmedPlan, Step, StepKind};
use crate::platform::Platform;

/// 读原像与摘要时分段大小。
const CHUNK: usize = 1 << 20;

/// 执行一份已确认的整表写入计划。
pub fn run(platform: &dyn Platform, target: &Path, plan: &ConfirmedPlan) -> Outcome {
    match execute_plan(platform, target, plan, true, None) {
        Ok(Some(why)) => Outcome::committed_unsynced(why),
        Ok(None) => Outcome::completed(),
        Err((error, wrote)) => failure(error, wrote),
    }
}

/// 表写事务主体；`resize` 也以它为表阶段，成功时返回内核视图未同步的原因（若有）。
///
/// `refresh` 为假时不在表提交后重读整盘：已挂载分区的在线路径随后用
/// `BLKPG_RESIZE_PARTITION` 按分区增量同步，整盘重读只会得到 `EBUSY`。
/// `online_check` 供在线复合路径注入挂载/整盘身份复核：它在记录会话与续跑判定
/// 之后、写前重验闸之前执行，失败与闸同走一个出口，已接手记录时按续跑归档。
pub(super) fn execute_plan(
    platform: &dyn Platform,
    target: &Path,
    plan: &ConfirmedPlan,
    refresh: bool,
    online_check: Option<&dyn Fn() -> Result<(), ExecError>>,
) -> Result<Option<String>, (ExecError, bool)> {
    let (step_index, step) = plan
        .steps()
        .iter()
        .enumerate()
        .find(|(_, step)| matches!(step.kind, StepKind::WriteTable { .. }))
        .ok_or_else(|| {
            (
                ExecError::InvalidPlan("the plan has no table write step".to_owned()),
                false,
            )
        })?;
    let (segment_size, intent, segments) = table_parts(step)?;
    match super::filesystem::ensure_block_capability(platform, target) {
        Ok(()) => {}
        Err(error @ ExecError::Unsupported(_)) if refresh => {
            return execute_via_carrier(
                platform,
                target,
                plan,
                segment_size,
                intent,
                segments,
                error,
            );
        }
        Err(error) => return Err((error, false)),
    }
    let mut handle = platform
        .open_target(target)
        .map_err(|error| (ExecError::from(error), false))?;
    if handle.len() < segment_size {
        return Err((
            ExecError::Io("the target is smaller than one sector".to_owned()),
            false,
        ));
    }
    let mut session = RecordSession::prepare(platform, plan.identity(), handle.len())
        .map_err(|error| (error, false))?;
    // 续跑读到的记录来自上一次可能已经动过目标的执行。`resumed()` 只在这里取值：
    // 本会话随后会写下自己的意图帧与原像，而这只说明本次要写什么。
    let continued = session.resumed();
    // `prepare` 之后、目标字节写下之前的失败出口只有这一个：本次没写目标字节，
    // 但盘上的续跑记录说明上一次运行可能已经动过它，这时不能再报"目标未改"。
    let fail = |error: ExecError| (error, continued);
    // 在线复合路径注入的挂载/身份复核：排在会话与续跑判定之后，盘上有续跑记录时
    // 复核失败按续跑归档，不得报"目标未改"；离线表计划没有这一步。
    if let Some(check) = online_check {
        check().map_err(fail)?;
    }
    // 持锁后的唯一重验：身份取自句柄，摘要与占用取自已打开的目标。
    let pass = super::preflight::gate(platform, target, plan, handle.as_ref(), Some(segment_size))
        .map_err(fail)?;

    let mut registered = Vec::with_capacity(segments.len());
    for segment in segments {
        let bytes = read_region(handle.as_mut(), segment.region, CHUNK).map_err(fail)?;
        registered.push((segment.region, bytes, segment.bytes.clone()));
    }
    session
        .register_tagged(plan.request_digest(), intent, &registered)
        .map_err(fail)?;

    let step_number = u64::try_from(step_index).expect("步骤号可表示");
    let token = session.token(step_number, &step.regions).map_err(fail)?;
    let mut channel = WriteChannel::new(
        handle.as_mut(),
        &pass,
        session.id(),
        session.bound_identity(),
        token,
        step_number,
        &step.regions,
    )
    .map_err(fail)?;
    // 写阶段：续跑记录说明目标上可能已有上一次运行写下的半张表，`wrote` 的初值
    // 因此取 `continued`，此后本会话每写成一笔再置真。
    let mut wrote = continued;
    for segment in segments {
        channel
            .write(segment.region, &segment.bytes)
            .map_err(|error| {
                let uncertain = error.may_have_written();
                (error, wrote || uncertain)
            })?;
        wrote = true;
    }
    channel.barrier().map_err(|error| (error, wrote))?;
    super::postcondition::verify(&channel).map_err(|error| (error, wrote))?;
    drop(channel);

    session.commit().into_exec(wrote)?;
    // 记录已提交；内核视图同步失败属于"持久状态已达成但视图未同步"。
    if !refresh {
        return Ok(None);
    }
    match handle.refresh_partitions() {
        Ok(()) => Ok(None),
        Err(error) => Ok(Some(format!(
            "the table is committed but the kernel view did not refresh: {error}"
        ))),
    }
}

/// 宿主缺块层能力时经虚拟机载体落表：字节由来宾写，锁/摘要/原像/记录留在宿主。
fn execute_via_carrier(
    platform: &dyn Platform,
    target: &Path,
    plan: &ConfirmedPlan,
    segment_size: u64,
    intent: &[u8],
    segments: &[TableSegment],
    unsupported: ExecError,
) -> Result<Option<String>, (ExecError, bool)> {
    let carrier = match platform.carrier() {
        Ok(Some(carrier)) => carrier,
        Ok(None) => return Err((unsupported, false)),
        Err(error) => return Err((ExecError::from(error), false)),
    };
    let mut handle = platform
        .open_target(target)
        .map_err(|error| (ExecError::from(error), false))?;
    if handle.len() < segment_size {
        return Err((
            ExecError::Io("the target is smaller than one sector".to_owned()),
            false,
        ));
    }
    let mut session = RecordSession::prepare(platform, plan.identity(), handle.len())
        .map_err(|error| (error, false))?;
    // 与离线路径同一口径：续跑记录说明上一次运行可能已经动过目标字节。
    let continued = session.resumed();
    let fail = |error: ExecError| (error, continued);
    // 载体写的是同一块盘的字节：交出去之前同样过写前重验闸。
    let _pass = super::preflight::gate(platform, target, plan, handle.as_ref(), Some(segment_size))
        .map_err(fail)?;
    let mut registered = Vec::with_capacity(segments.len());
    for segment in segments {
        let bytes = read_region(handle.as_mut(), segment.region, CHUNK).map_err(fail)?;
        registered.push((segment.region, bytes, segment.bytes.clone()));
    }
    session
        .register_tagged(plan.request_digest(), intent, &registered)
        .map_err(fail)?;

    let writes: Vec<crate::platform::CarrierWrite> = segments
        .iter()
        .map(|segment| crate::platform::CarrierWrite {
            offset: segment.region.start(),
            bytes: segment.bytes.clone(),
        })
        .collect();
    let request = crate::platform::DiskWriteRequest {
        disk: target.to_path_buf(),
        sector_size: segment_size,
        writes,
    };
    if let Err(error) = carrier.write_disk(&request) {
        return Err((ExecError::from(error), true));
    }
    // 来宾报成功不等于字节落到宿主目标：按已写分段逐区间回读，失败按已写待恢复。
    let expected: Vec<(diskedit_core::region::Region, Digest)> = segments
        .iter()
        .map(|segment| (segment.region, digest(&segment.bytes)))
        .collect();
    super::write::verify_digests(handle.as_ref(), &expected).map_err(|error| (error, true))?;
    session.commit().into_exec(true)?;
    match handle.refresh_partitions() {
        Ok(()) => Ok(Some(
            "the table is committed through the VM carrier; the host kernel view was refreshed"
                .to_owned(),
        )),
        Err(error) => Ok(Some(format!(
            "the table is committed through the VM carrier but the host kernel view did not refresh: {error}"
        ))),
    }
}

/// 表写步骤的三元组：扇区大小、意图标签与分段；写前摘要由统一闸自行取用。
type TableWrite<'a> = (u64, &'static [u8], &'a [TableSegment]);

fn table_parts(step: &Step) -> Result<TableWrite<'_>, (ExecError, bool)> {
    match &step.kind {
        StepKind::WriteTable {
            intent,
            segment_size,
            segments,
            ..
        } => Ok((*segment_size, intent.record_tag(), segments)),
        StepKind::Inspect
        | StepKind::Check { .. }
        | StepKind::ListRecords
        | StepKind::VerifyRecord { .. }
        | StepKind::ScanRecords
        | StepKind::SetProperty { .. }
        | StepKind::MakeFilesystem { .. }
        | StepKind::GrowFilesystem { .. }
        | StepKind::ShrinkFilesystem { .. }
        | StepKind::GrowFilesystemOnline { .. }
        | StepKind::ShrinkFilesystemOnline { .. }
        | StepKind::RebuildSwap { .. }
        | StepKind::CopyPartition { .. }
        | StepKind::LvmPvShrink { .. }
        | StepKind::LvmGrowChain { .. }
        | StepKind::MovePartition { .. }
        | StepKind::RefreshKernelView { .. }
        | StepKind::RecoverRecords { .. } => Err((
            ExecError::InvalidPlan("the step is not a table write".to_owned()),
            false,
        )),
    }
}
