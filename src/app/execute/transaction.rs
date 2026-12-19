//! 事务：先取锁、再核对、登记原像之后才铸造写令牌，提交后才清理记录。
//!
//! 记录目录按目标身份派生，独占锁与记录文件同目录。首帧声明意图，第二帧登记
//! 本步将覆盖区间的原像；目标写完后写入提交帧并删除记录。每次状态变化都以完整
//! 记录替换文件。中断时记录留在原处，由恢复流程处理。

use std::path::{Path, PathBuf};

use diskedit_core::fingerprint::Fingerprint;
use diskedit_core::record::{
    self, Frame, FrameKind, Preimage, RecordBody, frame::PREIMAGE_DIGEST_BYTES, length_generation,
};
use diskedit_core::region::Region;

use super::digest::Hasher;
use super::token::SessionId;
use super::undo::{RecordedWrite, read_exact};
use super::{ExecError, Recorded, TargetDurable};
use crate::app::observe::records::{RECORD_FILE, hex16};
use crate::platform::{Platform, StateLock, TargetHandle};

mod relocate_session;

pub(crate) use relocate_session::Session as RelocateSession;

/// 提交结果。
///
/// 提交由两步组成：先写终态帧，再删除记录。两步各自会失败，失败后的盘面状态
/// 不同，因此结果不能折叠成一个布尔；走到提交时目标字节必然已经写过（本次或
/// 上一次运行），任何一步失败都要按"已写、待恢复"报告，不能报"未写"。
pub(crate) enum Commit {
    /// 终态帧已落盘且记录已清理。
    Clean,
    /// 终态帧已落盘，记录未清理：事务已提交，只剩清理。
    RecordLeft(ExecError),
    /// 终态帧未落盘：事务未收尾，盘上仍是不带终态帧的记录。
    Unfinished(ExecError),
}

impl Commit {
    /// 折叠成执行器的失败形：两种未收尾都按 `wrote` 报告，绝不报"未写"。
    pub(crate) fn into_exec(self, wrote: bool) -> Result<(), (ExecError, bool)> {
        match self {
            Self::Clean => Ok(()),
            Self::RecordLeft(error) | Self::Unfinished(error) => Err((error, wrote)),
        }
    }
}

/// 记录目录里的锁文件名。
pub const LOCK_FILE: &str = "record.lock";

/// 写入令牌的铸造权：持有者才能铸造 [`Recorded`]。
///
/// 构造函数只在 `transaction` 模块内可见（`relocate_session` 作为子模块也能用），
/// 元组字段私有，模块之外的代码——哪怕是 crate 内其他模块——都拿不到 `Mint`，
/// 因此无法伪造令牌。
///
/// [`Recorded`]: super::token::Recorded
pub struct Mint(());

impl Mint {
    const fn new() -> Self {
        Self(())
    }

    /// 把铸造权烙进令牌类型；令牌因此只可能出自持有 `Mint` 的模块。
    pub(crate) const fn brand(&self) -> std::marker::PhantomData<Self> {
        std::marker::PhantomData
    }

    /// 仅供测试模块构造；生产代码没有别的入口。
    #[cfg(test)]
    pub(crate) const fn for_test() -> Self {
        Self(())
    }
}

/// 一条不可逆意图及其完成状态；`completed` 对应记录里是否已出现完成帧。
struct IrreversibleIntent {
    intent: Vec<u8>,
    completed: bool,
}

/// 确认计划授予记录会话的摘要关系。
struct RecordPlanBinding {
    request: [u8; 32],
    accepted: Vec<[u8; 32]>,
    original: Option<[u8; 32]>,
    stage: Option<[u8; 32]>,
    resize_binding: Option<Vec<u8>>,
}

fn pending_digest_allowed(
    accepted: Option<&[[u8; 32]]>,
    pending: [u8; 32],
    plan_digest: [u8; 32],
) -> bool {
    match accepted {
        Some(accepted) => accepted.contains(&pending),
        // 仅底层会话单测没有确认计划上下文；生产路径总是 Some。
        None => pending == plan_digest,
    }
}

/// 核对跨阶段续跑的记录体、stage 摘要与原计划摘要。
///
/// prepare 只传 `None` 核对已存附件；`begin_irreversible` 传入当前完整 intent，
/// 再要求记录中的意图逐字节相同，覆盖在线工具等未进入摘要的现场文本。
fn verify_stage_resume_binding(
    record_original: Option<[u8; 32]>,
    stage_resume: Option<[u8; 32]>,
    plan_digest: [u8; 32],
    pending: [u8; 32],
    pending_intent: Option<&[u8]>,
    expected_intent: Option<&[u8]>,
) -> Result<(), ExecError> {
    let Some(stage_resume) = stage_resume else {
        return Ok(());
    };
    if record_original != Some(pending) {
        return Err(ExecError::Record(
            "the existing record body is not the original full plan authorized for this \
             remaining stage; run undo, replay, or release before retrying"
                .to_owned(),
        ));
    }
    let expected_stage = if stage_resume == plan_digest {
        stage_resume
    } else {
        return Err(ExecError::Record(
            "the existing record predates stage-bound resume; run undo, replay, or \
             release before retrying"
                .to_owned(),
        ));
    };
    let recorded_stage =
        crate::app::recovery::recorded_stage_digest(pending_intent).ok_or_else(|| {
            ExecError::Record(
                "the existing record has no stage request binding; run undo, replay, or \
                 release before retrying"
                    .to_owned(),
            )
        })?;
    let recorded_original = crate::app::recovery::recorded_stage_original(pending_intent);
    let intent_matches = match expected_intent {
        Some(expected) => pending_intent == Some(expected),
        None => true,
    };
    if recorded_stage != expected_stage || recorded_original != record_original || !intent_matches {
        return Err(ExecError::Record(
            "the existing record belongs to a different remaining step; run undo, replay, \
             or release before retrying"
                .to_owned(),
        ));
    }
    Ok(())
}

/// 一次写目标字节的事务现场。
pub struct RecordSession<'a> {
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
    /// 已有的未终结记录所绑定的摘要。
    pending: Option<[u8; 32]>,
    /// 确认计划允许接管的记录体摘要；`None` 只供底层会话单元测试使用。
    accepted_record_digests: Option<Vec<[u8; 32]>>,
    /// 本会话确认计划的当前请求摘要，防止调用方传入另一个摘要。
    request_digest: Option<[u8; 32]>,
    /// 判定层已核对的原完整计划摘要与跨阶段授权摘要；普通计划均为 `None`。
    record_original: Option<[u8; 32]>,
    stage_resume: Option<[u8; 32]>,
    /// 复用记录里最后一条意图帧的意图；没有意图帧时为 `None`。
    pending_intent: Option<Vec<u8>>,
    /// 复用记录里是否已经有表写原像。
    pending_has_preimage: bool,
    ///  prepare 时记录中已经存在的可重放表原像；没有时为 `None`。
    resumed_preimages: Option<Vec<Preimage>>,
    /// 接手记录与本会话累积的不可逆意图及其完成状态。
    pending_irreversible: Vec<IrreversibleIntent>,
    /// 本会话最近声明的不可逆步骤意图。
    current_intent: Option<Vec<u8>>,
    /// 当前记录体；首次登记时确定。
    body: Option<RecordBody>,
    /// 当前记录的完整帧序列。
    frames: Vec<Frame>,
    /// 最近一次写入或读到的记录字节；删除记录前据此回读比对。
    written: Option<Vec<u8>>,
    registered: bool,
    /// 记录由本会话新建；续跑读到的记录为假，不能被当成"本次尚未开始"的证据。
    fresh: bool,

    /// 随本计划首个记录一起持久化的跨阶段 `resize` 意图绑定帧。
    resize_binding: Option<Vec<u8>>,
}

impl<'a> RecordSession<'a> {
    /// 取目标记录目录的独占锁，并读出仍在进行中的记录（若有）。
    pub fn prepare(
        platform: &'a dyn Platform,
        identity: Fingerprint,
        total_bytes: u64,
    ) -> Result<Self, ExecError> {
        Self::prepare_with_plan(platform, identity, total_bytes, None, None, None)
    }

