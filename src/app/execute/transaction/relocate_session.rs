//! 搬移/复制的记录现场。
//!
//! 搬迁记录带逐块进度游标与帧压实；会话状态、令牌铸造、帧写入与提交终态
//! 全部由 [`super::RecordSession`] 单一推进，这里只做薄委托。

use diskedit_core::fingerprint::Fingerprint;
use diskedit_core::record::Preimage;
use diskedit_core::region::Region;

use super::RecordSession;
use crate::app::execute::attempt::ExecutionAttempt;
use crate::app::execute::token::SessionId;
use crate::app::execute::{ExecError, Recorded, TargetDurable};
use crate::platform::{Platform, TargetHandle};

/// 可续跑游标：已写块数与已写前缀摘要。
type ResumePoint = (u64, [u8; 16]);

/// 一次搬移/复制的记录现场：全部状态推进委托给统一的记录会话。
pub(crate) struct Session<'a> {
    inner: RecordSession<'a>,
}

impl<'a> Session<'a> {
    /// 按已确认计划取锁并续跑：确认时绑定的记录必须仍是锁内读到的那一份。
    pub(crate) fn prepare_for_plan(
        platform: &'a dyn Platform,
        target: &std::path::Path,
        plan: &crate::app::decide::ConfirmedPlan,
        spec: &[u8],
        attempt: &mut ExecutionAttempt,
    ) -> Result<(Self, Option<ResumePoint>), ExecError> {
        let (inner, resume) =
            RecordSession::prepare_relocation_for_plan(platform, target, plan, spec, attempt)?;
        Ok((Self { inner }, resume))
    }

    pub(crate) fn token(&mut self, step: u64, regions: &[Region]) -> Result<Recorded, ExecError> {
        self.inner.token(step, regions)
    }

    pub(crate) const fn id(&self) -> SessionId {
        self.inner.id()
    }

    /// 本会话绑定的目标身份；写通道据此与闸凭据对账。
    pub(crate) fn bound_identity(&self) -> Fingerprint {
        self.inner.bound_identity()
    }

    pub(crate) fn table_registered(&self) -> bool {
        self.inner.table_registered()
    }

    /// 本会话接手了可用于核对当前表字节的非空原像。
    pub(crate) fn has_resumed_table_preimage(&self) -> bool {
        self.inner.has_resumed_table_preimage()
    }

    /// 接手记录里的表原像，供表前闸还原计划时刻的表区字节。
    pub(crate) fn resumed_preimages(&self) -> &[Preimage] {
        self.inner.resumed_preimages()
    }

    /// 本次是否接手了盘上既有记录。
    #[cfg(test)]
    pub(crate) fn adopted(&self) -> bool {
        self.inner.adopted()
    }

    /// 写入一条进度帧：块游标与已写前缀摘要。
    pub(crate) fn checkpoint(
        &mut self,
        attempt: &mut ExecutionAttempt,
        durable: &TargetDurable,
        cursor: u64,
        digest: [u8; 16],
    ) -> Result<(), ExecError> {
        self.inner.checkpoint(attempt, durable, cursor, digest)
    }

    /// 登记表区原像与写后字节；已有原像帧时复用。
    pub(crate) fn register_table(
        &mut self,
        attempt: &mut ExecutionAttempt,
        segments: &[(Region, Vec<u8>, Vec<u8>)],
    ) -> Result<(), ExecError> {
        self.inner.register_table(attempt, segments)
    }

    /// 表段重放前核对 prepare 时已存在的原像与当前目标字节。
    pub(crate) fn verify_resumed_table(
        &self,
        handle: &dyn TargetHandle,
        segments: &[(Region, Vec<u8>, Vec<u8>)],
    ) -> Result<(), ExecError> {
        self.inner.verify_resumed_table(handle, segments)
    }

    /// 写入提交帧、落盘并删除记录。
    pub(crate) fn commit(
        &mut self,
        attempt: &mut ExecutionAttempt,
        durable: &TargetDurable,
    ) -> super::Commit {
        self.inner.commit(attempt, durable)
    }

    /// 表阶段提交后把记录交给尚未完成的内容阶段。
    pub(crate) fn commit_stage_handoff(
        &mut self,
        attempt: &mut ExecutionAttempt,
        content_intent: &[u8],
    ) -> Result<(), ExecError> {
        self.inner.commit_stage_handoff(attempt, content_intent)
    }
}

