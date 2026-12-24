//! 表几何已经达到请求值后的剩余内容阶段判定。
//!
//! 这不是跳过记录准入的新入口：目标身份、未终结状态与摘要仍由
//! `admit_prior_plan` 核对；只有意图匹配的剩余内容阶段可以沿用原完整计划摘要。
//! 这里只决定是否还需要 FS/PV 步骤，避免在 `Unchanged` 的早退之后丢掉
//! “表已提交、内容未完成”的重跑。

use crate::app::observe::{ContentSize, LvmCurrent, ResizeSnapshot};

use super::filesystem::FsGeometry;
use super::pv::pv_chain_step_with_old_bytes;
use crate::app::decide::{
    Decision, PriorAdmission, Refusal, Step, StepKind, prior_admission, prior_target_matches,
};
use crate::app::observe::{PriorRecord, PriorState, ResizeRequest};
use crate::app::recovery::{FS_INTENT, LVM_INTENT, is_online_fs_grow_intent, split_stage_intent};

/// 表已满足后，内容阶段相对请求目标的状态。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ContentStage {
    Complete,
    Missing,
    Unverifiable,
}

/// 内容尺寸相对请求目标的三态关系；FS 与 PV 共用这一判据。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ContentRelation {
    Below,
    At,
    Above,
}

/// 唯一的内容尺寸关系谓词。
///
/// 超过目标边界是无容差的 `Above`；未超过且距目标不足一个分配单位（FS 为块/簇，
/// PV 为 extent）为 `At`；其余为 `Below`。
fn content_relation(bytes: u64, target: u64, unit: u64) -> ContentRelation {
    if bytes > target {
        ContentRelation::Above
    } else if target - bytes < unit.max(1) {
        ContentRelation::At
    } else {
        ContentRelation::Below
    }
}

/// 纯判据：当前内容尺寸是否已经到达请求边界。
pub(super) fn content_stage(
    content: Option<&Result<ContentSize, String>>,
    target_bytes: u64,
) -> ContentStage {
    let Some(observed) = content else {
        return ContentStage::Unverifiable;
    };
    match observed {
        Ok(ContentSize::Filesystem { bytes, unit }) => {
            match content_relation(*bytes, target_bytes, *unit) {
                ContentRelation::At => ContentStage::Complete,
                ContentRelation::Below => ContentStage::Missing,
                // 超过请求分区边界不是“多长了一点”：可能读错对象或外部改过。
                ContentRelation::Above => ContentStage::Unverifiable,
            }
        }
        Ok(ContentSize::Pv(current)) => pv_stage(current, target_bytes),
        Ok(ContentSize::Unverifiable) | Err(_) => ContentStage::Unverifiable,
    }
}

/// PV 的数据区按 extent 分配；尾部元数据与对齐余量不要求 `pv_size == 分区字节数`。
///
/// 采集层 `capture_lvm` 以分区字节数绑定 loop 设备并读取 PV 报表，正常情形
/// `pv_size <= 分区字节数`；该报表来自外部工具，越界值仍按 `Above` 判为不可证明，
/// 不当作已完成。
fn pv_stage(current: &LvmCurrent, target_bytes: u64) -> ContentStage {
    if current.pv_pe_count == 0 {
        return ContentStage::Unverifiable;
    }
    let extent = current.pv_size / current.pv_pe_count;
    if extent == 0 {
        return ContentStage::Unverifiable;
    }
    match content_relation(current.pv_size, target_bytes, extent) {
        ContentRelation::At => ContentStage::Complete,
        ContentRelation::Above => ContentStage::Unverifiable,
        ContentRelation::Below if current.dev_size < target_bytes => {
            // 设备/内核视图尚未达到目标时，不能把“PV 比分区小”误判为只需 pvresize。
            ContentStage::Unverifiable
        }
        ContentRelation::Below => ContentStage::Missing,
    }
}

/// 在线重跑只在只读事实证明内核视图已是请求几何时继续内容步骤。
pub(super) fn kernel_view_is_current(
    snapshot: &ResizeSnapshot,
    start_bytes: u64,
    target_bytes: u64,
) -> Result<bool, String> {
    if !snapshot.target.kind.is_block_device()
        && snapshot.online.is_none()
        && !pv_online_held(snapshot)
    {
        // 离线镜像内容阶段经当前表重新定位，不经过宿主内核的分区长度。
        return Ok(true);
    }
    let Some(observed) = snapshot.kernel_partition.as_ref() else {
        return Err("the kernel partition geometry was not captured".to_owned());
    };
    let Some((kernel_start, kernel_bytes)) = observed
        .clone()
        .map_err(|why| format!("the current kernel partition geometry is unreadable: {why}"))?
    else {
        return Err("the kernel exposes no such partition".to_owned());
    };
    if kernel_start != start_bytes {
        return Err(format!(
            "the kernel still exposes partition #{} at byte offset {kernel_start}, expected \
             {start_bytes}",
            snapshot
                .selected
                .as_ref()
                .map(|partition| partition.number)
                .unwrap_or(0)
        ));
    }
    if kernel_bytes != target_bytes {
        return Ok(false);
    }
    Ok(true)
}

/// 内容（FS 或 PV）已越过当前表边界时，任何扩缩计划都可能按旧几何再次改写它；
/// 交人工检查。
pub(super) fn filesystem_exceeds_current(
    snapshot: &ResizeSnapshot,
    current_bytes: u64,
) -> Option<Refusal> {
    match snapshot.content_size.as_ref() {
        Some(Ok(ContentSize::Filesystem { bytes, .. })) if *bytes > current_bytes => {
            Some(Refusal::RecoveryRefused {
                why: format!(
                    "the partition table currently exposes {current_bytes} bytes, but the \
                     filesystem still reports {bytes} bytes above that boundary; do not shrink \
                     or grow it again from stale geometry — inspect the table and filesystem \
                     manually"
                ),
            })
        }
        Some(Ok(ContentSize::Pv(current))) if current.pv_size > current_bytes => {
            Some(Refusal::RecoveryRefused {
                why: format!(
                    "the partition table currently exposes {current_bytes} bytes, but the PV \
                     still reports a pv_size of {} bytes above that boundary; do not shrink or \
                     grow it again from stale geometry — inspect the table and PV manually",
                    current.pv_size
                ),
            })
        }
        _ => None,
    }
}

/// 表事务还持有可回放原像时，必须先结清表写入，不能直接接管剩余内容阶段。
pub(super) fn table_preimage_needs_replay(prior: &PriorState) -> bool {
    matches!(
        prior,
        PriorState::Present(PriorRecord {
            pending: true,
            table_preimage: true,
            ..
        })
    )
}

