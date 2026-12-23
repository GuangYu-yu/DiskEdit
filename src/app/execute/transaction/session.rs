//! 统一记录会话：单一私有生命周期状态与唯一落盘/清理写点。
//!
//! 结构体字段只在本模块内可访问：父模块与兄弟模块（含搬迁薄委托）无法拼出
//! `RecordSession { ... }` 字面量，只能经本模块构造器与推进方法改变状态。
//! 每次记录写入的真实结果在本模块内直接推进 [`ExecutionAttempt`]，调用方无需
//! 手工同步落盘结论。

use std::path::{Path, PathBuf};

use diskedit_core::fingerprint::Fingerprint;
use diskedit_core::record::{
    self, Frame, FrameKind, Preimage, RecordBody, RelocationSpec, length_generation,
};
use diskedit_core::region::Region;

use super::{
    Commit, IrreversibleIntent, LOCK_FILE, Mint, RecordPlanBinding, compact_frames,
    frames_for_encoding, pending_digest_allowed, preimage, verify_stage_resume_binding,
    verify_table_preimages,
};
use crate::app::execute::attempt::ExecutionAttempt;
use crate::app::execute::token::SessionId;
use crate::app::execute::{ExecError, Recorded, TargetDurable};
use crate::app::observe::records::{RECORD_FILE, hex16};
use crate::platform::{Platform, PlatformError, StateLock, TargetHandle};

type ResumePoint = (u64, [u8; 16]);
type PlanDigest = [u8; 32];

/// 可证明本会话新建且未接手的记录已被持久删除的凭据。
///
/// 字段私有且只在 `discard_unstarted` 确认删除返回 `Ok` 时铸造；调用方拿到它
/// 才能把执行尝试退回未写暴露。
#[derive(Debug)]
pub(crate) struct RecordWithdrawn {
    _mint: (),
}

/// 外部动作未启动时撤回本会话记录的结局；不把"未撤回"混成 `Ok(())`。
#[derive(Debug)]
pub(crate) enum DiscardOutcome {
    /// 本会话新建的记录已确认删除，附带撤回证明凭据。
    Withdrawn(RecordWithdrawn),
    /// 记录接手自盘上既有记录（或记录已提交/已撤回），原样保留。
    KeptExisting,
    /// 本会话新建但尚无已落盘记录可删。
    NotPersisted,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Origin {
    /// 记录由本会话首次创建。
    Fresh,
    /// 记录在本会话开始前已在盘上，由本会话接手。
    Adopted,
}

/// 会话绑定的确认计划摘要关系；生产构建只含 `Confirmed` 非 Option 摘要字段。
#[cfg(not(test))]
enum PlanBinding {
    Confirmed(RecordPlanBinding),
}

#[cfg(test)]
enum PlanBinding {
    Confirmed(RecordPlanBinding),
    Unbound,
}

impl PlanBinding {
    #[cfg(not(test))]
    fn confirmed(&self) -> Option<&RecordPlanBinding> {
        match self {
            PlanBinding::Confirmed(binding) => Some(binding),
        }
    }

    #[cfg(test)]
    fn confirmed(&self) -> Option<&RecordPlanBinding> {
        match self {
            PlanBinding::Confirmed(binding) => Some(binding),
            PlanBinding::Unbound => None,
        }
    }

    fn check_request_digest(&self, plan_digest: [u8; 32]) -> Result<(), ExecError> {
        match self.confirmed() {
            Some(binding) if binding.request != plan_digest => Err(ExecError::Record(
                "the executor supplied a digest that does not belong to the confirmed plan"
                    .to_owned(),
            )),
            Some(_) | None => Ok(()),
        }
    }

    fn accepted_digests(&self) -> Option<&[[u8; 32]]> {
        self.confirmed().map(|binding| binding.accepted.as_slice())
    }

    fn record_original(&self) -> Option<[u8; 32]> {
        self.confirmed().and_then(|binding| binding.original)
    }

    fn stage_resume(&self) -> Option<[u8; 32]> {
        self.confirmed().and_then(|binding| binding.stage)
    }

    fn resize_binding(&self) -> Option<&[u8]> {
        self.confirmed()
            .and_then(|binding| binding.resize_binding.as_deref())
    }
}

#[cfg(test)]
fn unbound_plan_binding() -> Option<PlanBinding> {
    Some(PlanBinding::Unbound)
}

#[cfg(not(test))]
fn unbound_plan_binding() -> Option<PlanBinding> {
    None
}

/// 盘上已确认存在一份完整未终结记录时的全部可变记录内容。
///
/// `written` 是盘上当前确认的完整记录字节，`plan_digest` 是记录体摘要；只有这些
/// 字段聚合在 `Active` 变体内，`Withdrawn`/`Committed`/`Empty` 不会残留它们。
struct ActiveRecord {
    origin: Origin,
    body: RecordBody,
    plan_digest: [u8; 32],
    frames: Vec<Frame>,
    written: Vec<u8>,
    resumed_preimages: Option<Vec<Preimage>>,
    pending_intent: Option<Vec<u8>>,
    pending_has_preimage: bool,
    pending_irreversible: Vec<IrreversibleIntent>,
    current_intent: Option<Vec<u8>>,
    registered: bool,
}

/// 记录会话的唯一生命周期状态；查询方法全部从这里派生。
enum RecordState {
    /// 盘上无本会话记录：本会话新建且尚未写盘。
    Empty,
    /// 一份未终结记录已确认落盘（本会话新建或接手上次留下的）。
    Active(Box<ActiveRecord>),
    /// 最近一次记录写或删返回目录项状态不明：盘上记录是否存在/为何字节无法确认。
    Uncertain,
    /// 本会话新建的未启动记录已证明删除。
    Withdrawn,
    /// 终态帧已确认落盘且记录文件已删除。
    Committed,
}

struct LockedRecordDir {
    target_lock: Option<Box<dyn StateLock>>,
    lock: Box<dyn StateLock>,
    file: PathBuf,
}

fn lock_record_dir(
    platform: &dyn Platform,
    identity: Fingerprint,
    target: Option<&Path>,
) -> Result<LockedRecordDir, ExecError> {
    let target_lock = match target {
        Some(target) => Some(crate::app::execute::acquire_target_lock(platform, target)?),
        None => None,
    };
    let root = platform
        .state_root()
        .ok_or_else(|| ExecError::Record("the host has no state directory".to_owned()))?;
    let directory = root.join("images").join(hex16(identity));
    platform
        .create_directory_all(&directory)
        .map_err(ExecError::from)?;
    let lock = platform
        .lock_state(&directory.join(LOCK_FILE))
        .map_err(ExecError::from)?;
    Ok(LockedRecordDir {
        target_lock,
        lock,
        file: directory.join(RECORD_FILE),
    })
}

fn read_existing_record(
    platform: &dyn Platform,
    file: &Path,
    record_binding: Option<&crate::app::decide::RecordBinding>,
    identity: Fingerprint,
) -> Result<Option<Vec<u8>>, ExecError> {
    let existing =
        crate::app::observe::records::read_bytes(platform, file).map_err(ExecError::from)?;
    if record_binding.is_some() && existing.is_none() {
        return Err(ExecError::RecordChanged(
            "not executed: the confirmed recovery record disappeared before the session \
             could lock it"
                .to_owned(),
        ));
    }
    if let Some(bytes) = &existing {
        if bytes.is_empty() {
            return Err(ExecError::Record(
                "the existing record file is empty — its layout and target cannot be read"
                    .to_owned(),
            ));
        }
        if let Some(binding) = record_binding
            && let Some(why) = binding.mismatch(identity, bytes)
        {
            return Err(ExecError::RecordChanged(why));
        }
    }
    Ok(existing)
}

fn reject_existing(unexpected: bool) -> impl Fn(String) -> ExecError {
    move |why: String| {
        if unexpected {
            ExecError::RecordConcurrent(format!(
                "a recovery record appeared after this plan was confirmed: {why}"
            ))
        } else {
            ExecError::Record(why)
        }
    }
}

/// 一次写目标字节的事务现场。
///
/// 字段封装在本模块内：外部（包括兄弟模块）只能经构造器与推进方法操作。
pub(crate) struct RecordSession<'a> {
    platform: &'a dyn Platform,
    file: PathBuf,
    _target_lock: Option<Box<dyn StateLock>>,
    _lock: Box<dyn StateLock>,
    mint: Mint,
    /// 本会话的标识；令牌与写通道据此拒绝别的会话。
    session: SessionId,
    /// 已铸造过令牌的步骤号；同一步骤只发一枚，重放没有第二枚可用。
    minted: Vec<u64>,
    /// 本次事务绑定的目标身份，同时用于记录载荷与目录定位。
    bound: Fingerprint,
    /// 本次事务看到的目标总字节数展开出的长度代次。
    generation: u64,
    /// 搬迁记录在帧数超过阈值时压实；表/内容记录保持逐帧追加。
    compact: bool,
    binding: PlanBinding,
    /// prepare 从盘上接手的记录帧序列；不随本会话写入更新，续跑证据判定只读它。
    resumed_frames: Vec<Frame>,
    state: RecordState,
}

