//! 事务：先取锁、再核对、登记原像之后才铸造写令牌，提交后才清理记录。
//!
//! 记录目录按目标身份派生，独占锁与记录文件同目录。首帧声明意图，第二帧登记
//! 本步将覆盖区间的原像；目标写完后追加提交帧并删除记录。中断时记录留在原处，
//! 由恢复流程处理。

use std::path::PathBuf;

use diskedit_core::fingerprint::Fingerprint;
use diskedit_core::record::{
    self, Frame, FrameKind, Preimage, RecordBody, frame::PREIMAGE_DIGEST_BYTES, length_generation,
};
use diskedit_core::region::Region;

use super::digest::Hasher;
use super::token::SessionId;
use super::{ExecError, Recorded};
use crate::app::observe::records::{RECORD_FILE, hex16};
use crate::platform::{Platform, StateLock};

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

/// 一次写目标字节的事务现场。
pub struct RecordSession<'a> {
    platform: &'a dyn Platform,
    file: PathBuf,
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
    /// 复用记录里最后一条意图帧的意图；没有意图帧时为 `None`。
    pending_intent: Option<Vec<u8>>,
    /// 复用记录里是否已经有表写原像。
    pending_has_preimage: bool,
    /// 接手记录与本会话累积的不可逆意图及其完成状态。
    pending_irreversible: Vec<IrreversibleIntent>,
    /// 本会话最近声明的不可逆步骤意图。
    current_intent: Option<Vec<u8>>,
    /// 复用的记录已有这么多帧。
    sequence: u32,
    registered: bool,
    /// 记录由本会话新建；续跑读到的记录为假，不能被当成"本次尚未开始"的证据。
    fresh: bool,
    /// 不可逆动作已有完成帧，续跑不得再次执行。
    completed_irreversible: bool,
}

impl<'a> RecordSession<'a> {
    /// 取目标记录目录的独占锁，并读出仍在进行中的记录（若有）。
    pub fn prepare(
        platform: &'a dyn Platform,
        identity: Fingerprint,
        total_bytes: u64,
    ) -> Result<Self, ExecError> {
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
        let mut pending = None;
        let mut pending_intent = None;
        let mut pending_has_preimage = false;
        let mut pending_irreversible = Vec::new();
        let mut sequence = 0;
        let mut fresh = true;
        let mut completed_irreversible = false;
        if let Some(bytes) =
            crate::app::observe::records::read_bytes(platform, &file).map_err(ExecError::from)?
            && !bytes.is_empty()
        {
            let decoded =
                record::decode(&bytes).map_err(|error| ExecError::Record(error.to_string()))?;
            // 记录目录按身份派生，但记录内容仍要自证归属：末帧未终结只说明"没做完"，
            // 不说明它是本目标的记录。指向别的载体时拒绝，不能把它当作本目标的原像。
            if !decoded.body.target.matches(identity) {
                return Err(ExecError::Record(
                    "the record targets a different device".to_owned(),
                ));
            }
            // 长度代次同样绑定当前载体：目标在记录写下后变长/变短，旧偏移与原像不能
            // 续写到当前长度上。
            if decoded.body.length_generation == 0
                || decoded.body.length_generation != expected_generation
            {
                return Err(ExecError::Record(
                    "the record's length generation does not match the current target".to_owned(),
                ));
            }
            let last_pending = decoded
                .frames
                .last()
                .map(|frame| !frame.kind.is_terminal())
                .unwrap_or(true);
            if !last_pending {
                return Err(ExecError::Record(
                    "the existing record has a terminal frame; run undo, replay, or release to clear it before starting another operation"
                        .to_owned(),
                ));
            }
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
            for frame in decoded.frames.iter().filter(|frame| frame.irreversible) {
                pending_irreversible.push(IrreversibleIntent {
                    intent: frame.intent.clone(),
                    completed: frame.completed,
                });
            }
            sequence = u32::try_from(decoded.frames.len())
                .map_err(|_| ExecError::Record("record has too many frames".to_owned()))?;
            fresh = false;
            // 续跑的记录可能已经带着上一次外部动作成功后的完成帧；再调
            // `complete_irreversible` 时不能追加第二个。
            completed_irreversible = decoded
                .frames
                .iter()
                .any(|frame| frame.irreversible && frame.completed);
        }
        Ok(Self {
            platform,
            file,
            _lock: lock,
            mint: Mint::new(),
            session: SessionId::next(),
            minted: Vec::new(),
            bound: identity,
            generation: expected_generation,
            pending,
            pending_intent,
            pending_has_preimage,
            pending_irreversible,
            current_intent: None,
            sequence,
            registered: false,
            fresh,
            completed_irreversible,
        })
    }

    /// 已有一条针对当前计划的未终结记录：本次从中断处继续。
    pub fn resumed(&self) -> bool {
        self.pending.is_some()
    }