/// 剩余内容步骤与记录中最近一条阶段意图（含非不可逆占位）是否属于同一阶段。
///
/// 这里同时核对基础标签和阶段请求摘要附件：只匹配 `filesystem` / `lvm-pv` 或
/// 在线 `direction=grow` 已不足以证明分区、起点、字节与挂载目标一致。记录缺少
/// 阶段附件时返回 `false`，调用方必须拒绝自动续跑并提示 undo/replay/release。
fn remaining_intent_matches(record: &PriorRecord, steps: &[Step], stage: [u8; 32]) -> bool {
    let Some(intent) = record.intent.as_deref() else {
        return false;
    };
    let Some((base, binding)) = split_stage_intent(intent) else {
        return false;
    };
    if binding.digest != stage || binding.original != record.plan_digest {
        return false;
    }
    let [step] = steps else {
        return false;
    };
    if matches!(
        &step.kind,
        StepKind::GrowFilesystem { .. } | StepKind::RebuildSwap { .. }
    ) {
        base == FS_INTENT
    } else if matches!(&step.kind, StepKind::GrowFilesystemOnline { .. }) {
        is_online_fs_grow_intent(base)
    } else if matches!(&step.kind, StepKind::LvmGrowChain { .. }) {
        base == LVM_INTENT
    } else {
        false
    }
}

/// 核对剩余阶段是否有权接管记录，并返回记录体中的原完整计划摘要。
///
/// 授权由两部分组成：目标身份与 pending 沿用现有规则；意图附件必须等于当前剩余
/// 步骤按正常算法计算的请求摘要。返回的原摘要只用于告诉执行层“记录体允许仍是
/// 原值”，不会覆盖当前计划摘要。`Absent` 返回 `None` 表示新事务；任何已有记录
/// 不满足条件都返回 `None`，随后由普通准入按冲突/不可读/终态拒绝。
pub(super) fn prior_content_authorization(
    prior: &PriorState,
    steps: &[Step],
    identity: diskedit_core::fingerprint::Fingerprint,
    stage: [u8; 32],
) -> Option<[u8; 32]> {
    let PriorState::Present(record) = prior else {
        return None;
    };
    if !record.pending
        || !prior_target_matches(record, Some(identity))
        || !remaining_intent_matches(record, steps, stage)
    {
        return None;
    }
    Some(record.plan_digest)
}

/// 表终点与请求相同时，是否进入“表后内容阶段”而不是普通等值 no-op。
///
/// 裸 grow/grow-to-end 没有显式终点可用来判断表是否已经达标；只要采集层发现它
/// 可能已无右侧空间、存在记录或内核几何变化，就必须读取内容。显式 SIZE/END 在
/// 没有任何记录或内容观察时仍按普通 no-op 处理，避免给所有等值请求强加探针。
///
/// 没有记录的裸 `SizeSpec::Grow` 是例外：表终点未扩大时仍按无空间可扩拒绝，
/// 不能因为读到了较小的 FS、内核旧长度或 `--no-fs` 就构造新的内容事务。
/// `grow_to_end` 与已有记录不在此例外内。
pub(super) fn enter_content_resume(
    snapshot: &ResizeSnapshot,
    resize: &ResizeRequest,
    at_usable_end: bool,
) -> bool {
    if matches!(snapshot.prior, PriorState::Absent) && resize.is_plain_grow() {
        return false;
    }
    let has_prior = !matches!(snapshot.prior, PriorState::Absent);
    has_prior
        || snapshot.content_size.is_some()
        || kernel_geometry_needs_review(snapshot)
        || (bare_grow_requested(resize) && at_usable_end)
}

fn bare_grow_requested(resize: &ResizeRequest) -> bool {
    resize.size.as_ref() == Some(&crate::app::observe::SizeSpec::Grow) || resize.grow_to_end
}

/// 内核仍暴露与当前表不同的长度，是“表可能已在先前阶段变化”的独立证据。
/// 读取失败或没有内核事实不能用来证明发生过表后变化。
fn kernel_geometry_differs_from_table(snapshot: &ResizeSnapshot) -> bool {
    let Some(partition) = snapshot.selected.as_ref() else {
        return false;
    };
    matches!(
        snapshot.kernel_partition.as_ref(),
        Some(Ok(Some((start, len))))
            if *start == partition.base_bytes && *len != partition.bytes
    )
}

/// 块设备/在线现场必须能证明内核当前几何；读取失败不能被当成“没有变化”。
/// 普通镜像本来就没有内核子分区事实，不因此改变显式等值 no-op。
fn kernel_geometry_needs_review(snapshot: &ResizeSnapshot) -> bool {
    if kernel_geometry_differs_from_table(snapshot) {
        return true;
    }
    (snapshot.target.kind.is_block_device() || snapshot.online.is_some())
        && !matches!(snapshot.kernel_partition.as_ref(), Some(Ok(Some(_))))
}

/// 续跑判定的三类结果；`Unverifiable` 永远不能落进 `VerifiedComplete`。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ResumeOutcome {
    /// 已验证内容完成，或请求是真实的零变化 no-op。
    VerifiedComplete,
    /// 内容动作仍待执行，但当前事实无法证明其状态；安全幂等重试或拒绝。
    ActionPendingUnverified,
    /// 状态不明且继续自动执行可能重复改写；交人工检查。
    UnsafeToContinue,
}

fn content_unknown_refusal(
    geometry: &FsGeometry,
    detail: String,
    record_present: bool,
) -> Decision {
    let outcome = if record_present {
        ResumeOutcome::UnsafeToContinue
    } else {
        ResumeOutcome::ActionPendingUnverified
    };
    let status = match outcome {
        ResumeOutcome::VerifiedComplete => "complete",
        ResumeOutcome::ActionPendingUnverified => {
            "the content action may still be pending and unverified; it was not started \
             automatically"
        }
        ResumeOutcome::UnsafeToContinue => {
            "the content state cannot be proven and continuing automatically is unsafe; manual \
             inspection is required"
        }
    };
    let guidance = if record_present {
        "inspect the filesystem/PV and the record with `diskedit records show`, then choose \
         `diskedit replay` or `diskedit release` as applicable; no content was changed and \
         swap was not rebuilt blindly"
            .to_owned()
    } else {
        "no recovery record is present: inspect the content, then explicitly run a supported \
         grow/rebuild for it; do not replay or release an absent record, and do not rebuild \
         swap blindly"
            .to_owned()
    };
    Decision::Refuse(Refusal::RecoveryRefused {
        why: format!(
            "partition #{} table geometry is satisfied, but the remaining filesystem/PV stage \
             cannot be proven complete or incomplete ({status}): {detail}; {guidance}",
            geometry.number
        ),
    })
}

