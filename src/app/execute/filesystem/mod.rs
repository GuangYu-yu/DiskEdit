//! 文件系统步骤的执行：经外部工具改写分区内容。
//!
//! 这类步骤没有原像、不可回滚，因此先落一条不可逆意图记录，再动目标字节；
//! 工具退出或中断之后，记录保留在原处交给恢复流程。镜像经 loop 绑定成块设备，
//! 整盘经分区节点寻址，上层只看"设备路径"。

use std::path::{Path, PathBuf};

use diskedit_core::fs::{
    ContentKind, FsKind, MkfsKind, ProbeTarget, catalog, mkfs_invocation, path_operand,
};
use diskedit_core::region::Region;

use super::attempt::ExecutionAttempt;
use super::transaction::RecordSession;
use super::{ExecError, Outcome, WriteChannel, WriteGrant};
use crate::app::decide::{ConfirmedPlan, PropertyValue, StepKind};
use crate::app::observe::ContentProperty;
use crate::app::readback::{self, ReadbackError};
use crate::app::recovery::FS_INTENT;
use crate::platform::{
    Launched, LoopBindOutcome, LoopBinding, MountControl, Platform, TargetHandle, TargetIo,
    TargetKind, ToolRunner,
};

/// 残留签名的擦除半径。
const ERASE_RADIUS: u64 = 32 << 20;
/// 擦除点的上限。
const ERASE_COUNT: u64 = 512;
/// 每个擦除点覆盖的字节数。
const SIGNATURE_SITE_BYTES: u64 = 512 << 10;
/// 分区末尾保护的擦除窗口。
const ERASE_WINDOW_BYTES: u64 = 1 << 30;
/// 单次擦除写入的字节数。
const WIPE_CHUNK: usize = 1 << 20;

mod online;
mod property;
mod resize;
mod swap;
mod verify;
mod wipe;

#[cfg(test)]
mod testing;

use online::execute_online;
use property::{
    execute_property, prepare_property, read_uuid, readback_available, uuid_read_invocation,
    verify_label,
};
use resize::{grow, run_checked, run_while_mounted, shrink};
use swap::rebuild as rebuild_swap;
use wipe::erase_ranges;
use wipe::wipe as wipe_bytes;

pub(super) use online::{execute_online_step, online_base_intent, verify_online};
pub(super) use swap::preflight_swap;
pub(super) use verify::{SizeDirection, size_probe_mount, verify_size};

pub fn run(platform: &dyn Platform, target: &Path, plan: &ConfirmedPlan) -> Outcome {
    let mut attempt = ExecutionAttempt::begin(plan);
    match execute_plan(platform, target, plan, &mut attempt) {
        Ok(()) => attempt.completed(None),
        Err(error) => attempt.fail(error),
    }
}

/// 执行一份只含在线扩容步骤的计划。
///
/// 在线形态直接在用户已有的挂载上运行工具，不写分区表、不登记原像、不卸载挂载；
/// 工具启动前仍经记录会话落不可逆意图帧。工具一旦启动，目标字节就可能已经改变，
/// 失败按"已写、待恢复"报告。
pub fn run_online(platform: &dyn Platform, plan: &ConfirmedPlan) -> Outcome {
    let mut attempt = ExecutionAttempt::begin(plan);
    match execute_online(platform, plan, &mut attempt) {
        Ok(()) => attempt.completed(None),
        Err(error) => attempt.fail(error),
    }
}

enum FsAction {
    Make {
        partition: u32,
        filesystem: MkfsKind,
        label: Option<diskedit_core::fs::FsLabel>,
    },
    Grow {
        partition: u32,
        filesystem: FsKind,
        /// 文件系统应长到的字节数（分区容量）。
        bytes: u64,
    },
    Shrink {
        partition: u32,
        filesystem: FsKind,
        bytes: u64,
    },
    RebuildSwap {
        partition: u32,
        start_bytes: u64,
    },
    Set {
        partition: u32,
        property: ContentProperty,
        value: PropertyValue,
        content: ContentKind,
    },
}

impl FsAction {
    fn partition(&self) -> u32 {
        match self {
            Self::Make { partition, .. }
            | Self::Grow { partition, .. }
            | Self::Shrink { partition, .. }
            | Self::RebuildSwap { partition, .. }
            | Self::Set { partition, .. } => *partition,
        }
    }
}

/// 首个写目标字节的步骤号由执行层统一的写前重验组件负责；这里只保留文件系统
/// 动作到块设备视图的映射。
pub(super) fn execute_plan(
    platform: &dyn Platform,
    target: &Path,
    plan: &ConfirmedPlan,
    attempt: &mut ExecutionAttempt,
) -> Result<(), ExecError> {
    let (step_index, action, region) = fs_action(plan)?;
    ensure_block_capability(platform, target)?;
    let probe = platform
        .open_target_read_only(target)
        .map_err(ExecError::from)?;
    let total_bytes = probe.len();
    let mut session =
        RecordSession::prepare_for_plan(platform, target, plan, total_bytes, attempt)?;
    // 每个文件系统阶段先按阶段口径复核身份与占用，落不可逆意图后、擦除或启动
    // 外部工具前再复核一次；表已提交时只做内容阶段检查，不拿计划前表摘要和
    // 表前偏移误判本计划已经提交的写入。
    let phase = super::preflight::phase_for_step(plan, step_index);
    super::preflight::gate_for_step(
        platform,
        target,
        plan,
        step_index,
        probe.as_ref(),
        None,
        phase,
    )?;

    let fs_intent = plan
        .bound_stage_intent(step_index, FS_INTENT)
        .map_err(ExecError::InvalidPlan)?;
    let baseline_tag = match &action {
        FsAction::RebuildSwap { .. } => Some(swap::SWAP_IDENTITY_EVIDENCE_TAG),
        FsAction::Set {
            property: ContentProperty::Uuid,
            value: PropertyValue::Generate,
            content,
            ..
        } if catalog::profile(*content).uuid_read.is_some() => Some(GENERATED_UUID_BEFORE_TAG),
        FsAction::Make { .. }
        | FsAction::Grow { .. }
        | FsAction::Shrink { .. }
        | FsAction::Set { .. } => None,
    };
    if let Some(tag) = baseline_tag
        && session.has_unfinished_irreversible(&fs_intent)
        && session.recorded_progress(tag).is_none()
    {
        return Err(ExecError::Record(
            "the record holds an unfinished irreversible content intent without its paired \
             baseline evidence; inspect the record and release it before retrying"
                .to_owned(),
        ));
    }
    let intent_digest = plan.request_digest();
    let mut declare_fs_intent = |attempt: &mut ExecutionAttempt| {
        session.declare_intent_placeholder(attempt, intent_digest, &fs_intent)
    };
    let mut device = resolve_device_with_probe(
        platform,
        DeviceResolution {
            target,
            expected_target: plan.identity(),
            expected_disk_rdev: probe.block_device_number(),
            partition: action.partition(),
            base: region.start(),
            len: region.len(),
            disk_probe: Some(probe.as_ref()),
        },
        attempt,
        &mut declare_fs_intent,
    )?;

    // 设备绑定之后的所有结果先由闭块汇总，统一在交回前显式释放 loop；只有解绑
    // 已证成功才允许 session.commit 清理记录。
    let body = (|| -> Result<_, ExecError> {
        path_operand(device.device()).map_err(|error| ExecError::InvalidPlan(error.to_string()))?;
        // UUID 生成以首次写前的 UUID 为基线：没有记录基线时（首跑或非不可逆占位接手）
        // 只读回读当前 UUID 并与不可逆意图同批写入证据帧；已有记录基线时直接消费记录
        // 基线，不拿后续读回的新 UUID 替换基线。
        let recorded_generate_baseline: Option<String> = session
            .recorded_progress(GENERATED_UUID_BEFORE_TAG)
            .map(decode_initial_uuid)
            .transpose()?;
        let before = match &action {
            FsAction::Set {
                property: ContentProperty::Uuid,
                value: PropertyValue::Generate,
                content,
                ..
            } => {
                let has_read = uuid_read_invocation(*content, device.device())
                    .map_err(|error| ExecError::InvalidPlan(error.to_string()))?
                    .is_some();
                if !has_read {
                    None
                } else if recorded_generate_baseline.is_some() {
                    recorded_generate_baseline.clone()
                } else {
                    Some(read_uuid(platform, *content, device.device())?)
                }
            }
            FsAction::Make { .. }
            | FsAction::Grow { .. }
            | FsAction::Shrink { .. }
            | FsAction::RebuildSwap { .. }
            | FsAction::Set { .. } => None,
        };

        // 属性写入的读回出口与完整命令行必须在落不可逆记录之前确定：缺读回出口或
        // 命令不成立都在这里拒绝，既不调用写工具，也不留下一条需要恢复的记录。
        let set_invocation = match &action {
            FsAction::Set {
                property,
                value,
                content,
                ..
            } => Some(prepare_property(
                *property,
                value,
                *content,
                device.device(),
            )?),
            FsAction::Make { .. }
            | FsAction::Grow { .. }
            | FsAction::Shrink { .. }
            | FsAction::RebuildSwap { .. } => None,
        };

        let make_invocation = match &action {
            FsAction::Make {
                filesystem, label, ..
            } => {
                let (program, mut args) =
                    mkfs_invocation(*filesystem, label.as_ref().map(|label| label.text()))
                        .ok_or_else(|| {
                            ExecError::InvalidPlan(
                                "this content kind has no volume to create".to_owned(),
                            )
                        })?;
                let target = path_operand(device.device())
                    .map_err(|error| ExecError::InvalidPlan(error.to_string()))?;
                args.push(target);
                let sector_size = super::preflight::planned_sector_size(plan)?;
                let ranges =
                    erase_ranges(region.len(), sector_size).map_err(ExecError::InvalidPlan)?;
                Some(((program, args), ranges))
            }
            FsAction::Grow { .. }
            | FsAction::Shrink { .. }
            | FsAction::RebuildSwap { .. }
            | FsAction::Set { .. } => None,
        };

        // 建卷的内容类型回读命令也必须在写前准备：缺探针或操作数不成立时不擦除、
        // 不调用建卷工具，也不落不可逆记录。
        let make_type_probe = match &action {
            FsAction::Make { filesystem, .. } => {
                let (probe_program, probe_args) = readback::prepare(
                    catalog::profile(filesystem.content()).type_readback,
                    device.device(),
                )
                .map_err(|error| match error {
                    ReadbackError::NoProbe(reason) => ExecError::Unsupported(format!(
                        "{} has no content-type read-back probe: {reason}",
                        filesystem.as_str()
                    )),
                    ReadbackError::Operand(reason) => ExecError::InvalidPlan(reason),
                    ReadbackError::ToolMissing { name, .. } => ExecError::Unsupported(format!(
                        "content-type read-back probe {name} is not available"
                    )),
                    ReadbackError::Failed(reason) => ExecError::InvalidPlan(reason),
                })?;
                if !platform.tool_available(probe_program) {
                    return Err(ExecError::Unsupported(format!(
                        "{} content-type read-back probe {} is not available; refusing filesystem creation before erasing",
                        filesystem.as_str(),
                        platform.tool_name(probe_program)
                    )));
                }
                Some((probe_program, probe_args))
            }
            FsAction::Grow { .. }
            | FsAction::Shrink { .. }
            | FsAction::RebuildSwap { .. }
            | FsAction::Set { .. } => None,
        };

        // 带卷标建卷且该内容有已验证的卷标回读出口时，标签回读程序与上面的类型探针同属
        // 写前工具预检：必须在擦写与 begin_irreversible 之前检查可用性，缺工具写前拒绝。
        if let FsAction::Make {
            filesystem,
            label: Some(_),
            ..
        } = &action
            && readback_available(
                ContentProperty::Label,
                filesystem.content(),
                device.device(),
            )
            && let Some((read_program, _, _)) =
                property::label_read_invocation(filesystem.content(), device.device())
                    .map_err(|error| ExecError::InvalidPlan(error.to_string()))?
            && !platform.tool_available(read_program)
        {
            return Err(ExecError::Unsupported(format!(
                "{} label read-back tool {} is not available; refusing filesystem creation before erasing",
                filesystem.as_str(),
                platform.tool_name(read_program)
            )));
        }

        // swap 绑定身份与 Generate 的首次写前基线在没有记录基线证据时随不可逆意图
        // 原子写入证据帧；已有记录基线证据时直接消费，不事后补写或改写。
        let mut intent_evidence: Option<Vec<u8>> = None;
        let mut swap_identity: Option<swap::SwapIdentity> = None;
        match &action {
            FsAction::RebuildSwap { start_bytes, .. } => {
                match session.recorded_progress(swap::SWAP_IDENTITY_EVIDENCE_TAG) {
                    Some(payload) => {
                        swap_identity = Some(swap::decode_identity_evidence(payload)?);
                    }
                    None => {
                        // 只解析首部位字段；标签安全性在不可逆意图与证据落盘后的
                        // rebuild 里校验（preflight_swap 在写表前已提前校验一次），
                        // 使直接调用 filesystem::run 的坏标签失败仍因意图已落盘而归入待恢复。
                        let id = swap::read_swap_identity(platform, target, *start_bytes)?;
                        intent_evidence = Some(swap::encode_identity_evidence(&id));
                        swap_identity = Some(id);
                    }
                }
            }
            FsAction::Set {
                property: ContentProperty::Uuid,
                value: PropertyValue::Generate,
                ..
            } => {
                if recorded_generate_baseline.is_none()
                    && let Some(initial) = before.as_deref()
                {
                    intent_evidence = Some(encode_initial_uuid(initial));
                }
            }
            FsAction::Make { .. }
            | FsAction::Grow { .. }
            | FsAction::Shrink { .. }
            | FsAction::Set { .. } => {}
        }
        match &intent_evidence {
            Some(evidence) => session.begin_irreversible_with_evidence(
                attempt,
                plan.request_digest(),
                &fs_intent,
                evidence,
            )?,
            None => session.begin_irreversible(attempt, plan.request_digest(), &fs_intent)?,
        }
        // 完成帧已在盘：动作与其写后核对已完成，只做只读 verify 确认目标仍满足，
        // 然后走 RecordSession 提交/清理收尾，绝不重跑建卷、resize、swap 或属性写工具。
        if session.irreversible_completed() {
            verify_completed_fs_action(
                platform,
                &action,
                CompletedFacts {
                    target,
                    device: device.device(),
                    session: &session,
                    generate_before: recorded_generate_baseline.as_deref(),
                    make_type_probe: make_type_probe.as_ref(),
                },
                attempt,
            )?;
            let durable = super::write::sync_external_writer(platform, device.device())?;
            return Ok(durable);
        }

        // 不可逆意图已落盘、擦除与外部写工具均未启动：再核一次身份、占用、loop 绑定与表几何。
        super::preflight::recheck_content_step_before_spawn(
            platform,
            plan,
            super::preflight::SpawnRecheck {
                target,
                step_index,
                probe: probe.as_ref(),
                device: &device,
                region,
                phase,
            },
            &mut session,
            attempt,
        )?;

        match &action {
            FsAction::Make {
                filesystem, label, ..
            } => {
                let ((program, args), ranges) = make_invocation.ok_or_else(|| {
                    ExecError::InvalidPlan("the mkfs action has no invocation".to_owned())
                })?;
                {
                    let mut handle = platform
                        .open_target(device.device())
                        .map_err(ExecError::from)?;
                    let content_pass = super::preflight::content_write_pass(
                        platform,
                        target,
                        plan,
                        &device,
                        region,
                        probe.block_device_number(),
                        handle.as_ref(),
                    )?;
                    let declared = [Region::sized(0, region.len()).map_err(|_| {
                        ExecError::InvalidPlan(
                            "the partition region is not constructible".to_owned(),
                        )
                    })?];
                    let step_number = u64::try_from(step_index).expect("步骤号可表示");
                    let token = session.token(step_number, &declared)?;
                    let mut channel = WriteChannel::new(
                        handle.as_mut(),
                        attempt,
                        &content_pass,
                        WriteGrant::new(
                            session.id(),
                            session.bound_identity(),
                            token,
                            step_number,
                            &declared,
                        ),
                    )?;
                    wipe_bytes(&mut channel, &ranges)?;
                    channel.finish()?;
                }
                run_checked(platform, program, &args, attempt).map(|_| ())?;
                let (probe_program, probe_args) = make_type_probe.ok_or_else(|| {
                    ExecError::InvalidPlan(
                        "the mkfs action has no prepared content-type probe".to_owned(),
                    )
                })?;
                let actual_type = readback::run(platform, probe_program, &probe_args)
                    .map_err(|error| ExecError::Postcondition(error.to_string()))?;
                let expected_type = filesystem.type_token();
                if actual_type != expected_type {
                    return Err(ExecError::Postcondition(format!(
                        "filesystem creation reported success but the target identifies as {actual_type:?}, expected {expected_type:?} for {}",
                        filesystem.as_str()
                    )));
                }
                // 请求带卷标且该内容有已验证的回读出口时，工具退 0 之后还要从目标读回
                // 卷标逐字比对，才算建卷成功；没有回读出口的族（如 F2fs）维持退出码判据。
                if let Some(label) = label
                    && readback_available(
                        ContentProperty::Label,
                        filesystem.content(),
                        device.device(),
                    )
                {
                    verify_label(
                        platform,
                        device.device(),
                        filesystem.content(),
                        &PropertyValue::Label(label.clone()),
                    )?;
                }
            }
            // 工具没启动只说明本次没动目标字节；不可逆意图帧已经落盘，续跑记录说明上一次
            // 运行也可能已经动过它，两种情形都不能再报"目标字节未改变"。
            FsAction::Grow {
                filesystem, bytes, ..
            } => {
                grow(platform, *filesystem, device.device(), *bytes, attempt)?;
            }
            FsAction::Shrink {
                filesystem, bytes, ..
            } => {
                shrink(platform, *filesystem, device.device(), *bytes, attempt)?;
            }
            FsAction::RebuildSwap { start_bytes, .. } => {
                let Some(identity) = swap_identity.as_ref() else {
                    return Err(ExecError::InvalidPlan(
                        "the swap rebuild identity was not prepared before write".to_owned(),
                    ));
                };
                // 有身份证据的续跑：当前首部 UUID/label 与绑定身份一致且 swap 魔数仍在
                // 才说明重建已生效并跳过工具；身份不符或魔数缺失都按绑定身份重新下发。
                let already_rebuilt = if session
                    .recorded_progress(swap::SWAP_IDENTITY_EVIDENCE_TAG)
                    .is_some()
                {
                    let current = swap::read_swap_identity(platform, target, *start_bytes)?;
                    swap::identity_matches(identity, &current)
                        && swap::signature_present(platform, target, *start_bytes)?
                } else {
                    false
                };
                if !already_rebuilt {
                    rebuild_swap(
                        platform,
                        target,
                        *start_bytes,
                        device.device(),
                        identity,
                        attempt,
                    )?;
                }
            }
            FsAction::Set {
                property,
                value,
                content,
                ..
            } => {
                let invocation = set_invocation.ok_or_else(|| {
                    ExecError::InvalidPlan(
                        "the property action has no prepared invocation".to_owned(),
                    )
                })?;
                // Generate UUID 接手续跑且带首次写前基线证据时：当前 UUID 已不同于首次
                // 基线即视为上一轮已生效，跳过工具直接收尾；否则以记录基线做写后比对。
                let skip_generated = *property == ContentProperty::Uuid
                    && matches!(value, PropertyValue::Generate)
                    && recorded_generate_baseline.is_some()
                    && match before.as_deref() {
                        Some(initial) => {
                            let current = read_uuid(platform, *content, device.device())?;
                            property::normalize_uuid(&current) != property::normalize_uuid(initial)
                        }
                        None => false,
                    };
                if !skip_generated {
                    execute_property(
                        platform,
                        device.device(),
                        property::PropertyWrite {
                            property: *property,
                            value,
                            content: *content,
                            before: before.as_deref(),
                        },
                        invocation,
                        attempt,
                    )?;
                }
            }
        }

        let durable = super::write::sync_external_writer(platform, device.device())?;
        session.complete_irreversible(attempt, &durable)?;
        Ok(durable)
    })();
    match body {
        Ok(durable) => {
            if let Err(release) = device.release_loop(platform) {
                return Err(ExecError::WriteUncertain(format!(
                    "{release}; the filesystem step finished on the target but the recovery record \
                     was kept uncommitted"
                )));
            }
            session.commit(attempt, &durable).settle()
        }
        Err(error) => match device.release_loop(platform) {
            Ok(()) => Err(error),
            Err(release) => Err(ExecError::WithContext {
                primary: Box::new(ExecError::WriteUncertain(release)),
                context: format!("the filesystem step also failed before loop release: {error}"),
            }),
        },
    }
}

