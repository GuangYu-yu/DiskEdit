//! 在线扩缩：在用户已有的挂载上运行工具，并复核挂载与身份。
//!
//! 本模块只处理在线路径；离线尺寸回读在 [`super::verify`]，搬迁与顺序执行在
//! [`super::resize`]。

use crate::app::execute::ExecError;
use crate::app::execute::preflight::verify_identity;
use crate::app::execute::transaction::RecordSession;
use crate::app::observe::records::hex16;
use crate::app::recovery::ONLINE_FS_INTENT_PREFIX;

use std::path::Path;

use diskedit_core::fingerprint::Fingerprint;
use diskedit_core::fs::{
    ContentKind, FsKind, Program, catalog, online_grow, online_shrink, profile,
};

use super::verify::{SizeDirection, read_size_geometry, verify_size};
use crate::app::decide::{ConfirmedPlan, Step, StepKind};
use crate::platform::{
    MountControl, MountFacts, Platform, TargetHandle, TargetKind, ToolOutcome, ToolRunner,
};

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
    let step = online_step(plan).map_err(|error| (error, false))?;
    execute_online_step(platform, plan, step)
}

/// 在任何写盘之前复核在线步骤的挂载与整盘身份。
///
/// 复合在线计划（先写表再动文件系统）把它作为表阶段的在线检查注入：表阶段的记录
/// 会话与续跑判定建好之后、写前重验闸之前执行一次；执行文件系统步前
/// `execute_online_step` 会再复核一次。
pub(crate) fn verify_online(
    platform: &dyn Platform,
    plan: &ConfirmedPlan,
    handle: &dyn TargetHandle,
) -> Result<(), ExecError> {
    let step = online_step(plan)?;
    let online = online_facts(step)?;
    confirm_mount(platform, &online, handle)?;
    verify_identity(plan, handle)
}