/// 构造内容-only 计划；调用点已确认请求终点与当前表终点相同且方向为扩容。
pub(super) fn grow_remaining(
    snapshot: &ResizeSnapshot,
    resize: &ResizeRequest,
    identity: crate::app::decide::WriteIdentity,
    geometry: FsGeometry,
    note_prefix: &str,
) -> Decision {
    if let PriorAdmission::Refused(refusal) =
        prior_admission(&snapshot.prior, || super::record_path(snapshot))
    {
        return Decision::Refuse(refusal);
    }
    // 非绑定原 argv（含无记录）时剩余步骤不消费 --allow-move/--chunk 等旗标，统一在此收口。
    let bound_argv = super::bound_resize_argv_matches(
        snapshot,
        resize,
        geometry.number,
        geometry.start_lba,
        geometry.sector,
    );
    if !bound_argv && let Some(refusal) = super::table::unconsumed_flags(resize) {
        return Decision::Refuse(refusal);
    }

    // ① 未结表原像必须先经 replay 结清，不进入内容阶段，也不报异计划冲突。
    if table_preimage_needs_replay(&snapshot.prior) {
        return Decision::Refuse(super::table_preimage_replay_refusal());
    }

    if resize.grow_lv || resize.lv.is_some() {
        return Decision::Refuse(Refusal::RecoveryRefused {
            why: "--grow-lv/--lv: an adopted pending record cannot reconstruct the remaining LV \
                  target as a fresh extent increment; inspect the PV/LV and existing record with \
                  diskedit records show, then extend it explicitly or release the record"
                .to_owned(),
        });
    }

    let pending = matches!(snapshot.prior, PriorState::Present(_));

    // ② 完成帧前置分派：剩余单步已带匹配完成帧且授权一致时直接进执行器只读核对与提交。
    if pending && !resize.no_fs {
        match completed_remaining_steps(snapshot, resize, identity.inner(), &geometry) {
            Ok(Some(steps)) => {
                let preview = remaining_preview(snapshot, &geometry);
                let note = format!(
                    "{note_prefix}partition table already at requested geometry; verifying and \
                     committing the completed remaining filesystem/PV stage for partition #{}",
                    geometry.number
                );
                return match super::write_content_resume_plan(snapshot, steps, identity) {
                    Ok(plan) => super::finish(snapshot, resize, plan, preview, note),
                    Err(refusal) => Decision::Refuse(refusal),
                };
            }
            Ok(None) => {}
            Err(refusal) => return Decision::Refuse(refusal),
        }
    }

    if resize.no_fs
        && let Some(decision) = present_no_completion_refusal(
            snapshot,
            &geometry,
            "--no-fs leaves no remaining content step to execute for this pending record",
        )
    {
        return decision;
    }
    if snapshot.target.kind.is_block_device()
        || snapshot.online.is_some()
        || pv_online_held(snapshot)
    {
        match kernel_view_is_current(
            snapshot,
            geometry.start_lba * geometry.sector,
            geometry.new_bytes,
        ) {
            Ok(true) => {}
            Ok(false) => {
                return Decision::Refuse(Refusal::RecoveryRefused {
                    why: "partition table already at requested geometry, but the kernel still \
                          exposes the old partition length; re-read the partition table or \
                          reboot, then rerun the same command — no filesystem/PV write was planned"
                        .to_owned(),
                });
            }
            Err(why) => {
                return Decision::Refuse(Refusal::RecoveryRefused {
                    why: format!(
                        "partition table already at requested geometry, but the kernel view \
                         cannot be proven current ({why}); re-read the partition table or \
                         reboot, then rerun the same command — no filesystem/PV write was planned"
                    ),
                });
            }
        }
    }
    let stage = content_stage(snapshot.content_size.as_ref(), geometry.new_bytes);
    match stage {
        ContentStage::Complete => {
            let _outcome = ResumeOutcome::VerifiedComplete;
            // ③ 无完成帧的 Present 不返回 RecordConflict("different plan")，给准确恢复指引。
            if let Some(decision) = present_no_completion_refusal(
                snapshot,
                &geometry,
                "the content size already reaches the target geometry, but the pending record holds no matching completion frame",
            ) {
                return decision;
            }
            if resize.no_fs {
                return Decision::Unchanged {
                    note: "partition table already at requested geometry; --no-fs leaves no \
                           content stage to complete"
                        .to_owned(),
                };
            }
            return Decision::Unchanged {
                note: format!(
                    "partition #{} already ends at the requested geometry and its content already \
                     reaches {} bytes — nothing to resize",
                    geometry.number, geometry.new_bytes
                ),
            };
        }
        ContentStage::Unverifiable => {
            if resize.no_fs {
                return Decision::Unchanged {
                    note: "partition table already at requested geometry; --no-fs leaves no \
                           content stage to complete"
                        .to_owned(),
                };
            }
            // pending 记录也不能把“不可证明”折叠成 RecordConflict 或 Unchanged。
            // 带绑定 pending 记录的 swap 重建可按证据帧绑定的身份与魔数核对、收敛，
            // 因此交后续单步计划构造；其余无尺寸探针且无法核验身份的内容不能盲目重跑。
            let verifiable_swap = pending
                && snapshot.selected.as_ref().is_some_and(|partition| {
                    partition.content == diskedit_core::fs::ContentKind::Swap
                });
            if !verifiable_swap {
                let detail = match snapshot.content_size.as_ref() {
                    Some(Err(why)) => why.clone(),
                    Some(Ok(ContentSize::Unverifiable)) => {
                        "this content provides no reliable read-only size (for example f2fs)"
                            .to_owned()
                    }
                    _ => "no trustworthy read-only content size is available".to_owned(),
                };
                return content_unknown_refusal(
                    &geometry,
                    detail,
                    matches!(snapshot.prior, PriorState::Present(_)),
                );
            }
        }
        ContentStage::Missing => {}
    }

    if resize.no_fs {
        return Decision::Unchanged {
            note: "partition table already at requested geometry; --no-fs leaves no content \
                   stage to complete"
                .to_owned(),
        };
    }
    let step = match build_remaining_step(snapshot, resize, &geometry) {
        Ok(Some(step)) => step,
        Ok(None) => {
            if let Some(decision) = present_no_completion_refusal(
                snapshot,
                &geometry,
                "no remaining content step can be rebuilt for this pending record",
            ) {
                return decision;
            }
            return Decision::Unchanged {
                note: "partition table and content need no further resize".to_owned(),
            };
        }
        Err(refusal) => return Decision::Refuse(refusal),
    };
    let steps = if snapshot.online.is_some() {
        match online_content_step(snapshot, &step, &geometry) {
            Ok(step) => vec![step],
            Err(refusal) => return Decision::Refuse(refusal),
        }
    } else {
        vec![step]
    };
    let preview = remaining_preview(snapshot, &geometry);
    let plan = match super::write_content_resume_plan(snapshot, steps, identity) {
        Ok(plan) => plan,
        Err(refusal) => return Decision::Refuse(refusal),
    };
    let note = format!(
        "{note_prefix}partition table already at requested geometry; completing the remaining \
         filesystem/PV stage for partition #{}",
        geometry.number
    );
    let note = if snapshot.online.is_some() || pv_online_held(snapshot) {
        format!("{note}; kernel partition view verified at the requested length")
    } else {
        note
    };
    super::finish(snapshot, resize, plan, preview, note)
}