impl<'a> RecordSession<'a> {
    /// 按已确认计划取锁并准备表/内容记录会话；接手既有记录时同步推进尝试现场。
    pub(crate) fn prepare_for_plan(
        platform: &'a dyn Platform,
        target: &Path,
        plan: &crate::app::decide::ConfirmedPlan,
        total_bytes: u64,
        attempt: &mut ExecutionAttempt,
    ) -> Result<Self, ExecError> {
        Self::prepare_bound(
            platform,
            plan.identity(),
            total_bytes,
            PlanBinding::Confirmed(RecordPlanBinding {
                request: plan.request_digest(),
                accepted: plan.accepted_record_digests(),
                original: plan.record_original_digest(),
                stage: plan.stage_resume_digest(),
                resize_binding: plan.resize_binding().map(<[u8]>::to_vec),
            }),
            plan.record_binding(),
            Some(target),
            attempt,
        )
    }

    #[cfg(test)]
    pub(crate) fn prepare(
        platform: &'a dyn Platform,
        identity: Fingerprint,
        total_bytes: u64,
        attempt: &mut ExecutionAttempt,
    ) -> Result<Self, ExecError> {
        Self::prepare_bound(
            platform,
            identity,
            total_bytes,
            PlanBinding::Unbound,
            None,
            None,
            attempt,
        )
    }

    #[cfg(test)]
    pub(super) fn prepare_with_plan(
        platform: &'a dyn Platform,
        identity: Fingerprint,
        total_bytes: u64,
        plan_digests: Option<RecordPlanBinding>,
        record_binding: Option<&crate::app::decide::RecordBinding>,
        target: Option<&Path>,
        attempt: &mut ExecutionAttempt,
    ) -> Result<Self, ExecError> {
        let binding = match plan_digests {
            Some(binding) => PlanBinding::Confirmed(binding),
            None => PlanBinding::Unbound,
        };
        Self::prepare_bound(
            platform,
            identity,
            total_bytes,
            binding,
            record_binding,
            target,
            attempt,
        )
    }

    fn prepare_bound(
        platform: &'a dyn Platform,
        identity: Fingerprint,
        total_bytes: u64,
        binding: PlanBinding,
        record_binding: Option<&crate::app::decide::RecordBinding>,
        target: Option<&Path>,
        attempt: &mut ExecutionAttempt,
    ) -> Result<Self, ExecError> {
        let locked = lock_record_dir(platform, identity, target)?;
        let expected_generation = length_generation(total_bytes);
        let confirmed_plan = matches!(&binding, PlanBinding::Confirmed(_));
        let existing = read_existing_record(platform, &locked.file, record_binding, identity)?;

        let mut state = RecordState::Empty;
        let mut resumed_frames = Vec::new();
        if let Some(bytes) = existing {
            let unexpected = confirmed_plan && record_binding.is_none();
            let reject = reject_existing(unexpected);
            let decoded = record::decode(&bytes)
                .map_err(|error| reject(format!("the existing record is unreadable: {error}")))?;
            // 记录目录按身份派生，但记录内容仍要自证归属：指向别的载体时按外来记录拒绝，
            // 不继承本目标已写风险，也不当作本目标确认的并发记录。
            if !decoded.body.target.matches(identity) {
                return Err(ExecError::Record(
                    "the existing record targets a different device and is not adopted".to_owned(),
                ));
            }
            if decoded.body.length_generation == 0
                || decoded.body.length_generation != expected_generation
            {
                return Err(reject(
                    "the record's length generation does not match the current target".to_owned(),
                ));
            }
            let last_pending = decoded
                .frames
                .last()
                .map(|frame| !frame.kind.is_terminal())
                .unwrap_or(true);
            if !last_pending {
                return Err(reject(
                    "the existing record has a terminal frame; run undo, replay, or release to \
                     clear it before starting another operation"
                        .to_owned(),
                ));
            }
            let plan_digest = decoded.body.plan_digest;
            // 阶段身份写在意图帧里；接管时以最后一条意图帧为准，同一条记录里
            // 先有不可逆阶段、后补表写意图时也能认对原像归属。
            let pending_intent = decoded
                .frames
                .iter()
                .rev()
                .find(|frame| frame.kind == FrameKind::Intent)
                .map(|frame| frame.intent.clone());
            let pending_has_preimage = decoded
                .frames
                .iter()
                .any(|frame| frame.kind == FrameKind::Preimage);
            let preimages: Vec<Preimage> = decoded
                .frames
                .iter()
                .filter(|frame| frame.is_restorable_preimage())
                .flat_map(|frame| frame.regions.iter().cloned())
                .collect();
            let resumed_preimages = pending_has_preimage.then_some(preimages);
            let mut pending_irreversible: Vec<IrreversibleIntent> = Vec::new();
            for frame in decoded.frames.iter().filter(|frame| frame.irreversible) {
                if frame.kind == FrameKind::Intent && !frame.intent.is_empty() {
                    pending_irreversible.push(IrreversibleIntent {
                        intent: frame.intent.clone(),
                        completed: frame.completed,
                    });
                } else if frame.completed {
                    let Some(entry) = pending_irreversible
                        .iter_mut()
                        .rev()
                        .find(|entry| !entry.completed)
                    else {
                        return Err(ExecError::Record(
                            "the existing record has an irreversible completion frame without a \
                             preceding step intent; inspect it manually"
                                .to_owned(),
                        ));
                    };
                    entry.completed = true;
                }
            }
            if let Some(plan_binding) = binding.confirmed() {
                if !pending_digest_allowed(
                    Some(&plan_binding.accepted),
                    plan_digest,
                    plan_binding.request,
                ) {
                    return Err(reject(
                        "the existing record belongs to a different plan".to_owned(),
                    ));
                }
                verify_stage_resume_binding(
                    plan_binding.original,
                    plan_binding.stage,
                    plan_binding.request,
                    plan_digest,
                    pending_intent.as_deref(),
                    None,
                )
                .map_err(|error| {
                    if unexpected && let ExecError::Record(why) = &error {
                        return ExecError::RecordConcurrent(format!(
                            "a recovery record appeared after this plan was confirmed: {why}"
                        ));
                    }
                    error
                })?;
            }
            resumed_frames = decoded.frames.clone();
            state = RecordState::Active(Box::new(ActiveRecord {
                origin: Origin::Adopted,
                body: decoded.body,
                plan_digest,
                frames: decoded.frames,
                written: bytes,
                resumed_preimages,
                pending_intent,
                pending_has_preimage,
                pending_irreversible,
                current_intent: None,
                registered: false,
            }));
        }
        let session = Self {
            platform,
            file: locked.file,
            _target_lock: locked.target_lock,
            _lock: locked.lock,
            mint: Mint::new(),
            session: SessionId::next(),
            minted: Vec::new(),
            bound: identity,
            generation: expected_generation,
            compact: false,
            binding,
            resumed_frames,
            state,
        };
        session.sync_adopted_to_attempt(attempt);
        Ok(session)
    }

