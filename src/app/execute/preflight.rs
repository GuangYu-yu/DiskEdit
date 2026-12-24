//! 执行层唯一的写前重验闸。
//!
//! 判定几何、占用与表摘要都取自锁前快照；从判定到真正写目标字节之间目标可能被
//! 外部改动。每个会写目标字节的阶段都在自己的记录会话建好之后过闸：
//!
//! - `Phase::TableAndData`：身份、占用与旧分区偏移；调用点另行决定是否复核
//!   计划表摘要/几何。表原像登记后的写前闸只重核身份与占用；
//! - `Phase::ContentAfterTable`：身份与占用；表摘要与几何属于表前阶段。
//!   镜像分区按当前表重新定位后复核内容；
//! - `Phase::Recovery`：身份与占用；记录长度代次、写入区间与前像由记录链核对。
//!
//! 身份取自打开的句柄：设备事实身份必须得到强匹配；受控声明身份只在现场给不出
//! 可比对身份时继续有效，一旦给出强观测仍须匹配。任一项不成立都返回结构化
//! [`ExecError`]，调用方在尚未写过本阶段目标字节的位置归档。

use std::path::Path;

use diskedit_core::fingerprint::{Fingerprint, Strength};
use diskedit_core::record::Preimage;

use super::ExecError;
use super::attempt::ExecutionAttempt;
use super::transaction::{DiscardOutcome, RecordSession};
use crate::app::decide::ConfirmedPlan;
use crate::app::decide::admission::usage::UsageReading;
use crate::app::decide::{GeometryExpectation, OccupancyScope, StepKind};
use crate::app::observe::table::{self, ObserveError};
use crate::app::observe::{GeometryContext, PartitionUsageFacts, Probe};
use crate::platform::{Occupancy, Platform, PlatformError, TargetHandle};

/// 写前重验通过后铸造的凭据。
///
/// 只有本模块的闸入口能铸造；字段私有，类型不实现 `Clone` 与 `Copy`。写通道开启必须
/// 收下它，证明这次写入走过身份与占用复核。`identity` 是计划目标身份（与记录会话
/// 绑定身份核对）；`handle_rdev` 与 `handle_identity` 是过闸句柄自身的设备号与强身份
/// 见证（取不到强身份时不记身份见证），写通道据它们核对实际写入句柄就是过闸句柄。
pub struct GatePass {
    identity: Fingerprint,
    handle_rdev: Option<u64>,
    handle_identity: Option<Fingerprint>,
    /// 首次表窗口去掉本计划数据目标区间后的摘要，供长数据阶段后的表前复核。
    table_stamp_baseline: Option<[u8; 32]>,
    /// 首次完整核对时读回的表区，供紧接着的原像登记直接切取。
    table_preimage: Option<TablePreimage>,
}

/// 与摘要区间一一对应的一批表区字节。
///
/// 对外可命名，使禁止构造 `GatePass` 的编译契约只检查字段私有性；字段与构造
/// 入口仍只在执行模块内可见。
#[doc(hidden)]
pub struct TablePreimage {
    regions: Vec<diskedit_core::region::Region>,
    bytes: Vec<Vec<u8>>,
}

impl TablePreimage {
    /// 取一个完整写段的旧字节；写段必须被某个已核对区间完整覆盖。
    pub fn segment(&self, region: diskedit_core::region::Region) -> Result<&[u8], ExecError> {
        for (window, bytes) in self.regions.iter().zip(&self.bytes) {
            if !window.contains_region(region) {
                continue;
            }
            let start = usize::try_from(region.start() - window.start()).map_err(|_| {
                ExecError::InvalidPlan("a table region offset does not fit this host".to_owned())
            })?;
            let len = usize::try_from(region.len()).map_err(|_| {
                ExecError::InvalidPlan("a table region length does not fit this host".to_owned())
            })?;
            let end = start.checked_add(len).ok_or_else(|| {
                ExecError::InvalidPlan("a table region range overflows this host".to_owned())
            })?;
            return bytes.get(start..end).ok_or_else(|| {
                ExecError::InvalidPlan("a table segment exceeds its observed region".to_owned())
            });
        }
        Err(ExecError::InvalidPlan(format!(
            "table segment {}..{} is outside the verified snapshot regions",
            region.start(),
            region.end()
        )))
    }
}

impl GatePass {
    fn issue(
        plan: &ConfirmedPlan,
        handle: &dyn TargetHandle,
        table_stamp_baseline: Option<[u8; 32]>,
        table_preimage: Option<TablePreimage>,
    ) -> Self {
        Self {
            identity: plan.identity(),
            handle_rdev: handle.block_device_number(),
            handle_identity: handle
                .identity()
                .ok()
                .filter(|identity| identity.strength() == Strength::Strong),
            table_stamp_baseline,
            table_preimage,
        }
    }

    pub(super) fn table_stamp_baseline(&self) -> Option<[u8; 32]> {
        self.table_stamp_baseline
    }

    pub(super) fn take_table_preimage(&mut self) -> Option<TablePreimage> {
        self.table_preimage.take()
    }

    /// 闸复核过的目标身份。
    pub(crate) fn identity(&self) -> Fingerprint {
        self.identity
    }

    /// 核对写通道实际持有的句柄与过闸句柄见证一致；在任何写入之前调用。
    pub(super) fn verify_witnessed_handle(
        &self,
        handle: &dyn TargetHandle,
    ) -> Result<(), ExecError> {
        if let Some(expected_rdev) = self.handle_rdev
            && handle.block_device_number() != Some(expected_rdev)
        {
            return Err(ExecError::IdentityChanged(
                "the write handle's device number differs from the handle that passed the write gate"
                    .to_owned(),
            ));
        }
        if let Some(expected_identity) = self.handle_identity {
            let observed = handle.identity().map_err(|error| {
                ExecError::IdentityChanged(format!(
                    "the write handle cannot attest the identity witnessed by the write gate: {error}"
                ))
            })?;
            if !expected_identity.matches(observed) {
                return Err(ExecError::IdentityChanged(
                    "the write handle is not the object that passed the write gate".to_owned(),
                ));
            }
        }
        Ok(())
    }
}

#[cfg(test)]
impl GatePass {
    /// 测试用凭据：只供通道边界单测构造，不带句柄见证，生产路径一律走闸入口铸造。
    pub(crate) fn for_test() -> Self {
        Self {
            identity: Fingerprint::strong([0x42; 32]),
            handle_rdev: None,
            handle_identity: None,
            table_stamp_baseline: None,
            table_preimage: None,
        }
    }
}

/// 写前重验的统一入口。
///
/// 调用点必须是本次执行里"即将写目标字节"的那一步之前；分区几何的观察与
/// 字节换算只使用计划采集时保存的逻辑扇区。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Phase {
    /// 表或数据仍使用计划前的表与偏移。
    TableAndData,
    /// 表已由本计划提交，后续 FS/LVM/在线阶段使用新边界。
    ContentAfterTable,
    /// 记录链授权的恢复写入：核对身份与占用，表摘要和几何不属于此阶段。
    Recovery,
}

/// 表提交之后的内容步骤使用新边界；收缩等表前步骤仍按计划采集时的表与偏移核对。
pub(super) fn phase_for_step(plan: &ConfirmedPlan, step_index: usize) -> Phase {
    let table_committed = plan.steps().iter().enumerate().any(|(index, step)| {
        index < step_index && matches!(step.kind, crate::app::decide::StepKind::WriteTable { .. })
    });
    if table_committed {
        Phase::ContentAfterTable
    } else {
        Phase::TableAndData
    }
}

/// 恢复写入的写前闸：核对句柄身份、计划记录的占用快照，以及块设备的内核分区号集合。
pub(super) fn recovery_gate(
    platform: &dyn Platform,
    target: &Path,
    plan: &ConfirmedPlan,
    handle: &dyn TargetHandle,
) -> Result<GatePass, ExecError> {
    gate(platform, target, plan, handle, None, Phase::Recovery)
}

pub(super) fn gate(
    platform: &dyn Platform,
    target: &Path,
    plan: &ConfirmedPlan,
    handle: &dyn TargetHandle,
    _sector_size: Option<u64>,
    phase: Phase,
) -> Result<GatePass, ExecError> {
    gate_for_step_inner(platform, target, plan, None, handle, _sector_size, phase)
}

/// 内容步骤闸：除统一身份/占用外，表后扩容还核对当前表与内核的新几何。
///
/// `step_index` 必须是正在执行的 FS/PV 步骤，不能用计划里任意一个内容步骤代替。
pub(super) fn gate_for_step(
    platform: &dyn Platform,
    target: &Path,
    plan: &ConfirmedPlan,
    step_index: usize,
    handle: &dyn TargetHandle,
    _sector_size: Option<u64>,
    phase: Phase,
) -> Result<GatePass, ExecError> {
    gate_for_step_inner(
        platform,
        target,
        plan,
        Some(step_index),
        handle,
        _sector_size,
        phase,
    )
}