/// ③ 已完成但无完成帧证据的 Present 记录：给准确的 `RecoveryRefused` 并指引 `records show`；
/// `Absent` 返回 `None` 交回正常 `Unchanged` 分支。
fn present_no_completion_refusal(
    snapshot: &ResizeSnapshot,
    geometry: &FsGeometry,
    detail: &str,
) -> Option<Decision> {
    let PriorState::Present(record) = &snapshot.prior else {
        return None;
    };
    if !prior_target_matches(record, snapshot.target.identity) {
        return Some(Decision::Refuse(Refusal::RecoveryRefused {
            why: format!(
                "partition #{} table geometry is satisfied, but the pending recovery record \
                 names a different target identity; inspect it with `diskedit records show` and \
                 follow its recovery guidance instead of reusing it here",
                geometry.number
            ),
        }));
    }
    Some(Decision::Refuse(Refusal::RecoveryRefused {
        why: format!(
            "partition #{} table geometry is satisfied, but {detail}; inspect the record and \
             target with `diskedit records show` and follow its recovery guidance before retrying",
            geometry.number
        ),
    }))
}

/// 执行器完成帧分支的只读核对是否总能失败关闭（不凭“完成帧存在”盲提交）：
/// 在线尺寸核对与有探针的离线尺寸核对总会运行探针，LVM 核对总会重读 `pvs` 并校验
/// `dev_size` 与 `pv_size` 区间。无探针离线文件系统与无标签证据可见性的 swap 不在这里直派。
fn completion_verify_is_fail_closed(step: &Step) -> bool {
    match &step.kind {
        StepKind::GrowFilesystemOnline { .. } => true,
        StepKind::GrowFilesystem { filesystem, .. } => diskedit_core::fs::catalog::profile(
            diskedit_core::fs::ContentKind::Filesystem(*filesystem),
        )
        .size_readback
        .probe()
        .is_some(),
        StepKind::LvmGrowChain { .. } => true,
        StepKind::Inspect
        | StepKind::Check { .. }
        | StepKind::ListRecords
        | StepKind::VerifyRecord { .. }
        | StepKind::ScanRecords
        | StepKind::WriteTable { .. }
        | StepKind::SetProperty { .. }
        | StepKind::MakeFilesystem { .. }
        | StepKind::ShrinkFilesystem { .. }
        | StepKind::RebuildSwap { .. }
        | StepKind::ShrinkFilesystemOnline { .. }
        | StepKind::LvmPvShrink { .. }
        | StepKind::CopyPartition { .. }
        | StepKind::MovePartition { .. }
        | StepKind::RefreshKernelView { .. }
        | StepKind::RecoverRecords { .. } => false,
    }
}

/// 判定剩余单步是否已带完成帧且可安全交执行器完成帧分支。
///
/// 只有执行端意图与记录意图能对齐（离线 FS/LVM 直接重建完整意图；在线由执行器在
/// `begin_irreversible` 比对不一致时于 spawn 前失败关闭）且 `prior_content_authorization`
/// 仍授权时才直派；授权不匹配时 fail-closed 返回 `RecoveryRefused`，不谎称异计划。
fn completed_remaining_steps(
    snapshot: &ResizeSnapshot,
    resize: &ResizeRequest,
    identity: diskedit_core::fingerprint::Fingerprint,
    geometry: &FsGeometry,
) -> Result<Option<Vec<Step>>, Refusal> {
    let PriorState::Present(record) = &snapshot.prior else {
        return Ok(None);
    };
    if !record.pending {
        return Ok(None);
    }
    let step = match build_remaining_step(snapshot, resize, geometry) {
        Ok(Some(step)) => step,
        Ok(None) | Err(_) => return Ok(None),
    };
    let steps = if snapshot.online.is_some() {
        match online_content_step(snapshot, &step, geometry) {
            Ok(step) => vec![step],
            Err(_) => return Ok(None),
        }
    } else {
        vec![step]
    };
    let stage_digest = crate::app::decide::plan::digest::stage_request_digest(identity, &steps);
    let only = &steps[0];
    let is_online = matches!(only.kind, StepKind::GrowFilesystemOnline { .. });
    let candidate_intent: Vec<u8> = if is_online {
        let Some(record_intent) = record.intent.clone() else {
            return Ok(None);
        };
        record_intent
    } else {
        let (base, old_bytes) = match &only.kind {
            StepKind::GrowFilesystem { .. } | StepKind::RebuildSwap { .. } => (FS_INTENT, 0u64),
            StepKind::LvmGrowChain { old_bytes, .. } => (LVM_INTENT, *old_bytes),
            StepKind::Inspect
            | StepKind::Check { .. }
            | StepKind::ListRecords
            | StepKind::VerifyRecord { .. }
            | StepKind::ScanRecords
            | StepKind::WriteTable { .. }
            | StepKind::SetProperty { .. }
            | StepKind::MakeFilesystem { .. }
            | StepKind::ShrinkFilesystem { .. }
            | StepKind::GrowFilesystemOnline { .. }
            | StepKind::ShrinkFilesystemOnline { .. }
            | StepKind::LvmPvShrink { .. }
            | StepKind::CopyPartition { .. }
            | StepKind::MovePartition { .. }
            | StepKind::RefreshKernelView { .. }
            | StepKind::RecoverRecords { .. } => return Ok(None),
        };
        crate::app::recovery::bind_stage_intent_parts(
            base,
            stage_digest,
            record.plan_digest,
            old_bytes,
        )
    };

    if !record.content_completed(snapshot.record.bytes.as_deref(), &candidate_intent) {
        return Ok(None);
    }
    if !completion_verify_is_fail_closed(only) {
        return Ok(None);
    }

    let authorized =
        prior_content_authorization(&snapshot.prior, &steps, identity, stage_digest).is_some();
    let intent_reusable = if is_online {
        remaining_intent_matches(record, &steps, stage_digest)
            && record.intent.as_deref().is_some_and(|intent| {
                split_stage_intent(intent).is_some_and(|(_, binding)| binding.old_bytes == 0)
            })
    } else {
        record.intent.as_deref() == Some(candidate_intent.as_slice())
    };
    if !authorized || !intent_reusable {
        return Err(Refusal::RecoveryRefused {
            why: "the recovery record holds a completion frame for the remaining content stage, \
                  but the rebuilt remaining step does not match the recorded stage authorization; \
                  inspect the record with `diskedit records show` and follow its recovery guidance"
                .to_owned(),
        });
    }
    Ok(Some(steps))
}

fn recorded_old_bytes(snapshot: &ResizeSnapshot) -> Option<u64> {
    match &snapshot.prior {
        PriorState::Present(record) => {
            crate::app::recovery::recorded_stage_old_bytes(record.intent.as_deref())
        }
        PriorState::Absent | PriorState::Unreadable { .. } => None,
    }
}