    /// 按已确认计划准备搬迁记录会话：压实模式开启，落首条意图帧后才进入已落盘状态。
    pub(crate) fn prepare_relocation_for_plan(
        platform: &'a dyn Platform,
        target: &Path,
        plan: &crate::app::decide::ConfirmedPlan,
        spec: &[u8],
        attempt: &mut ExecutionAttempt,
    ) -> Result<(Self, Option<ResumePoint>), ExecError> {
        Self::prepare_relocation_inner(
            platform,
            spec,
            Some((plan, target)),
            plan.identity(),
            plan.request_digest(),
            attempt,
        )
    }

    #[cfg(test)]
    pub(crate) fn prepare_relocation_unbound(
        platform: &'a dyn Platform,
        identity: Fingerprint,
        plan_digest: PlanDigest,
        spec: &[u8],
        attempt: &mut ExecutionAttempt,
    ) -> Result<(Self, Option<ResumePoint>), ExecError> {
        Self::prepare_relocation_inner(platform, spec, None, identity, plan_digest, attempt)
    }

    fn prepare_relocation_inner(
        platform: &'a dyn Platform,
        spec: &[u8],
        plan_context: Option<(&crate::app::decide::ConfirmedPlan, &Path)>,
        identity: Fingerprint,
        plan_digest: PlanDigest,
        attempt: &mut ExecutionAttempt,
    ) -> Result<(Self, Option<ResumePoint>), ExecError> {
        let decoded_spec = RelocationSpec::decode(spec).ok_or_else(|| {
            ExecError::Record("the relocation intent cannot be decoded".to_owned())
        })?;
        let total_bytes = decoded_spec.disk_len;
        decoded_spec
            .checked_geometry(decoded_spec.sector_size, total_bytes)
            .map_err(|error| ExecError::Record(error.to_string()))?;
        let generation = length_generation(total_bytes);
        let (target, binding, record_binding) = match plan_context {
            Some((plan, target)) => (
                Some(target),
                PlanBinding::Confirmed(RecordPlanBinding {
                    request: plan.request_digest(),
                    accepted: plan.accepted_record_digests(),
                    original: plan.record_original_digest(),
                    stage: plan.stage_resume_digest(),
                    resize_binding: plan.resize_binding().map(<[u8]>::to_vec),
                }),
                plan.record_binding(),
            ),
            None => match unbound_plan_binding() {
                Some(binding) => (None, binding, None),
                None => {
                    return Err(ExecError::InvalidPlan(
                        "a relocation session must be bound to a confirmed plan".to_owned(),
                    ));
                }
            },
        };
        let locked = lock_record_dir(platform, identity, target)?;
        let existing = read_existing_record(platform, &locked.file, record_binding, identity)?;
        let confirmed_plan = matches!(&binding, PlanBinding::Confirmed(_));

        let mut session = Self {
            platform,
            file: locked.file,
            _target_lock: locked.target_lock,
            _lock: locked.lock,
            mint: Mint::new(),
            session: SessionId::next(),
            minted: Vec::new(),
            bound: identity,
            generation,
            compact: true,
            binding,
            resumed_frames: Vec::new(),
            state: RecordState::Empty,
        };

        if let Some(bytes) = existing {
            let unexpected = confirmed_plan && record_binding.is_none();
            let reject = reject_existing(unexpected);
            let decoded = record::decode(&bytes)
                .map_err(|error| reject(format!("the existing record is unreadable: {error}")))?;
            if !decoded.body.target.matches(identity) {
                return Err(ExecError::Record(
                    "the existing record targets a different device and is not adopted".to_owned(),
                ));
            }
            if decoded.body.plan_digest != plan_digest {
                return Err(reject(
                    "the existing record belongs to a different plan".to_owned(),
                ));
            }
            if decoded.body.length_generation == 0 || decoded.body.length_generation != generation {
                return Err(reject(
                    "the record's length generation does not match the current target".to_owned(),
                ));
            }
            if decoded
                .frames
                .last()
                .is_some_and(|frame| frame.kind.is_terminal())
            {
                return Err(reject(
                    "the existing record has a terminal frame; clear it with undo, replay, or release first"
                        .to_owned(),
                ));
            }
            let relocation_intent = decoded.frames.iter().find(|frame| {
                frame.kind == FrameKind::Intent && !frame.irreversible && frame.intent == spec
            });
            if relocation_intent.is_none() {
                if !decoded
                    .frames
                    .iter()
                    .any(|frame| frame.kind == FrameKind::Intent && !frame.irreversible)
                {
                    return Err(ExecError::Record(
                        "the record does not begin with an intent".to_owned(),
                    ));
                }
                return Err(ExecError::Record(
                    "the record's relocation geometry does not match this request".to_owned(),
                ));
            }
            let resume = decoded.frames.iter().rev().find_map(|frame| {
                if frame.kind == FrameKind::Progress && frame.intent.len() == 24 {
                    Some(progress_of(&frame.intent))
                } else {
                    None
                }
            });
            let table_registered = decoded
                .frames
                .iter()
                .any(|frame| frame.is_restorable_preimage());
            let resumed_preimages: Vec<Preimage> = decoded
                .frames
                .iter()
                .filter(|frame| frame.is_restorable_preimage())
                .flat_map(|frame| frame.regions.iter().cloned())
                .collect();
            let pending_intent = decoded
                .frames
                .iter()
                .rev()
                .find(|frame| frame.kind == FrameKind::Intent)
                .map(|frame| frame.intent.clone());
            session.resumed_frames = decoded.frames.clone();
            session.state = RecordState::Active(Box::new(ActiveRecord {
                origin: Origin::Adopted,
                body: decoded.body,
                plan_digest: decoded.body.plan_digest,
                frames: decoded.frames,
                written: bytes,
                resumed_preimages: table_registered.then_some(resumed_preimages),
                pending_intent,
                pending_has_preimage: table_registered,
                pending_irreversible: Vec::new(),
                current_intent: None,
                registered: true,
            }));
            session.sync_adopted_to_attempt(attempt);
            return Ok((session, resume));
        }

        let body = RecordBody {
            target: identity,
            length_generation: generation,
            plan_digest,
        };
        let mut frames = Vec::new();
        if let Some(resize_binding) = session.binding.resize_binding() {
            frames.push(Frame {
                seq: 0,
                kind: FrameKind::Intent,
                completed: false,
                irreversible: false,
                intent: resize_binding.to_vec(),
                regions: Vec::new(),
            });
        }
        let intent_seq = u32::try_from(frames.len())
            .map_err(|_| ExecError::Record("the record has too many frames".to_owned()))?;
        frames.push(Frame {
            seq: intent_seq,
            kind: FrameKind::Intent,
            completed: false,
            irreversible: false,
            intent: spec.to_vec(),
            regions: Vec::new(),
        });
        let encoded = record::encode(&body, &frames)
            .map_err(|error| ExecError::Record(format!("the record cannot be encoded: {error}")))?;
        session.write_encoded(attempt, &encoded)?;
        session.state = RecordState::Active(Box::new(ActiveRecord {
            origin: Origin::Fresh,
            body,
            plan_digest,
            frames,
            written: encoded,
            resumed_preimages: None,
            pending_intent: Some(spec.to_vec()),
            pending_has_preimage: false,
            pending_irreversible: Vec::new(),
            current_intent: None,
            registered: true,
        }));
        Ok((session, None))
    }

