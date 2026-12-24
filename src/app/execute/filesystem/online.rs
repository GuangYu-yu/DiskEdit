//! 在线扩缩：在用户已有的挂载上运行工具，并复核挂载与身份。
//!
//! 本模块只处理在线路径；离线尺寸回读在 [`super::verify`]，搬迁与顺序执行在
//! [`super::resize`]。

use crate::app::execute::ExecError;
use crate::app::execute::attempt::ExecutionAttempt;
use crate::app::execute::preflight::verify_identity;
use crate::app::execute::transaction::{DiscardOutcome, RecordSession};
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
    Launched, MountControl, Platform, TargetHandle, TargetKind, ToolOutcome, ToolRunner,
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
    attempt: &mut ExecutionAttempt,
) -> Result<(), ExecError> {
    let step = online_step(plan)?;
    execute_online_step(platform, plan, step, attempt)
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
/// 工具返回且回读确认之后才追加完成帧并提交记录；意图落盘后工具启动前的复核拒绝、
/// 或外部工具没能启动时，撤回本会话新建且尚未写目标字节的意图并退回写前状态，本次
/// 之前已在盘上的记录原样留给恢复流程。撤回后失败按具体错误类别归档（身份/占用类
/// 拒绝退出码 3、平台/IO 环境故障 4、能力不支持 6），未撤回或接手记录按待恢复报 5。
pub(crate) fn execute_online_step(
    platform: &dyn Platform,
    plan: &ConfirmedPlan,
    step: &Step,
    attempt: &mut ExecutionAttempt,
) -> Result<(), ExecError> {
    let online = online_facts(step)?;
    // 只读探针与它回报的目标长度都不改目标字节；探针留到写前闸之后再关，闸按同一
    // 句柄复核身份、表摘要与几何。
    let probe = platform
        .open_target_read_only(online.disk)
        .map_err(ExecError::from)?;
    let total_bytes = probe.len();
    let mut session =
        RecordSession::prepare_for_plan(platform, online.disk, plan, total_bytes, attempt)?;
    let planned_sector = super::super::preflight::planned_sector_size(plan)?;
    let invocation = match online_invocation(&online) {
        Ok(invocation) => invocation,
        Err(error) => return Err(ExecError::InvalidPlan(error.to_string())),
    };
    let Some((program, args)) = invocation else {
        // 在线能力表说这个内容没有在线方式：按表给出的理由拒绝，不去试探载体，
        // 也不会启动任何工具。
        return Err(ExecError::Unsupported(online_refusal(&online)));
    };
    confirm_mount(platform, &online, probe.as_ref())?;
    verify_identity(plan, probe.as_ref())?;
    // 在线步骤直接改写挂载分区上的字节：工具启动之前过同一道写前重验闸。
    let step_index = super::super::single_step_index(plan, "online filesystem", |kind| {
        matches!(
            kind,
            StepKind::GrowFilesystemOnline { .. } | StepKind::ShrinkFilesystemOnline { .. }
        )
    })?;
    let phase = crate::app::execute::preflight::phase_for_step(plan, step_index);
    crate::app::execute::preflight::gate_for_step(
        platform,
        online.disk,
        plan,
        step_index,
        probe.as_ref(),
        None,
        phase,
    )?;
    let (native, tool) = online_tool_label(platform, program, &args);
    let base = online_intent(plan.identity(), &online, &tool);
    let intent = plan
        .bound_stage_intent(step_index, &base)
        .map_err(ExecError::InvalidPlan)?;
    session.begin_irreversible(attempt, plan.request_digest(), &intent)?;
    // 完成帧已在盘：写后核对与同步此前已完成，只做只读尺寸回读确认目标仍满足，
    // 再走提交/清理收尾，不重跑在线 resize 工具或载体。
    if session.irreversible_completed() {
        verify_online_size(platform, &online)?;
        let synced = if native { online.device } else { online.disk };
        let durable = super::super::write::sync_external_writer(platform, synced)?;
        session.commit(attempt, &durable).settle()?;
        return Ok(());
    }
    // 意图落盘与工具选择之后、真正 spawn 之前再缩小一次 TOCTOU 窗口；只读目标
    // 探针仍由本函数持有，不提前释放。几何闸必须再次覆盖独立 fs-only 的在线 grow，
    // 不能只复核挂载字符串与身份。
    let pre_spawn_recheck: Result<(), ExecError> = (|| {
        crate::app::execute::preflight::gate_for_step(
            platform,
            online.disk,
            plan,
            step_index,
            probe.as_ref(),
            None,
            phase,
        )?;
        verify_online(platform, plan, probe.as_ref())?;
        verify_online_device(platform, &online, step, probe.as_ref())
    })();
    if let Err(error) = pre_spawn_recheck {
        return Err(crate::app::execute::preflight::withdraw_unstarted_on_error(
            error,
            &mut session,
            attempt,
        ));
    }

    let result = if native {
        run_online_native(platform, &online, program, &args, attempt)
    } else {
        run_online_carrier(
            platform,
            &online,
            plan.identity(),
            total_bytes,
            planned_sector,
            attempt,
        )
    };
    match result {
        Ok(()) => {
            let synced = if native { online.device } else { online.disk };
            let durable = super::super::write::sync_external_writer(platform, synced)?;
            session.complete_irreversible(attempt, &durable)?;
            session.commit(attempt, &durable).settle()?;
            Ok(())
        }
        Err(OnlineToolFailure::Unstarted(error)) => {
            // 工具/来宾在启动阶段外失败：只有撤回凭据才允许把尝试退回未写；
            // 接手记录或未落盘记录保持原暴露，失败由归档判成待恢复。
            match session.discard_unstarted() {
                Ok(DiscardOutcome::Withdrawn(witness)) => attempt.note_withdrawn(witness),
                Ok(DiscardOutcome::KeptExisting | DiscardOutcome::NotPersisted) => {}
                Err(cleanup) => {
                    return Err(ExecError::WithContext {
                        primary: Box::new(error),
                        context: format!(
                            "the intent record could not be removed after the online tool \
                             did not start: {cleanup}"
                        ),
                    });
                }
            }
            Err(error)
        }
        Err(OnlineToolFailure::Started(error)) => Err(error),
    }
}

/// 在线外部步骤失败的阶段分类；由 `Launched` 直接决定，不查 `attempt` 暴露反推。
pub(super) enum OnlineToolFailure {
    Unstarted(ExecError),
    Started(ExecError),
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
    })?;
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
    // 只有已证明的 Mounted 事实可以进入设备绑定核对；其余分支一律视为身份变化。
    let Some(mounted) = facts.mounted() else {
        return Err(ExecError::IdentityChanged(
            "the mount point no longer resolves to the confirmed partition".to_owned(),
        ));
    };
    if mounted.device() != online.device
        || mounted.disk() != online.disk
        || mounted.partition() != online.partition
    {
        return Err(ExecError::IdentityChanged(
            "the mount point no longer resolves to the confirmed partition".to_owned(),
        ));
    }
    if disk.kind() != TargetKind::BlockDevice {
        return Ok(());
    }
    platform
        .verify_online_mount_device(mounted, disk.block_device_number())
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
    attempt: &mut ExecutionAttempt,
) -> Result<(), OnlineToolFailure> {
    match platform.run(program, args, crate::platform::TOOL_DEADLINE) {
        Launched::Unstarted(error) => Err(OnlineToolFailure::Unstarted(ExecError::from(error))),
        Launched::Started(run) => {
            // 工具已启动：目标字节可能已被改动；结局不明按写不确定记账。
            if matches!(run.outcome, ToolOutcome::Indeterminate(_)) {
                attempt.note_write_uncertain();
            } else {
                attempt.note_write_issued();
            }
            match run.outcome {
                ToolOutcome::Succeeded => {
                    verify_online_size(platform, online).map_err(OnlineToolFailure::Started)
                }
                ToolOutcome::Failed(_) | ToolOutcome::Indeterminate(_) => Err(
                    OnlineToolFailure::Started(ExecError::Postcondition(format!(
                        "{} {}: {}",
                        platform.tool_name(program),
                        run.outcome_text(),
                        run.stderr.trim()
                    ))),
                ),
            }
        }
    }
}

