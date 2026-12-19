//! 整表写入的唯一执行器：核对表区未变、登记原像、经写通道落表、回读并提交记录。
//!
//! 所有落成 `WriteTable` 步骤的命令（建表与表改动）走同一条路径：判定层给出
//! 写段，这里只负责把段安全地落到独占句柄上。身份在持锁后重新核对，表区摘要与
//! 计划里的一致才允许写。任何中途失败都按"是否已写目标字节"归档为未写或待恢复。

use std::path::Path;

use diskedit_core::write::WriteRequest;

use diskedit_core::table::create;
use diskedit_core::table::create::signature_sites;

use super::digest::{Digest, digest, read_region};
use super::transaction::RecordSession;
use super::{ExecError, Outcome, WriteChannel, failure};
use crate::app::decide::plan::step::TableSegment;
use crate::app::decide::{ConfirmedPlan, Step, StepKind, TableWriteIntent};
use crate::app::observe::TableFormat;
use crate::platform::{Platform, TargetHandle};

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
    online_check: Option<&OnlineCheck<'_>>,
) -> Result<Option<String>, (ExecError, bool)> {
    let step_index = super::single_step_index(plan, "table write", |kind| {
        matches!(kind, StepKind::WriteTable { .. })
    })?;
    let step = &plan.steps()[step_index];
    let table_write = table_parts(step)?;
    let format = table_write.format;
    let segment_size = table_write.segment_size;
    let intent = table_write.intent;
    let segments = table_write.segments;
    let pending_stage = pending_content_intent(plan, platform, step_index)?;
    match super::filesystem::ensure_block_capability(platform, target) {
        Ok(()) => {}
        Err(error @ ExecError::Unsupported(_)) if refresh => {
            return execute_via_carrier(platform, target, plan, table_write, error, pending_stage);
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
    let mut session = RecordSession::prepare_for_plan(platform, target, plan, handle.len())
        .map_err(|error| (error, false))?;
    // 续跑读到的记录来自上一次可能已经动过目标的执行。`resumed()` 只在这里取值：
    // 本会话随后会写下自己的意图帧与原像，而这只说明本次要写什么。
    let continued = session.resumed();
    // 登记前只有续跑记录能说明目标可能已动；`register_tagged` 返回后，即使本次
    // 一个目标字节都没写，盘上也可能已经留下未终结记录，必须按待恢复归档。
    let record_left = std::cell::Cell::new(continued);
    let fail = |error: ExecError| (error, record_left.get());
    // 在线复合路径注入的挂载/身份复核：排在会话与续跑判定之后，盘上有续跑记录时
    // 复核失败按续跑归档，不得报"目标未改"；离线表计划没有这一步。
    if let Some(check) = online_check {
        check(handle.as_ref()).map_err(fail)?;
    }
    let resumed_preimage = session.has_resumed_table_preimage();
    let mut gate = super::preflight::table_before_preimage_gate(
        platform,
        target,
        plan,
        handle.as_ref(),
        Some(segment_size),
        super::preflight::TablePreimageCheck {
            resumed_preimage,
            preimages: session.resumed_preimages(),
            baseline: None,
            data_regions: &[],
        },
    )
    .map_err(fail)?;
    let verified = gate.take_table_preimage();
    let mut registered = Vec::with_capacity(segments.len());
    for segment in segments {
        let bytes = match &verified {
            Some(snapshot) => snapshot.segment(segment.region).map(|bytes| bytes.to_vec()),
            None => read_region(handle.as_mut(), segment.region, CHUNK),
        }
        .map_err(fail)?;
        registered.push((segment.region, bytes, segment.bytes.clone()));
    }
    let registration = session.register_tagged(plan.request_digest(), intent, &registered);
    // Ok 自然已留记录；Err 也可能发生在记录已部分/全部落盘之后，无法据此证明
    // 盘上没有残留，因此两种返回都置真。这里不表示目标表字节已写。
    record_left.set(true);
    registration.map_err(fail)?;
    session
        .verify_resumed_table(handle.as_ref(), &registered)
        .map_err(fail)?;

    let step_number = u64::try_from(step_index).expect("步骤号可表示");
    let token = session.token(step_number, &step.regions).map_err(fail)?;
    // 原像与意图帧已经落盘；真正写第一笔表字节之前再核身份、占用与表快照，
    // 把登记窗口内的外部改动挡在写盘之前。
    let pass = super::preflight::table_before_write_gate(
        platform,
        target,
        plan,
        handle.as_ref(),
        Some(super::preflight::TablePreimageCheck {
            resumed_preimage,
            preimages: session.resumed_preimages(),
            baseline: None,
            data_regions: &[],
        }),
    )
    .map_err(fail)?;
    if resumed_preimage {
        session
            .verify_resumed_table(handle.as_ref(), &registered)
            .map_err(fail)?;
    }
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
    // 写阶段：`wrote` 只累计目标写及其不确定性；`record_left` 另行保证登记后的
    // 记录残留也进入 NeedsRecovery，二者不能互相替代。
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
    let durable = channel.finish().map_err(|error| (error, wrote))?;
    drop(channel);
    if intent == TableWriteIntent::Create.record_tag() {
        verify_create_postcondition(handle.as_ref(), format, segment_size)
            .map_err(|error| (error, wrote || record_left.get()))?;
    }

    if let Some(content_intent) = pending_stage {
        session
            .commit_stage_handoff(&content_intent)
            .map_err(|error| (error, true))?;
    } else {
        session
            .commit(&durable)
            .into_exec(wrote || record_left.get())?;
    }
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
    table_write: TableWrite<'_>,
    unsupported: ExecError,
    pending_stage: Option<Vec<u8>>,
) -> Result<Option<String>, (ExecError, bool)> {
    let TableWrite {
        format,
        segment_size,
        intent,
        segments,
    } = table_write;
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
    let mut session = RecordSession::prepare_for_plan(platform, target, plan, handle.len())
        .map_err(|error| (error, false))?;
    // 与离线路径同一口径：登记返回后还要把本次可能留下的未终结记录计入。
    let continued = session.resumed();
    let record_left = std::cell::Cell::new(continued);
    let fail = |error: ExecError| (error, record_left.get());
    let resumed_preimage = session.has_resumed_table_preimage();
    let mut gate = super::preflight::table_before_preimage_gate(
        platform,
        target,
        plan,
        handle.as_ref(),
        Some(segment_size),
        super::preflight::TablePreimageCheck {
            resumed_preimage,
            preimages: session.resumed_preimages(),
            baseline: None,
            data_regions: &[],
        },
    )
    .map_err(fail)?;
    let verified = gate.take_table_preimage();
    let mut registered = Vec::with_capacity(segments.len());
    for segment in segments {
        let bytes = match &verified {
            Some(snapshot) => snapshot.segment(segment.region).map(|bytes| bytes.to_vec()),
            None => read_region(handle.as_mut(), segment.region, CHUNK),
        }
        .map_err(fail)?;
        registered.push((segment.region, bytes, segment.bytes.clone()));
    }
    let registration = session.register_tagged(plan.request_digest(), intent, &registered);
    record_left.set(true);
    registration.map_err(fail)?;
    session
        .verify_resumed_table(handle.as_ref(), &registered)
        .map_err(fail)?;
    // 载体写的是同一块盘的字节：交出前再核身份、占用与表快照。
    let _pass = super::preflight::table_before_write_gate(
        platform,
        target,
        plan,
        handle.as_ref(),
        Some(super::preflight::TablePreimageCheck {
            resumed_preimage,
            preimages: session.resumed_preimages(),
            baseline: None,
            data_regions: &[],
        }),
    )
    .map_err(fail)?;
    if resumed_preimage {
        session
            .verify_resumed_table(handle.as_ref(), &registered)
            .map_err(fail)?;
    }

    let writes: Vec<WriteRequest> = segments
        .iter()
        .map(|segment| WriteRequest::from_region_bytes(segment.region, segment.bytes.clone()))
        .collect::<Result<_, _>>()
        .map_err(|error| fail(ExecError::InvalidPlan(error.to_string())))?;
    let request = crate::platform::DiskWriteRequest::new(
        target.to_path_buf(),
        segment_size,
        writes,
        handle.len(),
        plan.identity(),
    )
    .map_err(|error| fail(ExecError::InvalidPlan(error.to_string())))?;
    if let Err(error) = carrier.write_disk(&request) {
        return Err((ExecError::from(error), true));
    }
    let durable = super::write::barrier_target(handle.as_mut()).map_err(|error| (error, true))?;
    // 来宾报成功不等于字节落到宿主目标：按已写分段逐区间回读，失败按已写待恢复。
    let expected: Vec<(diskedit_core::region::Region, Digest)> = segments
        .iter()
        .map(|segment| (segment.region, digest(&segment.bytes)))
        .collect();
    super::write::verify_digests(handle.as_ref(), &expected).map_err(|error| (error, true))?;
    if intent == TableWriteIntent::Create.record_tag() {
        verify_create_postcondition(handle.as_ref(), format, segment_size)
            .map_err(|error| (error, true))?;
    }
    if let Some(content_intent) = pending_stage {
        session
            .commit_stage_handoff(&content_intent)
            .map_err(|error| (error, true))?;
    } else {
        session.commit(&durable).into_exec(true)?;
    }
    match handle.refresh_partitions() {
        // `Some` 在 resize 复合阶段表示“内核未同步，不得继续内容工具”；
        // 成功的载体写表不能返回提示性 Some 而被误当成这个停止信号。
        Ok(()) => Ok(None),
        Err(error) => Ok(Some(format!(
            "the table is committed through the VM carrier but the host kernel view did not refresh: {error}"
        ))),
    }
}

/// 建表写后的重新观察：新表头必须可识别，且全部允许扇区布局上的其它旧 GPT
/// 头签名必须已经消失。失败时关闭事务前返回后置条件错误并保留记录。
fn verify_create_postcondition(
    handle: &dyn TargetHandle,
    format: TableFormat,
    segment_size: u64,
) -> Result<(), ExecError> {
    let total = handle.len();
    let allowed_headers: Vec<u64> = match format {
        TableFormat::Gpt => {
            let layout = create::gpt_layout(total, segment_size).map_err(|error| {
                ExecError::Postcondition(format!(
                    "created GPT table cannot be re-observed: {error}"
                ))
            })?;
            vec![
                layout.primary_header().start(),
                layout.backup_header().start(),
            ]
        }
        TableFormat::Mbr => Vec::new(),
    };
    for offset in signature_sites(total, segment_size) {
        let mut signature = [0u8; 8];
        read_exact_at(handle, offset, &mut signature)?;
        if signature == *b"EFI PART" && !allowed_headers.contains(&offset) {
            return Err(ExecError::Postcondition(format!(
                "created table postcondition failed: an old GPT header remains at byte offset {offset}"
            )));
        }
    }
    match format {
        TableFormat::Gpt => {
            for offset in &allowed_headers {
                let mut signature = [0u8; 8];
                read_exact_at(handle, *offset, &mut signature)?;
                if signature != *b"EFI PART" {
                    return Err(ExecError::Postcondition(format!(
                        "created GPT table postcondition failed: no GPT header at byte offset {offset}"
                    )));
                }
            }
        }
        TableFormat::Mbr => {
            let mut sector = [0u8; 512];
            read_exact_at(handle, 0, &mut sector)?;
            if sector[510..512] != [0x55, 0xAA] {
                return Err(ExecError::Postcondition(
                    "created MBR table postcondition failed: boot signature is missing".to_owned(),
                ));
            }
        }
    }
    Ok(())
}

fn read_exact_at(
    handle: &dyn TargetHandle,
    offset: u64,
    buffer: &mut [u8],
) -> Result<(), ExecError> {
    let mut filled = 0usize;
    while filled < buffer.len() {
        let at = offset
            .checked_add(filled as u64)
            .ok_or_else(|| ExecError::Io("postcondition read offset overflows".to_owned()))?;
        let read = handle
            .read_at(at, &mut buffer[filled..])
            .map_err(ExecError::from)?;
        if read == 0 {
            return Err(ExecError::Io(format!(
                "postcondition read at byte {at} ended early"
            )));
        }
        filled += read;
    }
    Ok(())
}

/// 表提交后仍有待完成的内容阶段时，算出该阶段要写入记录的不可逆意图。
///
/// 表阶段提交后记录不删除，而是转成带原请求绑定的阶段交接记录，直到内容阶段
/// 完成并核验；没有表后内容步骤（纯表、搬迁、收缩）时返回 `None`，按原路径提交清理。
pub(super) fn pending_content_intent(
    plan: &ConfirmedPlan,
    platform: &dyn Platform,
    table_index: usize,
) -> Result<Option<Vec<u8>>, (ExecError, bool)> {
    for (index, step) in plan.steps().iter().enumerate().skip(table_index + 1) {
        let invalid = |why: String| (ExecError::InvalidPlan(why), false);
        match &step.kind {
            StepKind::GrowFilesystem { .. } | StepKind::RebuildSwap { .. } => {
                let intent = plan
                    .bound_stage_intent(index, crate::app::recovery::FS_INTENT)
                    .map_err(invalid)?;
                return Ok(Some(intent));
            }
            StepKind::LvmGrowChain { .. } => {
                let intent = plan
                    .bound_stage_intent(index, crate::app::recovery::LVM_INTENT)
                    .map_err(invalid)?;
                return Ok(Some(intent));
            }
            StepKind::GrowFilesystemOnline { .. } => {
                let base = super::filesystem::online_base_intent(platform, plan, index)
                    .map_err(|error| (error, false))?;
                let intent = plan.bound_stage_intent(index, &base).map_err(invalid)?;
                return Ok(Some(intent));
            }
            StepKind::Inspect
            | StepKind::Check { .. }
            | StepKind::ListRecords
            | StepKind::VerifyRecord { .. }
            | StepKind::ScanRecords
            | StepKind::WriteTable { .. }
            | StepKind::SetProperty { .. }
            | StepKind::MakeFilesystem { .. }
            | StepKind::ShrinkFilesystem { .. }
            | StepKind::ShrinkFilesystemOnline { .. }
            | StepKind::LvmPvShrink { .. }
            | StepKind::CopyPartition { .. }
            | StepKind::MovePartition { .. }
            | StepKind::RefreshKernelView { .. }
            | StepKind::RecoverRecords { .. } => {}
        }
    }
    Ok(None)
}

/// 表写步骤：格式、扇区大小、意图标签与分段；写前摘要由统一闸自行取用。
#[derive(Clone, Copy)]
struct TableWrite<'a> {
    format: TableFormat,
    segment_size: u64,
    intent: &'static [u8],
    segments: &'a [TableSegment],
}
type OnlineCheck<'a> = dyn Fn(&dyn TargetHandle) -> Result<(), ExecError> + 'a;

fn table_parts(step: &Step) -> Result<TableWrite<'_>, (ExecError, bool)> {
    match &step.kind {
        StepKind::WriteTable {
            format,
            intent,
            segment_size,
            segments,
            ..
        } => Ok(TableWrite {
            format: *format,
            segment_size: *segment_size,
            intent: intent.record_tag(),
            segments,
        }),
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