fn gate_for_step_inner(
    platform: &dyn Platform,
    target: &Path,
    plan: &ConfirmedPlan,
    step_index: Option<usize>,
    handle: &dyn TargetHandle,
    _sector_size: Option<u64>,
    phase: Phase,
) -> Result<GatePass, ExecError> {
    let table = (phase == Phase::TableAndData).then_some(PlanTableCheck {
        resumed_preimage: false,
        preimages: &[],
        baseline: None,
        data_regions: &[],
    });
    gate_inner(
        platform,
        plan,
        GateSubject {
            target,
            handle,
            step_index,
        },
        phase,
        table,
    )
}

/// 表前闸的快照复核选项。
pub(super) struct TablePreimageCheck<'a> {
    /// 记录中已有原像：用记录里的原像字节还原计划时刻的表区再核对计划摘要。
    pub resumed_preimage: bool,
    /// 记录中接手的表原像；`resumed_preimage` 为真时用于还原写前字节。
    pub preimages: &'a [Preimage],
    /// 首次完整复核时保存的掩码基线；`None` 表示直接核对计划完整 stamp。
    pub baseline: Option<[u8; 32]>,
    /// 本计划数据阶段会改写的目标区间；表段本身始终不被掩码。
    pub data_regions: &'a [diskedit_core::region::Region],
}

/// 用记录里的写前字节替换摘要窗口中被原像覆盖的部分，其余字节保持当前盘面。
fn reconstruct_stamp_bytes(
    expected: &diskedit_core::table::TableSnapshot,
    current: &[Vec<u8>],
    preimages: &[Preimage],
) -> Vec<Vec<u8>> {
    let mut restored = current.to_vec();
    for (window, bytes) in expected.regions().iter().zip(restored.iter_mut()) {
        for preimage in preimages {
            let Ok(region) = diskedit_core::region::Region::sized(preimage.offset, preimage.len)
            else {
                continue;
            };
            if window.end() <= region.start() || region.end() <= window.start() {
                continue;
            }
            let start = window.start().max(region.start());
            let end = window.end().min(region.end());
            let Ok(from) = usize::try_from(start - window.start()) else {
                continue;
            };
            let Ok(to) = usize::try_from(end - window.start()) else {
                continue;
            };
            let Some(source) = usize::try_from(start - region.start()).ok() else {
                continue;
            };
            let Some(source_end) = source.checked_add(to - from) else {
                continue;
            };
            if to > bytes.len() || source_end > preimage.data.len() {
                continue;
            }
            bytes[from..to].copy_from_slice(&preimage.data[source..source_end]);
        }
    }
    restored
}

/// 读表区当前字节作为原像之前的表阶段闸。
///
/// 新事务核对计划旧 stamp 与几何。接手已有表原像时，当前表可能是完整后像或撕裂
/// 形态；闸把记录原像里的写前字节替换回当前表区，再与计划时刻的完整摘要比对，
/// 使写段之外的字节（如保护 MBR、未写表扇区）仍受同一份计划摘要约束。
pub(super) fn table_before_preimage_gate(
    platform: &dyn Platform,
    target: &Path,
    plan: &ConfirmedPlan,
    handle: &dyn TargetHandle,
    _sector_size: Option<u64>,
    check: TablePreimageCheck<'_>,
) -> Result<GatePass, ExecError> {
    let table = Some(PlanTableCheck {
        resumed_preimage: check.resumed_preimage,
        preimages: check.preimages,
        baseline: check.baseline,
        data_regions: check.data_regions,
    });
    gate_inner(
        platform,
        plan,
        GateSubject {
            target,
            handle,
            step_index: None,
        },
        Phase::TableAndData,
        table,
    )
}

/// 原像登记后、真正写第一笔表字节前再次核对身份、占用与表快照。
///
/// 登记窗口内的外部改动同样挡在写盘之前；已有续跑原像时仍按记录原像还原写前
/// 表区后与计划摘要比对。
pub(super) fn table_before_write_gate(
    platform: &dyn Platform,
    target: &Path,
    plan: &ConfirmedPlan,
    handle: &dyn TargetHandle,
    check: Option<TablePreimageCheck<'_>>,
) -> Result<GatePass, ExecError> {
    let table = check.map(|check| PlanTableCheck {
        resumed_preimage: check.resumed_preimage,
        preimages: check.preimages,
        baseline: check.baseline,
        data_regions: check.data_regions,
    });
    gate_inner(
        platform,
        plan,
        GateSubject {
            target,
            handle,
            step_index: None,
        },
        Phase::TableAndData,
        table,
    )
}

struct GateSubject<'a> {
    target: &'a Path,
    handle: &'a dyn TargetHandle,
    step_index: Option<usize>,
}

/// 表/数据阶段需要执行的计划表复核。
struct PlanTableCheck<'a> {
    resumed_preimage: bool,
    preimages: &'a [Preimage],
    baseline: Option<[u8; 32]>,
    data_regions: &'a [diskedit_core::region::Region],
}

fn gate_inner(
    platform: &dyn Platform,
    plan: &ConfirmedPlan,
    subject: GateSubject<'_>,
    phase: Phase,
    table: Option<PlanTableCheck<'_>>,
) -> Result<GatePass, ExecError> {
    let GateSubject {
        target,
        handle,
        step_index,
    } = subject;
    verify_identity(plan, handle)?;
    verify_occupancy(platform, target, plan, handle, phase)?;
    let (table_stamp_baseline, table_preimage) =
        check_table_expectation(platform, target, plan, handle, step_index, phase, table)?;
    Ok(GatePass::issue(
        plan,
        handle,
        table_stamp_baseline,
        table_preimage,
    ))
}

/// 表摘要与表几何复核；闸入口与 spawn 前复核共用同一实现。
///
/// 只有内容步骤（`step_index` 为 `Some`）在 `TableAlreadySatisfied` 下跳过计划表
/// 摘要；表级闸（`step_index` 为 `None`）始终核对 `expected_stamp`。
fn check_table_expectation(
    platform: &dyn Platform,
    target: &Path,
    plan: &ConfirmedPlan,
    handle: &dyn TargetHandle,
    step_index: Option<usize>,
    phase: Phase,
    table: Option<PlanTableCheck<'_>>,
) -> Result<(Option<[u8; 32]>, Option<TablePreimage>), ExecError> {
    let mut table_stamp_baseline = None;
    let mut table_preimage = None;
    if let Some(check) = table {
        let context = plan.context().ok_or_else(|| {
            ExecError::InvalidPlan("a target-writing plan carries no write-time context".to_owned())
        })?;
        let content_resume_step = step_index.is_some()
            && matches!(
                context.geometry(),
                GeometryExpectation::TableAlreadySatisfied(..)
            );
        if !content_resume_step {
            let expected = expected_stamp(context.stamp())?;
            let holes = stamp_holes(plan, check.data_regions);
            let current = read_stamp_bytes(handle, expected.regions())?;
            if check.resumed_preimage {
                let restored = reconstruct_stamp_bytes(expected, &current, check.preimages);
                let (full, masked) = stamp_digests(expected.regions(), &restored, &holes);
                let holes_overlap_stamp = holes.iter().any(|hole| {
                    expected
                        .regions()
                        .iter()
                        .any(|window| hole.start() < window.end() && window.start() < hole.end())
                });
                if !holes_overlap_stamp {
                    if full != expected.digest() {
                        return Err(ExecError::IdentityChanged(
                            "the target table bytes outside the recorded preimages changed after \
                             the plan was made"
                                .to_owned(),
                        ));
                    }
                } else {
                    match check.baseline {
                        Some(baseline) if masked != baseline => {
                            return Err(ExecError::IdentityChanged(
                                "the partition table changed during data relocation".to_owned(),
                            ));
                        }
                        Some(_) => {}
                        None => {
                            return Err(ExecError::IdentityChanged(
                                "the resumed table cannot be verified while data writes overlap \
                                 its stamp windows; run undo, replay, or release first"
                                    .to_owned(),
                            ));
                        }
                    }
                }
                table_stamp_baseline = Some(masked);
            } else {
                let (full, masked) = stamp_digests(expected.regions(), &current, &holes);
                match check.baseline {
                    Some(baseline) if masked != baseline => {
                        return Err(ExecError::IdentityChanged(
                            "the partition table changed during data relocation".to_owned(),
                        ));
                    }
                    None if full != expected.digest() => {
                        return Err(ExecError::IdentityChanged(
                            "the target bytes changed after the plan was made".to_owned(),
                        ));
                    }
                    None => {
                        table_preimage = Some(TablePreimage {
                            regions: expected.regions().to_vec(),
                            bytes: current,
                        });
                    }
                    Some(_) => {}
                }
                table_stamp_baseline = Some(masked);
            }
        }
        // 续跑时重建后的完整摘要已证明写前表区等于计划时刻字节，几何随之成立；
        // 当前盘面可能是撕裂形态，不再按计划几何读实际表。
        if !check.resumed_preimage {
            verify_geometry(context.geometry(), handle)?;
        }
        if matches!(
            context.geometry(),
            GeometryExpectation::TableAlreadySatisfied(..)
        ) {
            if let Some(index) = step_index {
                let expected = content_geometry(plan, index)?;
                verify_content_after_table(
                    platform,
                    target,
                    plan,
                    handle,
                    &expected,
                    planned_sector_size(plan)?,
                )?;
            } else {
                verify_kernel_content_view(platform, target, plan)?;
            }
        } else if let Some(index) = step_index {
            let expected = content_geometry(plan, index)?;
            verify_online_grow_kernel_view(platform, plan, &expected)?;
        }
    } else if phase == Phase::ContentAfterTable {
        if plan.context().is_none() {
            return Err(ExecError::InvalidPlan(
                "a content phase carries no occupancy snapshot".to_owned(),
            ));
        }
        if let Some(index) = step_index {
            let geometry = content_geometry(plan, index)?;
            verify_content_after_table(
                platform,
                target,
                plan,
                handle,
                &geometry,
                planned_sector_size(plan)?,
            )?;
        }
    }
    Ok((table_stamp_baseline, table_preimage))
}

