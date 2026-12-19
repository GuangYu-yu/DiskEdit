//! 搬移/复制的记录现场。
//!
//! 它与 [`super::RecordSession`] 同属 `transaction` 模块（这里是一个子模块），
//! 因此能使用该模块私有的铸造权 [`Mint`]。把会话放在铸造权所在模块之内，
//! `Mint` 的构造函数就可以保持私有：`execute` 下其他模块（写通道、令牌）
//! 拿不到 `Mint`，也就无法伪造令牌。

use std::path::PathBuf;

use diskedit_core::fingerprint::Fingerprint;
use diskedit_core::record::{
    self, Frame, FrameKind, Preimage, RecordBody, RelocationSpec, length_generation,
};
use diskedit_core::region::Region;

use super::{Commit, LOCK_FILE, Mint, preimage};
use crate::app::execute::token::SessionId;
use crate::app::execute::{ExecError, Recorded, TargetDurable};
use crate::app::observe::records::{RECORD_FILE, hex16};
use crate::platform::{Platform, StateLock, TargetHandle};

/// 超过这个帧数后，在下一次编码前压实。
///
/// 续跑只需要首条意图、最新表原像与最新进度；较早的进度帧不参与恢复判定。
/// 32 帧把完整记录重写的字节量和状态盘写入放大限制在有界范围内，最新游标
/// 仍随记录保留。
const MAX_CHECKPOINT_FRAMES: usize = 32;

/// 可续跑游标：已写块数与已写前缀摘要。
type ResumePoint = (u64, [u8; 16]);

/// 记录体的请求摘要。
#[cfg(test)]
type PlanDigest = [u8; 32];

/// 执行失败与"目标是否可能已被写过"的成对结果。
type ExecFailure = (ExecError, bool);

/// 一次搬移/复制的记录现场。
pub(crate) struct Session<'a> {
    platform: &'a dyn Platform,
    file: PathBuf,
    _target_lock: Option<Box<dyn StateLock>>,
    _lock: Box<dyn StateLock>,
    body: RecordBody,
    frames: Vec<Frame>,
    /// 最近一次写入或读到的记录字节；删除记录前据此回读比对。
    written: Option<Vec<u8>>,
    mint: Mint,
    session: SessionId,
    minted: Vec<u64>,
    table_registered: bool,
    /// 接手记录中的表原像；首次运行或尚无原像时为空。
    resumed_preimages: Vec<Preimage>,
    /// 本次接手了盘上既有记录（意图/进度/原像任一帧）；新记录为假。
    adopted: bool,
    /// 本次完整 `resize` 计划的阶段意图绑定帧；普通搬移计划为 `None`。
    resize_binding: Option<Vec<u8>>,
}

impl<'a> Session<'a> {
    /// 按已确认计划取锁并续跑：确认时绑定的记录必须仍是锁内读到的那一份。
    pub(crate) fn prepare_for_plan(
        platform: &'a dyn Platform,
        target: &std::path::Path,
        plan: &crate::app::decide::ConfirmedPlan,
        spec: &[u8],
    ) -> Result<(Self, Option<ResumePoint>), ExecFailure> {
        Self::prepare_inner(
            platform,
            plan.identity(),
            plan.request_digest(),
            spec,
            Some(plan),
            Some(target),
        )
    }