/// 在线扩缩之后回读：有只读探针的家族必须真的到位，其余族按"已写、待恢复"
/// 报告，而不是凭工具退出码当作成功。
pub(super) fn verify_online_size(
    platform: &dyn Platform,
    online: &Online<'_>,
) -> Result<(), ExecError> {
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
}
/// 本机没有在线工具时交给虚拟机载体；没有载体就按"不支持"拒绝，而不是照常尝试。
pub(super) fn run_online_carrier(
    platform: &dyn Platform,
    online: &Online<'_>,
    planned_identity: Fingerprint,
    known_len: u64,
    sector_size: u64,
    attempt: &mut ExecutionAttempt,
) -> Result<(), OnlineToolFailure> {
    use crate::platform::PlatformError;
    if online.shrink {
        return Err(OnlineToolFailure::Unstarted(ExecError::Unsupported(
            "online shrink needs the local btrfs tool; the VM carrier only grows".to_owned(),
        )));
    }
    let carrier = platform
        .carrier()
        .map_err(ExecError::from)
        .map_err(OnlineToolFailure::Unstarted)?;
    let Some(carrier) = carrier else {
        return Err(OnlineToolFailure::Unstarted(ExecError::Unsupported(
            format!(
                "no online grow tool for {} is available and no VM carrier is configured; install \
             the filesystem tools or set DISKEDIT_VM_BUNDLE",
                online.filesystem.as_str()
            ),
        )));
    };
    let request = online_carrier_request(online, planned_identity, known_len, sector_size);
    match carrier.online_grow(&request) {
        Launched::Unstarted(PlatformError::NotSupported(why)) => {
            Err(OnlineToolFailure::Unstarted(ExecError::Unsupported(why)))
        }
        Launched::Unstarted(error) => Err(OnlineToolFailure::Unstarted(ExecError::Platform(error))),
        Launched::Started(result) => {
            // 来宾已经启动过：目标可能已被改动，按"已写、待恢复"报告。
            attempt.note_write_issued();
            let report = result.map_err(|error| {
                OnlineToolFailure::Started(ExecError::Postcondition(error.to_string()))
            })?;
            match confirm_online_completion(platform, online, &report) {
                Ok(()) => Ok(()),
                Err(why) => Err(OnlineToolFailure::Started(ExecError::Postcondition(why))),
            }
        }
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
    use std::collections::VecDeque;
    use std::path::{Path, PathBuf};
    use std::sync::{Arc, Mutex};

    use diskedit_core::evidence::{Observation, Source};
    use diskedit_core::fs::{ContentKind, FsKind, ProgramKind, online_grow, profile};
    use diskedit_core::record::{self, FrameKind, RecordBody, length_generation};
    use diskedit_core::region::Region;
    use diskedit_core::table::TableSnapshot;

    use super::*;
    use crate::app::decide::{
        GeometryExpectation, OccupancyScope, OccupancySnapshot, Plan, WriteContext, confirm,
    };
    use crate::app::execute::{ExecutionState, FailureKind};
    use crate::app::observe::records::{RECORD_FILE, hex16};
    use crate::app::report::{exit, text};
    use crate::platform::testing::{FakePlatform, IDENTITY};
    use crate::platform::{
        IndeterminateReason, Launched, MountFacts, MountedFacts, Occupancy, PlatformError,
        ToolOutcome, ToolRun,
    };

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

    const ONLINE_BYTES: u64 = 8192;

    fn confirmed_online_plan(filesystem: FsKind) -> ConfirmedPlan {
        let region = Region::sized(0, ONLINE_BYTES).expect("在线区间");
        let snapshot =
            TableSnapshot::from_parts(vec![region], &[&vec![0x5Au8; ONLINE_BYTES as usize]]);
        let step = Step::new(
            StepKind::GrowFilesystemOnline {
                mount_point: PathBuf::from("/mnt"),
                device: PathBuf::from("/dev/sda1"),
                disk: PathBuf::from("/dev/sda"),
                partition: 1,
                filesystem,
                bytes: ONLINE_BYTES,
            },
            vec![region],
        );
        let context = WriteContext::new(
            snapshot,
            OccupancySnapshot {
                scope: OccupancyScope::Target,
                occupancy: Occupancy::Idle,
                partition: None,
                extra_partitions: Vec::new(),
            },
            GeometryExpectation::NotApplicable(512),
        );
        let plan = Plan::write(vec![step], IDENTITY.try_strong().expect("强身份"), context)
            .expect("在线计划可构造");
        confirm(
            plan,
            true,
            &Observation::known(IDENTITY, Source::new("test")),
        )
        .expect("在线计划可确认")
    }

    fn online_fake_platform() -> (Vec<u8>, FakePlatform) {
        let bytes = vec![0x5Au8; ONLINE_BYTES as usize];
        let mut platform = FakePlatform::with_target(bytes.clone()).with_occupancy(Occupancy::Idle);
        platform.mount_facts_reply = Some(MountFacts::Mounted(MountedFacts::new(
            PathBuf::from("/mnt"),
            PathBuf::from("/dev/sda1"),
            PathBuf::from("/dev/sda"),
            1,
        )));
        platform.kernel_geometry = Some((0, ONLINE_BYTES));
        (bytes, platform)
    }

    fn record_file_path() -> PathBuf {
        PathBuf::from("/state")
            .join("images")
            .join(hex16(IDENTITY))
            .join(RECORD_FILE)
    }

    fn assert_recovery_record_kept(
        platform: &FakePlatform,
        original_target: &[u8],
        original_frame_intent: Option<&[u8]>,
    ) {
        let files = platform.files.lock().unwrap();
        let bytes = files
            .get(&record_file_path())
            .expect("恢复记录文件必须留在记录位置")
            .clone();
        let decoded = record::decode(&bytes).expect("盘上记录可完整解码");
        if let Some(intent) = original_frame_intent {
            assert_eq!(
                decoded.frames[0].intent, intent,
                "接手的原始记录帧必须原样保留"
            );
        } else {
            assert!(
                decoded
                    .frames
                    .iter()
                    .any(|f| f.kind == FrameKind::Intent && f.irreversible && !f.completed),
                "盘上必须有未完成的不可逆意图帧：{decoded:?}"
            );
        }
        drop(files);
        assert_eq!(
            platform.target_bytes(),
            original_target,
            "目标字节必须逐字节不变"
        );
    }

    fn assert_partial_with_guidance(outcome: &crate::app::execute::Outcome, what: &str) {
        assert_eq!(
            outcome.state(),
            ExecutionState::NeedsRecovery,
            "{what}: {outcome:?}"
        );
        assert_eq!(
            outcome.failure(),
            Some(FailureKind::NeedsRecovery),
            "{what}"
        );
        let code = exit::exit_of(outcome);
        assert_eq!(code, exit::PARTIAL, "{what}: {outcome:?}");
        assert!(exit::is_partial(code));
        let guidance = text::recovery(outcome.reason().expect("待恢复必须给原因"));
        assert!(guidance.contains("diskedit undo"), "{what}: {guidance}");
        assert!(guidance.contains("diskedit release"), "{what}: {guidance}");
        assert!(!guidance.contains("IndeterminateReason"), "{guidance}");
        assert!(!guidance.contains("PlatformError"), "{guidance}");
    }

    #[test]
    fn real_online_executor_withdraws_fresh_record_when_carrier_never_starts() {
        let plan = confirmed_online_plan(FsKind::Ext);

        // 启动前能力不支持 -> fresh 意图记录撤回、盘上无记录文件、目标不变、exit 6。
        let (bytes, mut platform) = online_fake_platform();
        platform.tools_available = false;
        let queue = Arc::new(Mutex::new(VecDeque::from([Launched::Unstarted(
            PlatformError::not_supported("carrier block device fd was not opened with O_DIRECT"),
        )])));
        platform.carrier_replies = Some(Arc::clone(&queue));
        let outcome = crate::app::execute::filesystem::run_online(&platform, &plan);
        assert_eq!(outcome.state(), ExecutionState::Unwritten, "{outcome:?}");
        assert_eq!(outcome.failure(), Some(FailureKind::Unsupported));
        assert_eq!(exit::exit_of(&outcome), exit::UNSUPPORTED, "{outcome:?}");
        assert!(
            !platform
                .files
                .lock()
                .unwrap()
                .contains_key(&record_file_path()),
            "撤回成功后盘上记录文件必须消失"
        );
        assert_eq!(platform.target_bytes(), bytes);
        assert!(queue.lock().unwrap().is_empty(), "载体端口确实被调用过一次");

        // 启动前槽位占用 -> fresh 记录撤回、exit 4。
        let (bytes, mut platform) = online_fake_platform();
        platform.tools_available = false;
        platform.carrier_replies =
            Some(Arc::new(Mutex::new(VecDeque::from([Launched::Unstarted(
                PlatformError::not_applicable(
                    "another carrier request is already in progress for this target",
                ),
            )]))));
        let outcome = crate::app::execute::filesystem::run_online(&platform, &plan);
        assert_eq!(outcome.state(), ExecutionState::Unwritten, "{outcome:?}");
        assert_eq!(outcome.failure(), Some(FailureKind::FailedBeforeWrite));
        assert_eq!(exit::exit_of(&outcome), exit::ENVIRONMENT, "{outcome:?}");
        assert!(
            !platform
                .files
                .lock()
                .unwrap()
                .contains_key(&record_file_path())
        );
        assert_eq!(platform.target_bytes(), bytes);
    }

    #[test]
    fn real_online_executor_keeps_adopted_record_on_pre_start_failure() {
        let plan = confirmed_online_plan(FsKind::Ext);
        let (bytes, mut platform) = online_fake_platform();
        platform.tools_available = false;
        let adopted = record::encode(
            &RecordBody {
                target: IDENTITY,
                length_generation: length_generation(ONLINE_BYTES),
                plan_digest: plan.request_digest(),
            },
            &[record::Frame {
                seq: 0,
                kind: FrameKind::Intent,
                completed: false,
                irreversible: false,
                intent: b"earlier-stage-intent".to_vec(),
                regions: Vec::new(),
            }],
        )
        .expect("既有记录可编码");
        platform
            .files
            .lock()
            .unwrap()
            .insert(record_file_path(), adopted);
        platform.carrier_replies =
            Some(Arc::new(Mutex::new(VecDeque::from([Launched::Unstarted(
                PlatformError::not_supported("this host's target handle exposes no descriptor"),
            )]))));

        let outcome = crate::app::execute::filesystem::run_online(&platform, &plan);
        assert_partial_with_guidance(&outcome, "接手记录后载体启动前拒绝");
        assert_recovery_record_kept(&platform, &bytes, Some(b"earlier-stage-intent"));
    }

    #[test]
    fn real_online_executor_keeps_record_and_exit_five_after_start_failures() {
        let plan = confirmed_online_plan(FsKind::Ext);

        // 工具启动后超时 Indeterminate。
        let (bytes, platform) = online_fake_platform();
        platform.replies.lock().unwrap().push_back(ToolRun {
            outcome: ToolOutcome::Indeterminate(IndeterminateReason::TimedOut),
            stdout: String::new(),
            stderr: "resize timed out".to_owned(),
        });
        let outcome = crate::app::execute::filesystem::run_online(&platform, &plan);
        assert_partial_with_guidance(&outcome, "在线工具启动后超时");
        assert_recovery_record_kept(&platform, &bytes, None);

        // 来宾握手 IO/管道失败。
        let (bytes, mut platform) = online_fake_platform();
        platform.tools_available = false;
        platform.carrier_replies = Some(Arc::new(Mutex::new(VecDeque::from([Launched::Started(
            Err(PlatformError::io(
                Path::new("carrier-channel"),
                std::io::Error::new(std::io::ErrorKind::BrokenPipe, "guest pipe closed"),
            )),
        )]))));
        let outcome = crate::app::execute::filesystem::run_online(&platform, &plan);
        assert_partial_with_guidance(&outcome, "来宾握手管道失败");
        assert_recovery_record_kept(&platform, &bytes, None);

        // 来宾启动后 worker 摘要/版本不符（Started 内 NotSupported）也不得报不支持 6 或撤回。
        let (bytes, mut platform) = online_fake_platform();
        platform.tools_available = false;
        platform.carrier_replies = Some(Arc::new(Mutex::new(VecDeque::from([Launched::Started(
            Err(PlatformError::not_supported(
                "the running guest worker does not match the bundle's worker digest",
            )),
        )]))));
        let outcome = crate::app::execute::filesystem::run_online(&platform, &plan);
        assert_partial_with_guidance(&outcome, "来宾启动后摘要核对失败");
        assert_recovery_record_kept(&platform, &bytes, None);
    }

    fn arm_occupancy_change_after_intent_write(platform: &mut FakePlatform) {
        use std::sync::atomic::{AtomicBool, Ordering};

        let written = Arc::new(AtomicBool::new(false));
        let after = Arc::clone(&written);
        *platform.after_write_record.lock().unwrap() = Some(Arc::new(move || {
            after.store(true, Ordering::SeqCst);
        }));
        platform.attached_occupancy_hook = Some(Arc::new(move |_path, request| {
            if !matches!(request, crate::platform::OccupancyRequest::Target) {
                return None;
            }
            if written.load(Ordering::SeqCst) {
                Some(Occupancy::Used {
                    evidence: "holder appeared after the online intent record was written"
                        .to_owned(),
                })
            } else {
                Some(Occupancy::Idle)
            }
        }));
    }

    #[test]
    fn online_pre_spawn_recheck_refusal_withdraws_fresh_intent() {
        let plan = confirmed_online_plan(FsKind::Ext);
        let (bytes, mut platform) = online_fake_platform();
        arm_occupancy_change_after_intent_write(&mut platform);

        let outcome = crate::app::execute::filesystem::run_online(&platform, &plan);

        assert_eq!(outcome.state(), ExecutionState::Unwritten, "{outcome:?}");
        assert_eq!(outcome.failure(), Some(FailureKind::Refused), "{outcome:?}");
        assert_eq!(exit::exit_of(&outcome), exit::REFUSED, "{outcome:?}");
        assert!(
            !platform
                .files
                .lock()
                .unwrap()
                .contains_key(&record_file_path()),
            "pre-spawn 复核拒绝撤回 Fresh 意图后盘上不得留下记录文件"
        );
        assert_eq!(
            platform.target_bytes(),
            bytes,
            "工具未启动且被撤回时目标字节必须不变"
        );
        assert!(
            platform.calls().is_empty(),
            "pre-spawn 复核拒绝不得启动写工具：{:?}",
            platform.calls()
        );
    }

    #[test]
    fn online_pre_spawn_recheck_refusal_keeps_adopted_record() {
        let plan = confirmed_online_plan(FsKind::Ext);
        let (bytes, mut platform) = online_fake_platform();
        let adopted = record::encode(
            &RecordBody {
                target: IDENTITY,
                length_generation: length_generation(ONLINE_BYTES),
                plan_digest: plan.request_digest(),
            },
            &[record::Frame {
                seq: 0,
                kind: FrameKind::Intent,
                completed: false,
                irreversible: false,
                intent: b"earlier-stage-intent".to_vec(),
                regions: Vec::new(),
            }],
        )
        .expect("既有记录可编码");
        platform
            .files
            .lock()
            .unwrap()
            .insert(record_file_path(), adopted);
        arm_occupancy_change_after_intent_write(&mut platform);

        let outcome = crate::app::execute::filesystem::run_online(&platform, &plan);

        assert_partial_with_guidance(&outcome, "接手记录后在线 pre-spawn 复核拒绝");
        assert_recovery_record_kept(&platform, &bytes, Some(b"earlier-stage-intent"));
        assert!(
            platform.calls().is_empty(),
            "接手记录 pre-spawn 拒绝同样不得启动写工具：{:?}",
            platform.calls()
        );
    }
}