    fn sync_adopted_to_attempt(&self, attempt: &mut ExecutionAttempt) {
        attempt.note_record_session(self.adopted());
        if matches!(self.state, RecordState::Active(_)) {
            attempt.note_record_persisted();
        }
    }

    fn active(&self) -> Option<&ActiveRecord> {
        match &self.state {
            RecordState::Active(active) => Some(active.as_ref()),
            RecordState::Empty
            | RecordState::Uncertain
            | RecordState::Withdrawn
            | RecordState::Committed => None,
        }
    }

    fn active_mut(&mut self) -> Option<&mut ActiveRecord> {
        match &mut self.state {
            RecordState::Active(active) => Some(active.as_mut()),
            RecordState::Empty
            | RecordState::Uncertain
            | RecordState::Withdrawn
            | RecordState::Committed => None,
        }
    }

    /// 当前会话持有一条已落盘的未终结记录（新建或接手）。
    #[cfg(test)]
    pub(crate) fn resumed(&self) -> bool {
        self.active().is_some()
    }

    /// 本次会话接手了盘上既有记录（而不是新建记录）。
    pub(crate) fn adopted(&self) -> bool {
        matches!(&self.state, RecordState::Active(active) if active.origin == Origin::Adopted)
    }

    /// 记录里已经登记过表区原像。
    pub(crate) fn table_registered(&self) -> bool {
        self.active().is_some_and(|a| a.pending_has_preimage)
    }

    /// 当前声明的不可逆步骤已有完成帧；按步骤意图判定。
    pub(crate) fn irreversible_completed(&self) -> bool {
        self.active().is_some_and(|active| {
            active.current_intent.as_deref().is_some_and(|intent| {
                active
                    .pending_irreversible
                    .iter()
                    .any(|entry| entry.intent == intent && entry.completed)
            })
        })
    }

    /// 接手记录里该意图是否已经带完成帧。
    pub(crate) fn completed_irreversible(&self, intent: &[u8]) -> bool {
        self.active().is_some_and(|active| {
            active
                .pending_irreversible
                .iter()
                .any(|entry| entry.intent == intent && entry.completed)
        })
    }

    /// 当前记录里该不可逆意图尚未带完成帧；非不可逆占位不计入。
    pub(crate) fn has_unfinished_irreversible(&self, intent: &[u8]) -> bool {
        self.active().is_some_and(|active| {
            active
                .pending_irreversible
                .iter()
                .any(|entry| entry.intent.as_slice() == intent && !entry.completed)
        })
    }

    /// 本会话接手了可用于核对当前表字节的非空原像。
    pub(crate) fn has_resumed_table_preimage(&self) -> bool {
        self.active()
            .and_then(|a| a.resumed_preimages.as_deref())
            .is_some_and(|preimages| !preimages.is_empty())
    }

    /// 接手记录里的表原像，供表前闸还原计划时刻的表区字节。
    pub(crate) fn resumed_preimages(&self) -> &[Preimage] {
        self.active()
            .and_then(|a| a.resumed_preimages.as_deref())
            .unwrap_or(&[])
    }

    fn check_request_digest(&self, plan_digest: [u8; 32]) -> Result<(), ExecError> {
        self.binding.check_request_digest(plan_digest)
    }

    fn not_active_error(&self) -> ExecError {
        match self.state {
            RecordState::Uncertain => ExecError::Record(
                "the record state on disk is uncertain; inspect it and run undo, replay, or release before continuing"
                    .to_owned(),
            ),
            RecordState::Empty
            | RecordState::Active(_)
            | RecordState::Withdrawn
            | RecordState::Committed => ExecError::Record(
                "the record session has already finished or holds no writable record".to_owned(),
            ),
        }
    }