const GENERATED_UUID_BEFORE_TAG: &[u8] = b"uuid-generate-before-v1:";

fn encode_initial_uuid(initial: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(GENERATED_UUID_BEFORE_TAG.len() + initial.len());
    out.extend_from_slice(GENERATED_UUID_BEFORE_TAG);
    out.extend_from_slice(initial.as_bytes());
    out
}

/// 生成 UUID 与 NTFS 序列号文本共用的合法格式判据：32 位十六进制、16 位十六进制序列号或标准连字符 UUID。
fn is_valid_generated_uuid_text(text: &str) -> bool {
    let is_hex32 = text.len() == 32 && text.chars().all(|c| c.is_ascii_hexdigit());
    let is_hex16 = text.len() == 16 && text.chars().all(|c| c.is_ascii_hexdigit());
    is_hex32 || is_hex16 || diskedit_core::table::Guid::parse(text).is_some()
}

fn decode_initial_uuid(payload: &[u8]) -> Result<String, ExecError> {
    let text = std::str::from_utf8(payload).map_err(|_| {
        ExecError::Record("the recorded generated-UUID baseline is not UTF-8".to_owned())
    })?;
    if !is_valid_generated_uuid_text(text) {
        return Err(ExecError::Record(
            "the recorded generated-UUID baseline is not a valid UUID".to_owned(),
        ));
    }
    Ok(text.to_owned())
}

/// 完成帧只读核对消费的记录会话事实与已准备的只读探针参数。
struct CompletedFacts<'a, 's> {
    target: &'a Path,
    device: &'a Path,
    session: &'a RecordSession<'s>,
    generate_before: Option<&'a str>,
    make_type_probe: Option<&'a (diskedit_core::fs::Program, Vec<String>)>,
}

/// 完成帧已在盘上的只读核对：只用只读探针验证目标仍满足该步骤的后条件，不调用
/// 任何建卷、resize、swap 或属性写工具。无尺寸回读探针的族沿用完成帧已证明的
/// 写后事实（执行完成帧之前必已做过该步骤的写后核对与目标同步）。
fn verify_completed_fs_action(
    platform: &dyn Platform,
    action: &FsAction,
    facts: CompletedFacts<'_, '_>,
    attempt: &mut ExecutionAttempt,
) -> Result<(), ExecError> {
    let CompletedFacts {
        target,
        device,
        session,
        generate_before,
        make_type_probe,
    } = facts;
    match action {
        FsAction::Make {
            filesystem, label, ..
        } => {
            let Some((probe_program, probe_args)) = make_type_probe else {
                return Err(ExecError::InvalidPlan(
                    "the mkfs action has no prepared content-type probe".to_owned(),
                ));
            };
            let actual_type = readback::run(platform, *probe_program, probe_args)
                .map_err(|error| ExecError::Postcondition(error.to_string()))?;
            if actual_type != filesystem.type_token() {
                return Err(ExecError::Postcondition(format!(
                    "recorded filesystem creation completion is not confirmed: target identifies as {actual_type:?}, expected {:?} for {}",
                    filesystem.type_token(),
                    filesystem.as_str()
                )));
            }
            if let Some(label) = label
                && readback_available(ContentProperty::Label, filesystem.content(), device)
            {
                verify_label(
                    platform,
                    device,
                    filesystem.content(),
                    &PropertyValue::Label(label.clone()),
                )?;
            }
            Ok(())
        }
        FsAction::Grow {
            filesystem, bytes, ..
        }
        | FsAction::Shrink {
            filesystem, bytes, ..
        } => {
            let direction = match action {
                FsAction::Grow { .. } => SizeDirection::Grow,
                FsAction::Shrink { .. } => SizeDirection::Shrink,
                FsAction::Make { .. } | FsAction::RebuildSwap { .. } | FsAction::Set { .. } => {
                    return Err(ExecError::InvalidPlan(
                        "filesystem size verify requested for a non-size action".to_owned(),
                    ));
                }
            };
            let readback = catalog::profile(ContentKind::Filesystem(*filesystem)).size_readback;
            if let Some((_, _, _, probe_target)) = readback.probe() {
                match probe_target {
                    ProbeTarget::MountPoint => match platform.device_mount_point(device) {
                        Ok(Some(point)) => verify_size(
                            platform,
                            *filesystem,
                            device,
                            Some(&point),
                            *bytes,
                            direction,
                        )?,
                        Ok(None) => run_while_mounted(
                            platform,
                            device,
                            &[],
                            *bytes,
                            Some((*filesystem, *bytes, direction)),
                            attempt,
                        )?,
                        Err(error) => return Err(ExecError::from(error)),
                    },
                    ProbeTarget::Device => {
                        let mounted = size_probe_mount(platform, *filesystem, device)?;
                        verify_size(
                            platform,
                            *filesystem,
                            device,
                            mounted.as_deref(),
                            *bytes,
                            direction,
                        )?;
                    }
                }
            }
            Ok(())
        }
        FsAction::RebuildSwap { start_bytes, .. } => {
            let after = swap::read_swap_identity(platform, target, *start_bytes)?;
            if let Some(payload) = session.recorded_progress(swap::SWAP_IDENTITY_EVIDENCE_TAG) {
                let want = swap::decode_identity_evidence(payload)?;
                if !swap::identity_matches(&want, &after)
                    || !swap::signature_present(platform, target, *start_bytes)?
                {
                    return Err(ExecError::Postcondition(
                        "recorded swap rebuild completion is not confirmed: current swap identity or signature differs from the bound identity"
                            .to_owned(),
                    ));
                }
            }
            Ok(())
        }
        FsAction::Set {
            property,
            value,
            content,
            ..
        } => {
            if !readback_available(*property, *content, device) {
                return Ok(());
            }
            if *property == ContentProperty::Label {
                return verify_label(platform, device, *content, value);
            }
            let after = read_uuid(platform, *content, device)?;
            if matches!(value, PropertyValue::Generate) {
                if let Some(initial) = generate_before {
                    if property::normalize_uuid(&after) == property::normalize_uuid(initial) {
                        return Err(ExecError::Postcondition(
                            "recorded generated UUID completion is not confirmed: UUID still equals the initial baseline"
                                .to_owned(),
                        ));
                    }
                } else if !is_valid_generated_uuid_text(&after) {
                    return Err(ExecError::Postcondition(
                        "recorded generated UUID completion is not confirmed: current UUID/serial readback is not valid UUID or serial hex text"
                            .to_owned(),
                    ));
                }
                Ok(())
            } else {
                property::uuid_verdict(value, None, &after).map_err(ExecError::Postcondition)
            }
        }
    }
}

/// 块设备目标需要块层能力（分区视图、内核重读、挂载）。
///
/// 普通文件经 loop 得到分区视图，不受限；块设备目标在缺能力且无载体时按
/// "不支持"拒绝，而不是照常执行再得到内核 `EPERM`。
pub(super) fn ensure_block_capability<P: TargetIo + MountControl + ?Sized>(
    platform: &P,
    target: &Path,
) -> Result<(), ExecError> {
    match capability_refusal(
        platform.path_kind(target),
        platform.filesystem_ready(target),
    ) {
        Some(error) => Err(error),
        None => Ok(()),
    }
}

/// 纯判据：文件目标不需要块层能力；块设备目标按探测结果决定。
fn capability_refusal(kind: TargetKind, ready: bool) -> Option<ExecError> {
    if kind == TargetKind::BlockDevice && !ready {
        return Some(ExecError::Unsupported(
            "this host cannot adjust a block device's partition view (missing CAP_SYS_ADMIN) and \
             no VM carrier is configured; make DISKEDIT_VM_BUNDLE available or run on a host with \
             the capability"
                .to_owned(),
        ));
    }
    None
}