    /// 按已确认计划准备记录会话。
    ///
    /// `accepted_record_digests` 只包含当前请求摘要与经判定层授权的原完整摘要；
    /// 跨阶段关系还会在 `begin_irreversible` 中核对当前步骤摘要附件。传 `None`
    /// 仅保留给事务自身的底层单元测试，生产执行器必须传 `Some`。
    pub fn prepare_for_plan(
        platform: &'a dyn Platform,
        target: &Path,
        plan: &crate::app::decide::ConfirmedPlan,
        total_bytes: u64,
    ) -> Result<Self, ExecError> {
        Self::prepare_with_plan(
            platform,
            plan.identity(),
            total_bytes,
            Some(RecordPlanBinding {
                request: plan.request_digest(),
                accepted: plan.accepted_record_digests(),
                original: plan.record_original_digest(),
                stage: plan.stage_resume_digest(),
                resize_binding: plan.resize_binding().map(<[u8]>::to_vec),
            }),
            plan.record_binding(),
            Some(target),
        )
    }

    fn prepare_with_plan(
        platform: &'a dyn Platform,
        identity: Fingerprint,
        total_bytes: u64,
        plan_digests: Option<RecordPlanBinding>,
        record_binding: Option<&crate::app::decide::RecordBinding>,
        target: Option<&Path>,
    ) -> Result<Self, ExecError> {
        let target_lock = match target {
            Some(target) => Some(super::acquire_target_lock(platform, target)?),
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
        let file = directory.join(RECORD_FILE);

        let expected_generation = length_generation(total_bytes);
        let confirmed_plan = plan_digests.is_some();
        let (
            request_digest,
            accepted_record_digests,
            record_original,
            stage_resume,
            resize_binding,
        ) = match plan_digests {
            Some(binding) => (
                Some(binding.request),
                Some(binding.accepted),
                binding.original,
                binding.stage,
                binding.resize_binding,
            ),
            None => (None, None, None, None, None),
        };
        let mut pending = None;
        let mut pending_intent = None;
        let mut pending_has_preimage = false;
        let mut resumed_preimages = None;
        let mut pending_irreversible = Vec::new();
        let mut body = None;
        let mut frames = Vec::new();
        let mut written = None;
        let mut fresh = true;
        let existing =
            crate::app::observe::records::read_bytes(platform, &file).map_err(ExecError::from)?;
        if record_binding.is_some() && existing.is_none() {
            return Err(ExecError::RecordChanged(
                "not executed: the confirmed recovery record disappeared before the session \
                 could lock it"
                    .to_owned(),
            ));
        }
        if let Some(bytes) = existing {
            if bytes.is_empty() {
                return Err(ExecError::Record(
                    "the existing record file is empty — its layout and target cannot be read"
                        .to_owned(),
                ));
            }
            if let Some(binding) = record_binding
                && let Some(why) = binding.mismatch(identity, &bytes)
            {
                return Err(ExecError::RecordChanged(why));
            }
            let unexpected = confirmed_plan && record_binding.is_none();
            let reject = |why: String| -> ExecError {
                if unexpected {
                    ExecError::RecordConcurrent(format!(
                        "a recovery record appeared after this plan was confirmed: {why}"
                    ))
                } else {
                    ExecError::Record(why)
                }
            };
            let decoded = record::decode(&bytes)
                .map_err(|error| reject(format!("the existing record is unreadable: {error}")))?;
            written = Some(bytes);
            // 记录目录按身份派生，但记录内容仍要自证归属：末帧未终结只说明"没做完"，
            // 不说明它是本目标的记录。指向别的载体时拒绝，不能把它当作本目标的原像。
            if !decoded.body.target.matches(identity) {
                // 记录自证属于别的载体：不是本目标确认后出现的并发记录，按外来
                // 记录拒绝，不继承本目标已写风险。
                return Err(ExecError::Record(
                    "the existing record targets a different device and is not adopted".to_owned(),
                ));
            }
            // 长度代次同样绑定当前载体：目标在记录写下后变长/变短，旧偏移与原像不能
            // 续写到当前长度上。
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
            body = Some(decoded.body);
            pending = Some(decoded.body.plan_digest);
            // 阶段身份写在意图帧里；接管时以最后一条意图帧为准，同一条记录里
            // 先有不可逆阶段、后补表写意图时也能认对原像归属。
            pending_intent = decoded
                .frames
                .iter()
                .rev()
                .find(|frame| frame.kind == FrameKind::Intent)
                .map(|frame| frame.intent.clone());
            pending_has_preimage = decoded
                .frames
                .iter()
                .any(|frame| frame.kind == FrameKind::Preimage);
            let preimages: Vec<Preimage> = decoded
                .frames
                .iter()
                .filter(|frame| frame.is_restorable_preimage())
                .flat_map(|frame| frame.regions.iter().cloned())
                .collect();
            if pending_has_preimage {
                resumed_preimages = Some(preimages);
            }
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
            if let Some(plan_digest) = request_digest {
                if !pending_digest_allowed(
                    accepted_record_digests.as_deref(),
                    decoded.body.plan_digest,
                    plan_digest,
                ) {
                    return Err(reject(
                        "the existing record belongs to a different plan".to_owned(),
                    ));
                }
                verify_stage_resume_binding(
                    record_original,
                    stage_resume,
                    plan_digest,
                    decoded.body.plan_digest,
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
            frames = decoded.frames;
            fresh = false;
        }
        Ok(Self {
            platform,
            file,
            _target_lock: target_lock,
            _lock: lock,
            mint: Mint::new(),
            session: SessionId::next(),
            minted: Vec::new(),
            bound: identity,
            generation: expected_generation,
            pending,
            accepted_record_digests,
            request_digest,
            record_original,
            stage_resume,
            pending_intent,
            pending_has_preimage,
            resumed_preimages,
            pending_irreversible,
            current_intent: None,
            body,
            frames,
            written,
            registered: false,
            fresh,
            resize_binding,
        })
    }

    /// 已有一条针对当前计划的未终结记录：本次从中断处继续。
    pub fn resumed(&self) -> bool {
        self.pending.is_some()
    }

    /// 当前声明的不可逆步骤已有完成帧；按步骤意图判定，不把别的步骤的完成
    /// 态算到这一步上。
    pub fn irreversible_completed(&self) -> bool {
        self.current_intent.as_deref().is_some_and(|intent| {
            self.pending_irreversible
                .iter()
                .any(|entry| entry.intent == intent && entry.completed)
        })
    }

    /// 本会话接手了可用于核对当前表字节的非空原像。
    pub(crate) fn has_resumed_table_preimage(&self) -> bool {
        self.resumed_preimages
            .as_deref()
            .is_some_and(|preimages| !preimages.is_empty())
    }

    /// 接手记录里的表原像，供表前闸还原计划时刻的表区字节。
    pub(crate) fn resumed_preimages(&self) -> &[Preimage] {
        self.resumed_preimages.as_deref().unwrap_or(&[])
    }

    /// 校验调用方传入的是同一确认计划的当前请求摘要。
    fn check_request_digest(&self, plan_digest: [u8; 32]) -> Result<(), ExecError> {
        if let Some(expected) = self.request_digest
            && expected != plan_digest
        {
            return Err(ExecError::Record(
                "the executor supplied a digest that does not belong to the confirmed plan"
                    .to_owned(),
            ));
        }
        Ok(())
    }

    /// 登记原像与写后字节；已有同计划记录时复用它。
    ///
    /// `intent` 写进意图帧，标明这条记录来自建表还是表编辑。同一条记录可能先被
    /// 本计划的不可逆阶段建立；那种情况下补写本步原像，而不是当作已登记跳过。
    pub fn register_tagged(
        &mut self,
        plan_digest: [u8; 32],
        intent: &[u8],
        segments: &[(Region, Vec<u8>, Vec<u8>)],
    ) -> Result<(), ExecError> {
        self.check_request_digest(plan_digest)?;
        if let Some(pending) = self.pending {
            // 原完整摘要的跨阶段授权只适用于不可逆内容步骤；表原像登记必须
            // 仍与当前计划摘要严格相等，不能借阶段关系给表记录追加原像。
            if pending != plan_digest {
                return Err(ExecError::Record(
                    "the existing record belongs to a different table plan".to_owned(),
                ));
            }
            if self.pending_has_preimage {
                if self.pending_intent.as_deref() != Some(intent) {
                    return Err(ExecError::Record(
                        "the existing record holds a preimage for a different step; run undo, \
                         replay, or release to clear it before retrying"
                            .to_owned(),
                    ));
                }
                self.registered = true;
                return Ok(());
            }
            // 本步的阶段身份先落进记录：接管"有记录但还没有原像"的情形时写入一条
            // 非不可逆意图帧，下一次 prepare 按最后一条意图帧认出本步原像的归属。
            self.record_frame(FrameKind::Intent, false, false, intent.to_vec())?;
            self.record_preimage(segments)?;
            self.pending_intent = Some(intent.to_vec());
            self.pending_has_preimage = true;
            self.registered = true;
            return Ok(());
        }
        let body = RecordBody {
            target: self.identity(),
            length_generation: self.generation,
            plan_digest,
        };
        let mut frames = Vec::new();
        if let Some(binding) = &self.resize_binding {
            frames.push(Frame {
                seq: 0,
                kind: FrameKind::Intent,
                completed: false,
                irreversible: false,
                intent: binding.clone(),
                regions: Vec::new(),
            });
        }
        let intent_seq = frames.len() as u32;
        frames.push(Frame {
            seq: intent_seq,
            kind: FrameKind::Intent,
            completed: false,
            irreversible: false,
            intent: intent.to_vec(),
            regions: Vec::new(),
        });
        frames.push(Frame {
            seq: intent_seq + 1,
            kind: FrameKind::Preimage,
            completed: true,
            irreversible: false,
            intent: Vec::new(),
            regions: segments
                .iter()
                .map(|(region, before, after)| preimage(*region, before, after))
                .collect(),
        });
        self.write_new(body, frames)?;
        // 记录此刻已经落盘：后续步骤再登记原像时，当前字节已是本事务写过的样子，
        // 必须复用这条记录，不能拿它覆盖掉更早的原像。
        self.pending = Some(plan_digest);
        self.pending_intent = Some(intent.to_vec());
        self.pending_has_preimage = true;
        self.registered = true;
        Ok(())
    }

    /// 续跑表写前，按记录中的原像与写后字节核对即将重放的区间。
    ///
    /// 只检查 prepare 时已经带有表原像的续跑记录。当前字节必须是完整原像、完整
    /// 写后字节，或撤销路径同一判据接受的单一切点撕裂形态；其他变化说明两次尝试
    /// 之间有本事务之外的写入，不能拿记录后像覆盖它。检查只读目标，失败时原样
    /// 保留记录。
    pub fn verify_resumed_table(
        &self,
        handle: &dyn TargetHandle,
        segments: &[(Region, Vec<u8>, Vec<u8>)],
    ) -> Result<(), ExecError> {
        let Some(recorded) = self.resumed_preimages.as_ref() else {
            return Ok(());
        };
        verify_table_preimages(handle, recorded, segments)
    }

    /// 把本步原像接入完整帧序列并写入记录。
    fn record_preimage(
        &mut self,
        segments: &[(Region, Vec<u8>, Vec<u8>)],
    ) -> Result<(), ExecError> {
        let frame = Frame {
            seq: u32::try_from(self.frames.len())
                .map_err(|_| ExecError::Record("the record has too many frames".to_owned()))?,
            kind: FrameKind::Preimage,
            completed: true,
            irreversible: false,
            intent: Vec::new(),
            regions: segments
                .iter()
                .map(|(region, before, after)| preimage(*region, before, after))
                .collect(),
        };
        self.push_and_write(frame)
    }

    /// 声明一步不可回滚的改写意图；已有同计划的未终结记录时复用它。
    ///
    /// 这类步骤（例如调用外部建卷程序）没有原像可回滚；意图帧落盘并同步目录
    /// 之后才允许动目标字节。中断时记录留在原处，由恢复流程报告待恢复。
    pub fn begin_irreversible(
        &mut self,
        plan_digest: [u8; 32],
        intent: &[u8],
    ) -> Result<(), ExecError> {
        self.check_request_digest(plan_digest)?;
        if let Some(pending) = self.pending {
            if !pending_digest_allowed(
                self.accepted_record_digests.as_deref(),
                pending,
                plan_digest,
            ) {
                return Err(ExecError::Record(
                    "the existing record belongs to a different plan".to_owned(),
                ));
            }
            // 跨阶段续跑：记录体仍是原完整计划摘要时，不能仅凭原摘要和粗粒度
            // 标签接管。当前意图必须与记录中最近的不可逆意图逐字节相同；该字节
            // 串包含当前步骤的请求摘要附件，因此分区、起点、尺寸、FS/LVM 类型
            // 与在线目标都由同一摘要绑定。旧记录没有附件时，判定层已拒绝，这里
            // 再做一次执行层兜底。
            verify_stage_resume_binding(
                self.record_original,
                self.stage_resume,
                plan_digest,
                pending,
                self.pending_intent.as_deref(),
                self.stage_resume.map(|_| intent),
            )?;
            // 带原像的待续记录不可接管：接管后一次提交会删掉唯一原像。同一进程内
            // 各阶段的 prepare/commit 各自独立，正常扩容/收缩路径不会在登记原像之后
            // 走到这里，因此这里只拦跨运行接管。
            if self.pending_has_preimage {
                return Err(ExecError::Record(
                    "an unfinished table write holds the preimage for this plan; run undo or replay before retrying"
                        .to_owned(),
                ));
            }
            if self
                .pending_irreversible
                .iter()
                .any(|existing| existing.intent.as_slice() == intent)
            {
                self.current_intent = Some(intent.to_vec());
                self.registered = true;
                return Ok(());
            }
            if self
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
            self.record_frame(FrameKind::Intent, false, true, intent.to_vec())?;
            self.pending_irreversible.push(IrreversibleIntent {
                intent: intent.to_vec(),
                completed: false,
            });
            self.current_intent = Some(intent.to_vec());
            self.registered = true;
            return Ok(());
        }
        let body = RecordBody {
            target: self.identity(),
            length_generation: self.generation,
            plan_digest,
        };
        let mut frames = Vec::new();
        if let Some(binding) = &self.resize_binding {
            frames.push(Frame {
                seq: 0,
                kind: FrameKind::Intent,
                completed: false,
                irreversible: false,
                intent: binding.clone(),
                regions: Vec::new(),
            });
        }
        let intent_seq = frames.len() as u32;
        frames.push(Frame {
            seq: intent_seq,
            kind: FrameKind::Intent,
            completed: false,
            irreversible: true,
            intent: intent.to_vec(),
            regions: Vec::new(),
        });
        self.write_new(body, frames)?;
        self.pending = Some(plan_digest);
        self.pending_intent = Some(intent.to_vec());
        self.pending_irreversible = vec![IrreversibleIntent {
            intent: intent.to_vec(),
            completed: false,
        }];
        self.current_intent = Some(intent.to_vec());
        self.registered = true;
        Ok(())
    }

    /// 外部不可逆动作成功后写入完成帧。
    ///
    /// `begin_irreversible` 落下的意图帧是 `completed:false`：中断时恢复器无法
    /// 判断外部动作是否已发生。驱动在外部动作成功后调用本方法把完成标记落盘，
    /// 恢复器据此把"已完成的不可逆步骤"与"未完成的不可逆步骤"分开。
    ///
    /// 完成帧只能出现一次：重复调用是无操作，续跑读到的记录若已带完成帧也同样
    /// 跳过，避免同一条记录里出现多个完成帧。
    pub(crate) fn complete_irreversible(
        &mut self,
        _durable: &TargetDurable,
    ) -> Result<(), ExecError> {
        if !self.registered {
            return Err(ExecError::Record(
                "no irreversible step was declared".to_owned(),
            ));
        }
        let Some(intent) = self.current_intent.clone() else {
            return Err(ExecError::Record(
                "no irreversible step was declared".to_owned(),
            ));
        };
        if self
            .pending_irreversible
            .iter()
            .any(|entry| entry.intent == intent && entry.completed)
        {
            return Ok(());
        }
        if !self
            .pending_irreversible
            .iter()
            .any(|entry| entry.intent == intent)
        {
            return Err(ExecError::Record(
                "no irreversible step was declared".to_owned(),
            ));
        }
        self.record_frame(FrameKind::Progress, true, true, Vec::new())?;
        for entry in &mut self.pending_irreversible {
            if entry.intent == intent {
                entry.completed = true;
            }
        }
        Ok(())
    }

    /// 外部动作尚未开始时撤回本会话刚写下的意图帧。
    ///
    /// 只有本会话新建的记录才能撤回；续跑读到的记录可能来自上一次已经动过目标的
    /// 执行，必须原样留给恢复流程。撤回后记录位置回到"没有记录"，因为可以证明
    /// 这次外部动作从未启动、目标字节没有改变。
    pub fn discard_unstarted(&mut self) -> Result<(), ExecError> {
        if !self.fresh || !self.registered {
            return Ok(());
        }
        let expected = self.written.as_deref().ok_or_else(|| {
            ExecError::Record("no record bytes were written for this session".to_owned())
        })?;
        super::undo::remove_record_if_matches(self.platform, &self.file, expected)?;
        self.written = None;
        self.registered = false;
        self.pending = None;
        self.pending_intent = None;
        self.pending_has_preimage = false;
        self.resumed_preimages = None;
        self.pending_irreversible.clear();
        self.current_intent = None;
        Ok(())
    }

    /// 把一帧接入完整序列，编码全部字节并替换记录文件。
    fn record_frame(
        &mut self,
        kind: FrameKind,
        completed: bool,
        irreversible: bool,
        intent: Vec<u8>,
    ) -> Result<(), ExecError> {
        let frame = Frame {
            seq: u32::try_from(self.frames.len())
                .map_err(|_| ExecError::Record("record has too many frames".to_owned()))?,
            kind,
            completed,
            irreversible,
            intent,
            regions: Vec::new(),
        };
        self.push_and_write(frame)
    }

    fn write_new(&mut self, body: RecordBody, frames: Vec<Frame>) -> Result<(), ExecError> {
        self.persist(&body, &frames)?;
        self.body = Some(body);
        self.frames = frames;
        Ok(())
    }

    fn push_and_write(&mut self, frame: Frame) -> Result<(), ExecError> {
        let body = self
            .body
            .ok_or_else(|| ExecError::Record("the record body is missing".to_owned()))?;
        let mut frames = self.frames.clone();
        record::push_frame(&mut frames, frame)
            .map_err(|error| ExecError::Record(error.to_string()))?;
        self.persist(&body, &frames)?;
        self.frames = frames;
        Ok(())
    }

    fn persist(&mut self, body: &RecordBody, frames: &[Frame]) -> Result<(), ExecError> {
        let encoded =
            record::encode(body, frames).map_err(|error| ExecError::Record(error.to_string()))?;
        self.platform
            .write_record(&self.file, &encoded)
            .map_err(ExecError::from)?;
        self.written = Some(encoded);
        Ok(())
    }

    /// 本步原像已落盘，可以写目标字节。
    ///
    /// 令牌按值交出并绑定 `(会话, 步骤号, 区间摘要)`；同一步骤再次索取会失败，
    /// 因此没有第二枚令牌可用于重放。
    pub fn token(&mut self, step: u64, regions: &[Region]) -> Result<Recorded, ExecError> {
        if self.minted.contains(&step) {
            return Err(ExecError::Record(format!(
                "step {step} already spent its write token"
            )));
        }
        self.minted.push(step);
        Ok(Recorded::mint(&self.mint, self.session, step, regions))
    }

    /// 本会话绑定的目标身份；写通道据此与闸凭据对账。
    pub(crate) fn bound_identity(&self) -> Fingerprint {
        self.bound
    }

    /// 本会话的标识。
    pub const fn id(&self) -> SessionId {
        self.session
    }

    /// 表阶段提交后把记录交给尚未完成的内容阶段。
    ///
    /// 记录体保留完整计划摘要，原像被内容阶段意图取代：表写入已经完成，后续内容
    /// 阶段（FS/PV/在线）在同一记录上接手，直到内容完成并核验后才由它提交删除。
    /// 表原像不再可回滚，避免后续不可逆动作之后误把表也回滚。
    pub(crate) fn commit_stage_handoff(&mut self, content_intent: &[u8]) -> Result<(), ExecError> {
        if !self.registered {
            return Err(ExecError::Record(
                "no table stage was registered before handing off the record".to_owned(),
            ));
        }
        let body = self
            .body
            .ok_or_else(|| ExecError::Record("the record body is missing".to_owned()))?;
        let mut frames = Vec::new();
        if let Some(binding) = &self.resize_binding {
            frames.push(Frame {
                seq: 0,
                kind: FrameKind::Intent,
                completed: false,
                irreversible: false,
                intent: binding.clone(),
                regions: Vec::new(),
            });
        }
        let intent_seq = frames.len() as u32;
        frames.push(Frame {
            seq: intent_seq,
            kind: FrameKind::Intent,
            completed: false,
            irreversible: true,
            intent: content_intent.to_vec(),
            regions: Vec::new(),
        });
        self.persist(&body, &frames)?;
        self.frames = frames;
        self.pending = Some(body.plan_digest);
        self.pending_intent = Some(content_intent.to_vec());
        self.pending_has_preimage = false;
        self.resumed_preimages = None;
        self.pending_irreversible = vec![IrreversibleIntent {
            intent: content_intent.to_vec(),
            completed: false,
        }];
        self.current_intent = None;
        Ok(())
    }

    /// 写入提交帧、落盘并删除记录。
    ///
    /// 终态帧随完整记录同步；删除记录前崩溃时，盘上仍是一条带终态帧的完整记录，
    /// 恢复器据此报已提交并只需清理。终态帧与清理各自失败，返回三态而不是布尔：
    /// 调用方据此区分"未收尾"与"已提交但记录未清理"。
    pub(crate) fn commit(&mut self, _durable: &TargetDurable) -> Commit {
        if !self.registered {
            return Commit::Unfinished(ExecError::Record("no preimage was registered".to_owned()));
        }
        if let Err(error) = self.record_frame(FrameKind::Committed, true, false, Vec::new()) {
            return Commit::Unfinished(error);
        }
        let Some(expected) = self.written.as_deref() else {
            return Commit::RecordLeft(ExecError::Record(
                "no record bytes were written for this session".to_owned(),
            ));
        };
        match super::undo::remove_record_if_matches(self.platform, &self.file, expected) {
            Ok(()) => {
                self.written = None;
                Commit::Clean
            }
            Err(error) => Commit::RecordLeft(error),
        }
    }

    fn identity(&self) -> Fingerprint {
        self.bound
    }
}

/// 核对记录原像与本次表段，并读当前目标确认其仍属于本事务的写前/写后/正向前沿。
pub(super) fn verify_table_preimages(
    handle: &dyn TargetHandle,
    recorded: &[Preimage],
    segments: &[(Region, Vec<u8>, Vec<u8>)],
) -> Result<(), ExecError> {
    if recorded.is_empty() {
        return Err(ExecError::Record(
            "the existing record holds no replayable table preimage; run undo, replay, or \
             release after inspection"
                .to_owned(),
        ));
    }
    for (region, _before, after) in segments {
        let mut matching = recorded
            .iter()
            .filter(|item| item.offset == region.start() && item.len == region.len());
        let preimage = matching.next().ok_or_else(|| {
            ExecError::Record(
                "the existing record has no preimage for a table segment of this plan; run \
                     undo, replay, or release after inspection"
                    .to_owned(),
            )
        })?;
        if matching.next().is_some() {
            return Err(ExecError::Record(
                "the existing record holds more than one preimage for the same table segment; \
                 run undo, replay, or release after inspection"
                    .to_owned(),
            ));
        }
        preimage.verify().map_err(|error| {
            ExecError::Record(format!(
                "the recorded table preimage is not replayable: {error}"
            ))
        })?;
        if preimage.data.is_empty()
            || preimage.after.len() != preimage.data.len()
            || preimage.after != *after
        {
            return Err(ExecError::Record(
                "the recorded before/after bytes do not match the table segment to replay; run \
                 undo, replay, or release after inspection"
                    .to_owned(),
            ));
        }
        let len = usize::try_from(preimage.len).map_err(|_| {
            ExecError::Record("the recorded table region does not fit this host".to_owned())
        })?;
        let now = read_exact(handle, preimage.offset, len)?;
        if !matches!(
            RecordedWrite::of(&now, &preimage.after, &preimage.data),
            Some(RecordedWrite::After | RecordedWrite::Original)
                | Some(RecordedWrite::Torn { forward: true, .. })
        ) {
            return Err(ExecError::Record(format!(
                "table region [{}..{}) was changed outside this transaction; run \
                 undo/replay/release after inspection",
                region.start(),
                region.end()
            )));
        }
    }
    Ok(())
}

fn preimage(region: Region, before: &[u8], after: &[u8]) -> Preimage {
    let mut hasher = Hasher::new();
    hasher.update(before);
    let full = hasher.finish();
    let mut digest = [0u8; PREIMAGE_DIGEST_BYTES];
    digest.copy_from_slice(&full[..PREIMAGE_DIGEST_BYTES]);
    Preimage {
        offset: region.start(),
        len: region.len(),
        digest,
        data: before.to_vec(),
        after: after.to_vec(),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::Ordering;

    use diskedit_core::record::{Disposition, RecoveryExpectation, recover};

    use super::*;
    use crate::platform::TargetIo;
    use crate::platform::testing::{FakePlatform, IDENTITY};

    /// 测试里记录会话看到的目标总字节数。
    const TOTAL_BYTES: u64 = 1 << 20;

    /// 搬移会话写入意图帧的几何规格；目标大小与 `TOTAL_BYTES` 一致。
    fn relocation_spec() -> Vec<u8> {
        diskedit_core::record::RelocationSpec {
            resumable: true,
            source_lba: 0,
            sectors: 1024,
            dest_lba: 1024,
            chunk: 64 * 512,
            sector_size: 512,
            disk_len: TOTAL_BYTES,
        }
        .encode()
    }

    /// 记录目录里的记录文件位置，与 [`RecordSession::prepare`] 拼出的路径一致。
    fn record_path() -> PathBuf {
        PathBuf::from("/state")
            .join("images")
            .join(hex16(IDENTITY))
            .join(RECORD_FILE)
    }

    /// 记录存储替身；其余角色由共享 fake 提供。
    type Memory = FakePlatform;

    /// 事务测试只关心记录位置上的字节与写入计数。
    trait MemoryExt {
        fn bytes(&self) -> Vec<u8>;
        fn has_record(&self) -> bool;
        fn state_bytes(&self) -> usize;
    }

    impl MemoryExt for Memory {
        fn bytes(&self) -> Vec<u8> {
            self.files
                .lock()
                .unwrap()
                .get(&record_path())
                .cloned()
                .expect("记录必须留在记录位置")
        }

        fn has_record(&self) -> bool {
            self.files.lock().unwrap().contains_key(&record_path())
        }

        fn state_bytes(&self) -> usize {
            self.state_bytes.load(Ordering::SeqCst)
        }
    }

    fn segments(
        region: Region,
        before: Vec<u8>,
        after: Vec<u8>,
    ) -> Vec<(Region, Vec<u8>, Vec<u8>)> {
        vec![(region, before, after)]
    }

    #[test]
    fn a_second_registration_keeps_the_earlier_preimage() {
        // 同一计划的第二个写步骤再次登记原像时，当前字节已经是第一次写后的样子。
        // 记录里的原像必须仍是第一次写之前的字节，否则回滚只能退到第一次写之后。
        let memory = Memory::default();
        let plan = [0x11u8; 32];
        let region = Region::sized(0, 512).expect("区间");
        let original = vec![0xAAu8; 512];
        let written = vec![0xBBu8; 512];
        let mut session =
            RecordSession::prepare(&memory, IDENTITY, TOTAL_BYTES).expect("准备应成立");
        session
            .register_tagged(
                plan,
                record::WRITE_TABLE_INTENT,
                &segments(region, original.clone(), written.clone()),
            )
            .expect("首次登记应成立");
        let first = memory.bytes();

        session
            .register_tagged(
                plan,
                record::WRITE_TABLE_INTENT,
                &segments(region, written, vec![0xCCu8; 512]),
            )
            .expect("同计划续跑登记应成立");
        assert_eq!(
            memory.bytes(),
            first,
            "同计划的第二次登记不得改写已经落盘的原像"
        );

        let decoded = record::decode(&first).expect("记录应可解码");
        let stored = decoded
            .frames
            .iter()
            .flat_map(|frame| &frame.regions)
            .find(|preimage| preimage.offset == 0)
            .expect("记录里应有覆盖该区间的原像");
        assert_eq!(stored.data, original, "记录里必须是第一次写之前的字节");
    }

    #[test]
    fn a_registration_for_another_plan_is_refused() {
        let memory = Memory::default();
        let region = Region::sized(0, 512).expect("区间");
        let mut session =
            RecordSession::prepare(&memory, IDENTITY, TOTAL_BYTES).expect("准备应成立");
        session
            .register_tagged(
                [0x11u8; 32],
                record::WRITE_TABLE_INTENT,
                &segments(region, vec![0xAA; 512], vec![0xBB; 512]),
            )
            .expect("首次登记应成立");
        let error = session
            .register_tagged(
                [0x22u8; 32],
                record::WRITE_TABLE_INTENT,
                &segments(region, vec![0xBB; 512], vec![0xCC; 512]),
            )
            .expect_err("另一份计划不得接管这条记录");
        assert!(
            error.to_string().contains("different table plan"),
            "实际错误：{error}"
        );
    }

    #[test]
    fn an_irreversible_step_is_marked_before_it_runs_and_resumes_by_the_marker() {
        let memory = Memory::default();
        let plan = [0x33u8; 32];
        let mut first = RecordSession::prepare(&memory, IDENTITY, TOTAL_BYTES).expect("准备应成立");
        assert!(!first.resumed(), "还没有记录时不是续跑");
        first
            .begin_irreversible(plan, b"make-filesystem")
            .expect("不可逆意图应落盘");

        // 外部动作还没成功就中断：盘上只有一条未完成的不可逆意图。
        let bytes = memory.bytes();
        let decoded = record::decode(&bytes).expect("记录应可解码");
        assert_eq!(decoded.frames.len(), 1, "进入不可逆前只落一条意图");
        assert!(decoded.frames[0].irreversible, "意图必须标为不可逆");
        assert!(!decoded.frames[0].completed, "外部动作尚未成功");
        assert_eq!(
            recover(&bytes, RecoveryExpectation::new(IDENTITY, TOTAL_BYTES)),
            Disposition::Restore {
                frames: decoded.frames.clone(),
            },
            "未完成的不可逆记录不是已提交"
        );
        drop(first);

        // 续跑：同一计划被接受，外部动作成功后补上完成标记。
        let mut second =
            RecordSession::prepare(&memory, IDENTITY, TOTAL_BYTES).expect("准备应成立");
        assert!(second.resumed(), "续跑必须从记录认出未完成的不可逆阶段");
        second
            .begin_irreversible(plan, b"make-filesystem")
            .expect("同计划续跑应被接受");
        second
            .complete_irreversible(&TargetDurable::for_test())
            .expect("完成标记应落盘");

        let decoded = record::decode(&memory.bytes()).expect("记录应可解码");
        assert_eq!(decoded.frames.len(), 2, "完成标记是额外一帧");
        assert!(
            decoded.frames[1].completed && decoded.frames[1].irreversible,
            "外部成功后必须留下已完成的不可逆标记：{:?}",
            decoded.frames
        );
    }

    #[test]
    fn completing_an_irreversible_step_twice_records_exactly_one_frame() {
        let memory = Memory::default();
        let plan = [0x34u8; 32];
        let mut session =
            RecordSession::prepare(&memory, IDENTITY, TOTAL_BYTES).expect("准备应成立");
        session
            .begin_irreversible(plan, b"filesystem")
            .expect("不可逆意图应落盘");
        session
            .complete_irreversible(&TargetDurable::for_test())
            .expect("完成标记应落盘");
        let after_first = memory.bytes();

        session
            .complete_irreversible(&TargetDurable::for_test())
            .expect("重复调用必须幂等，不得追加第二个完成帧");
        assert_eq!(memory.bytes(), after_first, "重复调用不得改写记录字节");
        let decoded = record::decode(&memory.bytes()).expect("记录应可解码");
        assert_eq!(
            decoded.frames.len(),
            2,
            "记录里只能有一条意图帧和一条完成帧：{:?}",
            decoded.frames
        );
        assert!(
            decoded.frames[1].completed && decoded.frames[1].irreversible,
            "唯一完成帧必须标记为已完成且不可逆"
        );
    }

    #[test]
    fn resuming_after_a_completion_does_not_append_a_second_one() {
        let memory = Memory::default();
        let plan = [0x35u8; 32];
        let mut first = RecordSession::prepare(&memory, IDENTITY, TOTAL_BYTES).expect("准备应成立");
        first
            .begin_irreversible(plan, b"filesystem")
            .expect("不可逆意图应落盘");
        first
            .complete_irreversible(&TargetDurable::for_test())
            .expect("完成标记应落盘");
        drop(first);

        let mut second =
            RecordSession::prepare(&memory, IDENTITY, TOTAL_BYTES).expect("准备应成立");
        assert!(second.resumed(), "完成帧仍在记录里，应判为续跑");
        second
            .begin_irreversible(plan, b"filesystem")
            .expect("同计划续跑应被接受");
        second
            .complete_irreversible(&TargetDurable::for_test())
            .expect("记录已带完成帧时不得再追加");
        let decoded = record::decode(&memory.bytes()).expect("记录应可解码");
        assert_eq!(decoded.frames.len(), 2, "续跑不得追加第二个完成帧");
    }

    #[test]
    fn an_unstarted_intent_from_this_session_is_withdrawn() {
        // 外部工具还没启动就放弃：撤回本会话刚写下的意图帧，盘面回到"没有记录"，
        // 因为可以证明外部动作从未启动、目标字节没有改变。
        let memory = Memory::default();
        let plan = [0x36u8; 32];
        let mut session =
            RecordSession::prepare(&memory, IDENTITY, TOTAL_BYTES).expect("准备应成立");
        assert!(!session.resumed());
        session
            .begin_irreversible(plan, b"filesystem")
            .expect("不可逆意图应落盘");
        assert!(!memory.bytes().is_empty(), "意图帧应已落盘");

        session.discard_unstarted().expect("本会话的意图帧应能撤回");
        assert!(!memory.has_record(), "撤回后记录位置应回到'没有记录'");
    }

    #[test]
    fn a_resumed_intent_is_left_for_recovery_not_withdrawn() {
        // 续跑会话读到的记录来自上一次可能已经动过目标的执行：撤回它等于把"别人
        // 是否已写"的证据丢掉。discard_unstarted 必须原样留记录，交给恢复流程。
        let memory = Memory::default();
        let plan = [0x37u8; 32];
        let mut first = RecordSession::prepare(&memory, IDENTITY, TOTAL_BYTES).expect("准备应成立");
        first
            .begin_irreversible(plan, b"filesystem")
            .expect("不可逆意图应落盘");
        drop(first);

        let mut second =
            RecordSession::prepare(&memory, IDENTITY, TOTAL_BYTES).expect("准备应成立");
        assert!(second.resumed(), "未终结的意图帧应判为续跑");
        second
            .begin_irreversible(plan, b"filesystem")
            .expect("同计划续跑应被接受");

        second
            .discard_unstarted()
            .expect("续跑会话放弃时不报错，只是不撤记录");
        assert!(
            !memory.bytes().is_empty(),
            "续跑会话不得撤回上一次执行留下的记录"
        );
        let decoded = record::decode(&memory.bytes()).expect("记录应保持可解码");
        assert_eq!(decoded.frames.len(), 1, "记录内容不得被改写");
    }

    #[test]
    fn checkpoints_are_fully_covered_by_the_record_header() {
        let memory = Memory::default();
        let (mut session, _) =
            RelocateSession::prepare(&memory, IDENTITY, [0x66u8; 32], &relocation_spec())
                .expect("准备应成立");
        let decode_complete = |bytes: &[u8]| {
            let header = record::RecordHeader::parse(bytes).expect("记录头应可解析");
            assert_eq!(
                header.payload_len as usize,
                bytes.len() - record::HEADER_LEN,
                "头声明的载荷长度必须覆盖写入的全部帧"
            );
            record::decode(bytes).expect("完整记录应可严格解码")
        };
        let checkpoints = 64u64;
        for cursor in 0..checkpoints {
            let before = memory.state_bytes();
            session
                .checkpoint(&TargetDurable::for_test(), cursor, [0xCD; 16])
                .expect("进度帧应落盘");
            let bytes = memory.bytes();
            assert_eq!(
                memory.state_bytes() - before,
                bytes.len(),
                "每次检查点都必须写入一份完整记录"
            );
            let decoded = decode_complete(&bytes);
            assert!(
                decoded.frames.len() <= 33,
                "接入新进度后，帧数不得超过 32 帧压实阈值加新帧：{}",
                decoded.frames.len()
            );
            let progress = decoded
                .frames
                .iter()
                .rev()
                .find(|frame| frame.kind == FrameKind::Progress)
                .expect("最新进度帧应在压实后保留");
            let recorded_cursor = u64::from_le_bytes(
                progress.intent[..8]
                    .try_into()
                    .expect("进度帧必须携带块游标"),
            );
            assert_eq!(recorded_cursor, cursor, "必须保留最新块游标");
        }

        let decoded = decode_complete(&memory.bytes());
        assert!(
            decoded.frames.len() <= 3,
            "64 次检查点后记录应已压实到有界的少量帧：{}",
            decoded.frames.len()
        );

        // 留下已提交的现场，以便同时核对终态帧及其之前的最新进度。
        memory.fail_next_remove.store(true, Ordering::SeqCst);
        let before_commit = memory.state_bytes();
        assert!(matches!(
            session.commit(&TargetDurable::for_test()),
            Commit::RecordLeft(_)
        ));
        let bytes = memory.bytes();
        assert_eq!(
            memory.state_bytes() - before_commit,
            bytes.len(),
            "提交也必须写入一份完整记录"
        );
        let decoded = decode_complete(&bytes);
        assert!(
            decoded.frames.len() <= 4,
            "提交帧不得使压实后的记录失去有界性"
        );
        assert_eq!(
            decoded.frames.last().map(|frame| frame.kind),
            Some(FrameKind::Committed),
            "Committed 必须位于记录末尾"
        );
        let progress = decoded
            .frames
            .iter()
            .rev()
            .find(|frame| frame.kind == FrameKind::Progress)
            .expect("提交前的最新进度必须保留");
        let recorded_cursor = u64::from_le_bytes(
            progress.intent[..8]
                .try_into()
                .expect("进度帧必须携带块游标"),
        );
        assert_eq!(recorded_cursor, checkpoints - 1);
    }

    #[test]
    fn a_commit_whose_terminal_frame_is_lost_is_unfinished_not_clean() {
        let memory = Memory::default();
        let (mut session, _) =
            RelocateSession::prepare(&memory, IDENTITY, [0x44u8; 32], &relocation_spec())
                .expect("准备应成立");
        memory.fail_next_write.store(true, Ordering::SeqCst);
        assert!(
            matches!(
                session.commit(&TargetDurable::for_test()),
                Commit::Unfinished(_)
            ),
            "终态帧没落盘时不能报成已提交"
        );
        let decoded = record::decode(&memory.bytes()).expect("记录应可解码");
        assert!(
            decoded
                .frames
                .last()
                .is_some_and(|frame| frame.kind != FrameKind::Committed),
            "盘上不应出现终态帧"
        );
    }

    #[test]
    fn a_commit_that_cannot_clear_the_record_is_record_left() {
        let memory = Memory::default();
        let (mut session, _) =
            RelocateSession::prepare(&memory, IDENTITY, [0x44u8; 32], &relocation_spec())
                .expect("准备应成立");
        memory.fail_next_remove.store(true, Ordering::SeqCst);
        assert!(
            matches!(
                session.commit(&TargetDurable::for_test()),
                Commit::RecordLeft(_)
            ),
            "终态帧已落盘、记录未清理是第三种结果"
        );
        let total = diskedit_core::record::RelocationSpec::decode(&relocation_spec())
            .expect("规格可解码")
            .disk_len;
        assert!(
            matches!(
                recover(&memory.bytes(), RecoveryExpectation::new(IDENTITY, total)),
                Disposition::Discard { .. }
            ),
            "记录未清理时盘上必须已经是完整的已提交记录"
        );
    }

    #[test]
    fn a_commit_that_clears_the_record_is_clean() {
        let memory = Memory::default();
        let (mut session, _) =
            RelocateSession::prepare(&memory, IDENTITY, [0x44u8; 32], &relocation_spec())
                .expect("准备应成立");
        assert!(matches!(
            session.commit(&TargetDurable::for_test()),
            Commit::Clean
        ));
        assert!(!memory.has_record(), "提交成功后记录应被清理");
    }

    #[test]
    fn a_checkpointed_cursor_survives_a_new_session() {
        let memory = Memory::default();
        let plan = [0x55u8; 32];
        let spec = &relocation_spec();
        let (mut first, resume) =
            RelocateSession::prepare(&memory, IDENTITY, plan, spec).expect("准备应成立");
        assert_eq!(resume, None, "没有进度时从头开始");
        first
            .checkpoint(&TargetDurable::for_test(), 3, [0xAB; 16])
            .expect("进度帧应落盘");

        // 会话随进程消失，只剩下记录字节。
        drop(first);
        let (_second, resume) =
            RelocateSession::prepare(&memory, IDENTITY, plan, spec).expect("准备应成立");
        assert_eq!(
            resume,
            Some((3, [0xAB; 16])),
            "块游标与已写前缀摘要必须随记录落盘，而不是只留在会话里"
        );
    }

    #[test]
    fn mint_grants_recorded_tokens() {
        let mint = Mint::new();
        let region = Region::sized(0, 512).expect("区间");
        let token = Recorded::mint(&mint, SessionId::next(), 7, &[region]);
        assert_eq!(token.step(), 7);
        assert_eq!(
            token.region_digest(),
            super::super::token::RegionDigest::of(&[region]).finish()
        );
    }

    #[test]
    fn preimage_digest_covers_the_bytes() {
        let region = Region::sized(512, 4).expect("区间");
        let left = preimage(region, &[1, 2, 3, 4], &[9, 9, 9, 9]);
        let right = preimage(region, &[1, 2, 3, 5], &[9, 9, 9, 9]);
        assert_ne!(left.digest, right.digest);
        assert_eq!(left.offset, 512);
        assert_eq!(left.len, 4);
        assert_eq!(left.after, vec![9, 9, 9, 9]);
    }

    #[test]
    fn a_record_session_commit_reports_record_left_when_cleanup_fails() {
        let memory = Memory::default();
        let region = Region::sized(0, 512).expect("区间");
        let mut session =
            RecordSession::prepare(&memory, IDENTITY, TOTAL_BYTES).expect("准备应成立");
        session
            .register_tagged(
                [0x11u8; 32],
                record::WRITE_TABLE_INTENT,
                &segments(region, vec![0xAA; 512], vec![0xBB; 512]),
            )
            .expect("登记应成立");
        memory.fail_next_remove.store(true, Ordering::SeqCst);
        assert!(
            matches!(
                session.commit(&TargetDurable::for_test()),
                Commit::RecordLeft(_)
            ),
            "终态帧已落盘、记录未清理是第三种结果"
        );
        assert!(
            matches!(
                recover(
                    &memory.bytes(),
                    RecoveryExpectation::new(IDENTITY, TOTAL_BYTES)
                ),
                Disposition::Discard { .. }
            ),
            "记录未清理时盘上必须已经是完整的已提交记录"
        );
    }

    #[test]
    fn a_record_session_commit_without_a_terminal_frame_is_unfinished() {
        let memory = Memory::default();
        let region = Region::sized(0, 512).expect("区间");
        let mut session =
            RecordSession::prepare(&memory, IDENTITY, TOTAL_BYTES).expect("准备应成立");
        session
            .register_tagged(
                [0x11u8; 32],
                record::WRITE_TABLE_INTENT,
                &segments(region, vec![0xAA; 512], vec![0xBB; 512]),
            )
            .expect("登记应成立");
        memory.fail_next_write.store(true, Ordering::SeqCst);
        assert!(
            matches!(
                session.commit(&TargetDurable::for_test()),
                Commit::Unfinished(_)
            ),
            "终态帧没落盘时不能报成已提交"
        );
        let decoded = record::decode(&memory.bytes()).expect("记录应可解码");
        assert!(
            decoded
                .frames
                .last()
                .is_some_and(|frame| frame.kind != FrameKind::Committed),
            "盘上不应出现终态帧"
        );
    }

    #[test]
    fn a_record_session_commit_that_clears_the_record_is_clean() {
        let memory = Memory::default();
        let region = Region::sized(0, 512).expect("区间");
        let mut session =
            RecordSession::prepare(&memory, IDENTITY, TOTAL_BYTES).expect("准备应成立");
        session
            .register_tagged(
                [0x11u8; 32],
                record::WRITE_TABLE_INTENT,
                &segments(region, vec![0xAA; 512], vec![0xBB; 512]),
            )
            .expect("登记应成立");
        assert!(matches!(
            session.commit(&TargetDurable::for_test()),
            Commit::Clean
        ));
        assert!(!memory.has_record(), "提交成功后记录应被清理");
    }

    #[test]
    fn resumed_table_bytes_accept_before_after_and_one_forward_tear() {
        let before = vec![0xAAu8; 512];
        let after = vec![0xBBu8; 512];
        let region = Region::sized(0, 512).expect("区间");
        let plan = [0x71u8; 32];

        for (name, current) in [
            ("before", before.clone()),
            ("after", after.clone()),
            (
                "tear",
                after[..256]
                    .iter()
                    .chain(before[256..].iter())
                    .copied()
                    .collect(),
            ),
        ] {
            let memory = Memory::with_target(vec![0u8; TOTAL_BYTES as usize]);
            {
                let mut first =
                    RecordSession::prepare(&memory, IDENTITY, TOTAL_BYTES).expect("首次准备");
                first
                    .register_tagged(
                        plan,
                        record::WRITE_TABLE_INTENT,
                        &segments(region, before.clone(), after.clone()),
                    )
                    .expect("首次登记");
            }
            memory.target.as_ref().expect("目标").lock().unwrap()[..current.len()]
                .copy_from_slice(&current);
            let mut resumed =
                RecordSession::prepare(&memory, IDENTITY, TOTAL_BYTES).expect("续跑准备");
            resumed
                .register_tagged(
                    plan,
                    record::WRITE_TABLE_INTENT,
                    &segments(region, before.clone(), after.clone()),
                )
                .expect("同计划登记");
            let handle = memory
                .open_target(std::path::Path::new("memory"))
                .expect("句柄");
            resumed
                .verify_resumed_table(handle.as_ref(), &[(region, before.clone(), after.clone())])
                .unwrap_or_else(|error| panic!("{name} 形态必须放行：{error}"));
            assert!(memory.has_record(), "核对通过不得清理记录");
        }
    }

    #[test]
    fn resumed_table_bytes_with_a_third_party_change_are_refused_and_kept() {
        let before = vec![0xAAu8; 512];
        let after = vec![0xBBu8; 512];
        let region = Region::sized(0, 512).expect("区间");
        let plan = [0x72u8; 32];
        let memory = Memory::with_target(vec![0u8; TOTAL_BYTES as usize]);
        {
            let mut first =
                RecordSession::prepare(&memory, IDENTITY, TOTAL_BYTES).expect("首次准备");
            first
                .register_tagged(
                    plan,
                    record::WRITE_TABLE_INTENT,
                    &segments(region, before.clone(), after.clone()),
                )
                .expect("首次登记");
        }
        let recorded = memory.bytes();
        let mut foreign = after.clone();
        foreign[10] = 0xCC;
        memory.target.as_ref().expect("目标").lock().unwrap()[..foreign.len()]
            .copy_from_slice(&foreign);
        let mut resumed = RecordSession::prepare(&memory, IDENTITY, TOTAL_BYTES).expect("续跑准备");
        resumed
            .register_tagged(
                plan,
                record::WRITE_TABLE_INTENT,
                &segments(region, before.clone(), after.clone()),
            )
            .expect("同计划登记");
        let handle = memory
            .open_target(std::path::Path::new("memory"))
            .expect("句柄");
        let error = resumed
            .verify_resumed_table(handle.as_ref(), &[(region, before, after)])
            .expect_err("第三方改动必须拒绝");
        let text = error.to_string();
        assert!(
            text.contains("changed outside this transaction")
                && text.contains("run undo/replay/release after inspection"),
            "实际错误：{text}"
        );
        assert_eq!(memory.bytes(), recorded, "拒绝不得改写或清理记录");
        let target = memory.target_bytes();
        assert_eq!(&target[..512], &foreign, "拒绝不得写任何目标字节");
    }

    #[test]
    fn resumed_table_after_bytes_must_match_the_replay_segment() {
        let before = vec![0xAAu8; 512];
        let recorded_after = vec![0xBBu8; 512];
        let planned_after = vec![0xCCu8; 512];
        let region = Region::sized(0, 512).expect("区间");
        let plan = [0x71u8; 32];
        let memory = Memory::with_target(before.clone());
        {
            let mut first =
                RecordSession::prepare(&memory, IDENTITY, TOTAL_BYTES).expect("首次准备");
            first
                .register_tagged(
                    plan,
                    record::WRITE_TABLE_INTENT,
                    &segments(region, before.clone(), recorded_after),
                )
                .expect("首次登记");
        }
        let recorded = memory.bytes();
        let mut resumed = RecordSession::prepare(&memory, IDENTITY, TOTAL_BYTES).expect("续跑准备");
        resumed
            .register_tagged(
                plan,
                record::WRITE_TABLE_INTENT,
                &segments(region, before.clone(), planned_after.clone()),
            )
            .expect("同计划登记");
        let handle = memory
            .open_target(std::path::Path::new("memory"))
            .expect("句柄");
        let error = resumed
            .verify_resumed_table(handle.as_ref(), &[(region, before.clone(), planned_after)])
            .expect_err("记录中的写后字节与本次重放段不符时必须拒绝");
        assert!(
            error
                .to_string()
                .contains("recorded before/after bytes do not match"),
            "实际错误：{error}"
        );
        assert_eq!(memory.bytes(), recorded, "拒绝不得改写或清理记录");
        assert_eq!(memory.target_bytes(), before, "拒绝不得写目标字节");
    }

    #[test]
    fn stage_resume_preparation_checks_both_recorded_digest_parts() {
        let request = [0x44; 32];
        let original = [0x0D; 32];
        let other_body = [0x0F; 32];
        for (body_digest, recorded_stage, recorded_original, expected_error) in [
            (original, [0x55; 32], original, "different remaining step"),
            (original, request, [0x0E; 32], "different remaining step"),
            (
                other_body,
                request,
                original,
                "original full plan authorized",
            ),
        ] {
            let memory = Memory::default();
            let body = RecordBody {
                target: IDENTITY,
                length_generation: length_generation(TOTAL_BYTES),
                plan_digest: body_digest,
            };
            let intent = Frame {
                seq: 0,
                kind: FrameKind::Intent,
                completed: false,
                irreversible: true,
                intent: crate::app::recovery::bind_stage_intent_parts(
                    b"filesystem",
                    recorded_stage,
                    recorded_original,
                    0,
                ),
                regions: Vec::new(),
            };
            let bytes = record::encode(&body, &[intent]).expect("记录可编码");
            crate::platform::RecordStore::write_record(&memory, &record_path(), &bytes)
                .expect("写入应成立");
            let binding = crate::app::decide::RecordBinding::for_record(IDENTITY, &bytes);
            let error = RecordSession::prepare_with_plan(
                &memory,
                IDENTITY,
                TOTAL_BYTES,
                Some(RecordPlanBinding {
                    request,
                    accepted: vec![original, other_body],
                    original: Some(original),
                    stage: Some(request),
                    resize_binding: None,
                }),
                Some(&binding),
                None,
            )
            .err()
            .expect("记录意图中的 stage/original 摘要不符时必须拒绝续跑");
            assert!(
                error.to_string().contains(expected_error),
                "期望包含 {expected_error}，实际错误：{error}"
            );
            assert_eq!(memory.bytes(), bytes, "拒绝不得改写记录");
        }
    }

    #[test]
    fn a_pending_record_from_another_length_carrier_is_refused() {
        // 未终结记录按另一总字节数展开代次：目标长度漂移后续跑必须拒绝，不能拿旧
        // 偏移与原像写当前载体。
        let memory = Memory::default();
        let stale = RecordBody {
            target: IDENTITY,
            length_generation: length_generation(TOTAL_BYTES + 1),
            plan_digest: [0x11; 32],
        };
        let intent = Frame {
            seq: 0,
            kind: FrameKind::Intent,
            completed: false,
            irreversible: false,
            intent: b"write-table".to_vec(),
            regions: Vec::new(),
        };
        let bytes = record::encode(&stale, &[intent]).expect("编码应成立");
        crate::platform::RecordStore::write_record(&memory, &record_path(), &bytes)
            .expect("写入应成立");
        let result = RecordSession::prepare(&memory, IDENTITY, TOTAL_BYTES);
        assert!(result.is_err(), "另一长度载体的未终结记录不得续跑");
    }

    #[test]
    fn a_relocate_record_from_another_length_carrier_is_refused() {
        let memory = Memory::default();
        let plan = [0x66u8; 32];
        let spec = &relocation_spec();
        let stale = RecordBody {
            target: IDENTITY,
            length_generation: length_generation(TOTAL_BYTES + 1),
            plan_digest: plan,
        };
        let intent = Frame {
            seq: 0,
            kind: FrameKind::Intent,
            completed: false,
            irreversible: false,
            intent: spec.to_vec(),
            regions: Vec::new(),
        };
        let bytes = record::encode(&stale, &[intent]).expect("编码应成立");
        crate::platform::RecordStore::write_record(&memory, &record_path(), &bytes)
            .expect("写入应成立");
        let result = RelocateSession::prepare(&memory, IDENTITY, plan, spec);
        assert!(result.is_err(), "另一长度载体的搬移记录不得续跑");
    }

    #[test]
    fn an_unstarted_intent_that_cannot_be_withdrawn_reports_the_removal_failure() {
        let plan = [0x38u8; 32];
        for uncertain in [false, true] {
            let memory = Memory::default();
            let mut session =
                RecordSession::prepare(&memory, IDENTITY, TOTAL_BYTES).expect("准备应成立");
            session
                .begin_irreversible(plan, b"filesystem")
                .expect("不可逆意图应落盘");
            let before = memory.bytes();
            if uncertain {
                memory
                    .fail_next_remove_uncertain
                    .store(true, Ordering::SeqCst);
            } else {
                memory.fail_next_remove.store(true, Ordering::SeqCst);
            }
            let error = session
                .discard_unstarted()
                .expect_err("删除失败不能证明本次记录已经撤回");
            if uncertain {
                assert!(
                    matches!(
                        &error,
                        ExecError::Platform(
                            crate::platform::PlatformError::RecordStateUncertain { .. }
                        )
                    ),
                    "{error:?}"
                );
                assert!(
                    !memory.has_record(),
                    "删除已经生效但结果不确定时记录位置为空"
                );
            } else {
                assert!(
                    error
                        .to_string()
                        .contains("injected record removal failure"),
                    "{error}"
                );
                assert_eq!(memory.bytes(), before, "删除失败必须保留原记录");
            }
        }
    }

    #[test]
    fn an_empty_or_corrupt_record_is_not_overwritten_as_absent() {
        for bytes in [Vec::new(), vec![0xFFu8; 8]] {
            let memory = Memory::default();
            crate::platform::RecordStore::write_record(&memory, &record_path(), &bytes)
                .expect("写入应成立");
            let error = RecordSession::prepare(&memory, IDENTITY, TOTAL_BYTES)
                .err()
                .expect("空/损坏记录不得当成没有记录");
            assert!(
                error.to_string().contains("empty") || error.to_string().contains("unreadable"),
                "{error}"
            );
            assert_eq!(
                memory.files.lock().unwrap().get(&record_path()),
                Some(&bytes),
                "拒绝后原记录必须逐字节保留"
            );
        }
    }

    #[test]
    fn irreversible_completion_is_judged_per_step_intent() {
        let body = RecordBody {
            target: IDENTITY,
            length_generation: length_generation(TOTAL_BYTES),
            plan_digest: [0x66; 32],
        };
        let frames = [
            Frame {
                seq: 0,
                kind: FrameKind::Intent,
                completed: false,
                irreversible: true,
                intent: b"step-one".to_vec(),
                regions: Vec::new(),
            },
            Frame {
                seq: 1,
                kind: FrameKind::Progress,
                completed: true,
                irreversible: true,
                intent: Vec::new(),
                regions: Vec::new(),
            },
            Frame {
                seq: 2,
                kind: FrameKind::Intent,
                completed: false,
                irreversible: true,
                intent: b"step-two".to_vec(),
                regions: Vec::new(),
            },
        ];
        let memory = Memory::default();
        let bytes = record::encode(&body, &frames).expect("记录可编码");
        crate::platform::RecordStore::write_record(&memory, &record_path(), &bytes)
            .expect("写入应成立");
        let mut session =
            RecordSession::prepare(&memory, IDENTITY, TOTAL_BYTES).expect("准备应成立");

        session
            .begin_irreversible(body.plan_digest, b"step-two")
            .expect("第二步应被识别");
        assert!(
            !session.irreversible_completed(),
            "第一步的完成帧不得把未执行的第二步算作已完成"
        );
        session
            .complete_irreversible(&TargetDurable::for_test())
            .expect("第二步完成帧应可写入");
        assert!(session.irreversible_completed());
        let decoded = record::decode(&memory.bytes()).expect("记录应可解码");
        assert_eq!(decoded.frames.len(), 4, "只追加第二步的完成帧");

        session
            .begin_irreversible(body.plan_digest, b"step-one")
            .expect("第一步意图仍可识别");
        assert!(
            session.irreversible_completed(),
            "已完成的第一步按自身意图判为已完成"
        );
    }
}