#[cfg(test)]
impl<'a> Session<'a> {
    /// 测试直接构造未确认会话：与 `prepare_for_plan` 共用同一取锁与读记录路径。
    pub(crate) fn prepare(
        platform: &'a dyn Platform,
        identity: Fingerprint,
        plan_digest: [u8; 32],
        spec: &[u8],
        attempt: &mut ExecutionAttempt,
    ) -> Result<(Self, Option<ResumePoint>), ExecError> {
        let (inner, resume) = RecordSession::prepare_relocation_unbound(
            platform,
            identity,
            plan_digest,
            spec,
            attempt,
        )?;
        Ok((Self { inner }, resume))
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::super::{MAX_CHECKPOINT_FRAMES, compact_frames, frames_for_encoding, push_next};
    use super::*;
    use crate::app::execute::attempt::ExecutionAttempt;
    use crate::app::observe::records::{RECORD_FILE, hex16};
    use crate::platform::testing::{FakePlatform, IDENTITY};
    use diskedit_core::record::{self, RelocationSpec};
    use diskedit_core::record::{Frame, FrameKind, RecordBody, length_generation};

    type PlanDigest = [u8; 32];

    const PLAN: PlanDigest = [0x66; 32];

    fn prepare<'a>(
        platform: &'a FakePlatform,
        identity: Fingerprint,
        plan_digest: PlanDigest,
        spec: &[u8],
    ) -> Result<(Session<'a>, Option<ResumePoint>), ExecError> {
        Session::prepare(
            platform,
            identity,
            plan_digest,
            spec,
            &mut ExecutionAttempt::for_test(),
        )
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
        let intent = diskedit_core::record::encode_relocation_cursor(cursor, [0xAB; 16]);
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

    fn single_frame_bytes(frame: &Frame) -> Vec<u8> {
        let mut bytes = Vec::new();
        frame.encode_into(&mut bytes).expect("帧可编码");
        bytes
    }

    #[test]
    fn undeclared_trailing_bytes_on_relocation_records_are_refused_and_kept() {
        for resumable in [false, true] {
            let spec = relocation_spec(resumable);
            let frames = relocation_frames(&spec);
            let base = record_bytes(&spec, &frames);
            let mut partial = single_frame_bytes(&progress_frame(2, 5));
            partial.truncate(4);
            let mut hidden_commit = partial.clone();
            hidden_commit.extend_from_slice(&single_frame_bytes(&frame(3, FrameKind::Committed)));
            for extra in [
                partial,
                hidden_commit,
                single_frame_bytes(&progress_frame(2, 5)),
            ] {
                let mut bytes = base.clone();
                bytes.extend_from_slice(&extra);
                let memory = FakePlatform::default();
                store(&memory, bytes.clone());

                let error = match prepare(&memory, IDENTITY, PLAN, &spec) {
                    Ok(_) => panic!("声明长度外字节必须拒绝续跑"),
                    Err(error) => error,
                };
                assert!(matches!(error, ExecError::Record(_)), "{error:?}");
                assert_eq!(
                    memory.files.lock().unwrap().get(&record_path()),
                    Some(&bytes),
                    "拒绝后原记录必须逐字节保留"
                );
            }
        }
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
        let (mut session, resume) = Session::prepare_for_plan(
            &memory,
            std::path::Path::new("memory"),
            &plan,
            &spec,
            &mut ExecutionAttempt::for_test(),
        )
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
            .register_table(
                &mut ExecutionAttempt::for_test(),
                &[(table_region, vec![0x11; 512], vec![0x22; 512])],
            )
            .expect("表原像登记应成立");
        let content = b"content-stage-intent".to_vec();
        session
            .commit_stage_handoff(&mut ExecutionAttempt::for_test(), &content)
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
            !decoded.frames[1].irreversible,
            "内容工具未启动前交接记录只携带非不可逆占位意图"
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
        let refused = match Session::prepare_for_plan(
            &memory,
            std::path::Path::new("memory"),
            &plan,
            &spec,
            &mut ExecutionAttempt::for_test(),
        ) {
            Ok(_) => panic!("锁内记录被替换时不得继续"),
            Err(error) => error,
        };
        assert!(
            matches!(refused, ExecError::RecordChanged(_)),
            "{refused:?}"
        );
        assert_eq!(
            memory.files.lock().unwrap().get(&record_path()),
            Some(&replacement)
        );
    }

    #[test]
    fn a_complete_relocation_record_resumes_from_the_last_progress() {
        let spec = relocation_spec(true);
        let frames = relocation_frames(&spec);
        let bytes = record_bytes(&spec, &frames);
        let memory = FakePlatform::default();
        store(&memory, bytes);

        let (session, resume) = prepare(&memory, IDENTITY, PLAN, &spec).expect("完整记录应放行");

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
            progress.intent = diskedit_core::record::encode_relocation_cursor(cursor, [0x5a; 16]);
            push_next(&mut frames, progress).expect("连续进度帧可接入");
        }
        assert!(frames.len() > MAX_CHECKPOINT_FRAMES);

        let mut next = frame(0, FrameKind::Progress);
        next.completed = true;
        next.irreversible = true;
        next.intent = diskedit_core::record::encode_relocation_cursor(40, [0x5b; 16]);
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
        assert_eq!(
            diskedit_core::record::decode_relocation_cursor(&progress.intent)
                .expect("游标进度可解码")
                .0,
            40
        );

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
        assert_eq!(
            diskedit_core::record::decode_relocation_cursor(&progress.intent)
                .expect("游标进度可解码")
                .0,
            40
        );
    }
}