/// 执行一个已确认计划里的在线步骤；调用方负责保证表阶段已成功。
///
/// 顺序固定为：现场事实 → 只读探针取目标长度 → 记录会话 → 取一次的 `continued`
/// → 在线能力表与挂载/身份复核 → 写前重验闸 → 落不可逆意图帧 → 启动外部工具。
///
/// `continued` 必须在一切写前闸之前取值：已接手的记录说明上一次运行可能已经动过
/// 目标字节，此后任何"本次没启动工具"的失败都只能报"需恢复/写不确定"，不能报
/// "未写"。能力表拒绝与写前闸失败都不启动工具，但它们同样排在 `continued` 之后，
/// 因此已接手记录时按续跑归档。
///
/// 闸口按阶段复核：`TableAndData` 核对旧表摘要与计划几何；`ContentAfterTable`
/// 核对当前表与内核的新几何。意图帧落盘后、工具 spawn 前还会按同一阶段再复核一次，
/// 缩小记录已写明但外部工具尚未启动时的目标变化窗口。
///
/// 工具返回且回读确认之后才追加完成帧并提交记录；工具没能启动时撤回本次刚写下的
/// 意图，本次之前已在盘上的记录原样留给恢复流程。
pub(crate) fn execute_online_step(
    platform: &dyn Platform,
    plan: &ConfirmedPlan,
    step: &Step,
) -> Result<(), (ExecError, bool)> {
    let online = online_facts(step).map_err(|error| (error, false))?;
    // 只读探针与它回报的目标长度都不改目标字节；探针留到写前闸之后再关，闸按同一
    // 句柄复核身份、表摘要与几何。
    let probe = platform
        .open_target_read_only(online.disk)
        .map_err(|error| (ExecError::from(error), false))?;
    let total_bytes = probe.len();
    let mut session = RecordSession::prepare_for_plan(platform, online.disk, plan, total_bytes)
        .map_err(|error| (error, false))?;
    // 续跑读到的记录来自上一次可能已经动过目标的执行。`resumed()` 只在这里取值：
    // 本会话随后会写下自己的不可逆意图帧，而这之后它对新会话同样为真。
    let continued = session.resumed();
    // `prepare` 之后、工具启动之前的失败出口全部走这里：本次没启动工具，但盘上的
    // 续跑记录说明上一次运行可能已经动过目标字节，这时不能再报"目标未改"。
    let fail = |error: ExecError| (error, continued);
    let planned_sector = super::super::preflight::planned_sector_size(plan).map_err(fail)?;
    let invocation = match online_invocation(&online) {
        Ok(invocation) => invocation,
        Err(error) => return Err(fail(ExecError::InvalidPlan(error.to_string()))),
    };
    let Some((program, args)) = invocation else {
        // 在线能力表说这个内容没有在线方式：按表给出的理由拒绝，不去试探载体，
        // 也不会启动任何工具。
        return Err(fail(ExecError::Unsupported(online_refusal(&online))));
    };
    confirm_mount(platform, &online, probe.as_ref()).map_err(fail)?;
    verify_identity(plan, probe.as_ref()).map_err(fail)?;
    // 在线步骤直接改写挂载分区上的字节：工具启动之前过同一道写前重验闸。
    let step_index = super::super::single_step_index(plan, "online filesystem", |kind| {
        matches!(
            kind,
            StepKind::GrowFilesystemOnline { .. } | StepKind::ShrinkFilesystemOnline { .. }
        )
    })
    .map_err(|(error, _)| fail(error))?;
    let phase = crate::app::execute::preflight::phase_for_step(plan, step_index);
    crate::app::execute::preflight::gate_for_step(
        platform,
        online.disk,
        plan,
        step_index,
        probe.as_ref(),
        None,
        phase,
    )
    .map_err(fail)?;
    let (native, tool) = online_tool_label(platform, program, &args);
    let base = online_intent(plan.identity(), &online, &tool);
    let intent = plan
        .bound_stage_intent(step_index, &base)
        .map_err(|why| fail(ExecError::InvalidPlan(why)))?;
    session
        .begin_irreversible(plan.request_digest(), &intent)
        .map_err(fail)?;
    // 不可逆意图帧已经落盘：此后任何失败都有一条待恢复记录留在盘上，不能报"未写"。
    let written = |error: ExecError| (error, true);
    if session.irreversible_completed() {
        return Err(written(ExecError::Record(
            "the recorded online filesystem action already completed; inspect the target and release the record"
                .to_owned(),
        )));
    }
    // 意图落盘与工具选择之后、真正 spawn 之前再缩小一次 TOCTOU 窗口；只读目标
    // 探针仍由本函数持有，不提前释放。几何闸必须再次覆盖独立 fs-only 的在线 grow，
    // 不能只复核挂载字符串与身份。
    crate::app::execute::preflight::gate_for_step(
        platform,
        online.disk,
        plan,
        step_index,
        probe.as_ref(),
        None,
        phase,
    )
    .map_err(written)?;
    verify_online(platform, plan, probe.as_ref()).map_err(written)?;
    verify_online_device(platform, &online, step, probe.as_ref()).map_err(written)?;

    let result = if native {
        run_online_native(platform, &online, program, &args)
    } else {
        run_online_carrier(
            platform,
            &online,
            plan.identity(),
            total_bytes,
            planned_sector,
        )
    };
    match result {
        Ok(()) => {
            let synced = if native { online.device } else { online.disk };
            let durable =
                super::super::write::sync_external_writer(platform, synced).map_err(written)?;
            session.complete_irreversible(&durable).map_err(written)?;
            session.commit(&durable).into_exec(true)?;
            Ok(())
        }
        Err((error, started)) => {
            if !started {
                // 工具没能启动：本次没有写目标字节，撤回本次刚写下的意图帧；续跑
                // 读到的记录不属于本次，`discard_unstarted` 会原样留给恢复流程。
                if let Err(cleanup) = session.discard_unstarted() {
                    // 撤回失败时本次新记录可能仍在盘上，不能证明操作回到"未写"。
                    return Err((
                        ExecError::WithContext {
                            primary: Box::new(error),
                            context: format!(
                                "the intent record could not be removed after the online tool \
                                 did not start: {cleanup}"
                            ),
                        },
                        true,
                    ));
                }
            }
            // 工具没启动不等于目标字节未变：本次新建的意图帧已经撤回，但续跑读到的
            // 记录仍留在盘上，说明上一次运行可能已经动过它。
            Err((error, started || continued))
        }
    }
}

fn online_tool_label<P: ToolRunner + ?Sized>(
    platform: &P,
    program: Program,
    args: &[String],
) -> (bool, String) {
    if platform.tool_available(program) {
        (
            true,
            format!("{} {}", platform.tool_name(program), args.join(" ")),
        )
    } else {
        (false, "vm-carrier".to_owned())
    }
}