/// 内容句柄（分区或自有 loop 节点）自身的占用必须为已知空闲。
///
/// 对句柄对应的块设备探测 `OccupancyRequest::Target`，不探测镜像 backing 文件，
/// 因此 DiskEdit 自己建立的 loop 映射不会被当成镜像占用。
fn verify_content_handle_occupancy(
    platform: &dyn crate::platform::OccupancyProbe,
    device_path: &Path,
    handle: &dyn TargetHandle,
) -> Result<(), ExecError> {
    let occupancy = Probe::from_result(
        platform.occupancy_attached_to(
            device_path,
            handle,
            crate::platform::OccupancyRequest::Target,
        ),
        "the content device usage",
    );
    if !probe_is_idle(&occupancy) {
        return Err(ExecError::IdentityChanged(format!(
            "the content device {} is in use or its usage is unknown before writing",
            device_path.display()
        )));
    }
    Ok(())
}

/// mkfs 擦除前的句柄闸：核验即将交给写通道的句柄并铸造带该句柄见证的 [`GatePass`]。
///
/// `pass.identity()` 保持计划目标身份供会话绑定核对；分区或 loop 句柄自身身份与整盘
/// 身份不同，因此这里按 loop 绑定或分区节点 rdev 绑定句柄，而不拿整盘计划身份去要求
/// 分区句柄自证。句柄长度必须覆盖擦除区间，句柄对应内容必须已知空闲。
pub(super) fn content_write_pass(
    platform: &dyn Platform,
    target: &Path,
    plan: &ConfirmedPlan,
    device: &super::filesystem::Device,
    region: diskedit_core::region::Region,
    expected_disk_rdev: Option<u64>,
    handle: &dyn TargetHandle,
) -> Result<GatePass, ExecError> {
    if handle.len() < region.len() {
        return Err(ExecError::IdentityChanged(format!(
            "the opened content write handle is {} bytes, shorter than the authorized {}-byte range",
            handle.len(),
            region.len()
        )));
    }
    if handle.block_device_number() != device.verified_rdev() {
        return Err(ExecError::IdentityChanged(
            "the opened content write handle's device number differs from the verified content node"
                .to_owned(),
        ));
    }
    if let Some(binding) = device.loop_binding() {
        platform
            .verify_loop_binding(
                binding,
                target,
                plan.identity(),
                region.start(),
                region.len(),
            )
            .map_err(ExecError::from)?;
    } else if device.partition() == 0 {
        verify_identity(plan, handle)?;
    } else {
        let verified = platform
            .open_verified_partition(
                target,
                expected_disk_rdev,
                device.partition(),
                region.start(),
                region.len(),
            )
            .map_err(ExecError::from)?;
        if verified != device.device() {
            return Err(ExecError::IdentityChanged(
                "the verified partition node path changed before content erasure".to_owned(),
            ));
        }
    }
    verify_content_handle_occupancy(platform, device.device(), handle)?;
    Ok(GatePass::issue(plan, handle, None, None))
}

/// 外部内容写工具启动前的复核：落不可逆意图之后、spawn 之前缩小现场变化窗口。
///
/// 复核在任何内容字节写入与任何写工具启动之前进行；若拒绝且记录是本会话新建、
/// 尚未写目标字节，则撤回这份未启动意图并退回写前状态。接手已有记录只保留记录
/// 报错，不撤回别人的记录。
/// spawn 前复核消费的现场句柄、设备视图与区间。
pub(super) struct SpawnRecheck<'a> {
    pub target: &'a Path,
    pub step_index: usize,
    pub probe: &'a dyn TargetHandle,
    pub device: &'a super::filesystem::Device,
    pub region: diskedit_core::region::Region,
    pub phase: Phase,
}

pub(super) fn recheck_content_step_before_spawn(
    platform: &dyn Platform,
    plan: &ConfirmedPlan,
    subject: SpawnRecheck<'_>,
    session: &mut RecordSession<'_>,
    attempt: &mut ExecutionAttempt,
) -> Result<(), ExecError> {
    let Err(error) = recheck_content_step_inner(platform, plan, &subject) else {
        return Ok(());
    };
    match session.discard_unstarted() {
        Ok(DiscardOutcome::Withdrawn(witness)) => attempt.note_withdrawn(witness),
        Ok(DiscardOutcome::KeptExisting | DiscardOutcome::NotPersisted) => {}
        Err(cleanup) => {
            return Err(ExecError::WithContext {
                primary: Box::new(error),
                context: format!(
                    "the intent record could not be withdrawn after the pre-spawn recheck refused: {cleanup}"
                ),
            });
        }
    }
    Err(error)
}

fn recheck_content_step_inner(
    platform: &dyn Platform,
    plan: &ConfirmedPlan,
    subject: &SpawnRecheck<'_>,
) -> Result<(), ExecError> {
    if let Some(binding) = subject.device.loop_binding() {
        // 镜像分区走自有 loop：整盘 `reprobe` 会把自有 loop 报成镜像占用，因此改为核对
        // backing 身份、loop 绑定、loop 节点自身占用，并在整盘句柄上核对表摘要与几何。
        verify_identity(plan, subject.probe)?;
        platform
            .verify_loop_binding(
                binding,
                subject.target,
                plan.identity(),
                subject.region.start(),
                subject.region.len(),
            )
            .map_err(ExecError::from)?;
        let content_handle = platform
            .open_target_read_only(subject.device.device())
            .map_err(ExecError::from)?;
        if let Some(expected_rdev) = subject.device.verified_rdev()
            && content_handle.block_device_number() != Some(expected_rdev)
        {
            return Err(ExecError::IdentityChanged(
                "the loop node reopened for occupancy probing differs from the verified loop node"
                    .to_owned(),
            ));
        }
        verify_content_handle_occupancy(
            platform,
            subject.device.device(),
            content_handle.as_ref(),
        )?;
        let table = (subject.phase == Phase::TableAndData).then_some(PlanTableCheck {
            resumed_preimage: false,
            preimages: &[],
            baseline: None,
            data_regions: &[],
        });
        check_table_expectation(
            platform,
            subject.target,
            plan,
            subject.probe,
            Some(subject.step_index),
            subject.phase,
            table,
        )?;
        return Ok(());
    }
    gate_for_step(
        platform,
        subject.target,
        plan,
        subject.step_index,
        subject.probe,
        None,
        subject.phase,
    )?;
    Ok(())
}

/// 句柄自证身份必须与计划身份相符。
///
/// `Attested` 计划要求句柄给出强身份，`NotSupported`、`Unusable` 与 `None` 一律
/// 拒绝。`Declared` 计划沿用 [`Fingerprint::accepts`]：这些不可比观测表示现场仍
/// 无法自证，受控声明名可以继续作为记录与占用命名空间；一旦给出强观测，仍须与
/// 声明来源及字节完全匹配。这里比较的是句柄给出的实际指纹，不比较来源标签。
pub(super) fn verify_identity(
    plan: &ConfirmedPlan,
    handle: &dyn TargetHandle,
) -> Result<(), ExecError> {
    let planned = plan.identity();
    let declared = planned.is_declared();
    let observed = match handle.identity() {
        Ok(observed) => Some(observed),
        Err(PlatformError::NotSupported(_)) if declared => None,
        Err(PlatformError::NotSupported(why)) => {
            return Err(ExecError::IdentityChanged(format!(
                "the open handle cannot attest the target identity: {why}"
            )));
        }
        Err(error) => {
            return Err(ExecError::IdentityChanged(format!(
                "the open handle cannot attest the target identity: {error}"
            )));
        }
    };
    let Some(observed) = observed else {
        return if planned.accepts(None) {
            Ok(())
        } else {
            Err(ExecError::IdentityChanged(
                "the open handle gives no comparable target identity; the write is refused"
                    .to_owned(),
            ))
        };
    };
    if observed.strength() != Strength::Strong && !declared {
        return Err(ExecError::IdentityChanged(
            "the open handle gives no comparable target identity; the write is refused".to_owned(),
        ));
    }
    if observed.strength() != Strength::Strong {
        // 不可比指纹不参与强身份匹配；`accepts` 对它与 `None` 的处理相同，
        // 均只允许受控声明身份。
        if planned.accepts(Some(observed)) {
            return Ok(());
        }
        return Err(ExecError::IdentityChanged(
            "the open handle gives no comparable target identity; the write is refused".to_owned(),
        ));
    }
    if planned.accepts(Some(observed)) {
        return Ok(());
    }
    Err(ExecError::IdentityChanged(
        "the open handle is not the object the plan was made for".to_owned(),
    ))
}

