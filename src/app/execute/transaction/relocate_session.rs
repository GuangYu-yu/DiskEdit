//! 搬移/复制的记录现场。
//!
//! 它与 [`super::RecordSession`] 同属 `transaction` 模块（这里是一个子模块），
//! 因此能使用该模块私有的铸造权 [`Mint`]。把会话放在铸造权所在模块之内，
//! `Mint` 的构造函数就可以保持私有：`execute` 下其他模块（写通道、令牌）
//! 拿不到 `Mint`，也就无法伪造令牌。

use std::path::PathBuf;

use diskedit_core::fingerprint::Fingerprint;
use diskedit_core::record::{
    self, Frame, FrameKind, HEADER_LEN, MAX_PAYLOAD_BYTES, RecordBody, length_generation,
};
use diskedit_core::region::Region;

use super::{Commit, LOCK_FILE, Mint, preimage};
use crate::app::execute::token::SessionId;
use crate::app::execute::{ExecError, Recorded};
use crate::app::observe::records::{RECORD_FILE, hex16};
use crate::platform::{Platform, StateLock};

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
    /// 本次接手了盘上既有记录（意图/进度/原像任一帧）；新记录为假。
    adopted: bool,
    /// 记录文件里头部之后的字节数；追加帧据此判断是否需要压实。
    payload_len: usize,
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
        let total_bytes = spec_total_bytes(spec).ok_or_else(|| {
            (
                ExecError::Record("the relocation geometry carries no target size".to_owned()),
                false,
            )
        })?;

        let existing = crate::app::observe::records::read_bytes(platform, &file)
            .map_err(|error| (ExecError::from(error), false))?;
        if let Some(bytes) = existing.filter(|bytes| !bytes.is_empty()) {
            // 残尾与长度字段损坏在字节上不可区分（见 D-TAIL）；这里按追加中断
            // 处理。本会话只接收已由判定层确认可续跑的搬移记录——能否续跑由
            // `observe::new::prior_from_decoded` / `record::recover` 用
            // `record::tail_is_resumable` 拦截；搬移块重写幂等，故此处直接从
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
            // 续跑保留盘上记录的载荷前缀：长度代次以记录写下时为准。
            let body = decoded.body;
            let frames = decoded.frames;
            let payload_len = if decoded.trailing > 0 {
                // 丢掉残尾后再追加，避免新帧接在半帧之后。
                let encoded = record::encode(&body, &frames).map_err(|error| {
                    (
                        ExecError::Record(format!("the record cannot be rewritten: {error}")),
                        false,
                    )
                })?;
                platform
                    .write_record(&file, &encoded)
                    .map_err(|error| (ExecError::from(error), false))?;
                encoded.len() - HEADER_LEN
            } else {
                bytes.len() - HEADER_LEN
            };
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
                    adopted: true,
                    payload_len,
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
                adopted: false,
                payload_len: encoded.len() - HEADER_LEN,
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

    /// 本次是否接手了盘上既有记录。
    ///
    /// 判据只看"记录是否存在"，不看帧种类：`prepare` 在写前闸之前就落下意图帧，
    /// 首块写入之后才追加进度帧，因此只有意图帧的记录同样不能证明目标未被写。
    pub(crate) fn adopted(&self) -> bool {
        self.adopted
    }

    /// 追加一条进度帧：块游标与已写前缀摘要。
    pub(crate) fn checkpoint(
        &mut self,
        cursor: u64,
        digest: [u8; 16],
    ) -> Result<(), (ExecError, bool)> {
        let mut intent = Vec::with_capacity(24);
        intent.extend_from_slice(&cursor.to_le_bytes());
        intent.extend_from_slice(&digest);
        self.append(Frame {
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
        self.append(frame)?;
        self.table_registered = true;
        Ok(())
    }

    /// 追加提交帧、落盘并删除记录。
    ///
    /// 返回三态而不是布尔：终态帧是否落盘、记录是否清理是两件事，调用方据此
    /// 决定报告哪一种"已写"。
    pub(crate) fn commit(&mut self) -> Commit {
        let frame = Frame {
            seq: 0,
            kind: FrameKind::Committed,
            completed: true,
            irreversible: false,
            intent: Vec::new(),
            regions: Vec::new(),
        };
        if let Err((error, _)) = self.append(frame) {
            return Commit::Unfinished(error);
        }
        match self.platform.remove_record(&self.file) {
            Ok(()) => Commit::Clean,
            Err(error) => Commit::RecordLeft(ExecError::from(error)),
        }
    }

    fn append(&mut self, mut frame: Frame) -> Result<(), (ExecError, bool)> {
        // 序号由追加点统一给出；压实会重排已有帧，调用点预先算出的序号不作数。
        frame.seq = u32::try_from(self.frames.len()).map_err(|_| {
            (
                ExecError::Record("record has too many frames".to_owned()),
                false,
            )
        })?;
        let mut encoded = self.encoded(&frame)?;
        if self.payload_len + encoded.len() > MAX_PAYLOAD_BYTES as usize {
            self.compact()?;
            frame.seq = u32::try_from(self.frames.len()).map_err(|_| {
                (
                    ExecError::Record("record has too many frames".to_owned()),
                    false,
                )
            })?;
            encoded = self.encoded(&frame)?;
        }
        self.platform
            .append_record(&self.file, &encoded)
            .map_err(|error| (ExecError::from(error), false))?;
        self.payload_len += encoded.len();
        self.frames.push(frame);
        Ok(())
    }

    fn encoded(&self, frame: &Frame) -> Result<Vec<u8>, (ExecError, bool)> {
        record::encode_frame(frame).map_err(|error| {
            (
                ExecError::Record(format!("the record cannot be encoded: {error}")),
                false,
            )
        })
    }

    /// 把记录压回"意图 + 最新原像 + 最新进度"，再继续追加。
    ///
    /// 头部只认证前缀，重写前缀即可丢掉不再需要的中间进度帧；保留最新进度是
    /// 为了续跑游标不倒退，保留原像是为了表区仍可回滚。
    fn compact(&mut self) -> Result<(), (ExecError, bool)> {
        let kept = compact_frames(&self.frames);
        let encoded = record::encode(&self.body, &kept).map_err(|error| {
            (
                ExecError::Record(format!("the record cannot be compacted: {error}")),
                false,
            )
        })?;
        self.platform
            .write_record(&self.file, &encoded)
            .map_err(|error| (ExecError::from(error), false))?;
        self.payload_len = encoded.len() - HEADER_LEN;
        self.frames = kept;
        Ok(())
    }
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
    for (seq, frame) in kept.iter_mut().enumerate() {
        frame.seq = u32::try_from(seq).unwrap_or(u32::MAX);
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

/// 搬移意图帧几何快照中的目标总字节数。
pub(super) fn spec_total_bytes(spec: &[u8]) -> Option<u64> {
    diskedit_core::record::RelocationSpec::decode(spec).map(|spec| spec.disk_len)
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
}