    /// 登记原像与写后字节；已有同计划记录时复用它。
    pub(crate) fn register_tagged(
        &mut self,
        attempt: &mut ExecutionAttempt,
        plan_digest: [u8; 32],
        intent: &[u8],
        segments: &[(Region, Vec<u8>, Vec<u8>)],
    ) -> Result<(), ExecError> {
        self.check_request_digest(plan_digest)?;
        if self.active().is_some() {
            if self.active().map(|a| a.plan_digest) != Some(plan_digest) {
                return Err(ExecError::Record(
                    "the existing record belongs to a different table plan".to_owned(),
                ));
            }
            if self.active().is_some_and(|a| a.pending_has_preimage) {
                if self.active().and_then(|a| a.pending_intent.as_deref()) != Some(intent) {
                    return Err(ExecError::Record(
                        "the existing record holds a preimage for a different step; run undo, \
                         replay, or release to clear it before retrying"
                            .to_owned(),
                    ));
                }
                if let Some(active) = self.active_mut() {
                    active.registered = true;
                }
                return Ok(());
            }
            self.record_frame(attempt, FrameKind::Intent, false, false, intent.to_vec())?;
            self.record_preimage(attempt, segments)?;
            if let Some(active) = self.active_mut() {
                active.pending_intent = Some(intent.to_vec());
                active.pending_has_preimage = true;
                active.registered = true;
            }
            return Ok(());
        }
        if !matches!(self.state, RecordState::Empty) {
            return Err(self.not_active_error());
        }
        let body = RecordBody {
            target: self.bound,
            length_generation: self.generation,
            plan_digest,
        };
        let mut frames = Vec::new();
        if let Some(binding) = self.binding.resize_binding() {
            frames.push(Frame {
                seq: 0,
                kind: FrameKind::Intent,
                completed: false,
                irreversible: false,
                intent: binding.to_vec(),
                regions: Vec::new(),
            });
        }
        let intent_seq = u32::try_from(frames.len())
            .map_err(|_| ExecError::Record("the record has too many frames".to_owned()))?;
        frames.push(Frame {
            seq: intent_seq,
            kind: FrameKind::Intent,
            completed: false,
            irreversible: false,
            intent: intent.to_vec(),
            regions: Vec::new(),
        });
        let preimage_seq = u32::try_from(frames.len())
            .map_err(|_| ExecError::Record("the record has too many frames".to_owned()))?;
        frames.push(Frame {
            seq: preimage_seq,
            kind: FrameKind::Preimage,
            completed: true,
            irreversible: false,
            intent: Vec::new(),
            regions: segments
                .iter()
                .map(|(region, before, after)| preimage(*region, before, after))
                .collect(),
        });
        let encoded =
            record::encode(&body, &frames).map_err(|error| ExecError::Record(error.to_string()))?;
        self.write_encoded(attempt, &encoded)?;
        self.state = RecordState::Active(Box::new(ActiveRecord {
            origin: Origin::Fresh,
            body,
            plan_digest,
            frames,
            written: encoded,
            resumed_preimages: None,
            pending_intent: Some(intent.to_vec()),
            pending_has_preimage: true,
            pending_irreversible: Vec::new(),
            current_intent: None,
            registered: true,
        }));
        Ok(())
    }

    /// 续跑表写前，按记录中的原像与写后字节核对即将重放的区间。
    pub(crate) fn verify_resumed_table(
        &self,
        handle: &dyn TargetHandle,
        segments: &[(Region, Vec<u8>, Vec<u8>)],
    ) -> Result<(), ExecError> {
        let Some(recorded) = self.active().and_then(|a| a.resumed_preimages.as_ref()) else {
            return Ok(());
        };
        verify_table_preimages(handle, recorded, segments)
    }

    fn record_preimage(
        &mut self,
        attempt: &mut ExecutionAttempt,
        segments: &[(Region, Vec<u8>, Vec<u8>)],
    ) -> Result<(), ExecError> {
        let seq = self.current_frame_len()?;
        let frame = Frame {
            seq,
            kind: FrameKind::Preimage,
            completed: true,
            irreversible: false,
            intent: Vec::new(),
            regions: segments
                .iter()
                .map(|(region, before, after)| preimage(*region, before, after))
                .collect(),
        };
        self.push_and_write(attempt, frame)
    }

    fn current_frame_len(&self) -> Result<u32, ExecError> {
        let active = self.active().ok_or_else(|| self.not_active_error())?;
        u32::try_from(active.frames.len())
            .map_err(|_| ExecError::Record("the record has too many frames".to_owned()))
    }

    /// 外部内容工具尚未启动但需要留下恢复提示记录时，写入或复用非不可逆占位意图；
    /// 盘上已有同一步不可逆意图时不降级原记录。
    pub(crate) fn declare_intent_placeholder(
        &mut self,
        attempt: &mut ExecutionAttempt,
        plan_digest: [u8; 32],
        intent: &[u8],
    ) -> Result<(), ExecError> {
        self.check_request_digest(plan_digest)?;
        if let Some(active) = self.active() {
            let pending = active.plan_digest;
            if !pending_digest_allowed(self.binding.accepted_digests(), pending, plan_digest) {
                return Err(ExecError::Record(
                    "the existing record belongs to a different plan".to_owned(),
                ));
            }
            if active.pending_has_preimage {
                return Err(ExecError::Record(
                    "an unfinished table write holds the preimage for this plan; run undo or replay before retrying"
                        .to_owned(),
                ));
            }
            let already_irreversible = active
                .pending_irreversible
                .iter()
                .any(|entry| entry.intent.as_slice() == intent);
            if !already_irreversible
                && active
                    .pending_irreversible
                    .iter()
                    .any(|entry| !entry.completed)
            {
                return Err(ExecError::Record(
                    "the existing record holds an unfinished irreversible step of a different \
                     kind; run undo, replay, or release to clear it before retrying"
                        .to_owned(),
                ));
            }
            let placeholder_on_disk = active.frames.iter().any(|frame| {
                frame.kind == FrameKind::Intent
                    && !frame.irreversible
                    && frame.intent.as_slice() == intent
            });
            if !already_irreversible && !placeholder_on_disk {
                self.record_frame(attempt, FrameKind::Intent, false, false, intent.to_vec())?;
            }
            if let Some(active) = self.active_mut() {
                active.pending_intent = Some(intent.to_vec());
                if already_irreversible {
                    active.current_intent = Some(intent.to_vec());
                }
                active.registered = true;
            }
            return Ok(());
        }
        if !matches!(self.state, RecordState::Empty) {
            return Err(self.not_active_error());
        }
        let body = RecordBody {
            target: self.bound,
            length_generation: self.generation,
            plan_digest,
        };
        let mut frames = Vec::new();
        if let Some(binding) = self.binding.resize_binding() {
            frames.push(Frame {
                seq: 0,
                kind: FrameKind::Intent,
                completed: false,
                irreversible: false,
                intent: binding.to_vec(),
                regions: Vec::new(),
            });
        }
        let intent_seq = u32::try_from(frames.len())
            .map_err(|_| ExecError::Record("the record has too many frames".to_owned()))?;
        frames.push(Frame {
            seq: intent_seq,
            kind: FrameKind::Intent,
            completed: false,
            irreversible: false,
            intent: intent.to_vec(),
            regions: Vec::new(),
        });
        let encoded =
            record::encode(&body, &frames).map_err(|error| ExecError::Record(error.to_string()))?;
        self.write_encoded(attempt, &encoded)?;
        self.state = RecordState::Active(Box::new(ActiveRecord {
            origin: Origin::Fresh,
            body,
            plan_digest,
            frames,
            written: encoded,
            resumed_preimages: None,
            pending_intent: Some(intent.to_vec()),
            pending_has_preimage: false,
            pending_irreversible: Vec::new(),
            current_intent: None,
            registered: true,
        }));
        Ok(())
    }