fn expected_stamp(
    stamp: &crate::app::decide::plan::TableStamp,
) -> Result<&diskedit_core::table::TableSnapshot, ExecError> {
    match stamp {
        crate::app::decide::plan::TableStamp::Sampled(stamp) => Ok(stamp),
        crate::app::decide::plan::TableStamp::Unavailable(why) => Err(ExecError::InvalidPlan(
            format!("a plan that writes table/data regions has no usable table stamp: {why}"),
        )),
    }
}

/// 数据目标中真正可能改变 stamp 窗口的部分；所有表写段始终排除在掩码之外。
fn stamp_holes(
    plan: &ConfirmedPlan,
    data_regions: &[diskedit_core::region::Region],
) -> Vec<diskedit_core::region::Region> {
    use diskedit_core::region::RegionSet;

    let table_regions = plan
        .steps()
        .iter()
        .filter_map(|step| {
            if let crate::app::decide::StepKind::WriteTable { segments, .. } = &step.kind {
                Some(segments)
            } else {
                None
            }
        })
        .flatten()
        .map(|segment| segment.region);
    let data = RegionSet::from_regions(data_regions.iter().copied());
    let table = RegionSet::from_regions(table_regions);
    data.difference(&table).iter().collect()
}

/// 按计划携带的区间各读一次，保持观察时的区间边界与摘要顺序。
fn read_stamp_bytes(
    handle: &dyn TargetHandle,
    regions: &[diskedit_core::region::Region],
) -> Result<Vec<Vec<u8>>, ExecError> {
    regions
        .iter()
        .map(|region| {
            read_stamp_part(handle, region.start(), region.len()).map_err(|error| {
                ExecError::IdentityChanged(format!(
                    "the partition table cannot be read at {}..{}: {error}",
                    region.start(),
                    region.end()
                ))
            })
        })
        .collect()
}

/// 同时给出完整摘要与排除数据目标后的摘要。
fn stamp_digests(
    regions: &[diskedit_core::region::Region],
    bytes_by_region: &[Vec<u8>],
    holes: &[diskedit_core::region::Region],
) -> ([u8; 32], [u8; 32]) {
    use diskedit_core::table::stamp::table_stamp;

    let full_refs: Vec<&[u8]> = bytes_by_region.iter().map(Vec::as_slice).collect();
    let full = table_stamp(&full_refs);

    let mut masked_parts = Vec::new();
    for (window, bytes) in regions.iter().zip(bytes_by_region) {
        let mut cursor = window.start();
        for hole in holes {
            if hole.end() <= cursor || hole.start() >= window.end() {
                continue;
            }
            let start = cursor.max(hole.start());
            let end = window.end().min(hole.end());
            if cursor < start {
                push_stamp_fragment(&mut masked_parts, window, bytes, cursor, start);
            }
            cursor = cursor.max(end);
        }
        if cursor < window.end() {
            push_stamp_fragment(&mut masked_parts, window, bytes, cursor, window.end());
        }
    }
    let masked_refs: Vec<&[u8]> = masked_parts.iter().map(Vec::as_slice).collect();
    (full, table_stamp(&masked_refs))
}

fn push_stamp_fragment(
    parts: &mut Vec<Vec<u8>>,
    window: &diskedit_core::region::Region,
    bytes: &[u8],
    start: u64,
    end: u64,
) {
    let from = usize::try_from(start - window.start()).expect("窗口偏移适合 usize");
    let to = usize::try_from(end - window.start()).expect("窗口偏移适合 usize");
    parts.push(bytes[from..to].to_vec());
}

fn read_stamp_part(handle: &dyn TargetHandle, offset: u64, len: u64) -> Result<Vec<u8>, ExecError> {
    let len = usize::try_from(len).map_err(|_| {
        ExecError::InvalidPlan("a table stamp window does not fit this host".to_owned())
    })?;
    let mut bytes = vec![0u8; len];
    let mut filled = 0;
    while filled < len {
        let read = handle
            .read_at(offset + filled as u64, &mut bytes[filled..])
            .map_err(ExecError::from)?;
        if read == 0 {
            return Err(ExecError::Io(format!(
                "table stamp read ended early at {}",
                offset + filled as u64
            )));
        }
        filled += read;
    }
    Ok(bytes)
}

/// 表后内容阶段沿用计划几何携带的扇区；没有扇区上下文的恢复计划再从表步取同一值。
pub(super) fn planned_sector_size(plan: &ConfirmedPlan) -> Result<u64, ExecError> {
    if let Some(context) = plan.context() {
        let sector = context.geometry().sector_size();
        if sector != 0 {
            return Ok(sector);
        }
    }
    plan.steps()
        .iter()
        .find_map(|step| {
            if let StepKind::WriteTable { segment_size, .. } = &step.kind
                && *segment_size != 0
            {
                Some(*segment_size)
            } else {
                None
            }
        })
        .ok_or_else(|| {
            ExecError::InvalidPlan(
                "the content phase has no planned logical sector size".to_owned(),
            )
        })
}

fn observe_planned_table(
    handle: &dyn TargetHandle,
    planned_sector: u64,
) -> Result<crate::app::observe::table::TableView, ExecError> {
    if planned_sector == 0 {
        return Err(ExecError::InvalidPlan(
            "the planned table has no logical sector size".to_owned(),
        ));
    }
    let geometry = GeometryContext::planned(planned_sector)
        .map_err(|error| ExecError::InvalidPlan(error.to_string()))?;
    let observed = match table::observe(handle, &geometry) {
        Ok(observed) => observed,
        Err(ObserveError::Platform(error)) => return Err(ExecError::from(error)),
        Err(ObserveError::AmbiguousSector { .. }) => {
            return Err(ExecError::IdentityChanged(
                "the partition table geometry is ambiguous under the planned sector size"
                    .to_owned(),
            ));
        }
    };
    let observed_sector = observed.view.sector_size().ok_or_else(|| {
        ExecError::IdentityChanged("the current table does not expose its sector size".to_owned())
    })?;
    if observed_sector != planned_sector {
        return Err(ExecError::IdentityChanged(format!(
            "the partition table is read with {observed_sector}-byte sectors, not the planned \
             {planned_sector}-byte geometry"
        )));
    }
    Ok(observed.view)
}

/// 重读分区表，逐个核对计划记录的受影响分区起点与长度。
fn verify_geometry(
    expectation: &GeometryExpectation,
    handle: &dyn TargetHandle,
) -> Result<(), ExecError> {
    let (planned_sector, expected_geometry) = match expectation {
        GeometryExpectation::Compare(sector_size, geometry)
        | GeometryExpectation::TableAlreadySatisfied(sector_size, geometry) => {
            (*sector_size, geometry)
        }
        // 新表没有旧表项可比；不要求当前表为 `None`，整表摘要已覆盖任何外部改动。
        GeometryExpectation::NewTable(_) | GeometryExpectation::NotApplicable(_) => return Ok(()),
    };
    let view = observe_planned_table(handle, planned_sector)?;
    let sector_size = planned_sector;
    for expected in expected_geometry {
        let found = view.find(expected.number).ok_or_else(|| {
            ExecError::IdentityChanged(format!(
                "partition {} is no longer in the partition table",
                expected.number
            ))
        })?;
        let bytes = expected
            .sectors
            .checked_mul(sector_size)
            .ok_or_else(|| ExecError::InvalidPlan("the planned geometry overflows".to_owned()))?;
        if found.first_lba != expected.start_lba || found.bytes != bytes {
            return Err(ExecError::IdentityChanged(format!(
                "partition {} moved or changed size after planning",
                expected.number
            )));
        }
    }
    Ok(())
}

fn content_geometry(
    plan: &ConfirmedPlan,
    index: usize,
) -> Result<crate::app::decide::plan::step::ContentGeometry, ExecError> {
    let step = plan.steps().get(index).ok_or_else(|| {
        ExecError::InvalidPlan("the content step index is outside the plan".to_owned())
    })?;
    step.content_geometry()
        .ok_or_else(|| {
            ExecError::InvalidPlan("the gated step is not an FS/PV content step".to_owned())
        })?
        .map_err(ExecError::InvalidPlan)
}

