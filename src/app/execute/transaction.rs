use diskedit_core::record::{self, Frame, FrameKind, Preimage, frame::PREIMAGE_DIGEST_BYTES};
use diskedit_core::region::Region;

use super::ExecError;
use super::digest::Hasher;
use super::undo::{RecordedWrite, read_exact};
use crate::platform::TargetHandle;

mod session;
pub(crate) use session::{DiscardOutcome, RecordSession, RecordWithdrawn};

mod relocate_session;
pub(crate) use relocate_session::Session as RelocateSession;

/// 提交结果。
///
/// 提交由两步组成：先写终态帧，再删除记录。两步各自会失败，失败后的盘面状态
/// 不同，因此结果保留三种终态；走到提交时目标字节必然已经写过（本次或上一次
/// 运行），任何一步失败都要按"已写、待恢复"报告，不能报"未写"。
pub(crate) enum Commit {
    /// 终态帧已落盘且记录已清理。
    Clean,
    /// 终态帧已落盘，记录未清理：事务已提交，只剩清理。
    RecordLeft(ExecError),
    /// 终态帧未落盘：事务未收尾，盘上仍是不带终态帧的记录。
    Unfinished(ExecError),
}

impl Commit {
    /// 未收尾的两种失败都交回执行器的失败归档；走到提交时目标可能已写的暴露
    /// 已由本次执行的写入阶段记录，绝不报"未写"。
    pub(crate) fn settle(self) -> Result<(), ExecError> {
        match self {
            Self::Clean => Ok(()),
            Self::RecordLeft(error) | Self::Unfinished(error) => Err(error),
        }
    }
}

/// 搬迁记录的检查点压实阈值：超过这个帧数后，在下一次编码前压实。
///
/// 续跑只需要首条意图、最新表原像与最新进度；较早的进度帧不参与恢复判定。
/// 32 帧把完整记录重写的字节量和状态盘写入放大限制在有界范围内，最新游标
/// 仍随记录保留。
const MAX_CHECKPOINT_FRAMES: usize = 32;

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

/// 新帧使用序列中的下一个序号，并经过唯一的连续性与终态检查。
fn push_next(frames: &mut Vec<Frame>, mut frame: Frame) -> Result<(), ExecError> {
    frame.seq = u32::try_from(frames.len())
        .map_err(|_| ExecError::Record("record has too many frames".to_owned()))?;
    record::push_frame(frames, frame).map_err(|error| {
        ExecError::Record(format!("the record frame sequence is invalid: {error}"))
    })
}

/// 已有帧超过主动阈值时先压实，再接入唯一的新帧。
fn frames_for_encoding(existing: &[Frame], new_frame: Frame) -> Result<Vec<Frame>, ExecError> {
    let mut frames = if existing.len() > MAX_CHECKPOINT_FRAMES {
        compact_frames(existing)
    } else {
        existing.to_vec()
    };
    push_next(&mut frames, new_frame)?;
    Ok(frames)
}