    pub(crate) fn begin_irreversible(
        &mut self,
        attempt: &mut ExecutionAttempt,
        plan_digest: [u8; 32],
        intent: &[u8],
    ) -> Result<(), ExecError> {
        self.begin_irreversible_inner(attempt, plan_digest, intent, None)
    }

    /// 首次登记不可逆意图时把证据帧与意图帧放进同一次编码与落盘替换（原子同批）；
    /// 盘上有同载荷非不可逆占位时原位替换该占位。已落盘的不可逆意图只复用原记录，
    /// 不事后补写或改写基线证据。
    pub(crate) fn begin_irreversible_with_evidence(
        &mut self,
        attempt: &mut ExecutionAttempt,
        plan_digest: [u8; 32],
        intent: &[u8],
        evidence: &[u8],
    ) -> Result<(), ExecError> {
        self.begin_irreversible_inner(attempt, plan_digest, intent, Some(evidence))
    }

    pub(crate) fn recorded_progress(&self, tag: &[u8]) -> Option<&[u8]> {
        self.resumed_frames.iter().rev().find_map(|frame| {
            if frame.kind == FrameKind::Progress && frame.irreversible && !frame.completed {
                frame.intent.strip_prefix(tag)
            } else {
                None
            }
        })
    }

    fn begin_irreversible_inner(
        &mut self,
        attempt: &mut ExecutionAttempt,
        plan_digest: [u8; 32],
        intent: &[u8],
        evidence: Option<&[u8]>,
    ) -> Result<(), ExecError> {
        self.check_request_digest(plan_digest)?;
        if let Some(active) = self.active() {
            let pending = active.plan_digest;
            if !pending_digest_allowed(self.binding.accepted_digests(), pending, plan_digest) {
                return Err(ExecError::Record(
                    "the existing record belongs to a different plan".to_owned(),
                ));
            }
            verify_stage_resume_binding(
                self.binding.record_original(),
                self.binding.stage_resume(),
                plan_digest,
                pending,
                active.pending_intent.as_deref(),
                self.binding.stage_resume().map(|_| intent),
            )?;
            if active.pending_has_preimage {
                return Err(ExecError::Record(
                    "an unfinished table write holds the preimage for this plan; run undo or replay before retrying"
                        .to_owned(),
                ));
            }
            if active
                .pending_irreversible
                .iter()
                .any(|existing| existing.intent.as_slice() == intent)
            {
                let active = self.active_mut().ok_or_else(|| {
                    ExecError::Record("the record session is not active".to_owned())
                })?;
                active.pending_intent = Some(intent.to_vec());
                active.current_intent = Some(intent.to_vec());
                active.registered = true;
                return Ok(());
            }
            if active
                .pending_irreversible
                .iter()
                .any(|existing| !existing.completed && existing.intent.as_slice() != intent)
            {
                return Err(ExecError::Record(
                    "the existing record holds an unfinished irreversible step of a different \
                     kind; run undo, replay, or release to clear it before retrying"
                        .to_owned(),
                ));
            }
            let placeholder = active.frames.iter().position(|frame| {
                frame.kind == FrameKind::Intent
                    && !frame.irreversible
                    && !frame.completed
                    && frame.intent.as_slice() == intent
            });
            let mut extra_frames = Vec::new();
            if let Some(evidence) = evidence {
                extra_frames.push(Frame {
                    seq: 0,
                    kind: FrameKind::Progress,
                    completed: false,
                    irreversible: true,
                    intent: evidence.to_vec(),
                    regions: Vec::new(),
                });
            }
            if let Some(index) = placeholder {
                let replacement = Frame {
                    seq: 0,
                    kind: FrameKind::Intent,
                    completed: false,
                    irreversible: true,
                    intent: intent.to_vec(),
                    regions: Vec::new(),
                };
                self.replace_placeholder_and_write(attempt, index, replacement, extra_frames)?;
            } else {
                let base_seq = self.current_frame_len()?;
                let mut new_frames = vec![Frame {
                    seq: base_seq,
                    kind: FrameKind::Intent,
                    completed: false,
                    irreversible: true,
                    intent: intent.to_vec(),
                    regions: Vec::new(),
                }];
                for mut frame in extra_frames {
                    let next = u32::try_from(new_frames.len()).map_err(|_| {
                        ExecError::Record("the record has too many frames".to_owned())
                    })?;
                    frame.seq = next;
                    new_frames.push(frame);
                }
                self.push_frames_and_write(attempt, new_frames)?;
            }
            let active = self
                .active_mut()
                .ok_or_else(|| ExecError::Record("the record session is not active".to_owned()))?;
            active.pending_irreversible.push(IrreversibleIntent {
                intent: intent.to_vec(),
                completed: false,
            });
            active.pending_intent = Some(intent.to_vec());
            active.current_intent = Some(intent.to_vec());
            active.registered = true;
            return Ok(());
        }
        if !matches!(self.state, RecordState::Empty) {
            return Err(self.not_active_error());
        }
        let body = RecordBody {
            target: self.bound,
            length_generation: self.generation,
            plan_digest,
        };
        let mut frames = Vec::new();
        if let Some(binding) = self.binding.resize_binding() {
            frames.push(Frame {
                seq: 0,
                kind: FrameKind::Intent,
                completed: false,
                irreversible: false,
                intent: binding.to_vec(),
                regions: Vec::new(),
            });
        }
        let intent_seq = u32::try_from(frames.len())
            .map_err(|_| ExecError::Record("the record has too many frames".to_owned()))?;
        frames.push(Frame {
            seq: intent_seq,
            kind: FrameKind::Intent,
            completed: false,
            irreversible: true,
            intent: intent.to_vec(),
            regions: Vec::new(),
        });
        if let Some(evidence) = evidence {
            let evidence_seq = u32::try_from(frames.len())
                .map_err(|_| ExecError::Record("the record has too many frames".to_owned()))?;
            frames.push(Frame {
                seq: evidence_seq,
                kind: FrameKind::Progress,
                completed: false,
                irreversible: true,
                intent: evidence.to_vec(),
                regions: Vec::new(),
            });
        }
        let encoded =
            record::encode(&body, &frames).map_err(|error| ExecError::Record(error.to_string()))?;
        self.write_encoded(attempt, &encoded)?;
        self.state = RecordState::Active(Box::new(ActiveRecord {
            origin: Origin::Fresh,
            body,
            plan_digest,
            frames,
            written: encoded,
            resumed_preimages: None,
            pending_intent: Some(intent.to_vec()),
            pending_has_preimage: false,
            pending_irreversible: vec![IrreversibleIntent {
                intent: intent.to_vec(),
                completed: false,
            }],
            current_intent: Some(intent.to_vec()),
            registered: true,
        }));
        Ok(())
    }