/// 计划里唯一的文件系统步骤、步骤号与它声明的区间。
fn fs_action(plan: &ConfirmedPlan) -> Result<(usize, FsAction, Region), ExecError> {
    let index = super::single_step_index(plan, "filesystem/content action", |kind| {
        matches!(
            kind,
            StepKind::MakeFilesystem { .. }
                | StepKind::GrowFilesystem { .. }
                | StepKind::ShrinkFilesystem { .. }
                | StepKind::RebuildSwap { .. }
                | StepKind::SetProperty { .. }
        )
    })?;
    let step = &plan.steps()[index];
    let action = match &step.kind {
        StepKind::MakeFilesystem {
            partition,
            filesystem,
            label,
        } => FsAction::Make {
            partition: *partition,
            filesystem: *filesystem,
            label: label.clone(),
        },
        StepKind::GrowFilesystem {
            partition,
            filesystem,
            bytes,
        } => FsAction::Grow {
            partition: *partition,
            filesystem: *filesystem,
            bytes: *bytes,
        },
        StepKind::ShrinkFilesystem {
            partition,
            filesystem,
            bytes,
        } => FsAction::Shrink {
            partition: *partition,
            filesystem: *filesystem,
            bytes: *bytes,
        },
        StepKind::RebuildSwap {
            partition,
            start_bytes,
            ..
        } => FsAction::RebuildSwap {
            partition: *partition,
            start_bytes: *start_bytes,
        },
        StepKind::SetProperty {
            partition,
            property,
            value,
            content,
        } => FsAction::Set {
            partition: *partition,
            property: *property,
            value: value.clone(),
            content: *content,
        },
        StepKind::Inspect
        | StepKind::Check { .. }
        | StepKind::ListRecords
        | StepKind::VerifyRecord { .. }
        | StepKind::ScanRecords
        | StepKind::WriteTable { .. }
        | StepKind::GrowFilesystemOnline { .. }
        | StepKind::ShrinkFilesystemOnline { .. }
        | StepKind::CopyPartition { .. }
        | StepKind::LvmPvShrink { .. }
        | StepKind::LvmGrowChain { .. }
        | StepKind::MovePartition { .. }
        | StepKind::RefreshKernelView { .. }
        | StepKind::RecoverRecords { .. } => {
            return Err(ExecError::InvalidPlan(
                "the filesystem action index does not point to a content step".to_owned(),
            ));
        }
    };
    let region = step.regions.first().copied().ok_or_else(|| {
        ExecError::InvalidPlan("the filesystem step declares no region".to_owned())
    })?;
    Ok((index, action, region))
}

/// 已在 `resolve_device` 时点核验的一步文件系统动作设备视图。
///
/// 外部工具仍按 `device()` 路径打开节点；内核对象可能在核验后被替换，因此这里
/// 不声称消除路径重开的 TOCTOU。`verified_rdev` 是该视图在核验时打开节点读到的
/// 设备号（普通文件为 `None`）；擦除与 spawn 前复核据此核对重开句柄与 loop 绑定。
pub(super) struct Device {
    binding: Option<LoopBinding>,
    path: Option<PathBuf>,
    verified_rdev: Option<u64>,
    partition: u32,
}

impl Device {
    pub(super) fn device(&self) -> &Path {
        match (&self.binding, &self.path) {
            (Some(binding), _) => binding.device(),
            (None, Some(path)) => path,
            (None, None) => Path::new(""),
        }
    }

    pub(super) fn loop_binding(&self) -> Option<&LoopBinding> {
        self.binding.as_ref()
    }

    pub(super) fn verified_rdev(&self) -> Option<u64> {
        self.verified_rdev
    }

    pub(super) fn partition(&self) -> u32 {
        self.partition
    }

    /// 取走临时 loop 绑定并显式释放一次；没有绑定或释放成功返回 `Ok(())`。
    ///
    /// 释放未证成功时返回带 loop 节点与人工分离指引的说明；绑定已被消耗，
    /// 后续析构不会再重复解绑。
    pub(super) fn release_loop(&mut self, platform: &dyn Platform) -> Result<(), String> {
        let Some(binding) = self.binding.take() else {
            return Ok(());
        };
        let node = binding.device().to_path_buf();
        platform
            .release_loop(binding)
            .map_err(|error| loop_detach_failure_text(platform, &node, &error))
    }
}

/// 组装未证成功的 loop 解绑说明；工具名取自端口目录，不在应用层硬编码可执行名。
pub(super) fn loop_detach_failure_text<P: ToolRunner + ?Sized>(
    platform: &P,
    node: &Path,
    error: &crate::platform::PlatformError,
) -> String {
    let tool = platform.tool_name(diskedit_core::fs::LOSETUP_STEP.program);
    format!(
        "loop detach for {} was not confirmed ({error}); a loop mapping may remain attached; inspect \
         loop mappings and, after confirming it belongs to this operation, detach it manually with \
         {tool} -d {} and verify it is gone before retrying or recovering",
        node.display(),
        node.display(),
    )
}

/// 设备解析中途失败时先显式释放已建立的 loop；释放成功保留原错误，释放失败转待恢复主错误。
fn release_loop_after_resolve_error<P: MountControl + ToolRunner + ?Sized>(
    platform: &P,
    binding: LoopBinding,
    primary: ExecError,
) -> ExecError {
    let node = binding.device().to_path_buf();
    match platform.release_loop(binding) {
        Ok(()) => primary,
        Err(error) => ExecError::WithContext {
            primary: Box::new(ExecError::WriteUncertain(loop_detach_failure_text(
                platform, &node, &error,
            ))),
            context: format!("the loop binding also failed during step preparation: {primary}"),
        },
    }
}

/// 解析一步内容动作设备所需的目标身份、授权区间与可选整盘探针。
pub(super) struct DeviceResolution<'a> {
    pub(super) target: &'a Path,
    pub(super) expected_target: diskedit_core::fingerprint::Fingerprint,
    pub(super) expected_disk_rdev: Option<u64>,
    pub(super) partition: u32,
    pub(super) base: u64,
    pub(super) len: u64,
    pub(super) disk_probe: Option<&'a dyn TargetHandle>,
}

#[cfg(test)]
pub(super) fn resolve_device<P: TargetIo + MountControl + ToolRunner + ?Sized>(
    platform: &P,
    target: &Path,
    expected_target: diskedit_core::fingerprint::Fingerprint,
    expected_disk_rdev: Option<u64>,
    partition: u32,
    base: u64,
    len: u64,
) -> Result<Device, ExecError> {
    let mut attempt = ExecutionAttempt::for_test();
    resolve_device_with_probe(
        platform,
        DeviceResolution {
            target,
            expected_target,
            expected_disk_rdev,
            partition,
            base,
            len,
            disk_probe: None,
        },
        &mut attempt,
        &mut |_| Ok(()),
    )
}