/// 压实后的帧集合：保留开头的连续意图帧、最新原像帧与最新进度帧，并重排序号。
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
    use std::path::PathBuf;
    use std::sync::atomic::Ordering;

    use diskedit_core::record::{
        self, Disposition, Frame, FrameKind, RecordBody, RecoveryExpectation, length_generation,
        recover,
    };

    use super::*;
    use crate::app::execute::attempt::{ExecutionAttempt, Exposure};
    use crate::app::execute::token::SessionId;
    use crate::app::execute::{ExecError, Recorded, TargetDurable};
    use crate::app::observe::records::{RECORD_FILE, hex16};
    use crate::platform::TargetIo;
    use crate::platform::testing::{FakePlatform, IDENTITY};

    fn attempt() -> ExecutionAttempt {
        ExecutionAttempt::for_test()
    }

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
        let mut session = RecordSession::prepare(&memory, IDENTITY, TOTAL_BYTES, &mut attempt())
            .expect("准备应成立");
        session
            .register_tagged(
                &mut attempt(),
                plan,
                record::WRITE_TABLE_INTENT,
                &segments(region, original.clone(), written.clone()),
            )
            .expect("首次登记应成立");
        let first = memory.bytes();

        session
            .register_tagged(
                &mut attempt(),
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
        let mut session = RecordSession::prepare(&memory, IDENTITY, TOTAL_BYTES, &mut attempt())
            .expect("准备应成立");
        session
            .register_tagged(
                &mut attempt(),
                [0x11u8; 32],
                record::WRITE_TABLE_INTENT,
                &segments(region, vec![0xAA; 512], vec![0xBB; 512]),
            )
            .expect("首次登记应成立");
        let error = session
            .register_tagged(
                &mut attempt(),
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
        let mut first = RecordSession::prepare(&memory, IDENTITY, TOTAL_BYTES, &mut attempt())
            .expect("准备应成立");
        assert!(!first.resumed(), "还没有记录时不是续跑");
        first
            .begin_irreversible(&mut attempt(), plan, b"make-filesystem")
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
        let mut second = RecordSession::prepare(&memory, IDENTITY, TOTAL_BYTES, &mut attempt())
            .expect("准备应成立");
        assert!(second.resumed(), "续跑必须从记录认出未完成的不可逆阶段");
        second
            .begin_irreversible(&mut attempt(), plan, b"make-filesystem")
            .expect("同计划续跑应被接受");
        second
            .complete_irreversible(&mut attempt(), &TargetDurable::for_test())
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
        let mut session = RecordSession::prepare(&memory, IDENTITY, TOTAL_BYTES, &mut attempt())
            .expect("准备应成立");
        session
            .begin_irreversible(&mut attempt(), plan, b"filesystem")
            .expect("不可逆意图应落盘");
        session
            .complete_irreversible(&mut attempt(), &TargetDurable::for_test())
            .expect("完成标记应落盘");
        let after_first = memory.bytes();

        session
            .complete_irreversible(&mut attempt(), &TargetDurable::for_test())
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
        let mut first = RecordSession::prepare(&memory, IDENTITY, TOTAL_BYTES, &mut attempt())
            .expect("准备应成立");
        first
            .begin_irreversible(&mut attempt(), plan, b"filesystem")
            .expect("不可逆意图应落盘");
        first
            .complete_irreversible(&mut attempt(), &TargetDurable::for_test())
            .expect("完成标记应落盘");
        drop(first);

        let mut second = RecordSession::prepare(&memory, IDENTITY, TOTAL_BYTES, &mut attempt())
            .expect("准备应成立");
        assert!(second.resumed(), "完成帧仍在记录里，应判为续跑");
        second
            .begin_irreversible(&mut attempt(), plan, b"filesystem")
            .expect("同计划续跑应被接受");
        second
            .complete_irreversible(&mut attempt(), &TargetDurable::for_test())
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
        let mut session = RecordSession::prepare(&memory, IDENTITY, TOTAL_BYTES, &mut attempt())
            .expect("准备应成立");
        assert!(!session.resumed());
        session
            .begin_irreversible(&mut attempt(), plan, b"filesystem")
            .expect("不可逆意图应落盘");
        assert!(!memory.bytes().is_empty(), "意图帧应已落盘");

        let outcome = session.discard_unstarted().expect("本会话的意图帧应能撤回");
        assert!(
            matches!(outcome, DiscardOutcome::Withdrawn(_)),
            "新建记录撤回应返回撤回凭据：{outcome:?}"
        );
        assert!(!session.resumed(), "撤回后 resumed() 必须为假");
        assert!(!session.adopted(), "撤回后 adopted() 必须为假");
        assert!(!session.table_registered());
        assert!(matches!(
            session.discard_unstarted(),
            Ok(DiscardOutcome::KeptExisting)
        ));
        assert!(!memory.has_record(), "撤回后记录位置应回到'没有记录'");
    }

    #[test]
    fn a_resumed_intent_is_left_for_recovery_not_withdrawn() {
        // 续跑会话读到的记录来自上一次可能已经动过目标的执行：撤回它等于把"别人
        // 是否已写"的证据丢掉。discard_unstarted 必须原样留记录，交给恢复流程。
        let memory = Memory::default();
        let plan = [0x37u8; 32];
        let mut first = RecordSession::prepare(&memory, IDENTITY, TOTAL_BYTES, &mut attempt())
            .expect("准备应成立");
        first
            .begin_irreversible(&mut attempt(), plan, b"filesystem")
            .expect("不可逆意图应落盘");
        drop(first);

        let mut second = RecordSession::prepare(&memory, IDENTITY, TOTAL_BYTES, &mut attempt())
            .expect("准备应成立");
        assert!(second.resumed(), "未终结的意图帧应判为续跑");
        second
            .begin_irreversible(&mut attempt(), plan, b"filesystem")
            .expect("同计划续跑应被接受");

        assert!(matches!(
            second.discard_unstarted(),
            Ok(DiscardOutcome::KeptExisting)
        ));
        assert!(
            second.adopted() && second.resumed(),
            "接手状态不得因拒绝撤回改变"
        );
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
        let (mut session, _) = RelocateSession::prepare(
            &memory,
            IDENTITY,
            [0x66u8; 32],
            &relocation_spec(),
            &mut attempt(),
        )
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
                .checkpoint(
                    &mut attempt(),
                    &TargetDurable::for_test(),
                    cursor,
                    [0xCD; 16],
                )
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
            session.commit(&mut attempt(), &TargetDurable::for_test()),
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
        let (mut session, _) = RelocateSession::prepare(
            &memory,
            IDENTITY,
            [0x44u8; 32],
            &relocation_spec(),
            &mut attempt(),
        )
        .expect("准备应成立");
        memory.fail_next_write.store(true, Ordering::SeqCst);
        assert!(
            matches!(
                session.commit(&mut attempt(), &TargetDurable::for_test()),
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
        let (mut session, _) = RelocateSession::prepare(
            &memory,
            IDENTITY,
            [0x44u8; 32],
            &relocation_spec(),
            &mut attempt(),
        )
        .expect("准备应成立");
        memory.fail_next_remove.store(true, Ordering::SeqCst);
        assert!(
            matches!(
                session.commit(&mut attempt(), &TargetDurable::for_test()),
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
        let (mut session, _) = RelocateSession::prepare(
            &memory,
            IDENTITY,
            [0x44u8; 32],
            &relocation_spec(),
            &mut attempt(),
        )
        .expect("准备应成立");
        assert!(matches!(
            session.commit(&mut attempt(), &TargetDurable::for_test()),
            Commit::Clean
        ));
        assert!(!memory.has_record(), "提交成功后记录应被清理");
    }

    #[test]
    fn clean_commit_clears_all_derived_queries_and_refuses_second_commit() {
        let memory = Memory::default();
        let region = Region::sized(0, 512).expect("区间");
        let mut attempt = ExecutionAttempt::for_test();
        let mut session = RecordSession::prepare(&memory, IDENTITY, TOTAL_BYTES, &mut attempt)
            .expect("准备应成立");
        session
            .register_tagged(
                &mut attempt,
                [0x11u8; 32],
                record::WRITE_TABLE_INTENT,
                &segments(region, vec![0xAA; 512], vec![0xBB; 512]),
            )
            .expect("登记应成立");
        assert!(session.resumed() && session.table_registered() && !session.adopted());
        assert!(matches!(
            session.commit(&mut attempt, &TargetDurable::for_test()),
            Commit::Clean
        ));
        assert!(!session.resumed(), "Clean 提交后 resumed 不得残留为真");
        assert!(!session.adopted());
        assert!(!session.table_registered());
        assert!(!session.irreversible_completed());
        assert!(matches!(
            session.discard_unstarted(),
            Ok(DiscardOutcome::KeptExisting)
        ));
        assert!(matches!(
            session.commit(&mut attempt, &TargetDurable::for_test()),
            Commit::Unfinished(_)
        ));
        assert!(!memory.has_record(), "重复提交不得重新落盘记录");
    }

    #[test]
    fn unwritten_fresh_session_discards_as_not_persisted() {
        let memory = Memory::default();
        let mut session = RecordSession::prepare(
            &memory,
            IDENTITY,
            TOTAL_BYTES,
            &mut ExecutionAttempt::for_test(),
        )
        .expect("准备应成立");
        assert!(matches!(
            session.discard_unstarted(),
            Ok(DiscardOutcome::NotPersisted)
        ));
        assert!(!session.resumed());
    }

    #[test]
    fn every_record_write_point_advances_attempt_exposure() {
        use crate::app::execute::attempt::Exposure;
        use crate::app::execute::{ExecutionState, FailureKind};

        // 1. 空会话写临时文件失败（替换前失败）：记录确定未落盘，保持写前暴露并报未写。
        {
            let memory = Memory::default();
            let mut attempt = ExecutionAttempt::for_test();
            let mut session = RecordSession::prepare(&memory, IDENTITY, TOTAL_BYTES, &mut attempt)
                .expect("准备应成立");
            memory.fail_next_write.store(true, Ordering::SeqCst);
            let failed = session.begin_irreversible(&mut attempt, [0x33; 32], b"step");
            assert!(failed.is_err());
            assert_eq!(attempt.exposure(), Exposure::BeforeWrite);
            assert!(!memory.has_record());
            let outcome = attempt.fail(ExecError::Platform(
                crate::platform::PlatformError::not_applicable("tool did not run"),
            ));
            assert_eq!(outcome.state(), ExecutionState::Unwritten);
            assert_eq!(outcome.failure(), Some(FailureKind::FailedBeforeWrite));
        }

        // 重试写成功：会话在同一写点推进尝试暴露，后续失败归档待恢复。
        {
            let memory = Memory::default();
            let mut attempt = ExecutionAttempt::for_test();
            let mut session = RecordSession::prepare(&memory, IDENTITY, TOTAL_BYTES, &mut attempt)
                .expect("准备应成立");
            session
                .begin_irreversible(&mut attempt, [0x33; 32], b"step")
                .expect("重试应落盘");
            assert_eq!(attempt.exposure(), Exposure::RecordDurable);
            let outcome = attempt.fail(ExecError::Platform(
                crate::platform::PlatformError::not_applicable("external tool failed before exec"),
            ));
            assert_eq!(outcome.state(), ExecutionState::NeedsRecovery);
            assert_eq!(outcome.failure(), Some(FailureKind::NeedsRecovery));
        }
    }

    #[test]
    fn checkpoint_and_relocation_prepare_sync_attempt_without_manual_calls() {
        let memory = Memory::default();
        let mut attempt = ExecutionAttempt::for_test();
        let (mut session, _) = RelocateSession::prepare(
            &memory,
            IDENTITY,
            [0x66; 32],
            &relocation_spec(),
            &mut attempt,
        )
        .expect("搬迁准备应成立");
        assert_eq!(attempt.exposure(), Exposure::RecordDurable);
        session
            .checkpoint(&mut attempt, &TargetDurable::for_test(), 1, [0xCD; 16])
            .expect("进度帧应落盘");
        assert_eq!(attempt.exposure(), Exposure::RecordDurable);
        assert!(!memory.files.lock().unwrap().is_empty());
    }

    #[test]
    fn a_checkpointed_cursor_survives_a_new_session() {
        let memory = Memory::default();
        let plan = [0x55u8; 32];
        let spec = &relocation_spec();
        let (mut first, resume) =
            RelocateSession::prepare(&memory, IDENTITY, plan, spec, &mut attempt())
                .expect("准备应成立");
        assert_eq!(resume, None, "没有进度时从头开始");
        first
            .checkpoint(&mut attempt(), &TargetDurable::for_test(), 3, [0xAB; 16])
            .expect("进度帧应落盘");

        // 会话随进程消失，只剩下记录字节。
        drop(first);
        let (_second, resume) =
            RelocateSession::prepare(&memory, IDENTITY, plan, spec, &mut attempt())
                .expect("准备应成立");
        assert_eq!(
            resume,
            Some((3, [0xAB; 16])),
            "块游标与已写前缀摘要必须随记录落盘，而不是只留在会话里"
        );
    }

    #[test]
    fn a_step_cannot_mint_a_second_write_token() {
        let memory = Memory::default();
        let mut session = RecordSession::prepare(&memory, IDENTITY, TOTAL_BYTES, &mut attempt())
            .expect("记录会话");
        let region = Region::sized(0, 512).expect("区间");
        session
            .token(7, &[region])
            .expect_err("未落盘登记可写记录前不得铸造写令牌");
        session
            .begin_irreversible(&mut attempt(), [0x42; 32], b"token-step")
            .expect("先落不可逆意图记录");
        session.token(7, &[region]).expect("首枚令牌");
        let error = session
            .token(7, &[region])
            .expect_err("同一步骤不能铸第二枚令牌，重放没有令牌可用");
        assert!(
            error.to_string().contains("already spent"),
            "实际错误：{error}"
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
        let mut session = RecordSession::prepare(&memory, IDENTITY, TOTAL_BYTES, &mut attempt())
            .expect("准备应成立");
        session
            .register_tagged(
                &mut attempt(),
                [0x11u8; 32],
                record::WRITE_TABLE_INTENT,
                &segments(region, vec![0xAA; 512], vec![0xBB; 512]),
            )
            .expect("登记应成立");
        memory.fail_next_remove.store(true, Ordering::SeqCst);
        assert!(
            matches!(
                session.commit(&mut attempt(), &TargetDurable::for_test()),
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
        let mut session = RecordSession::prepare(&memory, IDENTITY, TOTAL_BYTES, &mut attempt())
            .expect("准备应成立");
        session
            .register_tagged(
                &mut attempt(),
                [0x11u8; 32],
                record::WRITE_TABLE_INTENT,
                &segments(region, vec![0xAA; 512], vec![0xBB; 512]),
            )
            .expect("登记应成立");
        memory.fail_next_write.store(true, Ordering::SeqCst);
        assert!(
            matches!(
                session.commit(&mut attempt(), &TargetDurable::for_test()),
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
        let mut session = RecordSession::prepare(&memory, IDENTITY, TOTAL_BYTES, &mut attempt())
            .expect("准备应成立");
        session
            .register_tagged(
                &mut attempt(),
                [0x11u8; 32],
                record::WRITE_TABLE_INTENT,
                &segments(region, vec![0xAA; 512], vec![0xBB; 512]),
            )
            .expect("登记应成立");
        assert!(matches!(
            session.commit(&mut attempt(), &TargetDurable::for_test()),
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
                    RecordSession::prepare(&memory, IDENTITY, TOTAL_BYTES, &mut attempt())
                        .expect("首次准备");
                first
                    .register_tagged(
                        &mut attempt(),
                        plan,
                        record::WRITE_TABLE_INTENT,
                        &segments(region, before.clone(), after.clone()),
                    )
                    .expect("首次登记");
            }
            memory.target.as_ref().expect("目标").lock().unwrap()[..current.len()]
                .copy_from_slice(&current);
            let mut resumed =
                RecordSession::prepare(&memory, IDENTITY, TOTAL_BYTES, &mut attempt())
                    .expect("续跑准备");
            resumed
                .register_tagged(
                    &mut attempt(),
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
            let mut first = RecordSession::prepare(&memory, IDENTITY, TOTAL_BYTES, &mut attempt())
                .expect("首次准备");
            first
                .register_tagged(
                    &mut attempt(),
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
        let mut resumed = RecordSession::prepare(&memory, IDENTITY, TOTAL_BYTES, &mut attempt())
            .expect("续跑准备");
        resumed
            .register_tagged(
                &mut attempt(),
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
            let mut first = RecordSession::prepare(&memory, IDENTITY, TOTAL_BYTES, &mut attempt())
                .expect("首次准备");
            first
                .register_tagged(
                    &mut attempt(),
                    plan,
                    record::WRITE_TABLE_INTENT,
                    &segments(region, before.clone(), recorded_after),
                )
                .expect("首次登记");
        }
        let recorded = memory.bytes();
        let mut resumed = RecordSession::prepare(&memory, IDENTITY, TOTAL_BYTES, &mut attempt())
            .expect("续跑准备");
        resumed
            .register_tagged(
                &mut attempt(),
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
                &mut attempt(),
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
        let result = RecordSession::prepare(&memory, IDENTITY, TOTAL_BYTES, &mut attempt());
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
        let result = RelocateSession::prepare(&memory, IDENTITY, plan, spec, &mut attempt());
        assert!(result.is_err(), "另一长度载体的搬移记录不得续跑");
    }

    #[test]
    fn an_unstarted_intent_that_cannot_be_withdrawn_reports_the_removal_failure() {
        let plan = [0x38u8; 32];
        for uncertain in [false, true] {
            let memory = Memory::default();
            let mut session =
                RecordSession::prepare(&memory, IDENTITY, TOTAL_BYTES, &mut attempt())
                    .expect("准备应成立");
            session
                .begin_irreversible(&mut attempt(), plan, b"filesystem")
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
            let error = RecordSession::prepare(&memory, IDENTITY, TOTAL_BYTES, &mut attempt())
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
        let mut session = RecordSession::prepare(&memory, IDENTITY, TOTAL_BYTES, &mut attempt())
            .expect("准备应成立");

        session
            .begin_irreversible(&mut attempt(), body.plan_digest, b"step-two")
            .expect("第二步应被识别");
        assert!(
            !session.irreversible_completed(),
            "第一步的完成帧不得把未执行的第二步算作已完成"
        );
        session
            .complete_irreversible(&mut attempt(), &TargetDurable::for_test())
            .expect("第二步完成帧应可写入");
        assert!(session.irreversible_completed());
        let decoded = record::decode(&memory.bytes()).expect("记录应可解码");
        assert_eq!(decoded.frames.len(), 4, "只追加第二步的完成帧");

        session
            .begin_irreversible(&mut attempt(), body.plan_digest, b"step-one")
            .expect("第一步意图仍可识别");
        assert!(
            session.irreversible_completed(),
            "已完成的第一步按自身意图判为已完成"
        );
    }

    #[test]
    fn irreversible_evidence_rides_with_the_intent_and_is_read_only_from_an_adopted_record() {
        let memory = Memory::default();
        let plan = [0x71u8; 32];
        let evidence = b"lvm-pv-baseline-v1:payload".to_vec();
        let mut session = RecordSession::prepare(&memory, IDENTITY, TOTAL_BYTES, &mut attempt())
            .expect("准备应成立");
        session
            .begin_irreversible_with_evidence(&mut attempt(), plan, b"lvm-pv", &evidence)
            .expect("意图与证据应一起落盘");
        assert!(
            session.recorded_progress(b"lvm-pv-baseline-v1:").is_none(),
            "本次新写的证据不算接手的记录基线"
        );
        let bytes = memory.bytes();
        let decoded = record::decode(&bytes).expect("记录应可解码");
        assert_eq!(decoded.frames.len(), 2, "首建记录一次写入意图与证据帧");
        assert_eq!(decoded.frames[0].kind, FrameKind::Intent);
        assert!(decoded.frames[0].irreversible && !decoded.frames[0].completed);
        assert_eq!(decoded.frames[1].kind, FrameKind::Progress);
        assert!(decoded.frames[1].irreversible && !decoded.frames[1].completed);
        assert_eq!(decoded.frames[1].intent, evidence);
        assert_eq!(
            recover(&bytes, RecoveryExpectation::new(IDENTITY, TOTAL_BYTES)),
            Disposition::Restore {
                frames: decoded.frames.clone()
            },
            "证据帧不改变不可逆未完成记录的恢复分类"
        );

        // 重启后接手同一记录：证据可从接手帧读出；再次声明同意图不重复追加证据。
        let mut resumed = RecordSession::prepare(&memory, IDENTITY, TOTAL_BYTES, &mut attempt())
            .expect("续跑准备应成立");
        assert_eq!(
            resumed.recorded_progress(b"lvm-pv-baseline-v1:"),
            Some(b"payload".as_slice())
        );
        resumed
            .begin_irreversible_with_evidence(&mut attempt(), plan, b"lvm-pv", &evidence)
            .expect("同意图续跑应复用记录");
        let decoded = record::decode(&memory.bytes()).expect("记录应可解码");
        assert_eq!(decoded.frames.len(), 2, "已有证据不得重复追加");
        assert!(!resumed.irreversible_completed());
        resumed
            .complete_irreversible(&mut attempt(), &TargetDurable::for_test())
            .expect("完成帧应可写入");
        assert!(resumed.irreversible_completed());
        let after = record::decode(&memory.bytes()).expect("记录应可解码");
        assert_eq!(after.frames.len(), 3);
        assert_eq!(after.frames[2].kind, FrameKind::Progress);
        assert!(after.frames[2].completed && after.frames[2].intent.is_empty());
    }

    #[test]
    fn an_unadopted_intent_without_evidence_frame_stays_evidence_free_on_resume() {
        let memory = Memory::default();
        let plan = [0x72u8; 32];
        let mut session = RecordSession::prepare(&memory, IDENTITY, TOTAL_BYTES, &mut attempt())
            .expect("准备应成立");
        session
            .begin_irreversible(&mut attempt(), plan, b"lvm-pv")
            .expect("不带证据帧的意图可写入");
        let bytes = memory.bytes();
        let decoded = record::decode(&bytes).expect("记录应可解码");
        assert_eq!(decoded.frames.len(), 1, "未带证据的记录只有意图帧");
        assert_eq!(
            recover(&bytes, RecoveryExpectation::new(IDENTITY, TOTAL_BYTES)),
            Disposition::Restore {
                frames: decoded.frames
            }
        );
        let mut resumed = RecordSession::prepare(&memory, IDENTITY, TOTAL_BYTES, &mut attempt())
            .expect("无证据记录可接手");
        assert_eq!(
            resumed.recorded_progress(b"lvm-pv-baseline-v1:"),
            None,
            "没有基线证据帧时不得折成默认基线"
        );
        resumed
            .begin_irreversible_with_evidence(&mut attempt(), plan, b"lvm-pv", b"tag:value")
            .expect("同意图重新声明应被接受");
        let updated = record::decode(&memory.bytes()).expect("记录仍可解码");
        assert_eq!(
            updated.frames.len(),
            1,
            "证据只在意图首次登记时原子写入；接手无证据意图不得事后追加证据帧"
        );
        assert_eq!(
            resumed.recorded_progress(b"lvm-pv-baseline-v1:"),
            None,
            "本会话刚接手时仍不应把记录当成带基线证据"
        );
    }

    #[test]
    fn a_stage_handoff_keeps_the_same_content_steps_evidence() {
        let memory = Memory::default();
        let plan = [0x73u8; 32];
        let region = Region::sized(0, 512).expect("区间");
        let mut resumed = RecordSession::prepare(&memory, IDENTITY, TOTAL_BYTES, &mut attempt())
            .expect("准备应成立");
        resumed
            .begin_irreversible_with_evidence(&mut attempt(), plan, b"lvm-pv", b"tag:value")
            .expect("证据应落盘");
        let mut table = RecordSession::prepare(&memory, IDENTITY, TOTAL_BYTES, &mut attempt())
            .expect("表阶段应接手");
        table
            .register_tagged(
                &mut attempt(),
                plan,
                record::WRITE_TABLE_INTENT,
                &segments(region, vec![0xAA; 512], vec![0xBB; 512]),
            )
            .expect("表步应可登记");
        table
            .commit_stage_handoff(&mut attempt(), b"lvm-pv")
            .expect("阶段交接应成立");
        let decoded = record::decode(&memory.bytes()).expect("记录应可解码");
        assert_eq!(decoded.frames.len(), 2, "{:?}", decoded.frames);
        assert!(decoded.frames[0].irreversible && decoded.frames[0].intent == b"lvm-pv");
        assert_eq!(decoded.frames[1].kind, FrameKind::Progress);
        assert_eq!(decoded.frames[1].intent, b"tag:value".to_vec());
        let again = RecordSession::prepare(&memory, IDENTITY, TOTAL_BYTES, &mut attempt())
            .expect("续跑准备应成立");
        assert_eq!(
            again.recorded_progress(b"tag:"),
            Some(b"value".as_slice()),
            "阶段交接后同一内容步骤的基线证据必须仍可读"
        );
    }

    #[test]
    fn stage_handoff_persists_a_non_irreversible_content_placeholder() {
        let memory = Memory::default();
        let plan = [0x74u8; 32];
        let region = Region::sized(0, 512).expect("区间");
        let mut table = RecordSession::prepare(&memory, IDENTITY, TOTAL_BYTES, &mut attempt())
            .expect("准备应成立");
        table
            .register_tagged(
                &mut attempt(),
                plan,
                record::WRITE_TABLE_INTENT,
                &segments(region, vec![0xAA; 512], vec![0xBB; 512]),
            )
            .expect("表步应可登记");
        table
            .commit_stage_handoff(&mut attempt(), b"bound-content-intent")
            .expect("阶段交接应成立");

        let decoded = record::decode(&memory.bytes()).expect("交接记录可解码");
        let placeholders: Vec<_> = decoded
            .frames
            .iter()
            .filter(|frame| {
                frame.kind == FrameKind::Intent && frame.intent == b"bound-content-intent"
            })
            .collect();
        assert_eq!(placeholders.len(), 1, "{:?}", decoded.frames);
        assert!(
            !placeholders[0].irreversible,
            "交接落盘的内容占位必须是非不可逆意图：{:?}",
            placeholders[0]
        );
        assert!(
            decoded
                .frames
                .iter()
                .all(|frame| !(frame.kind == FrameKind::Intent && frame.irreversible)),
            "内容工具未启动前盘上不得有不可逆内容 Intent：{:?}",
            decoded.frames
        );
    }

    #[test]
    fn a_placeholder_is_replaced_by_one_atomic_irreversible_intent_and_evidence_write() {
        let memory = Memory::default();
        let plan = [0x75u8; 32];
        let body = RecordBody {
            target: IDENTITY,
            length_generation: length_generation(TOTAL_BYTES),
            plan_digest: plan,
        };
        let placeholder = Frame {
            seq: 0,
            kind: FrameKind::Intent,
            completed: false,
            irreversible: false,
            intent: b"lvm-pv".to_vec(),
            regions: Vec::new(),
        };
        let initial = record::encode(&body, &[placeholder]).expect("占位记录可编码");
        crate::platform::RecordStore::write_record(&memory, &record_path(), &initial)
            .expect("写入占位记录");
        memory.events.lock().unwrap().clear();

        let mut session = RecordSession::prepare(&memory, IDENTITY, TOTAL_BYTES, &mut attempt())
            .expect("接手占位记录应成立");
        assert!(session.adopted());
        session
            .begin_irreversible_with_evidence(
                &mut attempt(),
                plan,
                b"lvm-pv",
                b"lvm-pv-baseline-v1:evidence",
            )
            .expect("占位原子升级为不可逆意图与基线");

        let decoded = record::decode(&memory.bytes()).expect("升级后记录可解码");
        assert_eq!(decoded.frames.len(), 2, "{:?}", decoded.frames);
        assert_eq!(decoded.frames[0].kind, FrameKind::Intent);
        assert!(decoded.frames[0].irreversible);
        assert_eq!(decoded.frames[0].intent, b"lvm-pv");
        assert_eq!(decoded.frames[1].kind, FrameKind::Progress);
        assert!(decoded.frames[1].irreversible && !decoded.frames[1].completed);
        assert_eq!(decoded.frames[1].intent, b"lvm-pv-baseline-v1:evidence");
        let writes = memory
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
        assert_eq!(writes, 1, "占位升级只能产生一次整文件替换写入");

        drop(session);
        let mut resumed = RecordSession::prepare(&memory, IDENTITY, TOTAL_BYTES, &mut attempt())
            .expect("跨进程接手升级后记录应成立");
        assert_eq!(
            resumed.recorded_progress(b"lvm-pv-baseline-v1:"),
            Some(b"evidence".as_slice())
        );
        let before = memory.bytes();
        resumed
            .begin_irreversible_with_evidence(
                &mut attempt(),
                plan,
                b"lvm-pv",
                b"lvm-pv-baseline-v1:other",
            )
            .expect("已有基线的不可逆意图重复声明幂等");
        assert_eq!(memory.bytes(), before, "已落盘基线不得被事后改写");
    }
}