    pub(crate) fn complete_irreversible(
        &mut self,
        attempt: &mut ExecutionAttempt,
        _durable: &TargetDurable,
    ) -> Result<(), ExecError> {
        let active = self
            .active()
            .filter(|a| a.registered)
            .ok_or_else(|| ExecError::Record("no irreversible step was declared".to_owned()))?;
        let intent = active
            .current_intent
            .clone()
            .ok_or_else(|| ExecError::Record("no irreversible step was declared".to_owned()))?;
        if active
            .pending_irreversible
            .iter()
            .any(|entry| entry.intent == intent && entry.completed)
        {
            return Ok(());
        }
        if !active
            .pending_irreversible
            .iter()
            .any(|entry| entry.intent == intent)
        {
            return Err(ExecError::Record(
                "no irreversible step was declared".to_owned(),
            ));
        }
        self.record_frame(attempt, FrameKind::Progress, true, true, Vec::new())?;
        if let Some(active) = self.active_mut() {
            for entry in &mut active.pending_irreversible {
                if entry.intent == intent {
                    entry.completed = true;
                }
            }
        }
        Ok(())
    }

    /// 外部动作尚未开始时撤回本会话刚写下的意图帧。
    ///
    /// 只有本会话新建且已落盘的记录才尝试持久删除；只有删除确认返回 `Ok` 才返回
    /// `Withdrawn(RecordWithdrawn)` 并把会话置为终态 `Withdrawn`。接手记录返回
    /// `KeptExisting` 不改动；删除结果不明转入 `Uncertain` 并返回 `Err`。
    pub(crate) fn discard_unstarted(&mut self) -> Result<DiscardOutcome, ExecError> {
        match &self.state {
            RecordState::Empty => return Ok(DiscardOutcome::NotPersisted),
            RecordState::Withdrawn | RecordState::Committed => {
                return Ok(DiscardOutcome::KeptExisting);
            }
            RecordState::Uncertain => {
                return Err(ExecError::Record(
                    "the record's on-disk state is uncertain after an earlier operation; inspect it before retrying"
                        .to_owned(),
                ));
            }
            RecordState::Active(_) => {}
        }
        let Some(active) = self.active() else {
            return Ok(DiscardOutcome::NotPersisted);
        };
        if active.origin != Origin::Fresh {
            return Ok(DiscardOutcome::KeptExisting);
        }
        let removed = super::super::undo::remove_record_if_matches(
            self.platform,
            &self.file,
            &active.written,
        );
        match removed {
            Ok(()) => {
                self.state = RecordState::Withdrawn;
                Ok(DiscardOutcome::Withdrawn(RecordWithdrawn { _mint: () }))
            }
            Err(error) => {
                if matches!(
                    &error,
                    ExecError::Platform(PlatformError::RecordStateUncertain { .. })
                ) {
                    self.state = RecordState::Uncertain;
                }
                Err(error)
            }
        }
    }

    /// 写入一条进度帧：块游标与已写前缀摘要（搬迁记录使用）。
    pub(crate) fn checkpoint(
        &mut self,
        attempt: &mut ExecutionAttempt,
        _durable: &TargetDurable,
        cursor: u64,
        digest: [u8; 16],
    ) -> Result<(), ExecError> {
        let mut intent = Vec::with_capacity(24);
        intent.extend_from_slice(&cursor.to_le_bytes());
        intent.extend_from_slice(&digest);
        self.record_frame(attempt, FrameKind::Progress, true, true, intent)
    }

    /// 登记表区原像与写后字节；已有原像帧时复用（搬迁记录使用）。
    pub(crate) fn register_table(
        &mut self,
        attempt: &mut ExecutionAttempt,
        segments: &[(Region, Vec<u8>, Vec<u8>)],
    ) -> Result<(), ExecError> {
        if self.table_registered() {
            if let Some(active) = self.active_mut() {
                active.registered = true;
            }
            return Ok(());
        }
        if segments.is_empty() {
            return Err(ExecError::InvalidPlan(
                "a table preimage registration needs at least one table segment".to_owned(),
            ));
        }
        self.record_preimage(attempt, segments)?;
        if let Some(active) = self.active_mut() {
            active.pending_has_preimage = true;
            active.registered = true;
        }
        Ok(())
    }

    fn record_frame(
        &mut self,
        attempt: &mut ExecutionAttempt,
        kind: FrameKind,
        completed: bool,
        irreversible: bool,
        intent: Vec<u8>,
    ) -> Result<(), ExecError> {
        let seq = self.current_frame_len()?;
        let frame = Frame {
            seq,
            kind,
            completed,
            irreversible,
            intent,
            regions: Vec::new(),
        };
        self.push_and_write(attempt, frame)
    }

    fn push_and_write(
        &mut self,
        attempt: &mut ExecutionAttempt,
        frame: Frame,
    ) -> Result<(), ExecError> {
        self.push_frames_and_write(attempt, vec![frame])
    }

    /// 把若干帧作为一次编码与一次落盘写入追加到活动记录；多帧同批时原子生效。
    fn push_frames_and_write(
        &mut self,
        attempt: &mut ExecutionAttempt,
        new_frames: Vec<Frame>,
    ) -> Result<(), ExecError> {
        let (body, next_frames, encoded) = {
            let active = self.active().ok_or_else(|| self.not_active_error())?;
            let body = active.body;
            if self.compact {
                let mut frames = active.frames.clone();
                for frame in new_frames {
                    frames = frames_for_encoding(&frames, frame)?;
                }
                let encoded = match record::encode(&body, &frames) {
                    Ok(encoded) => encoded,
                    Err(record::RecordError::PayloadTooLarge(_)) => {
                        frames = compact_frames(&frames);
                        record::encode(&body, &frames).map_err(|error| {
                            ExecError::Record(format!("the record cannot be compacted: {error}"))
                        })?
                    }
                    Err(error) => {
                        return Err(ExecError::Record(format!(
                            "the record cannot be encoded: {error}"
                        )));
                    }
                };
                (body, frames, encoded)
            } else {
                let mut frames = active.frames.clone();
                for mut frame in new_frames {
                    frame.seq = u32::try_from(frames.len()).map_err(|_| {
                        ExecError::Record("the record has too many frames".to_owned())
                    })?;
                    record::push_frame(&mut frames, frame)
                        .map_err(|error| ExecError::Record(error.to_string()))?;
                }
                let encoded = record::encode(&body, &frames)
                    .map_err(|error| ExecError::Record(error.to_string()))?;
                (body, frames, encoded)
            }
        };
        self.write_encoded(attempt, &encoded)?;
        let active = self
            .active_mut()
            .ok_or_else(|| ExecError::Record("the record session is not active".to_owned()))?;
        active.body = body;
        active.frames = next_frames;
        active.written = encoded;
        Ok(())
    }

    /// 原位替换非不可逆占位帧并同批追加证据帧，以一次 `write_encoded` 整文件替换落盘。
    fn replace_placeholder_and_write(
        &mut self,
        attempt: &mut ExecutionAttempt,
        index: usize,
        replacement: Frame,
        extra: Vec<Frame>,
    ) -> Result<(), ExecError> {
        let (body, mut frames) = {
            let active = self.active().ok_or_else(|| self.not_active_error())?;
            (active.body, active.frames.clone())
        };
        if index >= frames.len() {
            return Err(ExecError::Record(
                "the placeholder frame is no longer present".to_owned(),
            ));
        }
        frames[index] = replacement;
        frames.extend(extra);
        for (seq, frame) in frames.iter_mut().enumerate() {
            frame.seq = u32::try_from(seq)
                .map_err(|_| ExecError::Record("the record has too many frames".to_owned()))?;
        }
        let encoded =
            record::encode(&body, &frames).map_err(|error| ExecError::Record(error.to_string()))?;
        self.write_encoded(attempt, &encoded)?;
        if let Some(active) = self.active_mut() {
            active.frames = frames;
            active.written = encoded;
        }
        Ok(())
    }