/// `disk_probe` 是写前闸已经打开的整盘句柄。块设备 superfloppy 必须用它证明
/// rdev 与整盘长度，不能再按 `/dev/sda0` 拼出一个不存在的分区节点。
///
/// `bind_loop` 已启动但失败或结局不明时，先按已发出副作用把 `attempt` 推进到写已发出
/// 或写不确定，再经 `declare_intent` 尝试写入非不可逆占位意图记录（内容写工具尚未启动）；
/// 记录写入失败时同时保留 loop 残留映射警告与记录错误。`Unstarted` 不推写发出也不建记录。
pub(super) fn resolve_device_with_probe<P: TargetIo + MountControl + ToolRunner + ?Sized>(
    platform: &P,
    resolution: DeviceResolution<'_>,
    attempt: &mut ExecutionAttempt,
    declare_intent: &mut dyn FnMut(&mut ExecutionAttempt) -> Result<(), ExecError>,
) -> Result<Device, ExecError> {
    let DeviceResolution {
        target,
        expected_target,
        expected_disk_rdev,
        partition,
        base,
        len,
        disk_probe,
    } = resolution;
    if partition != 0 {
        if base == 0 || len == 0 {
            return Err(ExecError::InvalidPlan(format!(
                "partition #{partition} content range is [{base}, +{len}); refusing to expose offset 0 or an empty range to a content tool"
            )));
        }
        let end = base.checked_add(len).ok_or_else(|| {
            ExecError::InvalidPlan("the partition content range overflows".to_owned())
        })?;
        if let Some(probe) = disk_probe
            && end > probe.len()
        {
            return Err(ExecError::InvalidPlan(format!(
                "partition #{partition} content range ends at byte {end}, beyond the {}-byte target",
                probe.len()
            )));
        }
    } else if base != 0 {
        return Err(ExecError::InvalidPlan(
            "whole-target partition 0 content range must start at offset 0".to_owned(),
        ));
    }
    match platform.path_kind(target) {
        // superfloppy：没有分区可偏移，工具直接作用在镜像文件上（e2fsprogs 一类接受
        // 常规文件）。有分区时仍经 loop 得到带偏移的块设备视图。
        TargetKind::File if partition == 0 && base == 0 => {
            // superfloppy 没有 loop 映射可核对；重新打开目标并从句柄 fstat
            // 取得身份，要求它与 gate/计划授权的是同一 dev+inode+长度对象。
            let handle = platform
                .open_target_read_only(target)
                .map_err(ExecError::from)?;
            let observed = handle.identity().map_err(ExecError::from)?;
            if !expected_target.accepts(Some(observed)) {
                return Err(ExecError::IdentityChanged(format!(
                    "{target:?} is not the same file object authorized by the write gate"
                )));
            }
            // partition=0/base=0 表示整个文件，而不是一个可忽略 len 的子区间。
            // 工具直接接收该文件路径；若授权区间较短，必须用带 sizelimit 的 loop，
            // 不能把整个文件交给工具后假装仍受 regions 限制。
            let file_len = handle.len();
            if len != file_len {
                return Err(ExecError::InvalidPlan(format!(
                    "the superfloppy content step authorizes {len} bytes at offset 0, but the opened file is {file_len} bytes; \
                     refusing to expose the whole file to a content tool"
                )));
            }
            Ok(Device {
                binding: None,
                verified_rdev: handle.block_device_number(),
                partition,
                path: Some(target.to_path_buf()),
            })
        }
        TargetKind::File => {
            let binding = match platform.bind_loop(target, base, len) {
                Launched::Unstarted(error) => return Err(ExecError::from(error)),
                Launched::Started(LoopBindOutcome::Bound(binding)) => binding,
                Launched::Started(LoopBindOutcome::Failed(error)) => {
                    attempt.note_write_issued();
                    let loop_why = format!(
                        "loop binding failed for {}: {error}; a loop mapping may have been \
                         attempted — inspect and detach any leftover loop mapping \
                         for this image before retrying",
                        target.display()
                    );
                    return Err(match declare_intent(attempt) {
                        Ok(()) => ExecError::Postcondition(loop_why),
                        Err(record_error) => ExecError::WithContext {
                            primary: Box::new(ExecError::Postcondition(loop_why)),
                            context: format!(
                                "additionally failed to record the recovery intent: {record_error}"
                            ),
                        },
                    });
                }
                Launched::Started(LoopBindOutcome::Indeterminate(reason, detail)) => {
                    let suffix = if detail.is_empty() {
                        String::new()
                    } else {
                        format!(" ({detail})")
                    };
                    let loop_why = format!(
                        "loop binding outcome is uncertain for {}: {reason}{suffix}; a loop \
                         mapping may remain attached — inspect and detach any \
                         leftover loop mapping for this image before retrying",
                        target.display()
                    );
                    attempt.note_write_uncertain();
                    return Err(match declare_intent(attempt) {
                        Ok(()) => ExecError::WriteUncertain(loop_why),
                        Err(record_error) => ExecError::WithContext {
                            primary: Box::new(ExecError::WriteUncertain(loop_why)),
                            context: format!(
                                "additionally failed to record the recovery intent: {record_error}"
                            ),
                        },
                    });
                }
            };
            if let Err(error) =
                platform.verify_loop_binding(&binding, target, expected_target, base, len)
            {
                return Err(release_loop_after_resolve_error(
                    platform,
                    binding,
                    ExecError::from(error),
                ));
            }
            let verified_rdev = match platform.open_target_read_only(binding.device()) {
                Ok(handle) => handle.block_device_number(),
                Err(error) => {
                    return Err(release_loop_after_resolve_error(
                        platform,
                        binding,
                        ExecError::from(error),
                    ));
                }
            };
            Ok(Device {
                binding: Some(binding),
                path: None,
                verified_rdev,
                partition,
            })
        }
        TargetKind::BlockDevice if partition == 0 && base == 0 => {
            let probe = disk_probe.ok_or_else(|| {
                ExecError::InvalidPlan(
                    "whole-disk superfloppy access requires the opened target handle".to_owned(),
                )
            })?;
            let observed_rdev = probe.block_device_number().ok_or_else(|| {
                ExecError::IdentityChanged(format!(
                    "the opened whole disk {target:?} provides no rdev; refusing superfloppy access"
                ))
            })?;
            if expected_disk_rdev != Some(observed_rdev) {
                return Err(ExecError::IdentityChanged(format!(
                    "{target:?} is not the same authorized whole-disk device"
                )));
            }
            // 严格端口语义要求无法确认拓扑时 Err，不能把探测失败当作整盘。
            if platform
                .partition_node_probe_handle(probe)
                .map_err(ExecError::from)?
            {
                return Err(ExecError::IdentityChanged(format!(
                    "{target:?} resolves to a partition, not the authorized whole disk"
                )));
            }
            // gate 之后按路径重开一次，防止 resolve 时路径已指向另一设备。
            // 这仍不保证外部工具随后第三次打开的是同一路径对象。
            let reopened = platform
                .open_target_read_only(target)
                .map_err(ExecError::from)?;
            let path_rdev = reopened.block_device_number().ok_or_else(|| {
                ExecError::IdentityChanged(format!(
                    "the reopened whole disk {target:?} provides no rdev"
                ))
            })?;
            if path_rdev != observed_rdev {
                return Err(ExecError::IdentityChanged(format!(
                    "{target:?} changed device after the write gate"
                )));
            }
            if platform
                .partition_node_probe_handle(reopened.as_ref())
                .map_err(ExecError::from)?
            {
                return Err(ExecError::IdentityChanged(format!(
                    "the reopened {target:?} is a partition, not the authorized whole disk"
                )));
            }
            let disk_len = reopened.len();
            if len != disk_len {
                return Err(ExecError::InvalidPlan(format!(
                    "the superfloppy content step authorizes {len} bytes at offset 0, but the opened whole disk is {disk_len} bytes; \
                     refusing to expose a different device range to a content tool"
                )));
            }
            Ok(Device {
                binding: None,
                path: Some(target.to_path_buf()),
                verified_rdev: Some(path_rdev),
                partition,
            })
        }
        TargetKind::BlockDevice => {
            let path = platform
                .open_verified_partition(target, expected_disk_rdev, partition, base, len)
                .map_err(ExecError::from)?;
            let verified_rdev = platform
                .open_target_read_only(&path)
                .map_err(ExecError::from)?
                .block_device_number();
            Ok(Device {
                binding: None,
                path: Some(path),
                verified_rdev,
                partition,
            })
        }
        TargetKind::Other => Err(ExecError::InvalidPlan(
            "the target is neither an image nor a block device".to_owned(),
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::execute::ExecError;
    use crate::platform::TargetKind;
    use crate::platform::testing::{FakePlatform, IDENTITY};

    fn fingerprint() -> diskedit_core::fingerprint::Fingerprint {
        IDENTITY
    }

    #[test]
    fn file_superfloppy_rejects_a_authorized_subrange_before_any_tool() {
        let platform = FakePlatform::with_target(vec![0u8; 4096]);
        let error = resolve_device(
            &platform,
            Path::new("image"),
            fingerprint(),
            None,
            0,
            0,
            512,
        )
        .err()
        .expect("短 region 不能换得整个文件路径");
        assert!(matches!(error, ExecError::InvalidPlan(_)), "{error:?}");
        assert!(platform.calls().is_empty());
    }

    #[test]
    fn file_superfloppy_accepts_only_the_whole_file_length() {
        let platform = FakePlatform::with_target(vec![0u8; 4096]);
        let device = resolve_device(
            &platform,
            Path::new("image"),
            fingerprint(),
            None,
            0,
            0,
            4096,
        )
        .expect("整个文件仍是合法 superfloppy");
        assert_eq!(device.device(), Path::new("image"));
    }

    #[test]
    fn block_superfloppy_uses_the_whole_disk_and_never_partition_zero() {
        let mut platform = FakePlatform::with_target(vec![0u8; 4096]);
        platform.path_kind = TargetKind::BlockDevice;
        platform.block_rdev = Some(8 << 8);
        let probe = platform
            .open_target_read_only(Path::new("/dev/sda"))
            .expect("整盘句柄");
        let device = resolve_device_with_probe(
            &platform,
            DeviceResolution {
                target: Path::new("/dev/sda"),
                expected_target: fingerprint(),
                expected_disk_rdev: Some(8 << 8),
                partition: 0,
                base: 0,
                len: 4096,
                disk_probe: Some(probe.as_ref()),
            },
            &mut ExecutionAttempt::for_test(),
            &mut |_| Ok(()),
        )
        .expect("0 号 superfloppy 应直接使用已验证整盘");
        assert_eq!(device.device(), Path::new("/dev/sda"));
        assert!(
            platform
                .partition_verification_calls
                .lock()
                .unwrap()
                .is_empty(),
            "不得寻找或验证 sda0"
        );
    }

    #[test]
    fn block_superfloppy_rejects_length_rdev_and_partition_topology_mismatches() {
        for (len, rdev, is_partition) in [
            (512, Some(8 << 8), false),
            (4096, None, false),
            (4096, Some(9 << 8), false),
            (4096, Some(8 << 8), true),
        ] {
            let mut platform = FakePlatform::with_target(vec![0u8; 4096]);
            platform.path_kind = TargetKind::BlockDevice;
            platform.block_rdev = rdev;
            platform.handle_is_partition = is_partition;
            let probe = platform
                .open_target_read_only(Path::new("/dev/sda"))
                .expect("句柄");
            let result = resolve_device_with_probe(
                &platform,
                DeviceResolution {
                    target: Path::new("/dev/sda"),
                    expected_target: fingerprint(),
                    expected_disk_rdev: Some(8 << 8),
                    partition: 0,
                    base: 0,
                    len,
                    disk_probe: Some(probe.as_ref()),
                },
                &mut ExecutionAttempt::for_test(),
                &mut |_| Ok(()),
            );
            assert!(
                result.is_err(),
                "必须拒绝 len={len} rdev={rdev:?} partition={is_partition}"
            );
            assert!(platform.calls().is_empty());
        }
    }

    #[test]
    fn block_partition_one_keeps_strict_partition_verification() {
        let mut platform = FakePlatform::with_target(vec![0u8; 4096]);
        platform.path_kind = TargetKind::BlockDevice;
        *platform.verified_partition.lock().unwrap() = Some((1, 2048, 1024));
        let device = resolve_device(
            &platform,
            Path::new("/dev/sda"),
            fingerprint(),
            Some(8 << 8),
            1,
            2048,
            1024,
        )
        .expect("1 号分区继续走严格验证");
        assert_eq!(device.device(), Path::new("/dev/sda1"));
        assert_eq!(
            platform
                .partition_verification_calls
                .lock()
                .unwrap()
                .as_slice(),
            &[(1, 2048, 1024)]
        );
    }

    #[test]
    fn a_block_device_without_the_capability_is_refused_as_unsupported() {
        // 普通文件经 loop 得到分区视图，不需要块层能力。
        assert!(capability_refusal(TargetKind::File, false).is_none());
        // 块设备缺能力且无载体：按不支持拒绝，而不是照常执行再得到 EPERM。
        assert!(matches!(
            capability_refusal(TargetKind::BlockDevice, false),
            Some(ExecError::Unsupported(_))
        ));
        // 有能力时放行。
        assert!(capability_refusal(TargetKind::BlockDevice, true).is_none());
    }

    fn confirmed_fs_step_plan(
        kind: StepKind,
        target: &[u8],
        resumed: Option<&[u8]>,
    ) -> ConfirmedPlan {
        let total_bytes = target.len() as u64;
        let region = Region::sized(0, total_bytes).expect("全目标区间");
        let step = crate::app::decide::Step::new(kind, vec![region]);
        let stamp_region = Region::sized(0, 512).expect("摘要区间");
        let stamp =
            diskedit_core::table::TableSnapshot::from_parts(vec![stamp_region], &[&target[..512]]);
        let occupancy = crate::app::decide::OccupancySnapshot {
            scope: crate::app::decide::OccupancyScope::Target,
            occupancy: crate::platform::Occupancy::Idle,
            partition: None,
            extra_partitions: Vec::new(),
        };
        let context = crate::app::decide::WriteContext::new(
            stamp,
            occupancy,
            crate::app::decide::GeometryExpectation::NotApplicable(512),
        );
        let mut plan = crate::app::decide::Plan::write(
            vec![step],
            IDENTITY.try_strong().expect("强身份"),
            context,
        )
        .expect("FS 计划可构造");
        if let Some(bytes) = resumed {
            plan.mark_resumed_scene(bytes);
        }
        let current = diskedit_core::evidence::Observation::known(
            IDENTITY,
            diskedit_core::evidence::Source::new("test"),
        );
        crate::app::decide::confirm(plan, true, &current).expect("FS 计划可确认")
    }

    fn fs_test_tool(
        outcome: crate::platform::ToolOutcome,
        stdout: &str,
    ) -> crate::platform::ToolRun {
        crate::platform::ToolRun {
            outcome,
            stdout: stdout.to_owned(),
            stderr: String::new(),
        }
    }

    fn strip_terminal_commit(bytes: &[u8]) -> Vec<u8> {
        let decoded = diskedit_core::record::decode(bytes).expect("记录可解码");
        let mut frames = decoded.frames;
        assert_eq!(
            frames.last().map(|frame| frame.kind),
            Some(diskedit_core::record::FrameKind::Committed)
        );
        frames.pop();
        diskedit_core::record::encode(&decoded.body, &frames).expect("无终态记录可编码")
    }

    fn apply_swap_header_args(target: &std::sync::Arc<std::sync::Mutex<Vec<u8>>>, args: &[String]) {
        let mut bytes = target.lock().unwrap();
        bytes[1036..1068].fill(0);
        bytes[4096 - 10..4096].copy_from_slice(b"SWAPSPACE2");
        if let Some(at) = args.iter().position(|arg| arg == "-U") {
            let hex: String = args[at + 1].chars().filter(|c| *c != '-').collect();
            for i in 0..16 {
                bytes[1036 + i] = u8::from_str_radix(&hex[2 * i..2 * i + 2], 16).unwrap();
            }
        }
        if let Some(at) = args.iter().position(|arg| arg == "-L") {
            let label = args[at + 1].as_bytes();
            bytes[1052..1052 + label.len()].copy_from_slice(label);
        }
    }

    #[test]
    fn swap_rebuild_binds_identity_in_atomic_evidence_across_a_wiped_header_rerun() {
        let total = 1usize << 20;
        let mut bytes = vec![0u8; total];
        bytes[1036..1052].copy_from_slice(&[
            0xde, 0xad, 0xbe, 0xef, 0xca, 0xfe, 0x4b, 0xab, 0x8d, 0xef, 0x01, 0x23, 0x45, 0x67,
            0x89, 0xab,
        ]);
        bytes[1052..1055].copy_from_slice(b"SWP");
        bytes[4096 - 10..4096].copy_from_slice(b"SWAPSPACE2");
        let original_uuid = "deadbeef-cafe-4bab-8def-0123456789ab";
        let step = StepKind::RebuildSwap {
            partition: 0,
            start_bytes: 0,
            bytes: total as u64,
        };
        let plan = confirmed_fs_step_plan(step.clone(), &bytes, None);
        let mut platform = FakePlatform::with_target(bytes.clone())
            .with_occupancy(crate::platform::Occupancy::Idle);
        platform.path_kind = TargetKind::File;

        // 首跑：mkswap 把盘头擦花后失败（退出码非零）。意图与身份证据已先原子落盘。
        let arc1 = platform.target.clone().unwrap();
        *platform.tool_effect.lock().unwrap() = Some(Box::new(move |_, _| {
            arc1.lock().unwrap()[1036..1068].fill(0);
        }));
        platform
            .replies
            .lock()
            .unwrap()
            .push_back(fs_test_tool(crate::platform::ToolOutcome::Failed(1), ""));
        let mut attempt = crate::app::execute::attempt::ExecutionAttempt::for_test();
        execute_plan(&platform, Path::new("memory"), &plan, &mut attempt)
            .expect_err("mkswap 失败应报错并保留记录");

        let (record_path, pending_bytes) = platform
            .files
            .lock()
            .unwrap()
            .iter()
            .next()
            .map(|(k, v)| (k.clone(), v.clone()))
            .expect("首跑失败留下记录");
        let decoded = diskedit_core::record::decode(&pending_bytes).expect("记录可解码");
        assert_eq!(decoded.frames.len(), 2, "意图与 swap 身份证据同批两帧");
        assert!(
            decoded.frames[1]
                .intent
                .starts_with(swap::SWAP_IDENTITY_EVIDENCE_TAG)
        );
        let record_writes = platform
            .events
            .lock()
            .unwrap()
            .iter()
            .filter(|event| {
                matches!(
                    **event,
                    "record-write" | "completion-record" | "commit-record"
                )
            })
            .count();
        assert_eq!(record_writes, 1, "首跑写前只做一次原子记录写入");
        let first_calls = platform.calls();
        assert_eq!(
            first_calls.len(),
            1,
            "首跑只调了一次 mkswap：{first_calls:?}"
        );
        assert!(first_calls[0].1.contains(&original_uuid.to_owned()));
        assert!(first_calls[0].1.contains(&"SWP".to_owned()));

        // 两轮之间盘头已是全零（上一轮擦花后未写入身份）；重跑必须从证据帧取回原身份。
        assert!(
            platform.target.as_ref().unwrap().lock().unwrap()[1036..1068]
                .iter()
                .all(|b| *b == 0)
        );
        platform.calls.lock().unwrap().clear();
        let arc2 = platform.target.clone().unwrap();
        *platform.tool_effect.lock().unwrap() = Some(Box::new(move |_, args| {
            apply_swap_header_args(&arc2, args);
        }));
        platform
            .replies
            .lock()
            .unwrap()
            .push_back(fs_test_tool(crate::platform::ToolOutcome::Succeeded, ""));
        let resumed = confirmed_fs_step_plan(step, &vec![0u8; total], Some(&pending_bytes));
        let mut attempt2 = crate::app::execute::attempt::ExecutionAttempt::begin(&resumed);
        execute_plan(&platform, Path::new("memory"), &resumed, &mut attempt2)
            .expect("盘头被擦坏后重跑仍按绑定身份恢复原 UUID/label 并收尾");

        let second_calls = platform.calls();
        assert_eq!(
            second_calls.len(),
            1,
            "重跑只调一次 mkswap：{second_calls:?}"
        );
        assert!(
            second_calls[0].1.contains(&original_uuid.to_owned()),
            "重跑仍必须把原 UUID 传给 -U，不得退成随机 UUID：{:?}",
            second_calls[0].1
        );
        assert!(second_calls[0].1.contains(&"SWP".to_owned()));
        assert!(
            platform.files.lock().unwrap().is_empty(),
            "成功后记录已清理"
        );
        let _ = record_path;
    }

    fn ext4_uuid_line(hyphenated: &str) -> String {
        format!("Filesystem UUID: {hyphenated}\n")
    }

    fn seed_record_files(platform: &FakePlatform, key: PathBuf, bytes: Vec<u8>) {
        platform.files.lock().unwrap().insert(key, bytes);
    }

    #[test]
    fn generate_uuid_binds_initial_baseline_and_is_idempotent_on_resume() {
        let total = 1usize << 20;
        let bytes = vec![0u8; total];
        let content = ContentKind::Filesystem(diskedit_core::fs::FsKind::Ext);
        let step = StepKind::SetProperty {
            partition: 0,
            property: ContentProperty::Uuid,
            value: PropertyValue::Generate,
            content,
        };
        let plan = confirmed_fs_step_plan(step.clone(), &bytes, None);
        let mut platform = FakePlatform::with_target(bytes.clone())
            .with_occupancy(crate::platform::Occupancy::Idle);
        platform.path_kind = TargetKind::File;

        // 首跑：读初始 UUID -> tune2fs 写新 UUID -> 回读新 UUID -> 目标同步失败留记录。
        platform.replies.lock().unwrap().extend([
            fs_test_tool(
                crate::platform::ToolOutcome::Succeeded,
                &ext4_uuid_line("11111111-1111-4111-8111-111111111111"),
            ),
            fs_test_tool(crate::platform::ToolOutcome::Succeeded, ""),
            fs_test_tool(
                crate::platform::ToolOutcome::Succeeded,
                &ext4_uuid_line("22222222-2222-4222-8222-222222222222"),
            ),
        ]);
        platform
            .fail_barrier_at
            .store(1, std::sync::atomic::Ordering::SeqCst);
        let mut attempt = crate::app::execute::attempt::ExecutionAttempt::for_test();
        execute_plan(&platform, Path::new("memory"), &plan, &mut attempt)
            .expect_err("目标同步失败留下未完成的 UUID 生成记录");
        assert_eq!(platform.calls().len(), 3, "首跑执行了写与写后回读");

        let (record_path, pending_bytes) = platform
            .files
            .lock()
            .unwrap()
            .iter()
            .next()
            .map(|(k, v)| (k.clone(), v.clone()))
            .expect("未完成记录");

        // 重跑 A：当前盘头已是上一轮生成的新 UUID（与证据帧首次基线不同）-> 只读核对一次后跳过写工具直接收尾。
        platform.calls.lock().unwrap().clear();
        platform
            .fail_barrier_at
            .store(0, std::sync::atomic::Ordering::SeqCst);
        platform.replies.lock().unwrap().clear();
        platform.replies.lock().unwrap().push_back(fs_test_tool(
            crate::platform::ToolOutcome::Succeeded,
            &ext4_uuid_line("22222222-2222-4222-8222-222222222222"),
        ));
        let resumed = confirmed_fs_step_plan(step.clone(), &bytes, Some(&pending_bytes));
        let mut attempt2 = crate::app::execute::attempt::ExecutionAttempt::begin(&resumed);
        execute_plan(&platform, Path::new("memory"), &resumed, &mut attempt2)
            .expect("已改变的 UUID 重跑应跳过写工具并收敛清理记录");
        let calls2 = platform.calls();
        assert_eq!(calls2.len(), 1, "重跑只做一次只读 UUID 核对：{calls2:?}");
        assert!(calls2[0].1.contains(&"-l".to_owned()), "{calls2:?}");
        assert!(
            !calls2[0].1.iter().any(|arg| arg == "random"),
            "重跑 A 不得下发随机 UUID 写参数：{calls2:?}"
        );
        assert!(platform.files.lock().unwrap().is_empty());

        // 重跑 B：当前 UUID 仍等于首次基线（上一轮工具实际未生效）-> 以证据帧基线执行一次写并按基线验收。
        let mut platform_b =
            FakePlatform::with_target(bytes).with_occupancy(crate::platform::Occupancy::Idle);
        platform_b.path_kind = TargetKind::File;
        seed_record_files(&platform_b, record_path, pending_bytes.clone());
        platform_b.replies.lock().unwrap().extend([
            // skip_generated 只读核对：仍是首次基线 UUID
            fs_test_tool(
                crate::platform::ToolOutcome::Succeeded,
                &ext4_uuid_line("11111111-1111-4111-8111-111111111111"),
            ),
            // 执行 tune2fs 随机写
            fs_test_tool(crate::platform::ToolOutcome::Succeeded, ""),
            // 写后回读：变成新 UUID
            fs_test_tool(
                crate::platform::ToolOutcome::Succeeded,
                &ext4_uuid_line("33333333-3333-4333-8333-333333333333"),
            ),
        ]);
        let mut attempt_b = crate::app::execute::attempt::ExecutionAttempt::begin(&resumed);
        execute_plan(&platform_b, Path::new("memory"), &resumed, &mut attempt_b)
            .expect("未改变的 UUID 重跑必须执行写并验收新值");
        let calls_b = platform_b.calls();
        assert_eq!(
            calls_b.len(),
            3,
            "核对 + 写 + 写后回读共 3 次工具调用：{calls_b:?}"
        );
        assert!(
            calls_b[1].1.iter().any(|arg| arg == "random"),
            "{calls_b:?}"
        );
        assert!(platform_b.files.lock().unwrap().is_empty());
    }

    #[test]
    fn completed_fs_record_verifies_read_only_and_commits_cleanup() {
        let total = 1usize << 20;
        let bytes = vec![0u8; total];
        let content = ContentKind::Filesystem(diskedit_core::fs::FsKind::Ext);
        let target_uuid = "44444444-4444-4444-8444-444444444444";
        let step = StepKind::SetProperty {
            partition: 0,
            property: ContentProperty::Uuid,
            value: PropertyValue::Text(target_uuid.to_owned()),
            content,
        };
        let plan = confirmed_fs_step_plan(step.clone(), &bytes, None);
        let mut platform = FakePlatform::with_target(bytes.clone())
            .with_occupancy(crate::platform::Occupancy::Idle);
        platform.path_kind = TargetKind::File;
        platform.replies.lock().unwrap().extend([
            fs_test_tool(crate::platform::ToolOutcome::Succeeded, ""),
            fs_test_tool(
                crate::platform::ToolOutcome::Succeeded,
                &ext4_uuid_line(target_uuid),
            ),
        ]);
        platform
            .fail_next_remove
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let mut attempt = crate::app::execute::attempt::ExecutionAttempt::for_test();
        execute_plan(&platform, Path::new("memory"), &plan, &mut attempt)
            .expect_err("注入 remove 失败使完成帧记录留在盘上");
        let (record_path, committed) = platform
            .files
            .lock()
            .unwrap()
            .iter()
            .next()
            .map(|(k, v)| (k.clone(), v.clone()))
            .expect("完成帧记录存在");
        let without_terminal = strip_terminal_commit(&committed);
        seed_record_files(&platform, record_path.clone(), without_terminal.clone());

        // 正例：当前 UUID 已达计划值 -> 只读回读后提交清理，不调用写工具。
        platform.calls.lock().unwrap().clear();
        platform.replies.lock().unwrap().push_back(fs_test_tool(
            crate::platform::ToolOutcome::Succeeded,
            &ext4_uuid_line(target_uuid),
        ));
        let resumed = confirmed_fs_step_plan(step.clone(), &bytes, Some(&without_terminal));
        let mut attempt2 = crate::app::execute::attempt::ExecutionAttempt::begin(&resumed);
        let result = execute_plan(&platform, Path::new("memory"), &resumed, &mut attempt2);
        assert!(
            result.is_ok(),
            "完成帧记录满足目标时应只读核对并提交清理：{result:?}"
        );
        assert!(platform.files.lock().unwrap().is_empty());
        let calls = platform.calls();
        assert_eq!(calls.len(), 1, "只应执行一次只读 UUID 回读：{calls:?}");
        assert!(calls[0].1.contains(&"-l".to_owned()));

        // 反例：目标 UUID 与计划不符 -> 只读核对失败保留记录，绝不重跑写工具。
        seed_record_files(&platform, record_path, without_terminal);
        platform.calls.lock().unwrap().clear();
        platform.replies.lock().unwrap().push_back(fs_test_tool(
            crate::platform::ToolOutcome::Succeeded,
            &ext4_uuid_line("99999999-9999-4999-8999-999999999999"),
        ));
        let mut attempt3 = crate::app::execute::attempt::ExecutionAttempt::begin(&resumed);
        let negative = execute_plan(&platform, Path::new("memory"), &resumed, &mut attempt3);
        assert!(negative.is_err(), "目标不满足时不得按完成帧收尾成功");
        assert!(
            !platform.files.lock().unwrap().is_empty(),
            "反例必须保留记录待恢复"
        );
        let neg_calls = platform.calls();
        assert_eq!(neg_calls.len(), 1, "反例只读一次也不写工具：{neg_calls:?}");
        assert!(neg_calls[0].1.contains(&"-l".to_owned()));
    }

    fn run_loop_bind_outcome_with_failing_record_write(
        outcome: crate::platform::LoopBindOutcome,
    ) -> crate::app::execute::Outcome {
        let total = 8192u64;
        let platform = FakePlatform::with_target(vec![0u8; total as usize])
            .with_occupancy(crate::platform::Occupancy::Idle);
        platform
            .loop_replies
            .lock()
            .unwrap()
            .push_back(crate::platform::Launched::Started(outcome));
        platform
            .fail_next_write
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let mut attempt = ExecutionAttempt::for_test();
        let mut session = RecordSession::prepare(&platform, fingerprint(), total, &mut attempt)
            .expect("准备会话");
        let mut declare = |attempt: &mut ExecutionAttempt| {
            session.declare_intent_placeholder(attempt, [0x33; 32], b"filesystem")
        };
        let error = resolve_device_with_probe(
            &platform,
            DeviceResolution {
                target: Path::new("disk.img"),
                expected_target: fingerprint(),
                expected_disk_rdev: None,
                partition: 1,
                base: 512,
                len: 4096,
                disk_probe: None,
            },
            &mut attempt,
            &mut declare,
        )
        .err()
        .expect("loop 失败必须返回错误");
        drop(declare);
        drop(session);
        attempt.fail(error)
    }

    #[test]
    fn loop_bind_failed_keeps_loop_context_and_needs_recovery_when_record_write_fails() {
        let outcome = run_loop_bind_outcome_with_failing_record_write(
            crate::platform::LoopBindOutcome::Failed(
                crate::platform::PlatformError::not_applicable("losetup exited with code 1"),
            ),
        );
        assert_eq!(
            outcome.state(),
            crate::app::execute::ExecutionState::NeedsRecovery,
            "{outcome:?}"
        );
        assert_eq!(
            crate::app::report::exit::exit_of(&outcome),
            5,
            "{outcome:?}"
        );
        let reason = outcome.reason().expect("原因");
        assert!(reason.contains("leftover loop mapping"), "{reason}");
        assert!(reason.contains("injected record write failure"), "{reason}");
    }

    #[test]
    fn loop_bind_indeterminate_keeps_loop_context_and_needs_recovery_when_record_write_fails() {
        let outcome = run_loop_bind_outcome_with_failing_record_write(
            crate::platform::LoopBindOutcome::Indeterminate(
                crate::platform::IndeterminateReason::TimedOut,
                "timed out".to_owned(),
            ),
        );
        assert_eq!(
            outcome.state(),
            crate::app::execute::ExecutionState::NeedsRecovery,
            "{outcome:?}"
        );
        assert_eq!(
            crate::app::report::exit::exit_of(&outcome),
            5,
            "{outcome:?}"
        );
        let reason = outcome.reason().expect("原因");
        assert!(reason.contains("leftover loop mapping"), "{reason}");
        assert!(reason.contains("injected record write failure"), "{reason}");
    }

    #[test]
    fn sixteen_hex_ntfs_serial_is_accepted_as_generate_baseline() {
        assert_eq!(
            decode_initial_uuid(b"a1b2c3d4e5f60718").expect("16 位十六进制序列号可解码"),
            "a1b2c3d4e5f60718"
        );
        assert!(decode_initial_uuid(b"a1b2c3d4e5f6071").is_err());
        assert!(decode_initial_uuid(b"a1b2c3d4e5f6071g").is_err());
        assert!(decode_initial_uuid(b"a1b2c3d4e5f6071800").is_err());
    }

    fn ntfs_serial_line(serial: &str) -> String {
        format!("Serial number : {serial}\n")
    }

    #[test]
    fn ntfs_generate_resume_uses_16_hex_baseline_to_skip_write_and_clean_record() {
        let total = 1usize << 20;
        let bytes = vec![0u8; total];
        let content = ContentKind::Filesystem(diskedit_core::fs::FsKind::Ntfs);
        let step = StepKind::SetProperty {
            partition: 0,
            property: ContentProperty::Uuid,
            value: PropertyValue::Generate,
            content,
        };
        let plan = confirmed_fs_step_plan(step.clone(), &bytes, None);
        let mut platform = FakePlatform::with_target(bytes.clone())
            .with_occupancy(crate::platform::Occupancy::Idle);
        platform.path_kind = TargetKind::File;
        platform.replies.lock().unwrap().extend([
            fs_test_tool(
                crate::platform::ToolOutcome::Succeeded,
                &ntfs_serial_line("a1b2c3d4e5f60718"),
            ),
            fs_test_tool(crate::platform::ToolOutcome::Succeeded, ""),
            fs_test_tool(
                crate::platform::ToolOutcome::Succeeded,
                &ntfs_serial_line("b2c3d4e5f6071829"),
            ),
        ]);
        platform
            .fail_barrier_at
            .store(1, std::sync::atomic::Ordering::SeqCst);
        let mut attempt = ExecutionAttempt::for_test();
        execute_plan(&platform, Path::new("memory"), &plan, &mut attempt)
            .expect_err("完成帧前的目标屏障失败必须保留记录");

        let (_, pending_bytes) = platform
            .files
            .lock()
            .unwrap()
            .iter()
            .next()
            .map(|(k, v)| (k.clone(), v.clone()))
            .expect("留下未完成记录");
        assert!(
            diskedit_core::record::decode(&pending_bytes)
                .expect("记录可解码")
                .frames
                .iter()
                .any(|f| f.intent.starts_with(GENERATED_UUID_BEFORE_TAG)),
            "首跑已把 16 位序列号基线写入证据帧"
        );

        platform.calls.lock().unwrap().clear();
        platform
            .fail_barrier_at
            .store(0, std::sync::atomic::Ordering::SeqCst);
        platform.replies.lock().unwrap().clear();
        platform.replies.lock().unwrap().push_back(fs_test_tool(
            crate::platform::ToolOutcome::Succeeded,
            &ntfs_serial_line("b2c3d4e5f6071829"),
        ));
        let resumed = confirmed_fs_step_plan(step, &bytes, Some(&pending_bytes));
        let mut attempt2 = ExecutionAttempt::begin(&resumed);
        execute_plan(&platform, Path::new("memory"), &resumed, &mut attempt2)
            .expect("当前序列号已不同于记录基线时应跳过写工具并提交清理");
        assert!(platform.files.lock().unwrap().is_empty(), "记录应被清理");
        let calls = platform.calls();
        assert_eq!(calls.len(), 1, "只应做一次只读序列号核对：{calls:?}");
        assert!(
            !calls[0].1.iter().any(|arg| arg.contains("new-serial")),
            "重跑不得再下发 --new-serial：{calls:?}"
        );
    }

    #[test]
    fn completed_generate_without_baseline_evidence_only_reads_and_cleans_up() {
        let total = 1usize << 20;
        let bytes = vec![0u8; total];
        let content = ContentKind::Filesystem(diskedit_core::fs::FsKind::Ext);
        let initial_uuid = "11111111-1111-4111-8111-111111111111";
        let generated_uuid = "55555555-5555-4555-8555-555555555555";
        let step = StepKind::SetProperty {
            partition: 0,
            property: ContentProperty::Uuid,
            value: PropertyValue::Generate,
            content,
        };
        let plan = confirmed_fs_step_plan(step.clone(), &bytes, None);
        let mut platform = FakePlatform::with_target(bytes.clone())
            .with_occupancy(crate::platform::Occupancy::Idle);
        platform.path_kind = TargetKind::File;
        platform.replies.lock().unwrap().extend([
            fs_test_tool(
                crate::platform::ToolOutcome::Succeeded,
                &ext4_uuid_line(initial_uuid),
            ),
            fs_test_tool(crate::platform::ToolOutcome::Succeeded, ""),
            fs_test_tool(
                crate::platform::ToolOutcome::Succeeded,
                &ext4_uuid_line(generated_uuid),
            ),
        ]);
        platform
            .fail_next_remove
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let mut attempt = ExecutionAttempt::for_test();
        execute_plan(&platform, Path::new("memory"), &plan, &mut attempt)
            .expect_err("注入 remove 失败使完成帧记录留在盘上");
        let (record_path, committed) = platform
            .files
            .lock()
            .unwrap()
            .iter()
            .next()
            .map(|(k, v)| (k.clone(), v.clone()))
            .expect("完成帧记录存在");
        let with_baseline = strip_terminal_commit(&committed);
        let mut stripped = diskedit_core::record::decode(&with_baseline).expect("记录可解码");
        stripped
            .frames
            .retain(|frame| !frame.intent.starts_with(GENERATED_UUID_BEFORE_TAG));
        for (seq, frame) in stripped.frames.iter_mut().enumerate() {
            frame.seq = u32::try_from(seq).expect("帧序号");
        }
        let without_baseline = diskedit_core::record::encode(&stripped.body, &stripped.frames)
            .expect("重编码无证据记录");

        let mut no_baseline_platform = FakePlatform::with_target(bytes.clone())
            .with_occupancy(crate::platform::Occupancy::Idle);
        no_baseline_platform.path_kind = TargetKind::File;
        no_baseline_platform
            .files
            .lock()
            .unwrap()
            .insert(record_path.clone(), without_baseline.clone());
        no_baseline_platform.replies.lock().unwrap().extend([
            fs_test_tool(
                crate::platform::ToolOutcome::Succeeded,
                &ext4_uuid_line(generated_uuid),
            ),
            fs_test_tool(
                crate::platform::ToolOutcome::Succeeded,
                &ext4_uuid_line(generated_uuid),
            ),
        ]);
        let no_baseline_plan =
            confirmed_fs_step_plan(step.clone(), &bytes, Some(&without_baseline));
        let mut no_baseline_attempt = ExecutionAttempt::begin(&no_baseline_plan);
        execute_plan(
            &no_baseline_platform,
            Path::new("memory"),
            &no_baseline_plan,
            &mut no_baseline_attempt,
        )
        .expect("无基线证据的已完成记录只读核对可读有效后应提交清理");
        assert!(no_baseline_platform.files.lock().unwrap().is_empty());
        let calls = no_baseline_platform.calls();
        assert!(!calls.is_empty(), "必须实际做只读 UUID 核对");
        for (_, args) in &calls {
            assert!(args.contains(&"-l".to_owned()), "只允许只读调用：{calls:?}");
            assert!(
                !args.iter().any(|a| a == "random"),
                "不得下发写 UUID：{calls:?}"
            );
        }

        let mut with_evidence_platform = FakePlatform::with_target(bytes.clone())
            .with_occupancy(crate::platform::Occupancy::Idle);
        with_evidence_platform.path_kind = TargetKind::File;
        with_evidence_platform
            .files
            .lock()
            .unwrap()
            .insert(record_path, with_baseline.clone());
        with_evidence_platform.replies.lock().unwrap().extend([
            fs_test_tool(
                crate::platform::ToolOutcome::Succeeded,
                &ext4_uuid_line(initial_uuid),
            ),
            fs_test_tool(
                crate::platform::ToolOutcome::Succeeded,
                &ext4_uuid_line(initial_uuid),
            ),
        ]);
        let evidence_plan = confirmed_fs_step_plan(step, &bytes, Some(&with_baseline));
        let mut evidence_attempt = ExecutionAttempt::begin(&evidence_plan);
        let negative = execute_plan(
            &with_evidence_platform,
            Path::new("memory"),
            &evidence_plan,
            &mut evidence_attempt,
        );
        assert!(
            negative.is_err(),
            "有证据记录当前 UUID 仍等于基线时必须失败"
        );
        assert!(!with_evidence_platform.files.lock().unwrap().is_empty());
    }

    #[test]
    fn completed_offline_xfs_grow_without_mount_verifies_via_temporary_mount_and_cleans_up() {
        let total = 1usize << 20;
        let bytes = vec![0u8; total];
        let probe_stdout = "data = bsize=4096 blocks=256\n";
        let step = StepKind::GrowFilesystem {
            partition: 0,
            filesystem: diskedit_core::fs::FsKind::Xfs,
            bytes: total as u64,
        };
        let plan = confirmed_fs_step_plan(step.clone(), &bytes, None);
        let mut platform = FakePlatform::with_target(bytes.clone())
            .with_occupancy(crate::platform::Occupancy::Idle);
        platform.path_kind = TargetKind::File;
        platform.temp = Some(PathBuf::from("target/fixtures/xfs-completed-grow"));
        platform.device_mount_point = None;
        platform.replies.lock().unwrap().extend([
            fs_test_tool(crate::platform::ToolOutcome::Succeeded, ""),
            fs_test_tool(crate::platform::ToolOutcome::Succeeded, ""),
            fs_test_tool(crate::platform::ToolOutcome::Succeeded, probe_stdout),
            fs_test_tool(crate::platform::ToolOutcome::Succeeded, ""),
        ]);
        platform
            .fail_next_remove
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let mut attempt = ExecutionAttempt::for_test();
        execute_plan(&platform, Path::new("memory"), &plan, &mut attempt)
            .expect_err("首跑临时挂载扩容成功但记录删除失败留下完成帧记录");
        let (record_path, committed) = platform
            .files
            .lock()
            .unwrap()
            .iter()
            .next()
            .map(|(k, v)| (k.clone(), v.clone()))
            .expect("完成帧记录存在");
        let pending = strip_terminal_commit(&committed);
        platform
            .files
            .lock()
            .unwrap()
            .insert(record_path, pending.clone());

        platform.calls.lock().unwrap().clear();
        platform.removed.lock().unwrap().clear();
        platform.replies.lock().unwrap().clear();
        assert_eq!(platform.device_mount_point, None);
        platform.replies.lock().unwrap().extend([
            fs_test_tool(crate::platform::ToolOutcome::Succeeded, ""),
            fs_test_tool(crate::platform::ToolOutcome::Succeeded, probe_stdout),
            fs_test_tool(crate::platform::ToolOutcome::Succeeded, ""),
        ]);
        let resumed = confirmed_fs_step_plan(step, &bytes, Some(&pending));
        let mut attempt2 = ExecutionAttempt::begin(&resumed);
        execute_plan(&platform, Path::new("memory"), &resumed, &mut attempt2)
            .expect("未挂载离线 XFS 完成帧记录应经临时挂载只读探尺寸后提交清理");
        assert!(platform.files.lock().unwrap().is_empty(), "记录已清理");
        let calls = platform.calls();
        assert_eq!(calls.len(), 3, "只应有 mount、只读探针、umount：{calls:?}");
        assert_eq!(
            calls[0].0.kind(),
            diskedit_core::fs::ProgramKind::Mount,
            "{calls:?}"
        );
        assert_eq!(
            calls[1].0.kind(),
            diskedit_core::fs::ProgramKind::XfsGrowfs,
            "{calls:?}"
        );
        assert!(calls[1].1.contains(&"-n".to_owned()), "{calls:?}");
        assert_eq!(
            calls[2].0.kind(),
            diskedit_core::fs::ProgramKind::Umount,
            "{calls:?}"
        );
        assert!(
            !platform.removed.lock().unwrap().is_empty(),
            "临时挂载目录已卸载并清理"
        );
    }

    #[test]
    fn swap_resume_does_not_skip_when_magic_is_missing_despite_matching_uuid_label() {
        let total = 1usize << 20;
        let mut first_bytes = vec![0u8; total];
        first_bytes[1036..1052].copy_from_slice(&[0x11; 16]);
        first_bytes[1052..1055].copy_from_slice(b"SWP");
        first_bytes[4096 - 10..4096].copy_from_slice(b"SWAPSPACE2");
        let step = StepKind::RebuildSwap {
            partition: 0,
            start_bytes: 0,
            bytes: total as u64,
        };
        let plan = confirmed_fs_step_plan(step.clone(), &first_bytes, None);
        let mut first = FakePlatform::with_target(first_bytes.clone())
            .with_occupancy(crate::platform::Occupancy::Idle);
        first.path_kind = TargetKind::File;
        first
            .replies
            .lock()
            .unwrap()
            .push_back(fs_test_tool(crate::platform::ToolOutcome::Failed(1), ""));
        let mut first_attempt = ExecutionAttempt::for_test();
        execute_plan(&first, Path::new("memory"), &plan, &mut first_attempt)
            .expect_err("首跑 mkswap 失败留下带身份证据的记录");
        let (record_path, pending_bytes) = first
            .files
            .lock()
            .unwrap()
            .iter()
            .next()
            .map(|(k, v)| (k.clone(), v.clone()))
            .expect("首跑记录存在");

        let mut damaged_bytes = first_bytes.clone();
        damaged_bytes[4096 - 10..4096].fill(0);
        let mut platform = FakePlatform::with_target(damaged_bytes)
            .with_occupancy(crate::platform::Occupancy::Idle);
        platform.path_kind = TargetKind::File;
        platform
            .files
            .lock()
            .unwrap()
            .insert(record_path, pending_bytes.clone());
        platform
            .replies
            .lock()
            .unwrap()
            .push_back(fs_test_tool(crate::platform::ToolOutcome::Succeeded, ""));
        let target = platform.target.clone().expect("目标字节");
        *platform.tool_effect.lock().unwrap() = Some(Box::new(move |_, args| {
            apply_swap_header_args(&target, args);
        }));
        let current_bytes = platform.target_bytes();
        let resumed = confirmed_fs_step_plan(step, &current_bytes, Some(&pending_bytes));
        let mut attempt = ExecutionAttempt::begin(&resumed);
        execute_plan(&platform, Path::new("memory"), &resumed, &mut attempt)
            .expect("UUID/label 残留但魔数缺失时必须按绑定身份重跑 mkswap 并收尾");

        let mkswap_calls: Vec<_> = platform
            .calls()
            .into_iter()
            .filter(|(program, _)| *program == diskedit_core::fs::SWAP_REBUILD_STEP.program)
            .collect();
        assert_eq!(
            mkswap_calls.len(),
            1,
            "魔数缺失不得跳过 mkswap：{mkswap_calls:?}"
        );
        assert_eq!(
            &platform.target_bytes()[4096 - 10..4096],
            b"SWAPSPACE2",
            "重跑后魔数已恢复"
        );
        assert!(
            platform.files.lock().unwrap().is_empty(),
            "完成后记录已清理"
        );
    }

    #[test]
    fn completed_generate_without_baseline_evidence_rejects_malformed_readback() {
        fn build_record(
            content: ContentKind,
            initial_stdout: &str,
            generated_stdout: &str,
        ) -> (StepKind, PathBuf, Vec<u8>) {
            let total = 1usize << 20;
            let bytes = vec![0u8; total];
            let step = StepKind::SetProperty {
                partition: 0,
                property: ContentProperty::Uuid,
                value: PropertyValue::Generate,
                content,
            };
            let plan = confirmed_fs_step_plan(step.clone(), &bytes, None);
            let mut platform = FakePlatform::with_target(bytes.clone())
                .with_occupancy(crate::platform::Occupancy::Idle);
            platform.path_kind = TargetKind::File;
            platform.replies.lock().unwrap().extend([
                fs_test_tool(crate::platform::ToolOutcome::Succeeded, initial_stdout),
                fs_test_tool(crate::platform::ToolOutcome::Succeeded, ""),
                fs_test_tool(crate::platform::ToolOutcome::Succeeded, generated_stdout),
            ]);
            platform
                .fail_next_remove
                .store(true, std::sync::atomic::Ordering::SeqCst);
            let mut attempt = ExecutionAttempt::for_test();
            execute_plan(&platform, Path::new("memory"), &plan, &mut attempt)
                .expect_err("注入 remove 失败使完成帧记录留在盘上");
            let (record_key, committed) = platform
                .files
                .lock()
                .unwrap()
                .iter()
                .next()
                .map(|(k, v)| (k.clone(), v.clone()))
                .expect("完成帧记录存在");
            let stripped = strip_terminal_commit(&committed);
            let mut decoded = diskedit_core::record::decode(&stripped).expect("记录可解码");
            decoded
                .frames
                .retain(|frame| !frame.intent.starts_with(GENERATED_UUID_BEFORE_TAG));
            for (seq, frame) in decoded.frames.iter_mut().enumerate() {
                frame.seq = u32::try_from(seq).expect("帧序号");
            }
            let record = diskedit_core::record::encode(&decoded.body, &decoded.frames)
                .expect("重编码无证据记录");
            (step, record_key, record)
        }

        let ext_content = ContentKind::Filesystem(diskedit_core::fs::FsKind::Ext);
        let ntfs_content = ContentKind::Filesystem(diskedit_core::fs::FsKind::Ntfs);
        let ext_initial = ext4_uuid_line("11111111-1111-4111-8111-111111111111");
        let ext_generated = ext4_uuid_line("22222222-2222-4222-8222-222222222222");
        let ntfs_initial = ntfs_serial_line("a1b2c3d4e5f60718");
        let ntfs_generated = ntfs_serial_line("b2c3d4e5f6071829");

        let mut accepted_malformed = Vec::new();
        for (label, content, init, generated, probe, should_succeed) in [
            (
                "ext non-hex text",
                ext_content,
                ext_initial.as_str(),
                ext_generated.as_str(),
                ext4_uuid_line("not-a-valid-uuid"),
                false,
            ),
            (
                "ext too short digits",
                ext_content,
                ext_initial.as_str(),
                ext_generated.as_str(),
                ext4_uuid_line("123"),
                false,
            ),
            (
                "ntfs non-hex serial",
                ntfs_content,
                ntfs_initial.as_str(),
                ntfs_generated.as_str(),
                ntfs_serial_line("zz"),
                false,
            ),
            (
                "ext valid hyphenated uuid",
                ext_content,
                ext_initial.as_str(),
                ext_generated.as_str(),
                ext4_uuid_line("11111111-2222-4333-8444-555555555555"),
                true,
            ),
            (
                "ntfs valid 16 hex serial",
                ntfs_content,
                ntfs_initial.as_str(),
                ntfs_generated.as_str(),
                ntfs_serial_line("a1b2c3d4e5f60718"),
                true,
            ),
        ] {
            let (step, record_key, record) = build_record(content, init, generated);
            let mut platform = FakePlatform::with_target(vec![0u8; 1usize << 20])
                .with_occupancy(crate::platform::Occupancy::Idle);
            platform.path_kind = TargetKind::File;
            platform
                .files
                .lock()
                .unwrap()
                .insert(record_key, record.clone());
            // 无证据记录续跑：写前只读一次当前值、完成核对再只读一次。
            for _ in 0..2 {
                platform.replies.lock().unwrap().push_back(fs_test_tool(
                    crate::platform::ToolOutcome::Succeeded,
                    &probe,
                ));
            }
            let resumed = confirmed_fs_step_plan(step, &[0u8; 1usize << 20], Some(&record));
            let mut attempt = ExecutionAttempt::begin(&resumed);
            let result = execute_plan(&platform, Path::new("memory"), &resumed, &mut attempt);
            if should_succeed {
                assert!(result.is_ok(), "{label}: 合法回读应核对通过：{result:?}");
                assert!(
                    platform.files.lock().unwrap().is_empty(),
                    "{label}: 记录应已清理"
                );
                let outcome = attempt.completed(None);
                assert_eq!(crate::app::report::exit::exit_of(&outcome), 0, "{label}");
            } else if let Ok(()) = result {
                accepted_malformed.push(label);
            } else {
                let error = result.expect_err("已在上一分支排除 Ok");
                assert!(
                    !platform.files.lock().unwrap().is_empty(),
                    "{label}: 核对失败必须保留记录，不得删除"
                );
                let outcome = attempt.fail(error);
                assert_ne!(
                    outcome.state(),
                    crate::app::execute::ExecutionState::Committed,
                    "{label}: 畸形回读不得进入 Committed"
                );
                assert_ne!(
                    crate::app::report::exit::exit_of(&outcome),
                    0,
                    "{label}: 畸形回读退出码不得为 0"
                );
            }
        }
        assert!(
            accepted_malformed.is_empty(),
            "畸形 UUID/序列号回读被错误放行（exit 0 提交删记录）的用例：{accepted_malformed:?}"
        )
    }

    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    use crate::platform::{Occupancy, OccupancyRequest};

    fn watch_fs_plan(
        kind: StepKind,
        region: Region,
        target: &[u8],
        identity: diskedit_core::fingerprint::Fingerprint,
    ) -> ConfirmedPlan {
        let stamp_region = Region::sized(0, 512).expect("stamp region");
        let stamp =
            diskedit_core::table::TableSnapshot::from_parts(vec![stamp_region], &[&target[..512]]);
        let step = crate::app::decide::Step::new(kind, vec![region]);
        let context = crate::app::decide::WriteContext::new(
            stamp,
            crate::app::decide::OccupancySnapshot {
                scope: crate::app::decide::OccupancyScope::Target,
                occupancy: Occupancy::Idle,
                partition: None,
                extra_partitions: Vec::new(),
            },
            crate::app::decide::GeometryExpectation::NotApplicable(512),
        );
        let plan = crate::app::decide::Plan::write(
            vec![step],
            identity.try_strong().expect("strong identity"),
            context,
        )
        .expect("watch plan");
        crate::app::decide::confirm(
            plan,
            true,
            &diskedit_core::evidence::Observation::known(
                identity,
                diskedit_core::evidence::Source::new("test"),
            ),
        )
        .expect("confirmed watch plan")
    }

    fn no_write_tools_called(platform: &FakePlatform) -> bool {
        platform
            .calls()
            .iter()
            .all(|(program, _)| program.access() != diskedit_core::fs::Access::WritesTarget)
    }

    #[test]
    fn mkfs_erase_refuses_a_reopened_handle_with_a_different_identity_before_erasing() {
        let total = 1usize << 20;
        let target_bytes = vec![0x11u8; total];
        let mut platform =
            FakePlatform::with_target(target_bytes.clone()).with_occupancy(Occupancy::Idle);
        platform.replies.lock().unwrap().extend([
            fs_test_tool(crate::platform::ToolOutcome::Succeeded, ""),
            fs_test_tool(crate::platform::ToolOutcome::Succeeded, "ext4\n"),
        ]);
        let b_bytes = Arc::new(std::sync::Mutex::new(vec![0xC3u8; total]));
        platform.rw_open_override = Some((
            Arc::clone(&b_bytes),
            diskedit_core::fingerprint::Fingerprint::strong([0x77; 32]),
        ));
        let plan = watch_fs_plan(
            StepKind::MakeFilesystem {
                partition: 0,
                filesystem: MkfsKind::Ext4,
                label: None,
            },
            Region::sized(0, total as u64).expect("whole region"),
            &target_bytes,
            IDENTITY,
        );
        let mut attempt = crate::app::execute::attempt::ExecutionAttempt::begin(&plan);
        let result = execute_plan(&platform, Path::new("memory"), &plan, &mut attempt);
        assert!(
            result.is_err(),
            "erase handle with a different identity must be refused before writing"
        );
        assert_eq!(
            *b_bytes.lock().unwrap(),
            vec![0xC3u8; total],
            "unverified reopened handle must not have a single byte erased"
        );
        assert!(
            no_write_tools_called(&platform),
            "no write tool may run when the erase handle fails verification"
        );
    }

    fn post_intent_target_used_hook(
        platform: &mut FakePlatform,
        injected: &Arc<AtomicBool>,
    ) -> Arc<AtomicBool> {
        let flag = Arc::clone(injected);
        *platform.after_write_record.lock().unwrap() = Some(Arc::new(move || {
            flag.store(true, Ordering::SeqCst);
        }));
        let flag = Arc::clone(injected);
        platform.attached_occupancy_hook = Some(Arc::new(move |_path, request| {
            if matches!(request, OccupancyRequest::Target) {
                if flag.load(Ordering::SeqCst) {
                    Some(Occupancy::Used {
                        evidence: "target usage appeared after the intent record was written"
                            .to_owned(),
                    })
                } else {
                    Some(Occupancy::Idle)
                }
            } else {
                None
            }
        }));
        Arc::clone(injected)
    }

    #[test]
    fn fs_spawn_recheck_refuses_usage_change_after_intent_and_withdraws_unstarted_record() {
        let total = 1usize << 20;
        let target_bytes = vec![0u8; total];
        let mut platform =
            FakePlatform::with_target(target_bytes.clone()).with_occupancy(Occupancy::Idle);
        platform.path_kind = TargetKind::BlockDevice;
        platform.block_rdev = Some(8 << 8);
        platform.filesystem_ready_reply = Some(true);
        platform
            .verified_partition
            .lock()
            .unwrap()
            .replace((1, 4096, 8192));
        post_intent_target_used_hook(&mut platform, &Arc::new(AtomicBool::new(false)));
        let plan = watch_fs_plan(
            StepKind::MakeFilesystem {
                partition: 1,
                filesystem: MkfsKind::Ext4,
                label: None,
            },
            Region::sized(4096, 8192).expect("partition region"),
            &target_bytes,
            IDENTITY,
        );
        let mut attempt = crate::app::execute::attempt::ExecutionAttempt::begin(&plan);
        let result = execute_plan(&platform, Path::new("/dev/sda"), &plan, &mut attempt);
        assert!(
            result.is_err(),
            "usage change after intent persistence must stop spawn"
        );
        assert!(
            no_write_tools_called(&platform),
            "no mkfs tool may start when usage changed after intent: {:?}",
            platform.calls()
        );
        assert_eq!(
            attempt.exposure(),
            crate::app::execute::attempt::Exposure::BeforeWrite,
            "fresh unstarted intent record must be withdrawn back to before-write"
        );
        assert!(
            platform.files.lock().unwrap().is_empty(),
            "withdrawn fresh record must not remain on disk"
        );
    }

    #[test]
    fn lvm_spawn_recheck_refuses_usage_change_after_intent_before_pvresize() {
        use diskedit_core::fs::ProgramKind;

        let old = 4u64 << 20;
        let new = 8u64 << 20;
        let target_bytes = vec![0u8; new as usize];
        let row = format!("/dev/pv|{new}|{old}|1048576|4|0\n");
        let mut platform = FakePlatform::with_replies(vec![fs_test_tool(
            crate::platform::ToolOutcome::Succeeded,
            &row,
        )])
        .with_occupancy(Occupancy::Idle);
        platform.device_match = crate::platform::DeviceMatch::Same;
        platform.path_kind = TargetKind::File;
        platform.target = Some(Arc::new(std::sync::Mutex::new(target_bytes.clone())));
        post_intent_target_used_hook(&mut platform, &Arc::new(AtomicBool::new(false)));

        let region = Region::sized(0, new).expect("pv region");
        let stamp_region = Region::sized(0, 512).expect("stamp region");
        let stamp = diskedit_core::table::TableSnapshot::from_parts(
            vec![stamp_region],
            &[&target_bytes[..512]],
        );
        let step = crate::app::decide::Step::new(
            StepKind::LvmGrowChain {
                partition: 0,
                start_bytes: 0,
                old_bytes: old,
                new_bytes: new,
                lv_target: None,
            },
            vec![region],
        );
        let context = crate::app::decide::WriteContext::new(
            stamp,
            crate::app::decide::OccupancySnapshot {
                scope: crate::app::decide::OccupancyScope::Target,
                occupancy: Occupancy::Idle,
                partition: None,
                extra_partitions: Vec::new(),
            },
            crate::app::decide::GeometryExpectation::NotApplicable(512),
        );
        let plan = crate::app::decide::Plan::write(
            vec![step],
            IDENTITY.try_strong().expect("strong"),
            context,
        )
        .expect("lvm plan");
        let plan = crate::app::decide::confirm(
            plan,
            true,
            &diskedit_core::evidence::Observation::known(
                IDENTITY,
                diskedit_core::evidence::Source::new("test"),
            ),
        )
        .expect("confirmed lvm plan");

        let mut attempt = crate::app::execute::attempt::ExecutionAttempt::begin(&plan);
        let result = crate::app::execute::lvm::execute_plan(
            &platform,
            Path::new("/dev/pv"),
            &plan,
            &mut attempt,
        );
        assert!(
            result.is_err(),
            "usage change after LVM intent persistence must stop pvresize"
        );
        let calls = platform.calls();
        assert!(
            calls.iter().all(|(program, _)| {
                !matches!(
                    program.kind(),
                    ProgramKind::Pvresize | ProgramKind::Lvextend
                )
            }),
            "neither pvresize nor lvextend may start: {calls:?}"
        );
        assert_eq!(
            attempt.exposure(),
            crate::app::execute::attempt::Exposure::BeforeWrite,
            "fresh unstarted LVM intent must be withdrawn"
        );
    }

    type LoopFixture = (
        FakePlatform,
        ConfirmedPlan,
        Arc<std::sync::Mutex<Occupancy>>,
    );

    fn loop_mkfs_fixture() -> LoopFixture {
        let total = 16 * 1024usize;
        let target_bytes = vec![0x11u8; total];
        let mut platform =
            FakePlatform::with_target(target_bytes.clone()).with_occupancy(Occupancy::Idle);
        platform.loop_verify_ok = true;
        platform
            .loop_replies
            .lock()
            .unwrap()
            .push_back(crate::platform::Launched::Started(
                crate::platform::LoopBindOutcome::Bound(LoopBinding::new(PathBuf::from(
                    "/dev/loop0",
                ))),
            ));
        platform.replies.lock().unwrap().extend([
            fs_test_tool(crate::platform::ToolOutcome::Succeeded, ""),
            fs_test_tool(crate::platform::ToolOutcome::Succeeded, "ext4\n"),
        ]);
        let plan = watch_fs_plan(
            StepKind::MakeFilesystem {
                partition: 1,
                filesystem: MkfsKind::Ext4,
                label: None,
            },
            Region::sized(4096, 8192).expect("partition region"),
            &target_bytes,
            IDENTITY,
        );
        let loop_occ = Arc::new(std::sync::Mutex::new(Occupancy::Idle));
        // 意图落盘后镜像自身因自有 loop 占用变 Used：镜像占用探测必须不被自有 loop 自撞。
        let own_loop_attached = Arc::new(AtomicBool::new(false));
        let own_loop_attached_hook = Arc::clone(&own_loop_attached);
        *platform.after_write_record.lock().unwrap() = Some(Arc::new(move || {
            own_loop_attached_hook.store(true, Ordering::SeqCst);
        }));
        let loop_occ_hook = Arc::clone(&loop_occ);
        platform.attached_occupancy_hook = Some(Arc::new(move |path, request| {
            if !matches!(request, OccupancyRequest::Target) {
                return None;
            }
            if path == Path::new("/dev/loop0") {
                return Some(loop_occ_hook.lock().unwrap().clone());
            }
            if own_loop_attached.load(Ordering::SeqCst) {
                Some(Occupancy::Used {
                    evidence: "bound to a block device through loop0".to_owned(),
                })
            } else {
                Some(Occupancy::Idle)
            }
        }));
        (platform, plan, loop_occ)
    }

    #[test]
    fn loop_fs_recheck_does_not_collide_with_own_loop_and_runs_mkfs() {
        let (platform, plan, _loop_occ) = loop_mkfs_fixture();
        let mut attempt = crate::app::execute::attempt::ExecutionAttempt::begin(&plan);
        let result = execute_plan(&platform, Path::new("disk.img"), &plan, &mut attempt);
        assert!(
            result.is_ok(),
            "own loop binding must not make the spawn recheck refuse itself: {result:?}"
        );
        assert!(
            !no_write_tools_called(&platform),
            "mkfs must run when only DiskEdit's own loop exists"
        );
    }

    struct MissingToolPlatform {
        inner: FakePlatform,
        missing: diskedit_core::fs::Program,
    }

    impl crate::platform::RecordStore for MissingToolPlatform {
        fn state_root(&self) -> Option<PathBuf> {
            self.inner.state_root()
        }

        fn is_directory(&self, path: &Path) -> bool {
            crate::platform::RecordStore::is_directory(&self.inner, path)
        }

        fn list_record_entries(
            &self,
            root: &Path,
            name: &str,
        ) -> crate::platform::PlatformResult<crate::platform::RecordListing> {
            self.inner.list_record_entries(root, name)
        }

        fn read_record(
            &self,
            path: &Path,
        ) -> crate::platform::PlatformResult<crate::platform::RecordEntry> {
            self.inner.read_record(path)
        }

        fn write_record(&self, path: &Path, bytes: &[u8]) -> crate::platform::PlatformResult<()> {
            self.inner.write_record(path, bytes)
        }

        fn create_record(&self, path: &Path, bytes: &[u8]) -> crate::platform::PlatformResult<()> {
            self.inner.create_record(path, bytes)
        }

        fn remove_record(&self, path: &Path) -> crate::platform::PlatformResult<()> {
            self.inner.remove_record(path)
        }

        fn rename_record(&self, from: &Path, to: &Path) -> crate::platform::PlatformResult<()> {
            self.inner.rename_record(from, to)
        }

        fn lock_state(
            &self,
            path: &Path,
        ) -> crate::platform::PlatformResult<Box<dyn crate::platform::StateLock>> {
            self.inner.lock_state(path)
        }
    }

    impl crate::platform::ToolRunner for MissingToolPlatform {
        fn check_arguments(&self, program: diskedit_core::fs::Program) -> &'static [&'static str] {
            self.inner.check_arguments(program)
        }

        fn run(
            &self,
            program: diskedit_core::fs::Program,
            args: &[String],
            deadline: std::time::Duration,
        ) -> crate::platform::Launched<crate::platform::ToolRun> {
            if program == self.missing {
                return crate::platform::Launched::Unstarted(
                    crate::platform::PlatformError::not_supported(
                        "label read-back tool is not installed",
                    ),
                );
            }
            crate::platform::ToolRunner::run(&self.inner, program, args, deadline)
        }

        fn tool_available(&self, program: diskedit_core::fs::Program) -> bool {
            program != self.missing
                && crate::platform::ToolRunner::tool_available(&self.inner, program)
        }

        fn tool_name(&self, program: diskedit_core::fs::Program) -> &'static str {
            crate::platform::ToolRunner::tool_name(&self.inner, program)
        }

        fn entropy(&self, len: usize) -> crate::platform::PlatformResult<Vec<u8>> {
            self.inner.entropy(len)
        }
    }

    impl crate::platform::TargetIo for MissingToolPlatform {
        fn open_target(
            &self,
            path: &Path,
        ) -> crate::platform::PlatformResult<Box<dyn crate::platform::TargetHandle>> {
            self.inner.open_target(path)
        }

        fn open_target_read_only(
            &self,
            path: &Path,
        ) -> crate::platform::PlatformResult<Box<dyn crate::platform::TargetHandle>> {
            self.inner.open_target_read_only(path)
        }

        fn open_target_direct(
            &self,
            path: &Path,
        ) -> crate::platform::PlatformResult<Box<dyn crate::platform::TargetHandle>> {
            self.inner.open_target_direct(path)
        }

        fn path_kind(&self, path: &Path) -> crate::platform::TargetKind {
            self.inner.path_kind(path)
        }

        fn partition_node_probe(&self, path: &Path) -> crate::platform::PlatformResult<bool> {
            self.inner.partition_node_probe(path)
        }

        fn partition_node_probe_handle(
            &self,
            handle: &dyn crate::platform::TargetHandle,
        ) -> crate::platform::PlatformResult<bool> {
            self.inner.partition_node_probe_handle(handle)
        }

        fn identity(
            &self,
            path: &Path,
        ) -> crate::platform::PlatformResult<diskedit_core::fingerprint::Fingerprint> {
            self.inner.identity(path)
        }

        fn compare_devices(&self, target: &Path, reported: &Path) -> crate::platform::DeviceMatch {
            self.inner.compare_devices(target, reported)
        }
    }

    impl crate::platform::OccupancyProbe for MissingToolPlatform {
        fn occupancy(
            &self,
            path: &Path,
        ) -> crate::platform::PlatformResult<crate::platform::Occupancy> {
            self.inner.occupancy(path)
        }

        fn occupancy_for_lvm(
            &self,
            path: &Path,
        ) -> crate::platform::PlatformResult<crate::platform::Occupancy> {
            self.inner.occupancy_for_lvm(path)
        }

        fn occupancy_attached_to(
            &self,
            path: &Path,
            handle: &dyn crate::platform::TargetHandle,
            request: crate::platform::OccupancyRequest,
        ) -> crate::platform::PlatformResult<crate::platform::Occupancy> {
            self.inner.occupancy_attached_to(path, handle, request)
        }

        fn partition_occupancy(
            &self,
            disk: &Path,
            number: u32,
        ) -> crate::platform::PlatformResult<crate::platform::Occupancy> {
            self.inner.partition_occupancy(disk, number)
        }

        fn minimum_content_bytes(
            &self,
            path: &Path,
        ) -> crate::platform::PlatformResult<Option<u64>> {
            self.inner.minimum_content_bytes(path)
        }

        fn content_occupancy_at(
            &self,
            path: &Path,
            offset: u64,
        ) -> crate::platform::PlatformResult<crate::platform::Occupancy> {
            self.inner.content_occupancy_at(path, offset)
        }
    }

    impl crate::platform::MountControl for MissingToolPlatform {
        fn filesystem_ready(&self, path: &Path) -> bool {
            crate::platform::MountControl::filesystem_ready(&self.inner, path)
        }

        fn mount_facts(
            &self,
            path: &Path,
        ) -> crate::platform::PlatformResult<crate::platform::MountFacts> {
            self.inner.mount_facts(path)
        }

        fn device_mount_point(
            &self,
            device: &Path,
        ) -> crate::platform::PlatformResult<Option<std::path::PathBuf>> {
            self.inner.device_mount_point(device)
        }

        fn verify_online_mount_device(
            &self,
            facts: &crate::platform::MountedFacts,
            disk_rdev: Option<u64>,
        ) -> crate::platform::PlatformResult<()> {
            self.inner.verify_online_mount_device(facts, disk_rdev)
        }

        fn partition_mount(
            &self,
            disk: &Path,
            partition: u32,
        ) -> crate::platform::PlatformResult<crate::platform::PartitionMount> {
            self.inner.partition_mount(disk, partition)
        }

        fn swap_active(
            &self,
            disk: &Path,
            partition: u32,
        ) -> crate::platform::PlatformResult<bool> {
            self.inner.swap_active(disk, partition)
        }

        fn resize_partition_live(
            &self,
            disk: &Path,
            partition: u32,
            start_bytes: u64,
            len_bytes: u64,
            expected: diskedit_core::fingerprint::Fingerprint,
        ) -> crate::platform::PlatformResult<()> {
            self.inner
                .resize_partition_live(disk, partition, start_bytes, len_bytes, expected)
        }

        fn kernel_partition(
            &self,
            disk: &Path,
            partition: u32,
        ) -> crate::platform::PlatformResult<Option<(u64, u64)>> {
            self.inner.kernel_partition(disk, partition)
        }

        fn kernel_partitions(&self, disk: &Path) -> crate::platform::PlatformResult<Vec<u32>> {
            self.inner.kernel_partitions(disk)
        }

        fn bind_loop(
            &self,
            path: &Path,
            offset: u64,
            len: u64,
        ) -> crate::platform::Launched<crate::platform::LoopBindOutcome> {
            crate::platform::MountControl::bind_loop(&self.inner, path, offset, len)
        }

        fn release_loop(
            &self,
            binding: crate::platform::LoopBinding,
        ) -> crate::platform::PlatformResult<()> {
            crate::platform::MountControl::release_loop(&self.inner, binding)
        }

        fn verify_loop_binding(
            &self,
            binding: &crate::platform::LoopBinding,
            target: &Path,
            expected_target: diskedit_core::fingerprint::Fingerprint,
            offset: u64,
            len: u64,
        ) -> crate::platform::PlatformResult<()> {
            self.inner
                .verify_loop_binding(binding, target, expected_target, offset, len)
        }

        fn open_verified_partition(
            &self,
            disk: &Path,
            expected_disk_rdev: Option<u64>,
            partition: u32,
            start: u64,
            len: u64,
        ) -> crate::platform::PlatformResult<PathBuf> {
            self.inner
                .open_verified_partition(disk, expected_disk_rdev, partition, start, len)
        }

        fn partition_device(
            &self,
            disk: &Path,
            number: u32,
        ) -> crate::platform::PlatformResult<PathBuf> {
            self.inner.partition_device(disk, number)
        }
    }

    impl crate::platform::HostEnvironment for MissingToolPlatform {
        fn carrier(
            &self,
        ) -> crate::platform::PlatformResult<Option<Box<dyn crate::platform::Carrier>>> {
            self.inner.carrier()
        }

        fn create_directory_all(&self, path: &Path) -> crate::platform::PlatformResult<()> {
            self.inner.create_directory_all(path)
        }

        fn remove_directory(&self, path: &Path) -> crate::platform::PlatformResult<()> {
            self.inner.remove_directory(path)
        }

        fn remove_directory_tree(&self, path: &Path) -> crate::platform::PlatformResult<()> {
            self.inner.remove_directory_tree(path)
        }

        fn temporary_directory(&self, tag: &str) -> crate::platform::PlatformResult<PathBuf> {
            self.inner.temporary_directory(tag)
        }
    }

    impl crate::platform::PlatformRole for MissingToolPlatform {}
    impl crate::platform::Platform for MissingToolPlatform {}

    #[test]
    fn mkfs_with_label_refuses_before_erasing_when_label_reader_is_missing() {
        use diskedit_core::fs::{Program, ProgramKind};

        let probe_program = Program::from_kind(ProgramKind::Blkid);
        let (inner, _old_plan, _loop_occ) = loop_mkfs_fixture();
        let original_bytes = vec![0x11u8; 16 * 1024];
        let filesystem = MkfsKind::Ext4;
        let content = ContentKind::Filesystem(FsKind::Ext);
        let mkfs_program = mkfs_invocation(filesystem, Some("DATA"))
            .expect("ext4 mkfs invocation")
            .0;
        let (read_program, _, _) = catalog::profile(content)
            .label_readback
            .verified()
            .expect("ext label read-back registered");
        assert_ne!(read_program, mkfs_program);
        assert_ne!(read_program, probe_program);

        let label =
            diskedit_core::fs::FsLabel::new(diskedit_core::fs::LabelChannel::Mkfs, content, "DATA")
                .expect("DATA is a valid ext4 mkfs label");
        let plan = watch_fs_plan(
            StepKind::MakeFilesystem {
                partition: 1,
                filesystem,
                label: Some(label),
            },
            Region::sized(4096, 8192).expect("partition region"),
            &original_bytes,
            IDENTITY,
        );
        let platform = MissingToolPlatform {
            inner,
            missing: read_program,
        };
        assert!(crate::platform::ToolRunner::tool_available(
            &platform,
            mkfs_program
        ));
        assert!(crate::platform::ToolRunner::tool_available(
            &platform,
            probe_program
        ));
        assert!(!crate::platform::ToolRunner::tool_available(
            &platform,
            read_program
        ));

        let mut attempt = crate::app::execute::attempt::ExecutionAttempt::begin(&plan);
        let result = execute_plan(&platform, Path::new("disk.img"), &plan, &mut attempt);
        let bytes_after = platform.inner.target_bytes();
        let calls = platform.inner.calls();
        let records_left = platform.inner.files.lock().unwrap().len();
        assert!(
            result.is_err()
                && bytes_after == original_bytes
                && calls.iter().all(|(program, _)| *program != mkfs_program)
                && records_left == 0,
            "missing label read-back tool must be refused before erasing and before irreversible intent: \
             result={result:?}, bytes_changed={}, calls={calls:?}, records_left={records_left}",
            bytes_after != original_bytes
        );
    }

    #[test]
    fn loop_fs_recheck_refuses_external_loop_mount_after_intent_before_mkfs() {
        let (platform, plan, loop_occ) = loop_mkfs_fixture();
        *platform.after_write_record.lock().unwrap() = Some(Arc::new(move || {
            *loop_occ.lock().unwrap() = Occupancy::Mounted {
                evidence: "loop content mounted by an external process".to_owned(),
            };
        }));
        let mut attempt = crate::app::execute::attempt::ExecutionAttempt::begin(&plan);
        let result = execute_plan(&platform, Path::new("disk.img"), &plan, &mut attempt);
        assert!(
            result.is_err(),
            "external mount on the loop device after intent must refuse before spawn"
        );
        assert!(
            no_write_tools_called(&platform),
            "mkfs must not run when the loop device became occupied: {:?}",
            platform.calls()
        );
        assert_eq!(
            attempt.exposure(),
            crate::app::execute::attempt::Exposure::BeforeWrite,
            "fresh unstarted intent must be withdrawn"
        );
    }

    #[test]
    fn loop_fs_recheck_refuses_loop_binding_change_after_intent_before_mkfs() {
        let (mut platform, plan, _loop_occ) = loop_mkfs_fixture();
        let broken = Arc::new(AtomicBool::new(false));
        let broken_hook = Arc::clone(&broken);
        platform.loop_verify_hook = Some(Arc::new(move || !broken_hook.load(Ordering::SeqCst)));
        *platform.after_write_record.lock().unwrap() = Some(Arc::new(move || {
            broken.store(true, Ordering::SeqCst);
        }));
        let mut attempt = crate::app::execute::attempt::ExecutionAttempt::begin(&plan);
        let result = execute_plan(&platform, Path::new("disk.img"), &plan, &mut attempt);
        assert!(
            result.is_err(),
            "loop binding change after intent must refuse before spawn"
        );
        assert!(
            no_write_tools_called(&platform),
            "mkfs must not run when loop binding verification fails"
        );
    }
}