    fn prepare_inner(
        platform: &'a dyn Platform,
        identity: Fingerprint,
        plan_digest: [u8; 32],
        spec: &[u8],
        confirmed: Option<&crate::app::decide::ConfirmedPlan>,
        target: Option<&std::path::Path>,
    ) -> Result<(Self, Option<ResumePoint>), ExecFailure> {
        let target_lock = match target {
            Some(target) => Some(
                super::super::acquire_target_lock(platform, target)
                    .map_err(|error| (ExecError::from(error), false))?,
            ),
            None => None,
        };
        let root = platform.state_root().ok_or_else(|| {
            (
                ExecError::Record("the host has no state directory".to_owned()),
                false,
            )
        })?;
        let directory = root.join("images").join(hex16(identity));
        platform
            .create_directory_all(&directory)
            .map_err(|error| (ExecError::from(error), false))?;
        let lock = platform
            .lock_state(&directory.join(LOCK_FILE))
            .map_err(|error| (ExecError::from(error), false))?;
        let file = directory.join(RECORD_FILE);
        let decoded_spec = RelocationSpec::decode(spec).ok_or_else(|| {
            (
                ExecError::Record("the relocation intent cannot be decoded".to_owned()),
                false,
            )
        })?;
        let total_bytes = decoded_spec.disk_len;
        decoded_spec
            .checked_geometry(decoded_spec.sector_size, total_bytes)
            .map_err(|error| (ExecError::Record(error.to_string()), false))?;

        let existing = crate::app::observe::records::read_bytes(platform, &file)
            .map_err(|error| (ExecError::from(error), false))?;
        let record_binding = confirmed.and_then(|plan| plan.record_binding());
        if record_binding.is_some() && existing.is_none() {
            return Err((
                ExecError::RecordChanged(
                    "not executed: the confirmed recovery record disappeared before the session \
                     could lock it"
                        .to_owned(),
                ),
                false,
            ));
        }
        if let Some(bytes) = existing {
            if bytes.is_empty() {
                return Err((
                    ExecError::Record(
                        "the existing record file is empty — its layout and target cannot be read"
                            .to_owned(),
                    ),
                    false,
                ));
            }
            if let Some(binding) = record_binding
                && let Some(why) = binding.mismatch(identity, &bytes)
            {
                return Err((ExecError::RecordChanged(why), false));
            }
            let unexpected = confirmed.is_some() && record_binding.is_none();
            let reject = |why: String| -> (ExecError, bool) {
                if unexpected {
                    (
                        ExecError::RecordConcurrent(format!(
                            "a recovery record appeared after this plan was confirmed: {why}"
                        )),
                        false,
                    )
                } else {
                    (ExecError::Record(why), false)
                }
            };
            let decoded = record::decode_prefix(&bytes)
                .map_err(|error| reject(format!("the existing record is unreadable: {error}")))?;
            // 残尾是否可续跑按恢复器、判定层共用的唯一判据判定：不是恰好一个截断帧
            // 或不可续跑的残尾整条交人工，不从最后一个完整帧续跑（残尾之后可能还
            // 隐藏着完整帧，包括提交帧）。
            if decoded.trailing > 0
                && (!record::torn_tail_is_resumable(&decoded.frames)
                    || !decoded.tail_is_single_truncated_frame)
            {
                return Err((
                    ExecError::Record(
                        "the existing record has trailing bytes that are not one truncated \
                         frame after its last complete frame; inspect it manually"
                            .to_owned(),
                    ),
                    false,
                ));
            }
            if !decoded.body.target.matches(identity) {
                return Err(reject("the record targets a different device".to_owned()));
            }
            if decoded.body.plan_digest != plan_digest {
                return Err(reject(
                    "the existing record belongs to a different plan".to_owned(),
                ));
            }
            // 长度代次绑定当前载体：记录写下后目标长度漂移，旧偏移不能续写到当前长度上。
            let expected_generation = length_generation(total_bytes);
            if decoded.body.length_generation == 0
                || decoded.body.length_generation != expected_generation
            {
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
                    return Err((
                        ExecError::Record("the record does not begin with an intent".to_owned()),
                        false,
                    ));
                }
                return Err((
                    ExecError::Record(
                        "the record's relocation geometry does not match this request".to_owned(),
                    ),
                    false,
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
            // 长度代次以盘上记录为准。残尾不进入内存帧序列，下一次完整记录写入
            // 会以编码后的字节替换整个文件。
            let resumed_preimages = decoded
                .frames
                .iter()
                .filter(|frame| frame.is_restorable_preimage())
                .flat_map(|frame| frame.regions.iter().cloned())
                .collect();
            let body = decoded.body;
            let frames = decoded.frames;
            return Ok((
                Self {
                    platform,
                    file,
                    _target_lock: target_lock,
                    _lock: lock,
                    body,
                    frames,
                    written: Some(bytes),
                    mint: Mint::new(),
                    session: SessionId::next(),
                    minted: Vec::new(),
                    table_registered,
                    resumed_preimages,
                    adopted: true,
                    resize_binding: confirmed
                        .and_then(|plan| plan.resize_binding())
                        .map(<[u8]>::to_vec),
                },
                resume,
            ));
        }

        let body = RecordBody {
            target: identity,
            length_generation: length_generation(total_bytes),
            plan_digest,
        };
        let resize_binding = confirmed
            .and_then(|plan| plan.resize_binding())
            .map(<[u8]>::to_vec);
        let mut frames = Vec::new();
        if let Some(binding) = &resize_binding {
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
            intent: spec.to_vec(),
            regions: Vec::new(),
        });
        let encoded = record::encode(&body, &frames).map_err(|error| {
            (
                ExecError::Record(format!("the record cannot be encoded: {error}")),
                false,
            )
        })?;
        platform
            .write_record(&file, &encoded)
            .map_err(|error| (ExecError::from(error), false))?;
        Ok((
            Self {
                platform,
                file,
                _target_lock: target_lock,
                _lock: lock,
                body,
                frames,
                written: Some(encoded),
                mint: Mint::new(),
                session: SessionId::next(),
                minted: Vec::new(),
                table_registered: false,
                resumed_preimages: Vec::new(),
                adopted: false,
                resize_binding,
            },
            None,
        ))
    }

    pub(crate) fn token(
        &mut self,
        step: u64,
        regions: &[Region],
    ) -> Result<Recorded, (ExecError, bool)> {
        if self.minted.contains(&step) {
            return Err((
                ExecError::Record(format!("step {step} already spent its write token")),
                false,
            ));
        }
        self.minted.push(step);
        Ok(Recorded::mint(&self.mint, self.session, step, regions))
    }

    pub(crate) const fn id(&self) -> SessionId {
        self.session
    }

    /// 本会话绑定的目标身份；写通道据此与闸凭据对账。
    pub(crate) fn bound_identity(&self) -> Fingerprint {
        self.body.target
    }

    pub(crate) fn table_registered(&self) -> bool {
        self.table_registered
    }

    /// 本会话接手了可用于核对当前表字节的非空原像。
    pub(crate) fn has_resumed_table_preimage(&self) -> bool {
        !self.resumed_preimages.is_empty()
    }

    /// 接手记录里的表原像，供表前闸还原计划时刻的表区字节。
    pub(crate) fn resumed_preimages(&self) -> &[Preimage] {
        &self.resumed_preimages
    }

    /// 本次是否接手了盘上既有记录。
    ///
    /// 判据只看"记录是否存在"，不看帧种类：`prepare` 在写前闸之前就落下意图帧，
    /// 首块写入之后才写入进度帧，因此只有意图帧的记录同样不能证明目标未被写。
    pub(crate) fn adopted(&self) -> bool {
        self.adopted
    }

    /// `prepare` 之后盘上是否已经留下本会话的记录（新写意图或接手既有）。
    pub(crate) fn has_record(&self) -> bool {
        self.written.is_some()
    }

    /// 写入一条进度帧：块游标与已写前缀摘要。
    pub(crate) fn checkpoint(
        &mut self,
        _durable: &TargetDurable,
        cursor: u64,
        digest: [u8; 16],
    ) -> Result<(), (ExecError, bool)> {
        let mut intent = Vec::with_capacity(24);
        intent.extend_from_slice(&cursor.to_le_bytes());
        intent.extend_from_slice(&digest);
        self.record_frame(Frame {
            seq: 0,
            kind: FrameKind::Progress,
            completed: true,
            irreversible: true,
            intent,
            regions: Vec::new(),
        })
    }

    /// 登记表区原像与写后字节；已有原像帧时复用。
    pub(crate) fn register_table(
        &mut self,
        segments: &[(Region, Vec<u8>, Vec<u8>)],
    ) -> Result<(), (ExecError, bool)> {
        if self.table_registered {
            return Ok(());
        }
        if segments.is_empty() {
            return Err((
                ExecError::InvalidPlan(
                    "a table preimage registration needs at least one table segment".to_owned(),
                ),
                false,
            ));
        }
        let frame = Frame {
            seq: 0,
            kind: FrameKind::Preimage,
            completed: true,
            irreversible: false,
            intent: Vec::new(),
            regions: segments
                .iter()
                .map(|(region, before, after)| preimage(*region, before, after))
                .collect(),
        };
        self.record_frame(frame)?;
        self.table_registered = true;
        Ok(())
    }

    /// 表段重放前核对 prepare 时已存在的原像与当前目标字节。
    pub(crate) fn verify_resumed_table(
        &self,
        handle: &dyn TargetHandle,
        segments: &[(Region, Vec<u8>, Vec<u8>)],
    ) -> Result<(), ExecError> {
        if self.resumed_preimages.is_empty() {
            return Ok(());
        }
        super::verify_table_preimages(handle, &self.resumed_preimages, segments)
    }

    /// 写入提交帧、落盘并删除记录。
    ///
    /// 返回三态而不是布尔：终态帧是否落盘、记录是否清理是两件事，调用方据此
    /// 决定报告哪一种"已写"。
    pub(crate) fn commit(&mut self, _durable: &TargetDurable) -> Commit {
        let frame = Frame {
            seq: 0,
            kind: FrameKind::Committed,
            completed: true,
            irreversible: false,
            intent: Vec::new(),
            regions: Vec::new(),
        };
        if let Err((error, _)) = self.record_frame(frame) {
            return Commit::Unfinished(error);
        }
        let Some(expected) = self.written.as_deref() else {
            return Commit::RecordLeft(ExecError::Record(
                "no record bytes were written for this session".to_owned(),
            ));
        };
        match crate::app::execute::undo::remove_record_if_matches(
            self.platform,
            &self.file,
            expected,
        ) {
            Ok(()) => {
                self.written = None;
                Commit::Clean
            }
            Err(error) => Commit::RecordLeft(error),
        }
    }

    /// 表阶段提交后把记录交给尚未完成的内容阶段。
    ///
    /// 完整 `resize` 计划保留其阶段意图绑定帧，并把内容阶段意图作为唯一的不可逆
    /// 意图写入同一记录；表原像与进度游标被丢弃，因为表已提交、内容阶段完成并
    /// 核验后才由内容阶段提交删除。没有内容阶段时调用方走 [`Self::commit`]。
    pub(crate) fn commit_stage_handoff(
        &mut self,
        content_intent: &[u8],
    ) -> Result<(), (ExecError, bool)> {
        if !self.table_registered {
            return Err((
                ExecError::Record(
                    "no table preimage was registered before handing off the record".to_owned(),
                ),
                false,
            ));
        }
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
        let intent_seq = u32::try_from(frames.len()).map_err(|_| {
            (
                ExecError::Record("the record has too many frames".to_owned()),
                false,
            )
        })?;
        frames.push(Frame {
            seq: intent_seq,
            kind: FrameKind::Intent,
            completed: false,
            irreversible: true,
            intent: content_intent.to_vec(),
            regions: Vec::new(),
        });
        let encoded = record::encode(&self.body, &frames).map_err(|error| {
            (
                ExecError::Record(format!("the record cannot be encoded: {error}")),
                false,
            )
        })?;
        self.platform
            .write_record(&self.file, &encoded)
            .map_err(|error| (ExecError::from(error), false))?;
        self.frames = frames;
        self.written = Some(encoded);
        self.table_registered = false;
        self.resumed_preimages.clear();
        Ok(())
    }

    /// 接入新帧并写入完整记录；帧数超过主动阈值或载荷超限时压实进度帧。
    fn record_frame(&mut self, frame: Frame) -> Result<(), (ExecError, bool)> {
        let mut frames = frames_for_encoding(&self.frames, frame)?;
        let encoded = match record::encode(&self.body, &frames) {
            Ok(encoded) => encoded,
            Err(record::RecordError::PayloadTooLarge(_)) => {
                frames = compact_frames(&frames);
                record::encode(&self.body, &frames).map_err(|error| {
                    (
                        ExecError::Record(format!("the record cannot be compacted: {error}")),
                        false,
                    )
                })?
            }
            Err(error) => {
                return Err((
                    ExecError::Record(format!("the record cannot be encoded: {error}")),
                    false,
                ));
            }
        };
        self.platform
            .write_record(&self.file, &encoded)
            .map_err(|error| (ExecError::from(error), false))?;
        self.frames = frames;
        self.written = Some(encoded);
        Ok(())
    }
}

/// 新帧使用序列中的下一个序号，并经过唯一的连续性与终态检查。
fn push_next(frames: &mut Vec<Frame>, mut frame: Frame) -> Result<(), (ExecError, bool)> {
    frame.seq = u32::try_from(frames.len()).map_err(|_| {
        (
            ExecError::Record("record has too many frames".to_owned()),
            false,
        )
    })?;
    record::push_frame(frames, frame).map_err(|error| {
        (
            ExecError::Record(format!("the record frame sequence is invalid: {error}")),
            false,
        )
    })
}

/// 已有帧超过主动阈值时先压实，再接入唯一的新帧。
fn frames_for_encoding(
    existing: &[Frame],
    new_frame: Frame,
) -> Result<Vec<Frame>, (ExecError, bool)> {
    let mut frames = if existing.len() > MAX_CHECKPOINT_FRAMES {
        compact_frames(existing)
    } else {
        existing.to_vec()
    };
    push_next(&mut frames, new_frame)?;
    Ok(frames)
}

/// 压实后的帧集合：保留首帧意图、最新原像帧与最新进度帧，并重排序号。
fn compact_frames(frames: &[Frame]) -> Vec<Frame> {
    let mut kept: Vec<Frame> = Vec::new();
    // 开头的连续意图帧（阶段绑定与搬移几何）都要保留：续跑按几何意图匹配记录。
    for frame in frames
        .iter()
        .take_while(|frame| frame.kind == FrameKind::Intent && !frame.irreversible)
    {
        kept.push(frame.clone());
    }
    if let Some(preimage) = frames
        .iter()
        .rev()
        .find(|frame| frame.kind == FrameKind::Preimage)
    {
        kept.push(preimage.clone());
    }
    if let Some(progress) = frames
        .iter()
        .rev()
        .find(|frame| frame.kind == FrameKind::Progress)
    {
        kept.push(progress.clone());
    }
    // 终态必须留在末尾，使后续 push 的终态检查拒绝任何新帧。
    if let Some(terminal) = frames.last().filter(|frame| frame.kind.is_terminal()) {
        kept.push(terminal.clone());
    }
    for (seq, frame) in kept.iter_mut().enumerate() {
        // 上面的筛选至多保留四帧，序号不可能溢出 u32。
        frame.seq = u32::try_from(seq).expect("compaction keeps at most four frames");
    }
    kept
}

fn progress_of(intent: &[u8]) -> (u64, [u8; 16]) {
    let mut cursor = [0u8; 8];
    cursor.copy_from_slice(&intent[..8]);
    let mut digest = [0u8; 16];
    digest.copy_from_slice(&intent[8..24]);
    (u64::from_le_bytes(cursor), digest)
}

#[cfg(test)]
impl<'a> Session<'a> {
    /// 测试直接构造未确认会话：与 `prepare_for_plan` 共用同一取锁与读记录路径。
    pub(crate) fn prepare(
        platform: &'a dyn Platform,
        identity: Fingerprint,
        plan_digest: PlanDigest,
        spec: &[u8],
    ) -> Result<(Self, Option<ResumePoint>), ExecFailure> {
        Self::prepare_inner(platform, identity, plan_digest, spec, None, None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::platform::testing::{FakePlatform, IDENTITY};

    const PLAN: PlanDigest = [0x66; 32];

    fn prepare<'a>(
        platform: &'a FakePlatform,
        identity: Fingerprint,
        plan_digest: PlanDigest,
        spec: &[u8],
    ) -> Result<(Session<'a>, Option<ResumePoint>), ExecFailure> {
        Session::prepare_inner(platform, identity, plan_digest, spec, None, None)
    }

    fn frame(seq: u32, kind: FrameKind) -> Frame {
        Frame {
            seq,
            kind,
            completed: true,
            irreversible: false,
            intent: Vec::new(),
            regions: Vec::new(),
        }
    }

    fn relocation_spec(resumable: bool) -> Vec<u8> {
        RelocationSpec {
            resumable,
            source_lba: 1,
            sectors: 2,
            dest_lba: 4,
            chunk: 512,
            sector_size: 512,
            disk_len: 8 * 512,
        }
        .encode()
    }

    fn progress_frame(seq: u32, cursor: u64) -> Frame {
        let mut intent = cursor.to_le_bytes().to_vec();
        intent.extend([0xAB; 16]);
        Frame {
            seq,
            kind: FrameKind::Progress,
            completed: true,
            irreversible: true,
            intent,
            regions: Vec::new(),
        }
    }

    fn record_path() -> PathBuf {
        PathBuf::from("/state")
            .join("images")
            .join(hex16(IDENTITY))
            .join(RECORD_FILE)
    }

    fn store(memory: &FakePlatform, bytes: Vec<u8>) {
        memory.files.lock().unwrap().insert(record_path(), bytes);
    }

    fn record_bytes(spec: &[u8], frames: &[Frame]) -> Vec<u8> {
        let disk_len = RelocationSpec::decode(spec).expect("规格可解码").disk_len;
        let body = RecordBody {
            target: IDENTITY,
            length_generation: length_generation(disk_len),
            plan_digest: PLAN,
        };
        record::encode(&body, frames).expect("记录可编码")
    }

    fn relocation_frames(spec: &[u8]) -> Vec<Frame> {
        vec![
            Frame {
                seq: 0,
                kind: FrameKind::Intent,
                completed: false,
                irreversible: false,
                intent: spec.to_vec(),
                regions: Vec::new(),
            },
            progress_frame(1, 3),
        ]
    }

    /// 不足一帧前缀的残片；其后的完整帧会被 `decode_prefix` 计进残尾。
    fn torn_frame(frame: Frame) -> Vec<u8> {
        let encoded = record::encode_frame(&frame).expect("帧可编码");
        encoded[..4].to_vec()
    }

    #[test]
    fn a_torn_tail_on_a_non_resumable_relocation_is_refused_before_resuming() {
        let spec = relocation_spec(false);
        let frames = relocation_frames(&spec);
        let mut bytes = record_bytes(&spec, &frames);
        // 残尾之后还藏着一条完整提交帧：按前缀续跑看不到它。
        bytes.extend_from_slice(&torn_frame(progress_frame(2, 5)));
        bytes.extend_from_slice(
            &record::encode_frame(&frame(3, FrameKind::Committed)).expect("提交帧可编码"),
        );
        let memory = FakePlatform::default();
        store(&memory, bytes.clone());

        let (error, wrote) = match prepare(&memory, IDENTITY, PLAN, &spec) {
            Ok(_) => panic!("不可续跑的残尾记录必须拒绝"),
            Err(error) => error,
        };

        assert!(matches!(error, ExecError::Record(_)), "{error:?}");
        assert!(
            error.to_string().contains("not one truncated frame"),
            "{error}"
        );
        assert!(!wrote);
        assert_eq!(
            memory.files.lock().unwrap().get(&record_path()),
            Some(&bytes),
            "拒绝后原记录必须逐字节保留"
        );
    }

    fn confirmed_relocation_plan(record_bytes: &[u8]) -> crate::app::decide::ConfirmedPlan {
        use crate::app::decide::plan::step::TableSegment;
        use crate::app::decide::{
            GeometryExpectation, OccupancyScope, OccupancySnapshot, Plan, Step, StepKind,
            TableWriteIntent, WriteContext,
        };
        use crate::app::observe::TableFormat;
        use diskedit_core::evidence::{Observation, Source};
        use diskedit_core::table::TableSnapshot;
        let source = Region::sized(2 * 512, 4 * 512).expect("源区间");
        let destination = Region::sized(0, 4 * 512).expect("目标区间");
        let data = Step::new(
            StepKind::MovePartition {
                partition: 1,
                source_lba: 2,
                offset_sectors: -2,
                chunk: 1024,
                ntfs_hidden: false,
            },
            vec![source, destination],
        );
        let table_region = Region::sized(8 * 512, 512).expect("表区间");
        let snapshot = TableSnapshot::from_digest([0; 32], vec![table_region]);
        let table = Step::new(
            StepKind::WriteTable {
                intent: TableWriteIntent::Edit,
                format: TableFormat::Mbr,
                segment_size: 512,
                stamp: snapshot.digest(),
                segments: vec![TableSegment {
                    region: table_region,
                    bytes: vec![0x33; 512],
                }],
            },
            vec![table_region],
        );
        let context = WriteContext::new(
            snapshot,
            OccupancySnapshot {
                scope: OccupancyScope::Target,
                occupancy: crate::platform::Occupancy::Idle,
                partition: None,
                extra_partitions: Vec::new(),
            },
            GeometryExpectation::NotApplicable(512),
        );
        let mut plan = Plan::write(
            vec![data, table],
            IDENTITY.try_strong().expect("强身份"),
            context,
        )
        .expect("搬移计划应成立");
        plan.mark_resumed_scene(record_bytes);
        let current = Observation::known(IDENTITY, Source::new("test"));
        crate::app::decide::confirm(plan, true, &current).expect("确认应成立")
    }

    fn confirmed_relocation_plan_with_binding(
        binding: Option<Vec<u8>>,
    ) -> crate::app::decide::ConfirmedPlan {
        use crate::app::decide::plan::step::TableSegment;
        use crate::app::decide::{
            GeometryExpectation, OccupancyScope, OccupancySnapshot, Plan, Step, StepKind,
            TableWriteIntent, WriteContext,
        };
        use crate::app::observe::TableFormat;
        use diskedit_core::evidence::{Observation, Source};
        use diskedit_core::table::TableSnapshot;
        let source = Region::sized(2 * 512, 4 * 512).expect("源区间");
        let destination = Region::sized(0, 4 * 512).expect("目标区间");
        let data = Step::new(
            StepKind::MovePartition {
                partition: 1,
                source_lba: 2,
                offset_sectors: -2,
                chunk: 1024,
                ntfs_hidden: false,
            },
            vec![source, destination],
        );
        let table_region = Region::sized(8 * 512, 512).expect("表区间");
        let snapshot = TableSnapshot::from_digest([0; 32], vec![table_region]);
        let table = Step::new(
            StepKind::WriteTable {
                intent: TableWriteIntent::Edit,
                format: TableFormat::Mbr,
                segment_size: 512,
                stamp: snapshot.digest(),
                segments: vec![TableSegment {
                    region: table_region,
                    bytes: vec![0x33; 512],
                }],
            },
            vec![table_region],
        );
        let context = WriteContext::new(
            snapshot,
            OccupancySnapshot {
                scope: OccupancyScope::Target,
                occupancy: crate::platform::Occupancy::Idle,
                partition: None,
                extra_partitions: Vec::new(),
            },
            GeometryExpectation::NotApplicable(512),
        );
        let mut plan = Plan::write(
            vec![data, table],
            IDENTITY.try_strong().expect("强身份"),
            context,
        )
        .expect("搬移计划应成立");
        if let Some(binding) = binding {
            plan.set_resize_binding(binding);
        }
        let current = Observation::known(IDENTITY, Source::new("test"));
        crate::app::decide::confirm(plan, true, &current).expect("确认应成立")
    }

    #[test]
    fn a_fresh_bound_resize_record_keeps_its_binding_and_hands_off_only_the_content_intent() {
        let spec = relocation_spec(true);
        let binding = crate::app::recovery::encode_resize_stage_binding(
            &crate::app::recovery::ResizeStageBinding {
                request: [0xCD; 32],
                operation: [0xAB; 32],
                partition: 1,
                sector_size: 512,
                start_lba: 2,
                old_end_lba: 5,
                old_bytes: 4 * 512,
                target_end_lba: 7,
                target_bytes: 6 * 512,
                grow: true,
            },
        )
        .expect("阶段绑定应可编码");
        let plan = confirmed_relocation_plan_with_binding(Some(binding.clone()));
        let memory = FakePlatform::default();
        let (mut session, resume) =
            Session::prepare_for_plan(&memory, std::path::Path::new("memory"), &plan, &spec)
                .expect("新计划应可准备");
        assert_eq!(resume, None);
        let initial = memory
            .files
            .lock()
            .unwrap()
            .get(&record_path())
            .cloned()
            .expect("新记录已落盘");
        let decoded = record::decode(&initial).expect("记录可解码");
        assert_eq!(decoded.frames.len(), 2, "{decoded:?}");
        assert_eq!(decoded.frames[0].kind, FrameKind::Intent);
        assert!(!decoded.frames[0].irreversible);
        assert_eq!(
            decoded.frames[0].intent, binding,
            "完整计划必须保留阶段绑定帧"
        );
        assert_eq!(decoded.frames[1].intent, spec, "搬移几何意图帧仍然保留");

        let table_region = Region::sized(8 * 512, 512).expect("表区间");
        session
            .register_table(&[(table_region, vec![0x11; 512], vec![0x22; 512])])
            .expect("表原像登记应成立");
        let content = b"content-stage-intent".to_vec();
        session
            .commit_stage_handoff(&content)
            .expect("表提交后应把记录交给内容阶段");
        let handed = memory
            .files
            .lock()
            .unwrap()
            .get(&record_path())
            .cloned()
            .expect("交接后记录必须保留");
        let decoded = record::decode(&handed).expect("交接记录可解码");
        assert_eq!(decoded.frames.len(), 2, "{decoded:?}");
        assert_eq!(decoded.frames[0].intent, binding, "交接必须保留阶段绑定");
        assert!(!decoded.frames[0].irreversible);
        assert_eq!(decoded.frames[1].intent, content);
        assert!(
            decoded.frames[1].irreversible,
            "内容意图必须是唯一不可逆意图"
        );
        assert!(
            decoded
                .frames
                .iter()
                .all(|frame| frame.kind != FrameKind::Preimage),
            "表已提交，交接记录不得再携带可回滚表原像：{decoded:?}"
        );
        let decoded_binding = crate::app::recovery::recorded_resize_stage_binding(Some(&handed))
            .expect("交接记录必须仍能解出绑定的绝对目标");
        assert_eq!(decoded_binding.target_end_lba, 7);
        assert_eq!(decoded_binding.target_bytes, 6 * 512);
        assert_eq!(decoded_binding.operation, [0xAB; 32]);
    }

    #[test]
    fn a_relocation_record_replaced_after_confirmation_is_refused() {
        let spec = relocation_spec(true);
        let disk_len = RelocationSpec::decode(&spec).expect("规格可解码").disk_len;
        // 先取计划摘要，再用同一摘要构造确认时看到的记录，最后把记录绑定进计划。
        let probe = confirmed_relocation_plan(&[]);
        let body = RecordBody {
            target: IDENTITY,
            length_generation: length_generation(disk_len),
            plan_digest: probe.request_digest(),
        };
        let original = record::encode(&body, &relocation_frames(&spec)).expect("记录可编码");
        let plan = confirmed_relocation_plan(&original);
        let memory = FakePlatform::default();
        let replacement = record::encode(
            &body,
            &[Frame {
                seq: 0,
                kind: FrameKind::Intent,
                completed: false,
                irreversible: false,
                intent: b"different relocation".to_vec(),
                regions: Vec::new(),
            }],
        )
        .expect("替换记录可编码");
        store(&memory, replacement.clone());
        let (refused, wrote) = match Session::prepare_for_plan(
            &memory,
            std::path::Path::new("memory"),
            &plan,
            &spec,
        ) {
            Ok(_) => panic!("锁内记录被替换时不得继续"),
            Err(error) => error,
        };
        assert!(
            matches!(refused, ExecError::RecordChanged(_)),
            "{refused:?}"
        );
        assert!(!wrote);
        assert_eq!(
            memory.files.lock().unwrap().get(&record_path()),
            Some(&replacement)
        );
    }

    #[test]
    fn a_hidden_commit_frame_after_a_torn_tail_on_a_resumable_relocation_is_refused() {
        let spec = relocation_spec(true);
        let frames = relocation_frames(&spec);
        let mut bytes = record_bytes(&spec, &frames);
        bytes.extend_from_slice(&torn_frame(progress_frame(2, 5)));
        bytes.extend_from_slice(
            &record::encode_frame(&frame(3, FrameKind::Committed)).expect("提交帧可编码"),
        );
        let memory = FakePlatform::default();
        store(&memory, bytes.clone());

        let (error, wrote) = match prepare(&memory, IDENTITY, PLAN, &spec) {
            Ok(_) => panic!("残尾后藏有完整提交帧时不得续跑"),
            Err(error) => error,
        };
        assert!(matches!(error, ExecError::Record(_)), "{error:?}");
        assert!(
            error.to_string().contains("not one truncated frame"),
            "{error}"
        );
        assert!(!wrote);
        assert_eq!(
            memory.files.lock().unwrap().get(&record_path()),
            Some(&bytes),
            "拒绝后原记录必须逐字节保留"
        );
    }

    #[test]
    fn a_torn_tail_on_a_resumable_relocation_resumes_from_the_last_complete_progress() {
        let spec = relocation_spec(true);
        let frames = relocation_frames(&spec);
        let mut bytes = record_bytes(&spec, &frames);
        bytes.extend_from_slice(&torn_frame(progress_frame(2, 5)));
        let memory = FakePlatform::default();
        store(&memory, bytes);

        let (session, resume) = prepare(&memory, IDENTITY, PLAN, &spec).expect("可续跑残尾应放行");

        assert_eq!(resume, Some((3, [0xAB; 16])));
        assert!(session.adopted());
    }

    #[test]
    fn a_complete_non_resumable_relocation_still_resumes() {
        let spec = relocation_spec(false);
        let frames = relocation_frames(&spec);
        let memory = FakePlatform::default();
        store(&memory, record_bytes(&spec, &frames));

        let (_session, resume) = prepare(&memory, IDENTITY, PLAN, &spec).expect("完整记录应可续跑");

        assert_eq!(resume, Some((3, [0xAB; 16])));
    }

    #[test]
    fn compaction_keeps_the_intent_the_latest_preimage_and_the_latest_progress() {
        let frames = vec![
            frame(0, FrameKind::Intent),
            frame(1, FrameKind::Progress),
            frame(2, FrameKind::Progress),
            frame(3, FrameKind::Preimage),
        ];
        let kept = compact_frames(&frames);
        let kinds: Vec<FrameKind> = kept.iter().map(|frame| frame.kind).collect();
        assert_eq!(
            kinds,
            vec![FrameKind::Intent, FrameKind::Preimage, FrameKind::Progress]
        );
        let sequences: Vec<u32> = kept.iter().map(|frame| frame.seq).collect();
        assert_eq!(sequences, vec![0, 1, 2], "序号必须重新连续");
    }

    #[test]
    fn compaction_keeps_both_leading_intents_for_a_bound_resize_record() {
        let frames = vec![
            frame(0, FrameKind::Intent),
            frame(1, FrameKind::Intent),
            frame(2, FrameKind::Progress),
            frame(3, FrameKind::Preimage),
        ];
        let kept = compact_frames(&frames);
        let kinds: Vec<FrameKind> = kept.iter().map(|frame| frame.kind).collect();
        assert_eq!(
            kinds,
            vec![
                FrameKind::Intent,
                FrameKind::Intent,
                FrameKind::Preimage,
                FrameKind::Progress
            ]
        );
    }

    #[test]
    fn proactive_compaction_bounds_progress_frames_and_preserves_the_last_cursor() {
        let body = RecordBody {
            target: Fingerprint::strong([0x6d; 32]),
            length_generation: 1,
            plan_digest: [0x71; 32],
        };
        let mut frames = vec![frame(0, FrameKind::Intent)];
        for cursor in 0..40u64 {
            let mut progress = frame(0, FrameKind::Progress);
            progress.completed = true;
            progress.irreversible = true;
            progress.intent = cursor.to_le_bytes().to_vec();
            progress.intent.extend([0x5a; 16]);
            push_next(&mut frames, progress).expect("连续进度帧可接入");
        }
        assert!(frames.len() > MAX_CHECKPOINT_FRAMES);

        let mut next = frame(0, FrameKind::Progress);
        next.completed = true;
        next.irreversible = true;
        next.intent = 40u64.to_le_bytes().to_vec();
        next.intent.extend([0x5b; 16]);
        let mut compacted = frames_for_encoding(&frames, next).expect("接入新进度并压实");
        assert!(compacted.len() <= 3, "意图、可选原像与最新进度至多三帧");
        for (index, frame) in compacted.iter().enumerate() {
            assert_eq!(frame.seq, index as u32, "压实后序号必须连续");
        }
        let progress = compacted
            .iter()
            .rev()
            .find(|frame| frame.kind == FrameKind::Progress)
            .expect("最新进度必须保留");
        assert_eq!(progress_of(&progress.intent).0, 40);

        push_next(&mut compacted, frame(0, FrameKind::Committed)).expect("提交帧可接入末尾");
        let encoded = record::encode(&body, &compacted).expect("压实后的记录可编码");
        let decoded = record::decode(&encoded).expect("压实后的记录可完整解码");
        assert_eq!(decoded.frames.len(), compacted.len());
        for (index, frame) in decoded.frames.iter().enumerate() {
            assert_eq!(frame.seq, index as u32, "解码后的帧序号必须连续");
        }
        assert_eq!(
            decoded.frames.last().map(|frame| frame.kind),
            Some(FrameKind::Committed),
            "终态帧仍必须位于末尾"
        );
        let progress = decoded
            .frames
            .iter()
            .rev()
            .find(|frame| frame.kind == FrameKind::Progress)
            .expect("解码后仍保留最新进度");
        assert_eq!(progress_of(&progress.intent).0, 40);
    }
}