/// 表已提交后的内容阶段：按当前步骤自己的区间重定位，并证明所需内核视图。
///
/// 独立 mkfs/set 若与表写组合，只要求当前表仍给出同一起点和已声明的完整区域；
/// 它们不要求该区域等于“新分区终点”。扩容、swap 重建与 LVM grow 则要求区域
/// 等于步骤声明的新长度。收缩不会进入这个阶段，因此不会拿新表几何误套旧设备。
fn verify_content_after_table(
    platform: &dyn Platform,
    target: &Path,
    plan: &ConfirmedPlan,
    handle: &dyn TargetHandle,
    expected: &crate::app::decide::plan::step::ContentGeometry,
    planned_sector: u64,
) -> Result<(), ExecError> {
    let view = observe_planned_table(handle, planned_sector)?;
    let found = view.find(expected.partition).ok_or_else(|| {
        ExecError::IdentityChanged(format!(
            "partition #{} is no longer in the current table before the content phase",
            expected.partition
        ))
    })?;
    if found.base_bytes != expected.start || found.bytes != expected.len {
        return Err(ExecError::IdentityChanged(format!(
            "partition #{} current table geometry {}+{} does not match the authorized content range {}+{}; \
             no filesystem/PV tool was started",
            expected.partition, found.base_bytes, found.bytes, expected.start, expected.len
        )));
    }
    if !expected.grows_into_table {
        return Ok(());
    }
    let online = plan.steps().iter().find_map(|step| step.kind.online_disk());
    let needs_kernel = online.is_some()
        || platform.path_kind(target) == crate::platform::TargetKind::BlockDevice
        || plan.steps().iter().any(|step| {
            matches!(
                step.kind,
                crate::app::decide::StepKind::RefreshKernelView { .. }
            )
        });
    if !needs_kernel {
        return Ok(());
    }
    verify_kernel_partition_now(
        platform,
        online.unwrap_or(target),
        expected.partition,
        expected.start,
        expected.len,
    )
}

/// 独立在线 fs-only 没有 WriteTable，也使用 `Compare` 几何；表可能已经由别的
/// 事务提交，因此不能因计划里没有表写就跳过内核新长度复核。只约束在线 grow，
/// 在线 shrink 与其他内容仍走各自的既有顺序和几何规则。
fn verify_online_grow_kernel_view(
    platform: &dyn Platform,
    plan: &ConfirmedPlan,
    expected: &crate::app::decide::plan::step::ContentGeometry,
) -> Result<(), ExecError> {
    if !expected.grows_into_table {
        return Ok(());
    }
    let Some(disk) = plan.steps().iter().find_map(|step| step.kind.online_disk()) else {
        return Ok(());
    };
    verify_kernel_partition_now(
        platform,
        disk,
        expected.partition,
        expected.start,
        expected.len,
    )
}

/// 严格读取一个内核子分区的当前字节起点与长度。
///
/// 在线 `BLKPG` 返回后与 FS/PV 写前闸共用这一入口；`Err`、缺节点和几何不符
/// 都不能折叠成“已同步”。错误文案明确内容工具尚未启动。
pub(super) fn verify_kernel_partition_now<P: crate::platform::MountControl + ?Sized>(
    platform: &P,
    disk: &Path,
    partition: u32,
    start: u64,
    len: u64,
) -> Result<(), ExecError> {
    let observed = platform
        .kernel_partition(disk, partition)
        .map_err(|error| {
            ExecError::KernelUnsynced(kernel_geometry_mismatch(
                partition,
                format!("the kernel partition cannot be re-read: {error}"),
            ))
        })?;
    match observed {
        Some((observed_start, observed_len)) if observed_start == start && observed_len == len => {
            Ok(())
        }
        _ => Err(ExecError::KernelUnsynced(kernel_geometry_mismatch(
            partition,
            "the kernel still exposes stale geometry".to_owned(),
        ))),
    }
}

/// 所有内核几何错误共用的中性事实。这里不能声称当前表或写后表已提交：
/// 独立 fs-only 也会经过同一读取与比较，表后上下文只能由归档外层补充。
fn kernel_geometry_mismatch(partition: u32, detail: String) -> String {
    format!(
        "the current table and kernel geometry disagree for partition #{partition}: {detail}; \
         no filesystem/PV tool was started; synchronize the kernel partition view and rerun"
    )
}

/// 内容-only 续跑在启动 FS/PV 前再证明一次内核视图；离线镜像没有内核分区节点。
fn verify_kernel_content_view(
    platform: &dyn Platform,
    target: &Path,
    plan: &ConfirmedPlan,
) -> Result<(), ExecError> {
    let online = plan.steps().iter().find_map(|step| step.kind.online_disk());
    if online.is_none() && platform.path_kind(target) != crate::platform::TargetKind::BlockDevice {
        return Ok(());
    }
    let (sector_size, expected) = match plan.context().map(|context| context.geometry()) {
        Some(GeometryExpectation::TableAlreadySatisfied(sector_size, geometry)) => {
            (*sector_size, geometry)
        }
        _ => return Ok(()),
    };
    for partition in expected {
        let disk = online.unwrap_or(target);
        let observed = platform
            .kernel_partition(disk, partition.number)
            .map_err(|error| {
                ExecError::KernelUnsynced(kernel_geometry_mismatch(
                    partition.number,
                    format!("the kernel partition cannot be re-read: {error}"),
                ))
            })?;
        let sectors = partition.sectors;
        let expected_bytes = sectors.checked_mul(sector_size).ok_or_else(|| {
            ExecError::InvalidPlan("the planned kernel partition length overflows".to_owned())
        })?;
        match observed {
            Some((start, len))
                if start == partition.start_lba.saturating_mul(sector_size)
                    && len == expected_bytes => {}
            _ => {
                return Err(ExecError::KernelUnsynced(kernel_geometry_mismatch(
                    partition.number,
                    "the kernel still exposes stale geometry".to_owned(),
                )));
            }
        }
    }
    Ok(())
}

/// 按计划记录的探测范围重探占用，任何 `Unknown` 或与快照不符都拒绝。
///
/// 与判定层同一套三态语义：`Unknown` 不能当作空闲；只有重探结论与快照逐项相等
/// 才继续。分区挂载、swap 与分区设备占用一并复核。`Phase::Recovery` 下块设备还要求
/// 当前内核分区号集合与快照记录的分区号集合完全一致。
pub(super) fn verify_occupancy(
    platform: &dyn Platform,
    target: &Path,
    plan: &ConfirmedPlan,
    handle: &dyn TargetHandle,
    phase: Phase,
) -> Result<(), ExecError> {
    let Some(context) = plan.context() else {
        return Err(ExecError::InvalidPlan(
            "a target-writing plan carries no occupancy snapshot".to_owned(),
        ));
    };
    let snapshot = context.occupancy();
    let online_plan = plan.steps().iter().any(|step| {
        matches!(
            step.kind,
            crate::app::decide::StepKind::GrowFilesystemOnline { .. }
                | crate::app::decide::StepKind::ShrinkFilesystemOnline { .. }
        )
    });
    let observed = reprobe(platform, target, handle, snapshot.scope.clone()).map_err(|error| {
        ExecError::IdentityChanged(format!("the target's usage could not be probed: {error}"))
    })?;
    match UsageReading::of(&observed) {
        UsageReading::Idle => {}
        UsageReading::Unknown(why) => {
            return Err(ExecError::IdentityChanged(format!(
                "the target's usage is unknown: {why}"
            )));
        }
        // 在线计划本来就作用于已挂载分区；挂载点与分区身份由 `verify_online`
        // 单独核对。这里要求整目标占用与计划时完全相同，新增持有者仍会被下面的
        // 相等比较拒绝。
        UsageReading::Occupied(_) | UsageReading::MultiDeviceMember(_) if online_plan => {}
        UsageReading::Occupied(_) | UsageReading::MultiDeviceMember(_) => {
            return Err(ExecError::IdentityChanged(format!(
                "the target's usage changed after planning: {}, now {}",
                usage_summary(&snapshot.occupancy),
                usage_summary(&observed)
            )));
        }
    }
    if observed != snapshot.occupancy {
        return Err(ExecError::IdentityChanged(format!(
            "the target's usage changed after planning: {}, now {}",
            usage_summary(&snapshot.occupancy),
            usage_summary(&observed)
        )));
    }
    // 恢复阶段写回的是判后旧表原像：块设备的内核子分区号全集必须仍等于快照记录的
    // 分区号全集（`extra_partitions` 在恢复快照中包含表内与内核补齐的全部号码）。
    // 表提交后的内容阶段可能已改变内核分区，故只在 `Phase::Recovery` 施加集合相等闸。
    if phase == Phase::Recovery
        && platform.path_kind(target) == crate::platform::TargetKind::BlockDevice
    {
        verify_target_path_binding(platform, target, handle)?;
        let current = platform.kernel_partitions(target).map_err(|error| {
            ExecError::IdentityChanged(format!(
                "the kernel's current child partitions could not be enumerated during recovery: \
                 {error}"
            ))
        })?;
        let current = crate::app::observe::snapshot::normalized_partition_numbers(current)
            .map_err(|why| {
                ExecError::IdentityChanged(format!(
                    "the kernel's current partition number set is invalid during recovery: {why}"
                ))
            })?;
        let planned = crate::app::observe::snapshot::normalized_partition_numbers(
            snapshot
                .extra_partitions
                .iter()
                .map(PartitionUsageFacts::number),
        )
        .map_err(|why| {
            ExecError::InvalidPlan(format!(
                "the plan's recorded partition number set is invalid: {why}"
            ))
        })?;
        if current != planned {
            return Err(ExecError::IdentityChanged(format!(
                "the kernel's partition numbers changed after the snapshot: expected {planned:?}, \
                 now {current:?}; refusing to write recorded preimages over a changed partition set"
            )));
        }
    }
    if let Some(partition) = &snapshot.partition {
        verify_partition_occupancy(platform, target, plan, handle, partition, phase)?;
    }
    for partition in &snapshot.extra_partitions {
        verify_partition_occupancy(platform, target, plan, handle, partition, phase)?;
    }
    Ok(())
}

