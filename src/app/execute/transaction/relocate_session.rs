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

/// 执行失败与"目标是否可能已被写过"的成对结果。
type ExecFailure = (ExecError, bool);

/// 一次搬移/复制的记录现场。
pub(crate) struct Session<'a> {
    platform: &'a dyn Platform,
    file: PathBuf,
    _lock: Box<dyn StateLock>,
    body: RecordBody,
    frames: Vec<Frame>,
    mint: Mint,
    session: SessionId,
    minted: Vec<u64>,
    table_registered: bool,
    /// 接手记录中的表原像；首次运行或尚无原像时为空。
    resumed_preimages: Vec<Preimage>,
    /// 本次接手了盘上既有记录（意图/进度/原像任一帧）；新记录为假。
    adopted: bool,
}

impl<'a> Session<'a> {
    /// 取锁、读出可续跑进度；没有记录时先落一条意图帧。
    pub(crate) fn prepare(
        platform: &'a dyn Platform,
        identity: Fingerprint,
        plan_digest: [u8; 32],
        spec: &[u8],
    ) -> Result<(Self, Option<ResumePoint>), ExecFailure> {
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
        if let Some(bytes) = existing.filter(|bytes| !bytes.is_empty()) {
            // 旧追加格式的残尾与长度字段损坏在字节上不可区分（见 D-TAIL）；这里
            // 按可续跑残尾处理。本会话只接收已由判定层确认可续跑的搬移记录——能否续跑由
            // `observe::new::prior_from_decoded` / `record::recover` 用
            // `record::torn_tail_is_resumable` 拦截；搬移块重写幂等，故此处直接从
            // 最后完整帧续跑。
            let decoded = record::decode_prefix(&bytes).map_err(|error| {
                (
                    ExecError::Record(format!("the existing record is unreadable: {error}")),
                    false,
                )
            })?;
            if !decoded.body.target.matches(identity) {
                return Err((
                    ExecError::Record("the record targets a different device".to_owned()),
                    false,
                ));
            }
            if decoded.body.plan_digest != plan_digest {
                return Err((
                    ExecError::Record("the existing record belongs to a different plan".to_owned()),
                    false,
                ));
            }
            // 长度代次绑定当前载体：记录写下后目标长度漂移，旧偏移不能续写到当前长度上。
            let expected_generation = length_generation(total_bytes);
            if decoded.body.length_generation == 0
                || decoded.body.length_generation != expected_generation
            {
                return Err((
                    ExecError::Record(
                        "the record's length generation does not match the current target"
                            .to_owned(),
                    ),
                    false,
                ));
            }
            if decoded
                .frames
                .last()
                .is_some_and(|frame| frame.kind.is_terminal())
            {
                return Err((
                    ExecError::Record(
                        "the existing record has a terminal frame; clear it with undo, replay, or release first"
                            .to_owned(),
                    ),
                    false,
                ));
            }
            let Some(Frame {
                kind: FrameKind::Intent,
                intent,
                ..
            }) = decoded.frames.first()
            else {
                return Err((
                    ExecError::Record("the record does not begin with an intent".to_owned()),
                    false,
                ));
            };
            if intent.as_slice() != spec {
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
                .any(|frame| frame.kind == FrameKind::Preimage);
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
                    _lock: lock,
                    body,
                    frames,
                    mint: Mint::new(),
                    session: SessionId::next(),
                    minted: Vec::new(),
                    table_registered,
                    resumed_preimages,
                    adopted: true,
                },
                resume,
            ));
        }

        let body = RecordBody {
            target: identity,
            length_generation: length_generation(total_bytes),
            plan_digest,
        };
        let intent = Frame {
            seq: 0,
            kind: FrameKind::Intent,
            completed: false,
            irreversible: false,
            intent: spec.to_vec(),
            regions: Vec::new(),
        };
        let frames = vec![intent];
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
                _lock: lock,
                body,
                frames,
                mint: Mint::new(),
                session: SessionId::next(),
                minted: Vec::new(),
                table_registered: false,
                resumed_preimages: Vec::new(),
                adopted: false,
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

    /// 本次是否接手了盘上既有记录。
    ///
    /// 判据只看"记录是否存在"，不看帧种类：`prepare` 在写前闸之前就落下意图帧，
    /// 首块写入之后才写入进度帧，因此只有意图帧的记录同样不能证明目标未被写。
    pub(crate) fn adopted(&self) -> bool {
        self.adopted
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
        match self.platform.remove_record(&self.file) {
            Ok(()) => Commit::Clean,
            Err(error) => Commit::RecordLeft(ExecError::from(error)),
        }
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
    if let Some(intent) = frames
        .first()
        .filter(|frame| frame.kind == FrameKind::Intent)
    {
        kept.push(intent.clone());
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
mod tests {
    use super::*;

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