fn build_remaining_step(
    snapshot: &ResizeSnapshot,
    resize: &ResizeRequest,
    geometry: &FsGeometry,
) -> Result<Option<Step>, Refusal> {
    if snapshot
        .selected
        .as_ref()
        .is_some_and(|p| p.content == diskedit_core::fs::ContentKind::Lvm2Pv)
    {
        pv_chain_step_with_old_bytes(
            snapshot,
            resize,
            true,
            false,
            geometry,
            recorded_old_bytes(snapshot),
        )
    } else {
        super::filesystem::filesystem_step(
            snapshot
                .selected
                .as_ref()
                .expect("selected partition was checked")
                .content,
            resize.no_fs,
            true,
            false,
            geometry,
            &snapshot.tools,
            snapshot.online.as_ref().map(|_| &snapshot.carrier),
        )
    }
}

fn remaining_preview(
    snapshot: &ResizeSnapshot,
    geometry: &FsGeometry,
) -> crate::app::decide::report_value::ResizePreview {
    let old_end = geometry
        .start_lba
        .checked_add(geometry.new_bytes / geometry.sector)
        .and_then(|sectors| sectors.checked_sub(1))
        .unwrap_or(geometry.start_lba);
    crate::app::decide::report_value::ResizePreview {
        partition: geometry.number,
        start_lba: geometry.start_lba,
        old_end_lba: old_end,
        new_end_lba: old_end,
        sector_size: geometry.sector,
        filesystem: snapshot.selected.as_ref().map(|p| p.content),
        grow: true,
    }
}

fn pv_online_held(snapshot: &ResizeSnapshot) -> bool {
    snapshot.target.kind.is_block_device()
        && snapshot
            .selected
            .as_ref()
            .is_some_and(|partition| partition.content == diskedit_core::fs::ContentKind::Lvm2Pv)
        && matches!(
            snapshot.partition_usage.as_ref(),
            Some(crate::app::observe::PartitionUsageFacts::Device {
                occupancy: crate::app::observe::Probe::Known(occupancy),
                ..
            }) if crate::app::decide::admission::usage::held_by_device_mapper(occupancy)
        )
}