    /// 唯一记录文件写入点：同步推进执行尝试暴露与会话落盘事实。
    ///
    /// 替换成功：盘上记录确认为 `encoded`，推进尝试记录已持久化；替换前失败：
    /// 盘上既有状态不变，尝试暴露不变；目录项状态不明：盘上可能有记录残留，
    /// 会话转 `Uncertain` 且尝试仍推进到记录持久暴露（不能报未写）。
    fn write_encoded(
        &mut self,
        attempt: &mut ExecutionAttempt,
        encoded: &[u8],
    ) -> Result<(), ExecError> {
        match self.platform.write_record(&self.file, encoded) {
            Ok(()) => {
                attempt.note_record_persisted();
                Ok(())
            }
            Err(error) => {
                if matches!(error, PlatformError::RecordStateUncertain { .. }) {
                    attempt.note_record_persisted();
                    self.state = RecordState::Uncertain;
                }
                Err(ExecError::from(error))
            }
        }
    }

    pub(crate) fn token(&mut self, step: u64, regions: &[Region]) -> Result<Recorded, ExecError> {
        if !self.active().is_some_and(|active| active.registered) {
            return Err(self.not_active_error());
        }
        if self.minted.contains(&step) {
            return Err(ExecError::Record(format!(
                "step {step} already spent its write token"
            )));
        }
        self.minted.push(step);
        Ok(Recorded::mint(&self.mint, self.session, step, regions))
    }

    pub(crate) fn bound_identity(&self) -> Fingerprint {
        self.bound
    }

    pub(crate) const fn id(&self) -> SessionId {
        self.session
    }

    /// 把内容阶段意图写入交接记录：尚未启动内容工具时写非不可逆占位，盘上
    /// 已有同一步不可逆意图与基线证据对时保留原对，不降级也不重复造对。
    pub(crate) fn commit_stage_handoff(
        &mut self,
        attempt: &mut ExecutionAttempt,
        content_intent: &[u8],
    ) -> Result<(), ExecError> {
        let (body, carried, has_irreversible_intent) = {
            let active = self.active().filter(|a| a.registered).ok_or_else(|| {
                ExecError::Record(
                    "no table stage was registered before handing off the record".to_owned(),
                )
            })?;
            let mut after_same_intent = false;
            let mut has_irreversible_intent = false;
            let carried: Vec<Vec<u8>> = active
                .frames
                .iter()
                .filter_map(|frame| {
                    if frame.kind == FrameKind::Intent && frame.irreversible {
                        after_same_intent = frame.intent.as_slice() == content_intent;
                        has_irreversible_intent |= after_same_intent;
                        None
                    } else if after_same_intent
                        && frame.kind == FrameKind::Progress
                        && frame.irreversible
                        && !frame.completed
                    {
                        Some(frame.intent.clone())
                    } else {
                        None
                    }
                })
                .collect();
            (active.body, carried, has_irreversible_intent)
        };
        if has_irreversible_intent && carried.is_empty() {
            return Err(ExecError::Record(
                "the record already holds an irreversible content intent without baseline evidence; \
                 inspect the record and release it before handoff"
                    .to_owned(),
            ));
        }
        let preserve_pair = !carried.is_empty();
        let mut frames = Vec::new();
        if let Some(binding) = self.binding.resize_binding() {
            frames.push(Frame {
                seq: 0,
                kind: FrameKind::Intent,
                completed: false,
                irreversible: false,
                intent: binding.to_vec(),
                regions: Vec::new(),
            });
        }
        let intent_seq = u32::try_from(frames.len())
            .map_err(|_| ExecError::Record("the record has too many frames".to_owned()))?;
        frames.push(Frame {
            seq: intent_seq,
            kind: FrameKind::Intent,
            completed: false,
            irreversible: preserve_pair,
            intent: content_intent.to_vec(),
            regions: Vec::new(),
        });
        for evidence in carried {
            let seq = u32::try_from(frames.len())
                .map_err(|_| ExecError::Record("the record has too many frames".to_owned()))?;
            frames.push(Frame {
                seq,
                kind: FrameKind::Progress,
                completed: false,
                irreversible: true,
                intent: evidence,
                regions: Vec::new(),
            });
        }
        let encoded =
            record::encode(&body, &frames).map_err(|error| ExecError::Record(error.to_string()))?;
        let unchanged = self
            .active()
            .is_some_and(|active| active.written == encoded);
        if !unchanged {
            self.write_encoded(attempt, &encoded)?;
        }
        let plan_digest = body.plan_digest;
        if let Some(active) = self.active_mut() {
            active.body = body;
            active.frames = frames;
            active.written = encoded;
            active.plan_digest = plan_digest;
            active.pending_intent = Some(content_intent.to_vec());
            active.pending_has_preimage = false;
            active.resumed_preimages = None;
            active.pending_irreversible = if preserve_pair {
                vec![IrreversibleIntent {
                    intent: content_intent.to_vec(),
                    completed: false,
                }]
            } else {
                Vec::new()
            };
            active.current_intent = None;
            active.registered = true;
        }
        Ok(())
    }

    pub(crate) fn commit(
        &mut self,
        attempt: &mut ExecutionAttempt,
        _durable: &TargetDurable,
    ) -> Commit {
        let Some(active) = self.active() else {
            return Commit::Unfinished(ExecError::Record(
                "the record session holds no active preimage to commit".to_owned(),
            ));
        };
        if !active.registered {
            return Commit::Unfinished(ExecError::Record("no preimage was registered".to_owned()));
        }
        if let Err(error) =
            self.record_frame(attempt, FrameKind::Committed, true, false, Vec::new())
        {
            return Commit::Unfinished(error);
        }
        let expected = match self.active() {
            Some(active) => active.written.clone(),
            None => {
                return Commit::Unfinished(ExecError::Record(
                    "the record session lost its active record before cleanup".to_owned(),
                ));
            }
        };
        match super::super::undo::remove_record_if_matches(self.platform, &self.file, &expected) {
            Ok(()) => {
                self.state = RecordState::Committed;
                Commit::Clean
            }
            Err(error) => Commit::RecordLeft(error),
        }
    }
}

pub(super) fn progress_of(intent: &[u8]) -> (u64, [u8; 16]) {
    let mut cursor = [0u8; 8];
    cursor.copy_from_slice(&intent[..8]);
    let mut digest = [0u8; 16];
    digest.copy_from_slice(&intent[8..24]);
    (u64::from_le_bytes(cursor), digest)
}