fn verify_partition_occupancy(
    platform: &dyn Platform,
    target: &Path,
    plan: &ConfirmedPlan,
    handle: &dyn TargetHandle,
    partition: &PartitionUsageFacts,
    phase: Phase,
) -> Result<(), ExecError> {
    match partition {
        // 镜像分区没有设备节点。表提交后按当前表重新定位，旧偏移只用于表/数据阶段。
        PartitionUsageFacts::ImageContent {
            number,
            offset,
            occupancy: planned,
        } => {
            let offset = if phase == Phase::ContentAfterTable {
                relocated_partition_offset(handle, planned_sector_size(plan)?, *number)?.ok_or_else(|| {
                    ExecError::IdentityChanged(format!(
                        "partition #{number} cannot be relocated in the current table for the content phase"
                    ))
                })?
            } else {
                *offset
            };
            let occupancy = Probe::from_result(
                platform.occupancy_attached_to(
                    target,
                    handle,
                    crate::platform::OccupancyRequest::Content { offset },
                ),
                "the partition content usage",
            );
            if occupancy_is_unknown(&occupancy) {
                return Err(ExecError::IdentityChanged(format!(
                    "partition #{number} content usage is unknown before the write"
                )));
            }
            if phase == Phase::ContentAfterTable {
                // 新表改变偏移是本计划的结果；内容必须仍明确空闲，不能与旧偏移的
                // 探测值做相等比较。
                if !probe_is_idle(&occupancy) {
                    return Err(ExecError::IdentityChanged(format!(
                        "partition #{number} content is not idle before the content-phase write"
                    )));
                }
            } else if occupancy != *planned {
                return Err(ExecError::IdentityChanged(format!(
                    "partition #{number} content usage changed after planning"
                )));
            }
            Ok(())
        }
        // 节点缺失时不打开设备节点；挂载、swap 与按内核拓扑探测的分区占用仍按
        // 同一口径复核，节点缺失不能豁免 holders/成员关系检查。
        PartitionUsageFacts::DeviceNodeAbsent {
            number,
            mount: planned_mount,
            swap_active: planned_swap,
            occupancy: planned_occupancy,
        } => {
            verify_target_path_binding(platform, target, handle)?;
            let mount = Probe::from_result(
                platform.partition_mount(target, *number),
                "the partition mount state",
            );
            let swap_active = Probe::from_result(
                platform.swap_active(target, *number),
                "the partition swap state",
            );
            let occupancy = Probe::from_result(
                platform.partition_occupancy(target, *number),
                "the partition usage",
            );
            if is_unknown(&mount) || is_unknown(&swap_active) || occupancy_is_unknown(&occupancy) {
                return Err(ExecError::IdentityChanged(format!(
                    "partition #{number} usage is unknown before the write"
                )));
            }
            if mount != *planned_mount {
                return Err(ExecError::IdentityChanged(format!(
                    "partition #{number} mount changed after planning"
                )));
            }
            if swap_active != *planned_swap {
                return Err(ExecError::IdentityChanged(format!(
                    "partition #{number} swap usage changed after planning"
                )));
            }
            if phase == Phase::ContentAfterTable {
                if !probe_is_idle(&occupancy)
                    && !same_non_idle_occupancy(&occupancy, planned_occupancy)
                {
                    return Err(ExecError::IdentityChanged(format!(
                        "partition #{number} usage is not compatible with the planned content phase"
                    )));
                }
            } else if occupancy != *planned_occupancy {
                return Err(ExecError::IdentityChanged(format!(
                    "partition #{number} usage changed after planning"
                )));
            }
            match platform.partition_device(target, *number) {
                Ok(device) => {
                    let occupancy = partition_device_occupancy(platform, &device, *number)?;
                    if occupancy_is_unknown(&occupancy) || !probe_is_idle(&occupancy) {
                        return Err(ExecError::IdentityChanged(format!(
                            "partition #{number} device node appeared and is not idle before the write"
                        )));
                    }
                }
                Err(error) if error.kind() == Some(std::io::ErrorKind::NotFound) => {}
                Err(error) => {
                    return Err(ExecError::IdentityChanged(format!(
                        "partition #{number} device node could not be relocated before the write: {error}"
                    )));
                }
            }
            Ok(())
        }
        // 设备分区：挂载、swap、设备占用三项都按计划重探。
        PartitionUsageFacts::Device {
            number,
            mount: planned_mount,
            swap_active: planned_swap,
            occupancy: planned_occupancy,
        } => {
            verify_target_path_binding(platform, target, handle)?;
            let mount = Probe::from_result(
                platform.partition_mount(target, *number),
                "the partition mount state",
            );
            let swap_active = Probe::from_result(
                platform.swap_active(target, *number),
                "the partition swap state",
            );
            let occupancy = match platform.partition_device(target, *number) {
                Ok(device) => partition_device_occupancy(platform, &device, *number)?,
                Err(error) => Probe::from_result(Err(error), "the partition usage"),
            };
            if is_unknown(&mount) || is_unknown(&swap_active) || occupancy_is_unknown(&occupancy) {
                return Err(ExecError::IdentityChanged(format!(
                    "partition #{number} usage is unknown before the write"
                )));
            }
            if mount != *planned_mount {
                return Err(ExecError::IdentityChanged(format!(
                    "partition #{number} mount changed after planning"
                )));
            }
            if swap_active != *planned_swap {
                return Err(ExecError::IdentityChanged(format!(
                    "partition #{number} swap usage changed after planning"
                )));
            }
            if phase == Phase::ContentAfterTable {
                if !probe_is_idle(&occupancy)
                    && !same_non_idle_occupancy(&occupancy, planned_occupancy)
                {
                    return Err(ExecError::IdentityChanged(format!(
                        "partition #{number} usage is not compatible with the planned content phase"
                    )));
                }
            } else if occupancy != *planned_occupancy {
                return Err(ExecError::IdentityChanged(format!(
                    "partition #{number} usage changed after planning"
                )));
            }
            Ok(())
        }
    }
}

/// 表提交后按编号重读当前分区起点；找不到分区或表不可读都按无法重定位拒绝。
fn relocated_partition_offset(
    handle: &dyn TargetHandle,
    planned_sector: u64,
    number: u32,
) -> Result<Option<u64>, ExecError> {
    let view = observe_planned_table(handle, planned_sector)?;
    Ok(view.find(number).map(|partition| partition.base_bytes))
}

fn probe_is_idle(probe: &Probe<Occupancy>) -> bool {
    matches!(probe, Probe::Known(occupancy) if matches!(UsageReading::of(occupancy), UsageReading::Idle))
}

fn same_non_idle_occupancy(current: &Probe<Occupancy>, planned: &Probe<Occupancy>) -> bool {
    current == planned && !probe_is_idle(current)
}

fn is_unknown<T>(probe: &Probe<T>) -> bool {
    matches!(probe, Probe::Unknown { .. })
}

fn occupancy_is_unknown(probe: &Probe<Occupancy>) -> bool {
    match probe {
        Probe::Unknown { .. } => true,
        Probe::Known(occupancy) => {
            matches!(UsageReading::of(occupancy), UsageReading::Unknown(_))
        }
    }
}

/// 打开的目标路径必须仍解析到同一对象；无法证明时拒绝后续按路径的挂载探测。
fn verify_target_path_binding(
    platform: &dyn crate::platform::TargetIo,
    target: &Path,
    handle: &dyn TargetHandle,
) -> Result<(), ExecError> {
    let opened = match handle.identity() {
        Ok(identity) => identity,
        Err(PlatformError::NotSupported(_)) => {
            return Err(ExecError::IdentityChanged(
                "the opened target cannot attest its identity for partition probes".to_owned(),
            ));
        }
        Err(error) => {
            return Err(ExecError::IdentityChanged(format!(
                "the opened target identity could not be read: {error}"
            )));
        }
    };
    let current = match platform.identity(target) {
        Ok(identity) => identity,
        Err(error) => {
            return Err(ExecError::IdentityChanged(format!(
                "the target path identity could not be verified before partition probes: {error}"
            )));
        }
    };
    if !same_identity(opened, current) {
        return Err(ExecError::IdentityChanged(
            "the target path no longer resolves to the opened target".to_owned(),
        ));
    }
    // 无强身份的块设备可用句柄的内核设备号绑定路径：重开同一路径必须给出同一设备号。
    let reopened = match platform.open_target_read_only(target) {
        Ok(handle) => handle,
        Err(error) => {
            return Err(ExecError::IdentityChanged(format!(
                "the target path could not be reopened for partition probing: {error}"
            )));
        }
    };
    let reopened_identity = match reopened.identity() {
        Ok(identity) => identity,
        Err(error) => {
            return Err(ExecError::IdentityChanged(format!(
                "the reopened target identity could not be read: {error}"
            )));
        }
    };
    if handle.block_device_number() != reopened.block_device_number()
        || !same_identity(opened, reopened_identity)
    {
        return Err(ExecError::IdentityChanged(
            "the target path no longer resolves to the opened target device".to_owned(),
        ));
    }
    Ok(())
}