/// 按计划步骤重建在线内容的意图前缀（不含阶段摘要附件）。
///
/// 表阶段交接记录与内容阶段执行器共用这一入口，保证同一计划的在线意图逐字节
/// 一致，重启后 `begin_irreversible` 能认出并复用已有阶段意图。
pub(crate) fn online_base_intent(
    platform: &dyn Platform,
    plan: &ConfirmedPlan,
    step_index: usize,
) -> Result<Vec<u8>, ExecError> {
    let step = plan.steps().get(step_index).ok_or_else(|| {
        ExecError::InvalidPlan(format!(
            "the online step index {step_index} is outside the confirmed plan"
        ))
    })?;
    let online = online_facts(step)?;
    let invocation =
        online_invocation(&online).map_err(|error| ExecError::InvalidPlan(error.to_string()))?;
    let Some((program, args)) = invocation else {
        return Err(ExecError::Unsupported(online_refusal(&online)));
    };
    let (_, tool) = online_tool_label(platform, program, &args);
    Ok(online_intent(plan.identity(), &online, &tool))
}

/// 在线扩缩在记录里的不可逆意图：目标身份、目标字节数、方向与步骤/工具。
///
/// 记录体同样携带身份与长度代次；意图帧再写一份完整描述，让单独一帧就能说明
/// 将要对谁、改多大、用哪个工具动手。
fn online_intent(identity: Fingerprint, online: &Online<'_>, tool: &str) -> Vec<u8> {
    let direction = if online.shrink { "shrink" } else { "grow" };
    format!(
        "{ONLINE_FS_INTENT_PREFIX}target={}\nbytes={}\ndirection={}\nfilesystem={}\n\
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

/// 计划里唯一的在线步骤。
pub(super) fn online_step(plan: &ConfirmedPlan) -> Result<&Step, ExecError> {
    let index = super::super::single_step_index(plan, "online step", |kind| {
        matches!(
            kind,
            StepKind::GrowFilesystemOnline { .. } | StepKind::ShrinkFilesystemOnline { .. }
        )
    })
    .map_err(|(error, _)| error)?;
    Ok(&plan.steps()[index])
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

/// 挂载点必须仍指向计划确认时的同一个分区。
pub(super) fn confirm_mount<P: MountControl + ?Sized>(
    platform: &P,
    online: &Online<'_>,
    disk: &dyn TargetHandle,
) -> Result<(), ExecError> {
    let facts = platform
        .mount_facts(online.mount_point)
        .map_err(ExecError::from)?;
    match &facts {
        MountFacts::Mounted {
            device,
            disk,
            partition,
            ..
        } if device == online.device && disk == online.disk && *partition == online.partition => {}
        MountFacts::Mounted { .. }
        | MountFacts::NotMounted
        | MountFacts::NotPartition { .. }
        | MountFacts::Ambiguous
        | MountFacts::Unmapped { .. } => {
            return Err(ExecError::IdentityChanged(
                "the mount point no longer resolves to the confirmed partition".to_owned(),
            ));
        }
    }
    if disk.kind() != TargetKind::BlockDevice {
        return Ok(());
    }
    platform
        .verify_online_mount_device(&facts, disk.block_device_number())
        .map_err(|error| {
            ExecError::IdentityChanged(format!(
                "the online mount device is not bound to its source: {error}"
            ))
        })
}

/// spawn 前最后一次设备绑定：块设备在线路径不能只凭计划中的路径字符串。
/// 授权区间取自同一步骤的 `content_geometry`，因此起点与长度必须在计划构造时
/// 已与显式字节数自洽。内存文件载体没有内核 rdev，仍由既有挂载/几何闸覆盖。
fn verify_online_device(
    platform: &dyn Platform,
    online: &Online<'_>,
    step: &Step,
    disk: &dyn TargetHandle,
) -> Result<(), ExecError> {
    if platform.path_kind(online.disk) != TargetKind::BlockDevice {
        return Ok(());
    }
    let geometry = step
        .content_geometry()
        .ok_or_else(|| ExecError::InvalidPlan("online step has no content geometry".to_owned()))?
        .map_err(ExecError::InvalidPlan)?;
    let expected_disk_rdev = disk.block_device_number();
    let verified = platform.open_verified_partition(
        online.disk,
        expected_disk_rdev,
        online.partition,
        geometry.start,
        geometry.len,
    )?;
    if verified != online.device {
        return Err(ExecError::IdentityChanged(format!(
            "the verified online partition node {} does not match the planned device {}",
            verified.display(),
            online.device.display()
        )));
    }
    Ok(())
}

/// 在线扩缩用的程序与参数。
///
/// 程序身份与参数模板都取自档案的在线列；本函数只把模板里的设备、挂载点与目标
/// 字节数代入，argv 只由这份参数模板生成。档案说没有在线方式时返回 `None`，因此
/// "档案支持在线扩缩、执行层却没有参数形态"的分叉无法出现。
pub(super) fn online_invocation(
    online: &Online<'_>,
) -> Result<Option<(Program, Vec<String>)>, diskedit_core::fs::ExpandError> {
    let kind = ContentKind::Filesystem(online.filesystem);
    let step = if online.shrink {
        // 在线收缩要求档案允许收缩，且该内容的在线形态本身存在。
        if !profile(kind).shrink.is_supported() {
            return Ok(None);
        }
        let Some(step) = online_shrink(kind) else {
            return Ok(None);
        };
        step
    } else {
        let Some(step) = online_grow(kind).step() else {
            return Ok(None);
        };
        step
    };
    let device = diskedit_core::fs::path_operand(online.device)?;
    let mount = diskedit_core::fs::path_operand(online.mount_point)?;
    // 在线步骤缺少设备/挂载点模板时，与载体侧同一处置：当作档案没有在线参数
    // 形态拒绝，不在执行路径上 panic。
    let Some(args) = step.expand(Some(&device), Some(&mount), online.bytes)? else {
        return Ok(None);
    };
    Ok(Some((step.program, args)))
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
    let direction = if online.shrink {
        SizeDirection::Shrink
    } else {
        SizeDirection::Grow
    };
    verify_size(
        platform,
        online.filesystem,
        online.device,
        Some(online.mount_point),
        online.bytes,
        direction,
    )
    .map_err(|error| (error, true))
}
/// 本机没有在线工具时交给虚拟机载体；没有载体就按"不支持"拒绝，而不是照常尝试。
pub(super) fn run_online_carrier(
    platform: &dyn Platform,
    online: &Online<'_>,
    planned_identity: Fingerprint,
    known_len: u64,
    sector_size: u64,
) -> Result<(), (ExecError, bool)> {
    use crate::platform::PlatformError;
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
    let request = online_carrier_request(online, planned_identity, known_len, sector_size);
    match carrier.online_grow(&request) {
        Ok(report) => match confirm_online_completion(platform, online, &report) {
            Ok(()) => Ok(()),
            Err(why) => Err((ExecError::Postcondition(why), true)),
        },
        Err(PlatformError::NotSupported(why)) => Err((ExecError::Unsupported(why), false)),
        Err(error @ PlatformError::CarrierNotStarted(_)) => {
            Err((ExecError::Platform(error), false))
        }
        // 来宾已经启动过：目标可能已被改动，按"已写、待恢复"报告。
        Err(error) => Err((ExecError::Postcondition(error.to_string()), true)),
    }
}

/// 载体回报只是来宾的自报事实；宿主必须用同一档案探针独立读回目标并核对。
/// guest 帧、宿主读回任一不达标或两者几何不一致都按未完成失败报告。
fn confirm_online_completion(
    platform: &dyn Platform,
    online: &Online<'_>,
    report: &crate::platform::OnlineReport,
) -> Result<(), String> {
    check_online_report(online.filesystem, online.bytes, report)?;
    let (host_blocks, host_block_size) = read_size_geometry(
        platform,
        online.filesystem,
        online.device,
        Some(online.mount_point),
    )
    .map_err(|error| {
        format!("the host could not independently read back the grown filesystem: {error}")
    })?;
    check_online_geometry(online.bytes, host_blocks, host_block_size)?;
    if let (Some(blocks), Some(block_size)) = (report.blocks, report.block_size)
        && (blocks, block_size) != (host_blocks, host_block_size)
    {
        return Err(format!(
            "the guest reported {blocks} blocks of {block_size} bytes but the host read back \
             {host_blocks} blocks of {host_block_size} bytes"
        ));
    }
    Ok(())
}

/// 宿主→载体的在线扩容请求：携带计划身份与已知长度，供载体重开路径时核验。
fn online_carrier_request(
    online: &Online<'_>,
    planned_identity: Fingerprint,
    known_len: u64,
    sector_size: u64,
) -> crate::platform::OnlineRequest {
    crate::platform::OnlineRequest {
        mount_point: online.mount_point.to_path_buf(),
        device: online.device.to_path_buf(),
        disk: online.disk.to_path_buf(),
        partition: online.partition,
        filesystem: online.filesystem,
        bytes: online.bytes,
        sector_size,
        planned_identity,
        known_len,
    }
}

/// 载体回执的几何是否足以证明扩容到位。
///
/// 档案登记了只读尺寸探针的族必须给出完整几何并核对到目标字节数；没有探针的族
/// 在工具成功后允许 `(None, None)`，给出几何时同样核对；只给一侧或数值对不上
/// 都按失败处理。
fn check_online_report(
    filesystem: FsKind,
    expected: u64,
    report: &crate::platform::OnlineReport,
) -> Result<(), String> {
    let geometry = match (report.blocks, report.block_size) {
        (Some(blocks), Some(block_size)) => Some((blocks, block_size)),
        (None, None) => None,
        _ => {
            return Err(
                "the guest gave an incomplete filesystem geometry after the online grow".to_owned(),
            );
        }
    };
    let has_probe = catalog::profile(ContentKind::Filesystem(filesystem))
        .size_readback
        .probe()
        .is_some();
    match geometry {
        None if has_probe => {
            Err("the guest gave no filesystem geometry after the online grow".to_owned())
        }
        None => Err(format!(
            "{} has no read-back size probe; an online grow cannot be independently verified and is refused",
            filesystem.as_str()
        )),
        Some((blocks, block_size)) => check_online_geometry(expected, blocks, block_size),
    }
}

fn check_online_geometry(expected: u64, blocks: u64, block_size: u64) -> Result<(), String> {
    if block_size == 0 {
        return Err("the read-back reports a zero filesystem block size".to_owned());
    }
    let total = blocks
        .checked_mul(block_size)
        .ok_or_else(|| "the reported filesystem geometry overflows".to_owned())?;
    if total > expected || expected - total >= block_size {
        return Err(format!(
            "the read-back reports a {total}-byte filesystem, not the expected {expected} bytes"
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    use diskedit_core::fs::{ContentKind, FsKind, Program, ProgramKind, online_grow, profile};

    use super::*;
    use crate::platform::PlatformError;

    mod carrier_stub {
        use std::path::{Path, PathBuf};
        use std::time::Duration;

        use diskedit_core::fingerprint::Fingerprint;
        use diskedit_core::fs::Program;

        use crate::platform::{
            Carrier, DeviceMatch, HostEnvironment, LoopBinding, MountControl, MountFacts,
            Occupancy, OccupancyProbe, OnlineReport, OnlineRequest, PartitionMount, Platform,
            PlatformError, PlatformResult, PlatformRole, RecordEntry, RecordListing, RecordStore,
            StateLock, TargetHandle, TargetIo, TargetKind, ToolRun, ToolRunner,
        };

        fn unsupported<T>() -> PlatformResult<T> {
            Err(PlatformError::not_supported("stub platform"))
        }

        struct StubTarget;

        impl TargetHandle for StubTarget {
            fn path(&self) -> &Path {
                Path::new("disk0")
            }

            fn len(&self) -> u64 {
                64 << 20
            }

            fn kind(&self) -> TargetKind {
                TargetKind::File
            }

            fn raw_fd(&self) -> Option<i32> {
                None
            }

            fn sector_size(&self) -> Option<u64> {
                Some(512)
            }

            fn read_at(&self, _offset: u64, _buf: &mut [u8]) -> PlatformResult<usize> {
                Ok(0)
            }

            fn write_at(&mut self, _offset: u64, _buf: &[u8]) -> PlatformResult<usize> {
                unsupported()
            }

            fn barrier(&mut self) -> PlatformResult<()> {
                Ok(())
            }

            fn refresh_partitions(&mut self) -> PlatformResult<()> {
                Ok(())
            }
        }

        struct NotStartedCarrier;

        impl Carrier for NotStartedCarrier {
            fn online_grow(&self, _request: &OnlineRequest) -> PlatformResult<OnlineReport> {
                Err(PlatformError::carrier_not_started(
                    "the reopened target is not the object the plan was made for; no guest write was started",
                ))
            }
        }

        pub(super) struct CarrierErrorPlatform;

        impl PlatformRole for CarrierErrorPlatform {}

        impl RecordStore for CarrierErrorPlatform {
            fn state_root(&self) -> Option<PathBuf> {
                None
            }

            fn is_directory(&self, _path: &Path) -> bool {
                false
            }

            fn list_record_entries(
                &self,
                _root: &Path,
                _name: &str,
            ) -> PlatformResult<RecordListing> {
                unsupported()
            }

            fn read_record(&self, _path: &Path) -> PlatformResult<RecordEntry> {
                unsupported()
            }

            fn write_record(&self, _path: &Path, _bytes: &[u8]) -> PlatformResult<()> {
                unsupported()
            }

            fn create_record(&self, _path: &Path, _bytes: &[u8]) -> PlatformResult<()> {
                unsupported()
            }

            fn remove_record(&self, _path: &Path) -> PlatformResult<()> {
                unsupported()
            }

            fn rename_record(&self, _from: &Path, _to: &Path) -> PlatformResult<()> {
                unsupported()
            }

            fn lock_state(&self, _path: &Path) -> PlatformResult<Box<dyn StateLock>> {
                unsupported()
            }
        }

        impl ToolRunner for CarrierErrorPlatform {
            fn run(
                &self,
                _program: Program,
                _args: &[String],
                _deadline: Duration,
            ) -> PlatformResult<ToolRun> {
                unsupported()
            }

            fn check_arguments(&self, _program: Program) -> &'static [&'static str] {
                &[]
            }

            fn tool_available(&self, _program: Program) -> bool {
                false
            }

            fn tool_name(&self, _program: Program) -> &'static str {
                "unavailable"
            }

            fn entropy(&self, _len: usize) -> PlatformResult<Vec<u8>> {
                unsupported()
            }
        }

        impl TargetIo for CarrierErrorPlatform {
            fn open_target(&self, _path: &Path) -> PlatformResult<Box<dyn TargetHandle>> {
                unsupported()
            }

            fn open_target_read_only(&self, _path: &Path) -> PlatformResult<Box<dyn TargetHandle>> {
                Ok(Box::new(StubTarget))
            }

            fn open_target_direct(&self, _path: &Path) -> PlatformResult<Box<dyn TargetHandle>> {
                unsupported()
            }

            fn path_kind(&self, _path: &Path) -> TargetKind {
                TargetKind::File
            }

            fn partition_node_probe(&self, _path: &Path) -> PlatformResult<bool> {
                Ok(false)
            }

            fn identity(&self, _path: &Path) -> PlatformResult<Fingerprint> {
                unsupported()
            }

            fn compare_devices(&self, _target: &Path, _reported: &Path) -> DeviceMatch {
                DeviceMatch::Unknown("stub".to_owned())
            }
        }

        impl OccupancyProbe for CarrierErrorPlatform {
            fn occupancy(&self, _path: &Path) -> PlatformResult<Occupancy> {
                unsupported()
            }

            fn occupancy_attached_to(
                &self,
                _path: &Path,
                _handle: &dyn crate::platform::TargetHandle,
                _request: crate::platform::OccupancyRequest,
            ) -> PlatformResult<Occupancy> {
                unsupported()
            }

            fn partition_occupancy(&self, _disk: &Path, _number: u32) -> PlatformResult<Occupancy> {
                unsupported()
            }

            fn minimum_content_bytes(&self, _path: &Path) -> PlatformResult<Option<u64>> {
                Ok(None)
            }

            fn content_occupancy_at(
                &self,
                _path: &Path,
                _offset: u64,
            ) -> PlatformResult<Occupancy> {
                unsupported()
            }
        }

        impl MountControl for CarrierErrorPlatform {
            fn filesystem_ready(&self, _path: &Path) -> bool {
                false
            }

            fn mount_facts(&self, _path: &Path) -> PlatformResult<MountFacts> {
                unsupported()
            }

            fn device_mount_point(
                &self,
                _device: &Path,
            ) -> PlatformResult<Option<std::path::PathBuf>> {
                unsupported()
            }

            fn verify_online_mount_device(
                &self,
                _facts: &MountFacts,
                _disk_rdev: Option<u64>,
            ) -> PlatformResult<()> {
                unsupported()
            }

            fn partition_mount(
                &self,
                _disk: &Path,
                _partition: u32,
            ) -> PlatformResult<PartitionMount> {
                unsupported()
            }

            fn swap_active(&self, _disk: &Path, _partition: u32) -> PlatformResult<bool> {
                unsupported()
            }

            fn resize_partition_live(
                &self,
                _disk: &Path,
                _partition: u32,
                _start_bytes: u64,
                _len_bytes: u64,
                _expected: Fingerprint,
            ) -> PlatformResult<()> {
                unsupported()
            }

            fn kernel_partition(
                &self,
                _disk: &Path,
                _partition: u32,
            ) -> PlatformResult<Option<(u64, u64)>> {
                unsupported()
            }

            fn kernel_partitions(&self, _disk: &Path) -> PlatformResult<Vec<u32>> {
                unsupported()
            }

            fn bind_loop(
                &self,
                _path: &Path,
                _offset: u64,
                _len: u64,
            ) -> PlatformResult<LoopBinding> {
                unsupported()
            }

            fn verify_loop_binding(
                &self,
                _binding: &LoopBinding,
                _target: &Path,
                _expected_target: Fingerprint,
                _offset: u64,
                _len: u64,
            ) -> PlatformResult<()> {
                unsupported()
            }

            fn open_verified_partition(
                &self,
                _disk: &Path,
                _expected_disk_rdev: Option<u64>,
                _partition: u32,
                _start: u64,
                _len: u64,
            ) -> PlatformResult<PathBuf> {
                unsupported()
            }

            fn partition_device(&self, _disk: &Path, _number: u32) -> PlatformResult<PathBuf> {
                unsupported()
            }
        }

        impl HostEnvironment for CarrierErrorPlatform {
            fn carrier(&self) -> PlatformResult<Option<Box<dyn Carrier>>> {
                Ok(Some(Box::new(NotStartedCarrier)))
            }

            fn create_directory_all(&self, _path: &Path) -> PlatformResult<()> {
                Ok(())
            }

            fn remove_directory(&self, _path: &Path) -> PlatformResult<()> {
                Ok(())
            }

            fn remove_directory_tree(&self, _path: &Path) -> PlatformResult<()> {
                Ok(())
            }

            fn temporary_directory(&self, _tag: &str) -> PlatformResult<PathBuf> {
                unsupported()
            }
        }

        impl Platform for CarrierErrorPlatform {}
    }

    #[test]
    fn a_carrier_rejection_before_guest_start_is_not_a_written_target() {
        use crate::app::execute::{ExecutionState, FailureKind};

        let platform = carrier_stub::CarrierErrorPlatform;
        let online = online_step_facts(FsKind::Ext, false);
        let identity = Fingerprint::strong([0x42; 32]);
        let (error, started) = run_online_carrier(&platform, &online, identity, 64 << 20, 512)
            .expect_err("载体启动前拒绝必须返回错误");
        assert!(!started, "载体启动前核验失败不得视为来宾已写目标");
        let ExecError::Platform(PlatformError::CarrierNotStarted(why)) = &error else {
            panic!("应为 Platform(CarrierNotStarted): {error:?}");
        };
        assert!(why.contains("no guest write was started"), "{why}");

        let outcome = crate::app::execute::failure(error, started);
        assert_eq!(
            outcome.state(),
            ExecutionState::Unwritten,
            "启动前拒绝应撤回未启动记录并按未写报告：{outcome:?}"
        );
        assert_eq!(outcome.failure(), Some(FailureKind::FailedBeforeWrite));
        assert!(
            outcome
                .reason()
                .is_some_and(|reason| reason.contains("no guest write was started")),
            "{:?}",
            outcome.reason()
        );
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
            match (
                online_grow(kind).program(),
                online_invocation(&grow).expect("尺寸对齐"),
            ) {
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
                online_invocation(&shrink).expect("尺寸对齐").is_some(),
                shrink_expected,
                "{filesystem:?} 的在线收缩只由档案表同时允许时成立"
            );
        }
    }

    #[test]
    fn online_grow_hands_the_tool_the_device_or_the_mount_point_it_asks_for() {
        let ext = online_invocation(&online_step_facts(FsKind::Ext, false))
            .expect("尺寸可换算")
            .expect("ext 有在线扩容");
        assert_eq!(ext.0, Program::from_kind(ProgramKind::Resize2fs));
        assert_eq!(ext.1, vec!["dev0".to_owned()]);

        let xfs = online_invocation(&online_step_facts(FsKind::Xfs, false))
            .expect("尺寸可换算")
            .expect("xfs 有在线扩容");
        assert_eq!(xfs.0, Program::from_kind(ProgramKind::XfsGrowfs));
        assert_eq!(xfs.1, vec!["/mnt".to_owned()]);

        let btrfs = online_invocation(&online_step_facts(FsKind::Btrfs, false))
            .expect("尺寸可换算")
            .expect("btrfs 有在线扩容");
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
            .expect("尺寸可换算")
            .expect("挂载中的 btrfs 可以收缩");
        assert_eq!(
            shrink.1,
            vec![
                "filesystem".to_owned(),
                "resize".to_owned(),
                "67108864".to_owned(),
                "/mnt".to_owned()
            ]
        );

        // 档案表判为不支持的内容不给出程序，并按表里的原话拒绝。
        for filesystem in [FsKind::Ntfs, FsKind::F2fs, FsKind::Vfat] {
            let facts = online_step_facts(filesystem, false);
            assert!(
                online_invocation(&facts).expect("尺寸对齐").is_none(),
                "{filesystem:?} 不得凭空得到在线程序"
            );
            assert!(
                online_refusal(&facts).len() > 20,
                "{filesystem:?} 的拒绝理由过短"
            );
        }
    }

    #[test]
    fn the_carrier_request_carries_the_planned_identity_and_known_length() {
        let facts = online_step_facts(FsKind::Ext, false);
        let identity = Fingerprint::strong([0x42; 32]);
        let request = online_carrier_request(&facts, identity, 64 << 20, 4096);

        assert_eq!(request.mount_point, PathBuf::from("/mnt"));
        assert_eq!(request.device, PathBuf::from("dev0"));
        assert_eq!(request.disk, PathBuf::from("disk0"));
        assert_eq!(request.partition, 1);
        assert_eq!(request.filesystem, FsKind::Ext);
        assert_eq!(request.bytes, 64 << 20);
        assert_eq!(request.sector_size, 4096);
        assert!(request.planned_identity.matches(identity));
        assert_eq!(request.planned_identity.bytes(), identity.bytes());
        assert_eq!(request.known_len, 64 << 20);

        // 编译期构造断言：载体入口请求必须同时携带计划身份与已知长度。
        let literal = crate::platform::OnlineRequest {
            mount_point: PathBuf::from("/mnt"),
            device: PathBuf::from("dev0"),
            disk: PathBuf::from("disk0"),
            partition: 1,
            filesystem: FsKind::Ext,
            bytes: 64 << 20,
            sector_size: 4096,
            planned_identity: identity,
            known_len: 64 << 20,
        };
        assert_eq!(literal, request);
    }

    #[test]
    fn carrier_geometry_is_checked_exhaustively_by_filesystem_family() {
        let expected = 64 << 20u64;
        let block_size = 4096u64;
        let report = |blocks: Option<u64>, block_size: Option<u64>| crate::platform::OnlineReport {
            blocks,
            block_size,
        };
        let full = report(Some(expected / block_size), Some(block_size));
        let absent = report(None, None);
        let too_large = report(Some(expected / block_size + 1), Some(block_size));
        let too_small = report(Some(expected / block_size - 1), Some(block_size));
        let only_blocks = report(Some(expected / block_size), None);
        let only_size = report(None, Some(block_size));

        for filesystem in FsKind::ALL {
            assert_eq!(
                check_online_report(filesystem, expected, &full),
                Ok(()),
                "{filesystem:?} 的完整几何应通过"
            );
            for (name, wrong) in [
                ("too large", &too_large),
                ("too small", &too_small),
                ("only blocks", &only_blocks),
                ("only block size", &only_size),
            ] {
                assert!(
                    check_online_report(filesystem, expected, wrong).is_err(),
                    "{filesystem:?} 的 {name} 几何必须失败"
                );
            }
            let requires_geometry = catalog::profile(ContentKind::Filesystem(filesystem))
                .size_readback
                .probe()
                .is_some();
            let why = match check_online_report(filesystem, expected, &absent) {
                Err(why) => why,
                Ok(()) => panic!("{filesystem:?} 缺几何回读必须失败，不能凭成功回执放行"),
            };
            if requires_geometry {
                assert!(
                    why.contains("no filesystem geometry"),
                    "{filesystem:?}: {why}"
                );
            } else {
                assert!(
                    why.contains("probe") || why.contains("verified"),
                    "{filesystem:?} 无探针时必须失败关闭：{why}"
                );
            }
        }
    }

    #[test]
    fn an_online_carrier_report_without_a_readback_probe_fails_closed() {
        let absent = crate::platform::OnlineReport {
            blocks: None,
            block_size: None,
        };
        let error = check_online_report(FsKind::F2fs, 64 << 20, &absent)
            .expect_err("在线路径没有独立读回探针时必须失败关闭，不能凭成功回执放行");
        assert!(
            error.contains("probe") || error.contains("verified"),
            "{error}"
        );
    }

    #[test]
    fn geometry_tolerance_accepts_only_a_partial_final_block_shortfall() {
        let expected = 3 * 4096 + 2048;
        let report = |blocks: u64| crate::platform::OnlineReport {
            blocks: Some(blocks),
            block_size: Some(4096),
        };

        assert_eq!(
            check_online_report(FsKind::Ext, expected, &report(3)),
            Ok(())
        );
        assert!(check_online_report(FsKind::Ext, expected, &report(2)).is_err());
        assert!(check_online_report(FsKind::Ext, expected, &report(4)).is_err());
    }
}