fn online_content_step(
    snapshot: &ResizeSnapshot,
    offline: &Step,
    geometry: &FsGeometry,
) -> Result<Step, Refusal> {
    let online = snapshot.online.as_ref().ok_or_else(|| Refusal::TableEdit {
        why: "the online content resume lost its mount facts".to_owned(),
    })?;
    let StepKind::GrowFilesystem { filesystem, .. } = offline.kind else {
        return Err(Refusal::TableEdit {
            why: "the remaining online stage is not a filesystem grow".to_owned(),
        });
    };
    let region = super::super::super::region_of_span(
        geometry.start_lba * geometry.sector,
        geometry.new_bytes,
    )?;
    Ok(Step::new(
        StepKind::GrowFilesystemOnline {
            mount_point: online.mount_point.clone(),
            device: online.device.clone(),
            disk: online.disk.clone(),
            partition: geometry.number,
            filesystem,
            bytes: geometry.new_bytes,
        },
        vec![region],
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::observe::PriorRecord;

    fn filesystem_content(bytes: u64, unit: u64) -> Option<Result<ContentSize, String>> {
        Some(Ok(ContentSize::Filesystem { bytes, unit }))
    }

    #[test]
    fn content_stage_distinguishes_complete_missing_and_oversized_filesystems() {
        assert_eq!(
            content_stage(filesystem_content(2048 * 512, 4096).as_ref(), 2048 * 512),
            ContentStage::Complete
        );
        assert_eq!(
            content_stage(filesystem_content(1024 * 512, 4096).as_ref(), 2048 * 512),
            ContentStage::Missing
        );
        assert_eq!(
            content_stage(filesystem_content(3072 * 512, 4096).as_ref(), 2048 * 512),
            ContentStage::Unverifiable,
            "超过请求边界意味着读错对象或外部改动，不能当作已完成"
        );
        assert_eq!(content_stage(None, 2048 * 512), ContentStage::Unverifiable);
        assert_eq!(
            content_stage(Some(&Err("read failed".to_owned())), 2048 * 512),
            ContentStage::Unverifiable
        );
    }

    #[test]
    fn pv_stage_requires_a_nonzero_extent_and_current_kernel_device_size() {
        let current = LvmCurrent {
            dev_size: 2048 * 512,
            pv_size: 2048 * 512,
            pv_pe_count: 2048,
        };
        assert_eq!(pv_stage(&current, 2048 * 512), ContentStage::Complete);
        let mut growing = current;
        growing.pv_size = 1024 * 512;
        assert_eq!(pv_stage(&growing, 2048 * 512), ContentStage::Missing);
        growing.dev_size = 1024 * 512;
        assert_eq!(
            pv_stage(&growing, 2048 * 512),
            ContentStage::Unverifiable,
            "设备视图未到目标时不能只凭 PV 大小判定只需 pvresize"
        );
        let mut invalid = current;
        invalid.pv_pe_count = 0;
        assert_eq!(pv_stage(&invalid, 2048 * 512), ContentStage::Unverifiable);
    }

    #[test]
    fn pv_content_stage_matches_the_filesystem_above_below_at_relation() {
        let target = 2048 * 512;
        let at = LvmCurrent {
            dev_size: target,
            pv_size: target,
            pv_pe_count: 2048,
        };
        assert_eq!(pv_stage(&at, target), ContentStage::Complete);
        assert_eq!(
            pv_stage(&at, target - 2048),
            ContentStage::Unverifiable,
            "PV 超出请求边界时不能当作已完成"
        );

        let within_extent = LvmCurrent {
            dev_size: target,
            pv_size: target - 256,
            pv_pe_count: 2048,
        };
        assert_eq!(pv_stage(&within_extent, target), ContentStage::Complete);

        let below = LvmCurrent {
            dev_size: target,
            pv_size: 1024 * 512,
            pv_pe_count: 1024,
        };
        assert_eq!(pv_stage(&below, target), ContentStage::Missing);

        let above = LvmCurrent {
            dev_size: 3072 * 512,
            pv_size: 3072 * 512,
            pv_pe_count: 2048,
        };
        assert_eq!(
            pv_stage(&above, target),
            ContentStage::Unverifiable,
            "PV 的 pv_size 大于目标时必须按不可证明拒绝，不能落 Complete"
        );
        assert_eq!(
            content_stage(Some(&Ok(ContentSize::Pv(above))), target),
            ContentStage::Unverifiable
        );
        assert_eq!(
            content_stage(Some(&Ok(ContentSize::Pv(below))), target),
            ContentStage::Missing
        );
        assert_eq!(
            content_stage(Some(&Ok(ContentSize::Pv(at))), target),
            ContentStage::Complete
        );
    }

    fn stage_snapshot(content: Option<Result<ContentSize, String>>) -> ResizeSnapshot {
        ResizeSnapshot {
            target: crate::app::observe::TargetFacts {
                display: "disk.img".to_owned(),
                path: std::path::PathBuf::from("disk.img"),
                bytes: 2048 * 512,
                kind: crate::platform::TargetKind::File,
                geometry: crate::app::observe::GeometryContext::fixed(
                    512,
                    crate::app::observe::SectorSource::ImageDefault,
                )
                .expect("测试扇区应合法"),
                identity: Some(diskedit_core::fingerprint::Fingerprint::strong([7; 32])),
                is_partition_node: Some(false),
            },
            occupancy: crate::platform::Occupancy::Idle,
            record: crate::app::observe::records::RecordState {
                directory: None,
                directory_exists: false,
                file: None,
                bytes: None,
                unavailable: None,
            },
            prior: PriorState::Absent,
            view: crate::app::observe::table::TableView::Mbr(crate::app::observe::table::MbrView {
                sector_size: 512,
                partitions: Vec::new(),
                damage: None,
                stamp_regions: Vec::new(),
            }),
            facts: None,
            whole_content: None,
            stamp: [0; 32],
            pre_write_stamp: diskedit_core::table::TableSnapshot::from_digest([0; 32], Vec::new()),
            is_partition_node: false,
            selector: None,
            selected: None,
            tools: Vec::new(),
            lvm: None,
            online: None,
            kernel_partition: None,
            content_size: content,
            partition_usage: None,
            table_partitions: crate::app::observe::Probe::Known(Vec::new()),
            relocation_usage: Vec::new(),
            min_bytes: None,
            carrier: crate::app::observe::CarrierStatus::Absent,
        }
    }

    #[test]
    fn unverifiable_pending_no_probe_grow_refuses_blind_retry_even_under_matching_bound_intent() {
        use crate::app::observe::PartitionSelector;
        use crate::app::observe::table::PartitionView;
        use diskedit_core::fs::{ContentKind, FsKind};
        use diskedit_core::region::Region;

        let fp = diskedit_core::fingerprint::Fingerprint::strong([7; 32]);
        let start_bytes = 2048 * 512;
        let target_bytes = 2048 * 512;
        let partition = PartitionView {
            number: 1,
            first_lba: 2048,
            last_lba: 4095,
            type_text: "Linux".to_owned(),
            name: String::new(),
            base_bytes: start_bytes,
            bytes: target_bytes,
            content: ContentKind::Filesystem(FsKind::F2fs),
        };
        let mut snapshot = stage_snapshot(Some(Ok(ContentSize::Unverifiable)));
        snapshot.target.bytes = 4096 * 512;
        snapshot.tools = vec![
            (
                diskedit_core::fs::Program::from_kind(diskedit_core::fs::ProgramKind::FsckF2fs),
                true,
            ),
            (
                diskedit_core::fs::Program::from_kind(diskedit_core::fs::ProgramKind::ResizeF2fs),
                true,
            ),
        ];
        snapshot.selector = Some(PartitionSelector::Number(1));
        snapshot.selected = Some(partition.clone());
        snapshot.view =
            crate::app::observe::table::TableView::Mbr(crate::app::observe::table::MbrView {
                sector_size: 512,
                partitions: vec![partition],
                damage: None,
                stamp_regions: Vec::new(),
            });
        let step = Step::new(
            StepKind::GrowFilesystem {
                partition: 1,
                filesystem: FsKind::F2fs,
                bytes: target_bytes,
            },
            vec![Region::sized(start_bytes, target_bytes).expect("目标区间")],
        );
        let stage = crate::app::decide::plan::digest::stage_request_digest(fp, &[step]);
        let original = [9u8; 32];
        let intent = crate::app::recovery::bind_stage_intent_parts(
            crate::app::recovery::FS_INTENT,
            stage,
            original,
            0,
        );
        snapshot.prior = PriorState::Present(PriorRecord {
            target: fp,
            plan_digest: original,
            pending: true,
            intent: Some(intent),
            table_preimage: false,
            create_intent: false,
            relocation_chunk: None,
        });
        snapshot.record.file = Some("/state/images/pending/record".into());
        snapshot.record.bytes = Some(b"pending-record-bytes".to_vec());
        let resize = ResizeRequest {
            partition: Some(PartitionSelector::Number(1)),
            size: None,
            end: Some(4095),
            grow_to_end: false,
            align: None,
            allow_move: false,
            chunk: None,
            grow_lv: false,
            lv: None,
            no_fs: false,
            fs_only: false,
            dry_run: false,
        };
        let identity =
            crate::app::decide::WriteIdentity::Attested(fp.try_strong().expect("强身份"));
        let geometry = super::FsGeometry {
            number: 1,
            start_lba: 2048,
            old_bytes: target_bytes,
            new_bytes: target_bytes,
            sector: 512,
        };
        let decision = grow_remaining(&snapshot, &resize, identity, geometry, "");
        let Decision::Refuse(Refusal::RecoveryRefused { why }) = decision else {
            panic!("无尺寸回读探针的 pending 内容即使有匹配绑定意图也不得盲目重跑：{decision:?}");
        };
        for expected in [
            "continuing automatically is unsafe",
            "diskedit records show",
            "diskedit replay",
            "diskedit release",
        ] {
            assert!(why.contains(expected), "拒绝文案须含 {expected}：{why}");
        }
    }

    #[test]
    fn filesystem_exceeds_current_also_refuses_a_pv_above_the_partition() {
        let current_bytes = 2048 * 512;
        let above = LvmCurrent {
            dev_size: 3072 * 512,
            pv_size: 3072 * 512,
            pv_pe_count: 2048,
        };
        let snapshot = stage_snapshot(Some(Ok(ContentSize::Pv(above))));
        let refusal = filesystem_exceeds_current(&snapshot, current_bytes)
            .expect("pv_size 大于当前分区字节时必须拒绝");
        let Refusal::RecoveryRefused { why } = refusal else {
            panic!("应按恢复拒绝处理：{refusal:?}");
        };
        assert!(why.contains("PV"), "{why}");
        assert!(why.contains("pv_size"), "{why}");

        for pv_size in [current_bytes, current_bytes - 512] {
            let snapshot = stage_snapshot(Some(Ok(ContentSize::Pv(LvmCurrent {
                dev_size: current_bytes,
                pv_size,
                pv_pe_count: 2048,
            }))));
            assert!(
                filesystem_exceeds_current(&snapshot, current_bytes).is_none(),
                "pv_size {pv_size} 未越过当前分区边界，不应在这里拒绝"
            );
        }
    }

    fn remaining_step() -> Step {
        Step::new(
            StepKind::GrowFilesystem {
                partition: 1,
                filesystem: diskedit_core::fs::FsKind::Ext,
                bytes: 2048 * 512,
            },
            Vec::new(),
        )
    }

    fn pending_record(
        identity: diskedit_core::fingerprint::Fingerprint,
        original: [u8; 32],
        intent: Option<Vec<u8>>,
    ) -> PriorState {
        PriorState::Present(PriorRecord {
            target: identity,
            plan_digest: original,
            pending: true,
            intent,
            table_preimage: false,
            create_intent: false,
            relocation_chunk: None,
        })
    }

    #[test]
    fn only_a_pending_nonempty_table_preimage_requires_replay() {
        let identity = diskedit_core::fingerprint::Fingerprint::strong([0x21; 32]);
        let original = [0xD; 32];
        let record = pending_record(identity, original, None);
        assert!(!table_preimage_needs_replay(&record));
        let mut with_preimage = record.clone();
        let PriorState::Present(present) = &mut with_preimage else {
            unreachable!();
        };
        present.table_preimage = true;
        assert!(table_preimage_needs_replay(&with_preimage));
        let mut terminal = with_preimage.clone();
        let PriorState::Present(present) = &mut terminal else {
            unreachable!();
        };
        present.pending = false;
        assert!(!table_preimage_needs_replay(&terminal));
        assert!(!table_preimage_needs_replay(&PriorState::Absent));
    }

    #[test]
    fn content_authorization_binds_target_original_digest_and_current_stage() {
        let identity = diskedit_core::fingerprint::Fingerprint::strong([0x21; 32]);
        let other = diskedit_core::fingerprint::Fingerprint::strong([0x22; 32]);
        let original = [0xD; 32];
        let stage = [0xA; 32];
        let step = remaining_step();
        let intent = crate::app::recovery::bind_stage_intent_parts(FS_INTENT, stage, original, 0);

        let prior = pending_record(identity, original, Some(intent.clone()));
        assert_eq!(
            prior_content_authorization(&prior, std::slice::from_ref(&step), identity, stage),
            Some(original)
        );

        let wrong_target = pending_record(other, original, Some(intent.clone()));
        assert_eq!(
            prior_content_authorization(
                &wrong_target,
                std::slice::from_ref(&step),
                identity,
                stage
            ),
            None
        );
        assert_eq!(
            prior_content_authorization(&prior, std::slice::from_ref(&step), identity, [0xB; 32]),
            None,
            "当前步骤摘要不匹配不得沿用原计划"
        );

        let mut wrong_original = original;
        wrong_original[0] ^= 1;
        let wrong_record_digest = pending_record(identity, wrong_original, Some(intent.clone()));
        assert_eq!(
            prior_content_authorization(
                &wrong_record_digest,
                std::slice::from_ref(&step),
                identity,
                stage
            ),
            None
        );

        let unbound = pending_record(identity, original, None);
        assert_eq!(
            prior_content_authorization(&unbound, &[step], identity, stage),
            None,
            "没有阶段附件的记录不能自动接管剩余内容写入"
        );
    }
}

#[cfg(test)]
mod resize_completion_dispatch_tests {
    use super::*;
    use crate::app::observe::resize::{LvmCurrent, LvmFacts};
    use diskedit_core::fs::{ContentKind, Program};
    use diskedit_core::record::{self, Frame, FrameKind, RecordBody, length_generation};
    use diskedit_core::region::Region;

    fn geom(target_bytes: u64) -> super::FsGeometry {
        super::FsGeometry {
            number: 1,
            start_lba: 2048,
            old_bytes: target_bytes,
            new_bytes: target_bytes,
            sector: 512,
        }
    }

    fn req(end: u64) -> ResizeRequest {
        ResizeRequest {
            partition: Some(crate::app::observe::PartitionSelector::Number(1)),
            size: None,
            end: Some(end),
            grow_to_end: false,
            align: None,
            allow_move: false,
            chunk: None,
            grow_lv: false,
            lv: None,
            no_fs: false,
            fs_only: false,
            dry_run: false,
        }
    }

    fn mk_snap(
        content: ContentKind,
        cs: Option<Result<ContentSize, String>>,
        target_bytes: u64,
    ) -> ResizeSnapshot {
        let part = crate::app::observe::table::PartitionView {
            number: 1,
            first_lba: 2048,
            last_lba: 4095,
            type_text: "t".to_owned(),
            name: String::new(),
            base_bytes: 2048 * 512,
            bytes: target_bytes,
            content,
        };
        ResizeSnapshot {
            target: crate::app::observe::TargetFacts {
                display: "disk.img".to_owned(),
                path: std::path::PathBuf::from("disk.img"),
                bytes: 4096 * 512,
                kind: crate::platform::TargetKind::File,
                geometry: crate::app::observe::GeometryContext::fixed(
                    512,
                    crate::app::observe::SectorSource::ImageDefault,
                )
                .unwrap(),
                identity: Some(diskedit_core::fingerprint::Fingerprint::strong([7; 32])),
                is_partition_node: Some(false),
            },
            occupancy: crate::platform::Occupancy::Idle,
            record: crate::app::observe::records::RecordState {
                directory: None,
                directory_exists: false,
                file: Some("/state/images/pending/record".into()),
                bytes: None,
                unavailable: None,
            },
            prior: PriorState::Absent,
            view: crate::app::observe::table::TableView::Mbr(crate::app::observe::table::MbrView {
                sector_size: 512,
                partitions: vec![part.clone()],
                damage: None,
                stamp_regions: vec![Region::sized(0, 512).unwrap()],
            }),
            facts: None,
            whole_content: None,
            stamp: [0; 32],
            pre_write_stamp: diskedit_core::table::TableSnapshot::from_digest([0; 32], Vec::new()),
            is_partition_node: false,
            selector: Some(crate::app::observe::PartitionSelector::Number(1)),
            selected: Some(part),
            tools: Program::ALL.iter().map(|p| (*p, true)).collect(),
            lvm: None,
            online: None,
            kernel_partition: None,
            content_size: cs,
            partition_usage: None,
            table_partitions: crate::app::observe::Probe::Known(Vec::new()),
            relocation_usage: Vec::new(),
            min_bytes: None,
            carrier: crate::app::observe::CarrierStatus::Absent,
        }
    }

    fn set_prior(
        snapshot: &mut ResizeSnapshot,
        original: [u8; 32],
        intent: Vec<u8>,
        frames: Vec<Frame>,
    ) {
        let body = RecordBody {
            target: diskedit_core::fingerprint::Fingerprint::strong([7; 32]),
            length_generation: length_generation(4096 * 512),
            plan_digest: original,
        };
        snapshot.record.bytes = Some(record::encode(&body, &frames).unwrap());
        snapshot.prior = PriorState::Present(PriorRecord {
            target: diskedit_core::fingerprint::Fingerprint::strong([7; 32]),
            plan_digest: original,
            pending: true,
            intent: Some(intent),
            table_preimage: false,
            create_intent: false,
            relocation_chunk: None,
        });
    }

    #[test]
    fn lvm_completion_frame_dispatches_complete_and_unverifiable() {
        let fp = diskedit_core::fingerprint::Fingerprint::strong([7; 32]);
        let target_bytes = 2048u64 * 512;
        let old_bytes = 1024u64 * 512;
        let mut snapshot = mk_snap(
            ContentKind::Lvm2Pv,
            Some(Ok(ContentSize::Pv(LvmCurrent {
                dev_size: target_bytes,
                pv_size: target_bytes - 4096,
                pv_pe_count: 16,
            }))),
            target_bytes,
        );
        snapshot.lvm = Some(LvmFacts {
            selection: None,
            allocated_end: Ok(target_bytes),
            current: Some(Ok(LvmCurrent {
                dev_size: target_bytes,
                pv_size: target_bytes - 4096,
                pv_pe_count: 16,
            })),
        });
        let lvm_step = Step::new(
            StepKind::LvmGrowChain {
                partition: 1,
                start_bytes: 2048 * 512,
                old_bytes,
                new_bytes: target_bytes,
                lv_target: None,
            },
            vec![Region::sized(2048 * 512, target_bytes).unwrap()],
        );
        let stage = crate::app::decide::plan::digest::stage_request_digest(
            fp,
            std::slice::from_ref(&lvm_step),
        );
        let original = [9u8; 32];
        let intent =
            crate::app::recovery::bind_stage_intent_parts(b"lvm-pv", stage, original, old_bytes);
        set_prior(
            &mut snapshot,
            original,
            intent.clone(),
            vec![
                Frame {
                    seq: 0,
                    kind: FrameKind::Intent,
                    completed: false,
                    irreversible: true,
                    intent: intent.clone(),
                    regions: Vec::new(),
                },
                Frame {
                    seq: 1,
                    kind: FrameKind::Progress,
                    completed: false,
                    irreversible: true,
                    intent: b"lvm-pv-baseline-v1:evidence".to_vec(),
                    regions: Vec::new(),
                },
                Frame {
                    seq: 2,
                    kind: FrameKind::Progress,
                    completed: true,
                    irreversible: true,
                    intent: Vec::new(),
                    regions: Vec::new(),
                },
            ],
        );
        let identity =
            crate::app::decide::WriteIdentity::Attested(fp.try_strong().expect("strong"));
        let decision = grow_remaining(&snapshot, &req(4095), identity, geom(target_bytes), "");
        assert!(
            matches!(decision, Decision::Execute { .. }),
            "LVM completion frame with stage Complete must dispatch to executor, got {decision:?}"
        );
        if let Decision::Execute { plan, .. } = decision {
            assert_eq!(plan.steps().len(), 1);
            assert!(matches!(
                plan.steps()[0].kind,
                StepKind::LvmGrowChain { .. }
            ));
            assert_eq!(plan.request_digest(), stage);
        }

        // Unverifiable 只读 PV 探针但记录带完成帧时同样交执行器失败关闭地核对收尾。
        let mut unverifiable_done = snapshot.clone();
        unverifiable_done.content_size = Some(Err("pvs failed".to_owned()));
        let dec_done_unverifiable = grow_remaining(
            &unverifiable_done,
            &req(4095),
            identity,
            geom(target_bytes),
            "",
        );
        assert!(
            matches!(dec_done_unverifiable, Decision::Execute { .. }),
            "completed LVM intent on Unverifiable probe must dispatch to executor: {dec_done_unverifiable:?}"
        );

        // 未完成意图在 Unverifiable PV 探针上必须拒绝。
        let mut unfinished_snap = snapshot.clone();
        unfinished_snap.content_size = Some(Err("pvs failed".to_owned()));
        set_prior(
            &mut unfinished_snap,
            original,
            intent.clone(),
            vec![
                Frame {
                    seq: 0,
                    kind: FrameKind::Intent,
                    completed: false,
                    irreversible: true,
                    intent: intent.clone(),
                    regions: Vec::new(),
                },
                Frame {
                    seq: 1,
                    kind: FrameKind::Progress,
                    completed: false,
                    irreversible: true,
                    intent: b"lvm-pv-baseline-v1:evidence".to_vec(),
                    regions: Vec::new(),
                },
            ],
        );
        let dec_unfin = grow_remaining(
            &unfinished_snap,
            &req(4095),
            identity,
            geom(target_bytes),
            "",
        );
        assert!(
            matches!(dec_unfin, Decision::Refuse(_)),
            "unfinished LVM intent on Unverifiable probe must refuse, got {dec_unfin:?}"
        );
    }

    #[test]
    fn swap_completion_with_identity_evidence_avoids_conflict_loop() {
        let fp = diskedit_core::fingerprint::Fingerprint::strong([7; 32]);
        let target_bytes = 2048u64 * 512;
        let mut snapshot = mk_snap(
            ContentKind::Swap,
            Some(Ok(ContentSize::Unverifiable)),
            target_bytes,
        );
        let swap_step = Step::new(
            StepKind::RebuildSwap {
                partition: 1,
                start_bytes: 2048 * 512,
                bytes: target_bytes,
            },
            vec![Region::sized(2048 * 512, target_bytes).unwrap()],
        );
        let stage = crate::app::decide::plan::digest::stage_request_digest(
            fp,
            std::slice::from_ref(&swap_step),
        );
        let original = [9u8; 32];
        let intent = crate::app::recovery::bind_stage_intent_parts(
            crate::app::recovery::FS_INTENT,
            stage,
            original,
            0,
        );
        set_prior(
            &mut snapshot,
            original,
            intent.clone(),
            vec![
                Frame {
                    seq: 0,
                    kind: FrameKind::Intent,
                    completed: false,
                    irreversible: true,
                    intent: intent.clone(),
                    regions: Vec::new(),
                },
                Frame {
                    seq: 1,
                    kind: FrameKind::Progress,
                    completed: false,
                    irreversible: true,
                    intent: b"swap-id-evidence".to_vec(),
                    regions: Vec::new(),
                },
                Frame {
                    seq: 2,
                    kind: FrameKind::Progress,
                    completed: true,
                    irreversible: true,
                    intent: Vec::new(),
                    regions: Vec::new(),
                },
            ],
        );
        let identity =
            crate::app::decide::WriteIdentity::Attested(fp.try_strong().expect("strong"));
        let decision = grow_remaining(&snapshot, &req(4095), identity, geom(target_bytes), "");
        assert!(
            matches!(decision, Decision::Execute { .. }),
            "RebuildSwap completion frame must not loop in RecordConflict/RecoveryRefused, got {decision:?}"
        );
        if let Decision::Execute { plan, .. } = decision {
            assert_eq!(plan.steps().len(), 1);
            assert!(matches!(plan.steps()[0].kind, StepKind::RebuildSwap { .. }));
        }
    }
}