/// 两个身份是否描述同一对象：强身份要求双方都强且匹配；否则只接受相同的不可用/声明状态。
fn same_identity(left: Fingerprint, right: Fingerprint) -> bool {
    if left.try_strong().is_some() || right.try_strong().is_some() {
        left.accepts(Some(right))
    } else {
        left.strength() == right.strength()
            && left.is_declared() == right.is_declared()
            && left.bytes() == right.bytes()
    }
}

/// 对已由端口核验的分区节点重新打开并绑定到该句柄探测占用。
fn partition_device_occupancy(
    platform: &dyn Platform,
    device: &Path,
    number: u32,
) -> Result<Probe<Occupancy>, ExecError> {
    let handle = match platform.open_target_read_only(device) {
        Ok(handle) => handle,
        Err(error) => {
            return Ok(Probe::unknown(format!(
                "partition #{number} device node {device:?} could not be opened for occupancy: {error}"
            )));
        }
    };
    Ok(Probe::from_result(
        platform.occupancy_attached_to(
            device,
            handle.as_ref(),
            crate::platform::OccupancyRequest::Target,
        ),
        "the partition usage",
    ))
}

/// 按计划记录的占用范围重新探测整目标占用。
fn reprobe(
    platform: &dyn Platform,
    target: &Path,
    handle: &dyn TargetHandle,
    scope: OccupancyScope,
) -> crate::platform::PlatformResult<Occupancy> {
    match scope {
        OccupancyScope::Target => platform.occupancy_attached_to(
            target,
            handle,
            crate::platform::OccupancyRequest::Target,
        ),
        OccupancyScope::TargetLvm => {
            platform.occupancy_attached_to(target, handle, crate::platform::OccupancyRequest::Lvm)
        }
        OccupancyScope::TargetThenPartition { number } => {
            let base = platform.occupancy_attached_to(
                target,
                handle,
                crate::platform::OccupancyRequest::Lvm,
            )?;
            if !UsageReading::of(&base).admits() {
                return Ok(base);
            }
            verify_target_path_binding(platform, target, handle).map_err(|error| {
                if let ExecError::Platform(error) = error {
                    error
                } else {
                    PlatformError::parse(error.to_string())
                }
            })?;
            let device = platform.partition_device(target, number)?;
            let partition_handle = platform.open_target_read_only(&device)?;
            platform.occupancy_attached_to(
                &device,
                partition_handle.as_ref(),
                crate::platform::OccupancyRequest::Target,
            )
        }
    }
}