    /// 已有不可逆动作完成，但事务尚未提交；调用方不能再次执行该动作。
    pub fn irreversible_completed(&self) -> bool {
        self.completed_irreversible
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
        if let Some(pending) = self.pending {
            if pending != plan_digest {
                return Err(ExecError::Record(
                    "the existing record belongs to a different plan".to_owned(),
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
            // 本步的阶段身份先落进记录：接管"有记录但还没有原像"的情形时追加一条
            // 非不可逆意图帧，下一次 prepare 按最后一条意图帧认出本步原像的归属。
            self.append_frame(FrameKind::Intent, false, false, intent.to_vec())?;
            self.append_preimage(segments)?;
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
        let frames = [
            Frame {
                seq: 0,
                kind: FrameKind::Intent,
                completed: false,
                irreversible: false,
                intent: intent.to_vec(),
                regions: Vec::new(),
            },
            Frame {
                seq: 1,
                kind: FrameKind::Preimage,
                completed: true,
                irreversible: false,
                intent: Vec::new(),
                regions: segments
                    .iter()
                    .map(|(region, before, after)| preimage(*region, before, after))
                    .collect(),
            },
        ];
        let encoded =
            record::encode(&body, &frames).map_err(|error| ExecError::Record(error.to_string()))?;
        self.platform
            .write_record(&self.file, &encoded)
            .map_err(ExecError::from)?;
        self.sequence = 2;
        // 记录此刻已经落盘：后续步骤再登记原像时，当前字节已是本事务写过的样子，
        // 必须复用这条记录，不能拿它覆盖掉更早的原像。
        self.pending = Some(plan_digest);
        self.pending_intent = Some(intent.to_vec());
        self.pending_has_preimage = true;
        self.registered = true;
        Ok(())
    }

    /// 向已有记录追加本步原像；不动记录头，也不覆盖更早的帧。
    fn append_preimage(
        &mut self,
        segments: &[(Region, Vec<u8>, Vec<u8>)],
    ) -> Result<(), ExecError> {
        let frame = Frame {
            seq: self.sequence,
            kind: FrameKind::Preimage,
            completed: true,
            irreversible: false,
            intent: Vec::new(),
            regions: segments
                .iter()
                .map(|(region, before, after)| preimage(*region, before, after))
                .collect(),
        };
        let encoded =
            record::encode_frame(&frame).map_err(|error| ExecError::Record(error.to_string()))?;
        self.platform
            .append_record(&self.file, &encoded)
            .map_err(ExecError::from)?;
        self.sequence = self
            .sequence
            .checked_add(1)
            .ok_or_else(|| ExecError::Record("the record has too many frames".to_owned()))?;
        Ok(())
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
        if let Some(pending) = self.pending {
            if pending != plan_digest {
                return Err(ExecError::Record(
                    "the existing record belongs to a different plan".to_owned(),
                ));
            }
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
            self.append_frame(FrameKind::Intent, false, true, intent.to_vec())?;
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
        let frames = [Frame {
            seq: 0,
            kind: FrameKind::Intent,
            completed: false,
            irreversible: true,
            intent: intent.to_vec(),
            regions: Vec::new(),
        }];
        let encoded =
            record::encode(&body, &frames).map_err(|error| ExecError::Record(error.to_string()))?;
        self.platform
            .write_record(&self.file, &encoded)
            .map_err(ExecError::from)?;
        self.sequence = 1;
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

    /// 外部不可逆动作成功后追加完成帧。
    ///
    /// `begin_irreversible` 落下的意图帧是 `completed:false`：中断时恢复器无法
    /// 判断外部动作是否已发生。驱动在外部动作成功后调用本方法把完成标记落盘，
    /// 恢复器据此把"已完成的不可逆步骤"与"未完成的不可逆步骤"分开。
    ///
    /// 完成帧只能出现一次：重复调用是无操作，续跑读到的记录若已带完成帧也同样
    /// 不再追加，避免同一条记录里出现多个完成帧。
    pub fn complete_irreversible(&mut self) -> Result<(), ExecError> {
        if !self.registered {
            return Err(ExecError::Record(
                "no irreversible step was declared".to_owned(),
            ));
        }
        if self.completed_irreversible {
            return Ok(());
        }
        self.append_frame(FrameKind::Progress, true, true, Vec::new())?;
        if let Some(intent) = self.current_intent.take() {
            self.pending_irreversible
                .retain(|existing| !(existing.intent == intent && !existing.completed));
        }
        self.completed_irreversible = true;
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
        self.platform
            .remove_record(&self.file)
            .map_err(ExecError::from)?;
        self.registered = false;
        self.pending = None;
        self.pending_intent = None;
        self.pending_has_preimage = false;
        self.pending_irreversible.clear();
        self.current_intent = None;
        Ok(())
    }

    /// 追加一帧并同步记录文件；头部前缀保持不变。
    fn append_frame(
        &mut self,
        kind: FrameKind,
        completed: bool,
        irreversible: bool,
        intent: Vec<u8>,
    ) -> Result<(), ExecError> {
        let frame = Frame {
            seq: self.sequence,
            kind,
            completed,
            irreversible,
            intent,
            regions: Vec::new(),
        };
        let encoded =
            record::encode_frame(&frame).map_err(|error| ExecError::Record(error.to_string()))?;
        self.platform
            .append_record(&self.file, &encoded)
            .map_err(ExecError::from)?;
        self.sequence = self
            .sequence
            .checked_add(1)
            .ok_or_else(|| ExecError::Record("record has too many frames".to_owned()))?;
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

    /// 追加提交帧、落盘并删除记录。
    ///
    /// 终态帧追加在记录末尾并同步；删除记录前崩溃时，盘上仍是一条带终态帧的
    /// 完整前缀，恢复器据此报已提交并只需清理。终态帧与清理各自失败，返回三态
    /// 而不是布尔：调用方据此区分"未收尾"与"已提交但记录未清理"。
    pub(crate) fn commit(&mut self) -> Commit {
        if !self.registered {
            return Commit::Unfinished(ExecError::Record("no preimage was registered".to_owned()));
        }
        if let Err(error) = self.append_frame(FrameKind::Committed, true, false, Vec::new()) {
            return Commit::Unfinished(error);
        }
        match self.platform.remove_record(&self.file) {
            Ok(()) => Commit::Clean,
            Err(error) => Commit::RecordLeft(ExecError::from(error)),
        }
    }

    fn identity(&self) -> Fingerprint {
        self.bound
    }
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
    use crate::platform::testing::{FakePlatform, IDENTITY};

    /// 测试里记录会话看到的目标总字节数。
    const TOTAL_BYTES: u64 = 1 << 20;

    /// 搬移会话写入意图帧的几何规格；目标大小与 `TOTAL_BYTES` 一致。
    fn relocation_spec() -> Vec<u8> {
        diskedit_core::record::RelocationSpec {
            resumable: true,
            source_lba: 2048,
            sectors: 4096,
            dest_lba: 8192,
            chunk: 64,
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
            error.to_string().contains("different plan"),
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
        second.complete_irreversible().expect("完成标记应落盘");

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
        session.complete_irreversible().expect("完成标记应落盘");
        let after_first = memory.bytes();

        session
            .complete_irreversible()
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
        first.complete_irreversible().expect("完成标记应落盘");
        drop(first);

        let mut second =
            RecordSession::prepare(&memory, IDENTITY, TOTAL_BYTES).expect("准备应成立");
        assert!(second.resumed(), "完成帧仍在记录里，应判为续跑");
        second
            .begin_irreversible(plan, b"filesystem")
            .expect("同计划续跑应被接受");
        second
            .complete_irreversible()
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
    fn checkpoints_append_frames_instead_of_rewriting_the_record() {
        // 每次 checkpoint 只写一帧；若退回"整条重写"，累计字节会随帧数平方增长。
        let memory = Memory::default();
        let (mut session, _) =
            RelocateSession::prepare(&memory, IDENTITY, [0x66u8; 32], &relocation_spec())
                .expect("准备应成立");
        let baseline = memory.state_bytes();
        let checkpoints = 64u64;
        for cursor in 0..checkpoints {
            session
                .checkpoint(cursor, [0xCD; 16])
                .expect("进度帧应落盘");
        }
        let written = memory.state_bytes() - baseline;
        assert!(
            written < usize::try_from(checkpoints).expect("可表示") * 128,
            "追加应随帧数线性增长，实际写入 {written} 字节"
        );
    }

    #[test]
    fn a_commit_whose_terminal_frame_is_lost_is_unfinished_not_clean() {
        let memory = Memory::default();
        let (mut session, _) =
            RelocateSession::prepare(&memory, IDENTITY, [0x44u8; 32], &relocation_spec())
                .expect("准备应成立");
        memory.fail_next_append.store(true, Ordering::SeqCst);
        assert!(
            matches!(session.commit(), Commit::Unfinished(_)),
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
            matches!(session.commit(), Commit::RecordLeft(_)),
            "终态帧已落盘、记录未清理是第三种结果"
        );
        let total = super::relocate_session::spec_total_bytes(&relocation_spec())
            .expect("规格携带目标大小");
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
        assert!(matches!(session.commit(), Commit::Clean));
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
        first.checkpoint(3, [0xAB; 16]).expect("进度帧应落盘");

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
            matches!(session.commit(), Commit::RecordLeft(_)),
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
        memory.fail_next_append.store(true, Ordering::SeqCst);
        assert!(
            matches!(session.commit(), Commit::Unfinished(_)),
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
        assert!(matches!(session.commit(), Commit::Clean));
        assert!(!memory.has_record(), "提交成功后记录应被清理");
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
}