fn usage_summary(occupancy: &Occupancy) -> String {
    match UsageReading::of(occupancy) {
        UsageReading::Idle => "idle".to_owned(),
        UsageReading::Occupied(evidence) => format!("in use ({evidence})"),
        UsageReading::MultiDeviceMember(evidence) => {
            format!("multi-device btrfs member ({evidence})")
        }
        UsageReading::Unknown(why) => format!("unknown ({why})"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::decide::plan::step::Step;
    use crate::app::decide::{
        GeometryExpectation, OccupancyScope, StepKind, WriteContext, confirm,
    };
    use crate::platform::TargetIo;
    use crate::platform::testing::FakePlatform;
    use diskedit_core::evidence::{Observation, Source};

    fn confirmed_plan(identity: Fingerprint) -> ConfirmedPlan {
        let region = diskedit_core::region::Region::sized(0, 512).expect("表区");
        let step = Step::new(
            StepKind::WriteTable {
                intent: crate::app::decide::TableWriteIntent::Edit,
                format: crate::app::observe::TableFormat::Mbr,
                segment_size: 512,
                stamp: [0; 32],
                segments: vec![crate::app::decide::plan::step::TableSegment {
                    region,
                    bytes: vec![0; 512],
                }],
            },
            vec![region],
        );
        let snapshot = diskedit_core::table::TableSnapshot::from_digest(
            [0; 32],
            vec![diskedit_core::region::Region::sized(0, 512).expect("表区")],
        );
        let context = WriteContext::new(
            snapshot,
            crate::app::decide::OccupancySnapshot {
                scope: OccupancyScope::Target,
                occupancy: Occupancy::Idle,
                partition: None,
                extra_partitions: Vec::new(),
            },
            GeometryExpectation::NotApplicable(512),
        );
        let identity = if identity.is_declared() {
            crate::app::decide::WriteIdentity::Declared(
                crate::app::decide::DeclaredIdentity::from_declared(identity)
                    .expect("受控声明身份"),
            )
        } else {
            crate::app::decide::WriteIdentity::Attested(
                identity.try_strong().expect("设备事实强身份"),
            )
        };
        let plan =
            crate::app::decide::Plan::write(vec![step], identity, context).expect("计划可构造");
        let current = Observation::known(identity.inner(), Source::new("test"));
        confirm(plan, true, &current).expect("确认成立")
    }

    #[test]
    fn occupancy_recheck_uses_the_handle_bound_probe_not_the_reopened_path() {
        let identity = Fingerprint::strong([0x42; 32]);
        let plan = confirmed_plan(identity);
        let platform = FakePlatform::with_target(vec![0; 4096]);
        *platform.occupancy.lock().unwrap() = Some(Occupancy::Idle);
        *platform.attached_occupancy.lock().unwrap() = Some(Occupancy::Used {
            evidence: "the opened handle is held by another user".to_owned(),
        });
        let handle = platform
            .open_target(Path::new("memory"))
            .expect("内存目标句柄");
        let error = verify_occupancy(
            &platform,
            Path::new("memory"),
            &plan,
            handle.as_ref(),
            Phase::TableAndData,
        )
        .expect_err("路径重开得到空闲不能替代已打开句柄上的占用复核");
        assert!(matches!(error, ExecError::IdentityChanged(_)), "{error:?}");
    }

    #[test]
    fn masked_stamp_ignores_data_changes_but_not_table_changes() {
        use crate::platform::TargetIo;

        let bytes: Vec<u8> = (0..4096).map(|index| (index % 251) as u8).collect();
        let platform = FakePlatform::with_target(bytes);
        let target_bytes = platform.target.clone().expect("目标字节");
        let handle = platform.open_target(Path::new("memory")).expect("句柄");
        let holes = [diskedit_core::region::Region::sized(1024, 512).expect("数据目标")];
        let regions = diskedit_core::region::RegionSet::from_regions([
            diskedit_core::region::Region::sized(0, 2048).expect("首窗口"),
            diskedit_core::region::Region::sized(2048, 2048).expect("尾窗口"),
        ])
        .iter()
        .collect::<Vec<_>>();
        let read =
            |handle: &dyn TargetHandle| read_stamp_bytes(handle, &regions).expect("表区应可读取");

        let bytes0 = read(handle.as_ref());
        let (full0, masked0) = stamp_digests(&regions, &bytes0, &holes);
        target_bytes.lock().unwrap()[1100] ^= 0xFF;
        let bytes1 = read(handle.as_ref());
        let (full1, masked1) = stamp_digests(&regions, &bytes1, &holes);
        assert_ne!(full1, full0, "完整 stamp 必须看见数据窗口内变化");
        assert_eq!(masked1, masked0, "数据目标必须从后续表快照比较中排除");

        target_bytes.lock().unwrap()[7] ^= 0xFF;
        let bytes2 = read(handle.as_ref());
        let (full2, masked2) = stamp_digests(&regions, &bytes2, &holes);
        assert_ne!(full2, full1);
        assert_ne!(masked2, masked1, "LBA0 表字节不得被数据掩码覆盖");
    }

    #[test]
    fn a_declared_plan_accepts_missing_and_unusable_handle_identity() {
        let plan = confirmed_plan(Fingerprint::declared("lab-disk"));
        for observed in [None, Some(Fingerprint::unusable([0; 32]))] {
            let mut platform = FakePlatform::with_target(vec![0; 4096]);
            platform.handle_identity = observed;
            let handle = platform
                .open_target(Path::new("memory"))
                .expect("内存目标句柄");
            verify_identity(&plan, handle.as_ref())
                .expect("声明身份只在现场给不出可比对身份时受控放行");
        }
    }

    #[test]
    fn a_declared_plan_still_requires_a_matching_strong_observation() {
        let plan = confirmed_plan(Fingerprint::declared("lab-disk"));
        let mut platform = FakePlatform::with_target(vec![0; 4096]);
        platform.handle_identity = Some(Fingerprint::strong([0x21; 32]));
        let handle = platform
            .open_target(Path::new("memory"))
            .expect("内存目标句柄");
        let error =
            verify_identity(&plan, handle.as_ref()).expect_err("设备事实强身份不能与声明来源互认");
        assert!(matches!(error, ExecError::IdentityChanged(_)));
    }

    #[test]
    fn an_attested_plan_is_refused_when_the_handle_gives_no_strong_identity() {
        let plan = confirmed_plan(Fingerprint::strong([0x21; 32]));
        for observed in [None, Some(Fingerprint::unusable([0x21; 32]))] {
            let mut platform = FakePlatform::with_target(vec![0; 4096]);
            platform.handle_identity = observed;
            let handle = platform
                .open_target(Path::new("memory"))
                .expect("内存目标句柄");
            let error = verify_identity(&plan, handle.as_ref())
                .expect_err("Attested 计划在 NotSupported/Unusable 下必须拒绝");
            assert!(matches!(error, ExecError::IdentityChanged(_)));
        }
    }

    #[test]
    fn recovery_on_block_device_refuses_unverifiable_kernel_partition_set() {
        let identity = Fingerprint::strong([0x42; 32]);
        let plan = confirmed_plan(identity);
        let mut platform = FakePlatform::with_target(vec![0; 8192]);
        platform.path_kind = crate::platform::TargetKind::BlockDevice;
        *platform.occupancy.lock().unwrap() = Some(Occupancy::Idle);
        let handle = platform
            .open_target(Path::new("memory"))
            .expect("内存目标句柄");
        let result = verify_occupancy(
            &platform,
            Path::new("memory"),
            &plan,
            handle.as_ref(),
            Phase::Recovery,
        );
        assert!(
            matches!(result, Err(ExecError::IdentityChanged(_))),
            "Recovery 在块设备上无法枚举当前内核分区集合时必须拒绝：{result:?}"
        );
    }

    fn partition_five_idle() -> PartitionUsageFacts {
        PartitionUsageFacts::Device {
            number: 5,
            mount: Probe::Known(crate::platform::PartitionMount::NotMounted),
            swap_active: Probe::Known(false),
            occupancy: Probe::Known(Occupancy::Idle),
        }
    }

    fn block_plan_with_extra_partitions(
        extra_partitions: Vec<PartitionUsageFacts>,
    ) -> ConfirmedPlan {
        let identity = Fingerprint::strong([0x42; 32]);
        let step = Step::new(
            StepKind::RecoverRecords {
                mode: crate::app::observe::RecoverMode::Undo,
            },
            vec![diskedit_core::region::Region::sized(0, 512).expect("恢复区间")],
        );
        let plan = crate::app::decide::Plan::recover_write_with_occupancy(
            vec![step],
            crate::app::decide::WriteIdentity::Attested(identity.try_strong().expect("强身份")),
            crate::app::decide::OccupancySnapshot {
                scope: OccupancyScope::Target,
                occupancy: Occupancy::Idle,
                partition: None,
                extra_partitions,
            },
            crate::app::decide::RecordBinding::for_record(identity, &[1, 2, 3]),
        )
        .expect("恢复计划可构造");
        let current = Observation::known(identity, Source::new("test"));
        confirm(plan, true, &current).expect("恢复计划确认成立")
    }

    #[test]
    fn recovery_on_block_device_enforces_snapshot_kernel_partition_numbers() {
        // 判后内核多出快照之外的分区 5：拒绝，不覆盖写原像。
        let plan_empty = block_plan_with_extra_partitions(Vec::new());
        let mut platform = FakePlatform::with_target(vec![0; 8192])
            .with_kernel_partitions(vec![5])
            .with_occupancy(Occupancy::Idle);
        platform.path_kind = crate::platform::TargetKind::BlockDevice;
        let handle = platform.open_target(Path::new("memory")).expect("句柄");
        let error = verify_occupancy(
            &platform,
            Path::new("memory"),
            &plan_empty,
            handle.as_ref(),
            Phase::Recovery,
        )
        .expect_err("快照之外新增内核分区号必须拒绝恢复写");
        assert!(matches!(error, ExecError::IdentityChanged(_)), "{error:?}");

        // 表后内容阶段允许出现计划执行新建立的号码，不误拒。
        verify_occupancy(
            &platform,
            Path::new("memory"),
            &plan_empty,
            handle.as_ref(),
            Phase::ContentAfterTable,
        )
        .expect("ContentAfterTable 不得套用 Recovery 的内核分区号集合相等闸");

        // 0 号或重复号码不是合法集合：拒绝。
        for bad in [vec![0], vec![1, 1]] {
            let mut bad_platform = FakePlatform::with_target(vec![0; 8192])
                .with_kernel_partitions(bad)
                .with_occupancy(Occupancy::Idle);
            bad_platform.path_kind = crate::platform::TargetKind::BlockDevice;
            let bad_handle = bad_platform.open_target(Path::new("memory")).expect("句柄");
            assert!(
                verify_occupancy(
                    &bad_platform,
                    Path::new("memory"),
                    &plan_empty,
                    bad_handle.as_ref(),
                    Phase::Recovery,
                )
                .is_err(),
                "0 号/重复号必须拒绝"
            );
        }

        // 文件目标不在块设备内核枚举口径内：不调用 kernel_partitions 也不误拒。
        let file_platform =
            FakePlatform::with_target(vec![0; 8192]).with_occupancy(Occupancy::Idle);
        let file_handle = file_platform
            .open_target(Path::new("memory"))
            .expect("句柄");
        verify_occupancy(
            &file_platform,
            Path::new("memory"),
            &plan_empty,
            file_handle.as_ref(),
            Phase::Recovery,
        )
        .expect("文件目标 Recovery 不要求内核分区枚举");
    }

    #[test]
    fn recovery_on_block_device_accepts_matching_kernel_partition_numbers() {
        let plan_with_5 = block_plan_with_extra_partitions(vec![partition_five_idle()]);
        let mut platform = FakePlatform::with_target(vec![0; 8192])
            .with_kernel_partitions(vec![5])
            .with_occupancy(Occupancy::Idle);
        platform.path_kind = crate::platform::TargetKind::BlockDevice;
        platform.partition_mount_reply = Some(crate::platform::PartitionMount::NotMounted);
        platform.swap_active_reply = Some(false);
        platform.partition_device_reply = Some(std::path::PathBuf::from("/dev/fake-partition-5"));
        let handle = platform.open_target(Path::new("memory")).expect("句柄");
        verify_occupancy(
            &platform,
            Path::new("memory"),
            &plan_with_5,
            handle.as_ref(),
            Phase::Recovery,
        )
        .expect("快照与当前内核分区号集合一致且各分区空闲时必须放行");

        // 快照含 5、内核却少了 5：同样拒绝。
        let mut missing = FakePlatform::with_target(vec![0; 8192])
            .with_kernel_partitions(Vec::new())
            .with_occupancy(Occupancy::Idle);
        missing.path_kind = crate::platform::TargetKind::BlockDevice;
        let missing_handle = missing.open_target(Path::new("memory")).expect("句柄");
        assert!(
            verify_occupancy(
                &missing,
                Path::new("memory"),
                &plan_with_5,
                missing_handle.as_ref(),
                Phase::Recovery,
            )
            .is_err(),
            "内核缺少快照记录的分区号也必须拒绝"
        );
    }

    #[test]
    fn satisfied_table_geometry_still_checks_stamp_on_table_level_gates() {
        let identity = Fingerprint::strong([0x42; 32]);
        let geometry = vec![crate::app::decide::plan::model::PartitionGeometry {
            number: 1,
            start_lba: 8,
            sectors: 16,
        }];
        let fs_region = diskedit_core::region::Region::sized(4096, 8192).expect("fs region");
        let step = Step::new(
            StepKind::GrowFilesystem {
                partition: 1,
                filesystem: diskedit_core::fs::FsKind::Ext,
                bytes: 8192,
            },
            vec![fs_region],
        );
        let stamp_region = diskedit_core::region::Region::sized(0, 512).expect("stamp region");
        let context = WriteContext::new(
            diskedit_core::table::TableSnapshot::from_digest([0xEE; 32], vec![stamp_region]),
            crate::app::decide::OccupancySnapshot {
                scope: OccupancyScope::Target,
                occupancy: Occupancy::Idle,
                partition: None,
                extra_partitions: Vec::new(),
            },
            GeometryExpectation::TableAlreadySatisfied(512, geometry),
        );
        let plan = crate::app::decide::Plan::write(
            vec![step],
            identity.try_strong().expect("强身份"),
            context,
        )
        .expect("content plan with TableAlreadySatisfied");
        let plan = confirm(
            plan,
            true,
            &Observation::known(identity, Source::new("test")),
        )
        .expect("confirm");
        let platform = FakePlatform::with_target(vec![0x11; 16384]).with_occupancy(Occupancy::Idle);
        let handle = platform
            .open_target(Path::new("memory"))
            .expect("memory handle");

        let error = table_before_write_gate(
            &platform,
            Path::new("memory"),
            &plan,
            handle.as_ref(),
            Some(TablePreimageCheck {
                resumed_preimage: true,
                preimages: &[],
                baseline: None,
                data_regions: &[],
            }),
        )
        .err()
        .expect("table-level gate must check table stamp even with TableAlreadySatisfied");
        assert!(
            matches!(error, ExecError::IdentityChanged(_))
                && error.to_string().contains("changed after the plan"),
            "stamp mismatch must be the refusal cause: {error}"
        );
    }
}
