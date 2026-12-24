//! 恢复执行器的最小宿主：记录与目标由共享 fake 提供，其余端口显式失败。
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;

use diskedit_core::record;
use diskedit_core::record::codec::encode_body;
use diskedit_core::record::{
    Frame, FrameKind, Preimage as RecordPreimage, RecordBody, RecordError, RecordHeader, encode,
    encode_frame,
};

use super::*;
use crate::app::decide::{Plan, Step, StepKind, confirm};
use crate::app::execute::digest::Hasher;
use crate::app::execute::{ExecutionState, Outcome};
use crate::platform::testing::{FakePlatform, IDENTITY, SECTOR};

/// 记录与目标替身；其余角色由共享 fake 提供。
type Memory = FakePlatform;

/// 恢复测试只关心记录位置与目标字节。
trait MemoryExt {
    fn put(&self, path: &Path, bytes: Vec<u8>);
    fn get(&self, path: &Path) -> Option<Vec<u8>>;
    /// 目标当前总字节数对应的长度代次下编码的记录。
    fn record_bytes(&self, frames: &[Frame]) -> Vec<u8>;
    fn names(&self) -> Vec<String>;
}

impl MemoryExt for Memory {
    fn put(&self, path: &Path, bytes: Vec<u8>) {
        self.files.lock().unwrap().insert(path.to_path_buf(), bytes);
    }

    fn get(&self, path: &Path) -> Option<Vec<u8>> {
        self.files.lock().unwrap().get(path).cloned()
    }

    fn record_bytes(&self, frames: &[Frame]) -> Vec<u8> {
        let total_bytes = self.target_bytes().len() as u64;
        encode(&body(total_bytes), frames).expect("记录可编码")
    }

    fn names(&self) -> Vec<String> {
        let mut names: Vec<String> = self
            .files
            .lock()
            .unwrap()
            .keys()
            .filter_map(|path| path.file_name().map(|n| n.to_string_lossy().into_owned()))
            .collect();
        names.sort();
        names
    }
}

fn record_path() -> PathBuf {
    PathBuf::from("/state")
        .join("images")
        .join(hex16(IDENTITY))
        .join(RECORD_FILE)
}

fn body(total_bytes: u64) -> RecordBody {
    RecordBody {
        target: IDENTITY,
        length_generation: diskedit_core::record::length_generation(total_bytes),
        plan_digest: [0x11; 32],
    }
}

fn preimage_frame(original: &[u8]) -> Frame {
    preimage_frame_with(original, &[])
}

fn first_preimage_frame(original: &[u8]) -> Frame {
    let mut frame = preimage_frame(original);
    frame.seq = 0;
    frame
}

fn preimage_frame_with(original: &[u8], after: &[u8]) -> Frame {
    preimage_frame_at(1, original, after)
}

fn preimage_frame_at(seq: u32, original: &[u8], after: &[u8]) -> Frame {
    let mut hasher = Hasher::new();
    hasher.update(original);
    Frame {
        seq,
        kind: FrameKind::Preimage,
        completed: true,
        irreversible: false,
        intent: Vec::new(),
        regions: vec![RecordPreimage {
            offset: 0,
            len: original.len() as u64,
            digest: hasher.finish(),
            data: original.to_vec(),
            after: after.to_vec(),
        }],
    }
}

fn intent_frame() -> Frame {
    Frame {
        seq: 0,
        kind: FrameKind::Intent,
        completed: false,
        irreversible: false,
        intent: b"write-table".to_vec(),
        regions: Vec::new(),
    }
}

fn confirmed(memory: &Memory, mode: RecoverMode, regions: Vec<Region>) -> ConfirmedPlan {
    let bytes = memory.get(&record_path()).unwrap_or_default();
    let step = Step::new(StepKind::RecoverRecords { mode }, regions);
    let occupancy = crate::app::decide::OccupancySnapshot {
        scope: crate::app::decide::OccupancyScope::Target,
        occupancy: crate::platform::Occupancy::Idle,
        partition: None,
        extra_partitions: Vec::new(),
    };
    let plan = Plan::recover_write_with_occupancy(
        vec![step],
        IDENTITY.try_strong().expect("强身份"),
        occupancy,
        crate::app::decide::RecordBinding::for_record(IDENTITY, &bytes),
    )
    .expect("写计划需要强身份");
    let current = diskedit_core::evidence::Observation::known(
        IDENTITY,
        diskedit_core::evidence::Source::new("test"),
    );
    confirm(plan, true, &current).expect("确认应成立")
}

fn run_mode(memory: &Memory, mode: RecoverMode) -> Outcome {
    let plan = confirmed(memory, mode, Vec::new());
    match mode {
        RecoverMode::Release { .. } => {
            crate::app::execute::release::run(memory, Path::new("memory"), &plan)
        }
        RecoverMode::Undo | RecoverMode::ReplayTableOnly => run(memory, Path::new("memory"), &plan),
    }
}

fn recovered(outcome: &Outcome) -> bool {
    matches!(
        outcome.state(),
        ExecutionState::RolledBack | ExecutionState::Committed
    )
}

#[test]
fn rollback_verifies_the_preimage_and_cleans_the_record() {
    let original = vec![0xAAu8; SECTOR];
    let memory =
        Memory::with_target(original.clone()).with_occupancy(crate::platform::Occupancy::Idle);
    memory.put(
        &record_path(),
        memory.record_bytes(&[
            Frame {
                seq: 0,
                kind: FrameKind::Intent,
                completed: false,
                irreversible: false,
                intent: b"write-table".to_vec(),
                regions: Vec::new(),
            },
            preimage_frame(&original),
        ]),
    );
    let plan = confirmed(
        &memory,
        RecoverMode::Undo,
        vec![Region::sized(0, SECTOR as u64).unwrap()],
    );
    let outcome = run(&memory, Path::new("memory"), &plan);
    assert!(recovered(&outcome), "{:?}", outcome.reason());
    assert_eq!(memory.target_bytes().as_slice(), original.as_slice());
    assert!(memory.get(&record_path()).is_none(), "清理后记录不应存在");
}

#[test]
fn undo_and_replay_restore_diverging_gpt_copies_from_record() {
    use diskedit_core::table::GptHeader;

    let total_bytes: u64 = 4 << 20;
    let sector: u64 = SECTOR as u64;
    let content = diskedit_core::table::create::gpt_content(
        total_bytes,
        sector,
        diskedit_core::table::Guid([0x21; 16]),
    )
    .expect("GPT content");
    let last_lba = content.layout.last_lba();
    let mut clean_image = vec![0u8; total_bytes as usize];
    for segment in &content.segments {
        let start = segment.region.start() as usize;
        let end = segment.region.end() as usize;
        clean_image[start..end].copy_from_slice(&segment.bytes);
    }
    let logical = 128usize * 128;
    let array = clean_image[1024..1024 + logical].to_vec();
    let clean_primary = clean_image[512..1024].to_vec();
    let backup_offset = (last_lba * sector) as usize;
    let clean_backup = clean_image[backup_offset..backup_offset + 512].to_vec();

    let mut primary_header = GptHeader::parse(&clean_primary).expect("primary header");
    let mut backup_header = GptHeader::parse(&clean_backup).expect("backup header");
    let reduced_usable = last_lba - 33 - 10;
    primary_header.last_usable_lba = reduced_usable;
    backup_header.last_usable_lba = reduced_usable;
    let post_primary = primary_header
        .serialize(SECTOR, &array)
        .expect("serialize primary");
    let post_backup = backup_header
        .serialize(SECTOR, &array)
        .expect("serialize backup");

    let mut post_image = clean_image.clone();
    post_image[512..1024].copy_from_slice(&post_primary);
    post_image[backup_offset..backup_offset + 512].copy_from_slice(&post_backup);

    // 写表在写完主头、尚未写备份头时中断：主头是新值、备份头仍是旧值，两副本 last_usable 分歧。
    let mut interrupted = clean_image.clone();
    interrupted[512..1024].copy_from_slice(&post_primary);
    let copy = match diskedit_core::table::gpt::parse::classify(
        &interrupted[512..1024],
        &interrupted[1024..1024 + logical],
        &interrupted[backup_offset..backup_offset + 512],
        &interrupted[backup_offset - logical..backup_offset],
        last_lba,
        sector,
    ) {
        diskedit_core::table::gpt::parse::GptEvidence::Usable(copy) => copy,
        other @ (diskedit_core::table::gpt::parse::GptEvidence::Absent
        | diskedit_core::table::gpt::parse::GptEvidence::Damaged(_)) => {
            panic!("interrupted copies must remain parseable: {other:?}")
        }
    };
    assert!(
        copy.issues
            .contains(&diskedit_core::table::gpt::HeaderIssue::CopiesDiverge),
        "interrupted scene presents diverging copies: {:?}",
        copy.issues
    );

    let region_bytes = |before: &[u8], after: &[u8], offset: u64| {
        let mut hasher = Hasher::new();
        hasher.update(before);
        RecordPreimage {
            offset,
            len: before.len() as u64,
            digest: hasher.finish(),
            data: before.to_vec(),
            after: after.to_vec(),
        }
    };
    let frame = Frame {
        seq: 1,
        kind: FrameKind::Preimage,
        completed: true,
        irreversible: false,
        intent: Vec::new(),
        regions: vec![
            region_bytes(&clean_primary, &post_primary, 512),
            region_bytes(&clean_backup, &post_backup, backup_offset as u64),
        ],
    };
    let regions = vec![
        Region::sized(512, SECTOR as u64).unwrap(),
        Region::sized(backup_offset as u64, SECTOR as u64).unwrap(),
    ];

    let memory =
        Memory::with_target(interrupted.clone()).with_occupancy(crate::platform::Occupancy::Idle);
    memory.put(
        &record_path(),
        memory.record_bytes(&[intent_frame(), frame.clone()]),
    );
    let undo_plan = confirmed(&memory, RecoverMode::Undo, regions.clone());
    let undo_outcome = run(&memory, Path::new("memory"), &undo_plan);
    assert!(recovered(&undo_outcome), "{:?}", undo_outcome.reason());
    assert_eq!(
        memory.target_bytes(),
        clean_image,
        "undo restores the recorded preimage across both copies over a diverging GPT"
    );
    assert!(memory.get(&record_path()).is_none());

    let replay_memory =
        Memory::with_target(interrupted).with_occupancy(crate::platform::Occupancy::Idle);
    replay_memory.put(
        &record_path(),
        replay_memory.record_bytes(&[intent_frame(), frame]),
    );
    let replay_plan = confirmed(&replay_memory, RecoverMode::ReplayTableOnly, regions);
    let replay_outcome = run(&replay_memory, Path::new("memory"), &replay_plan);
    assert!(recovered(&replay_outcome), "{:?}", replay_outcome.reason());
    assert_eq!(
        replay_memory.target_bytes(),
        post_image,
        "replay completes the recorded postimage across both copies from the same diverging GPT"
    );
    assert!(replay_memory.get(&record_path()).is_none());
}

#[test]
fn a_record_replaced_after_confirmation_is_refused_without_acting_on_it() {
    let original = vec![0xAAu8; SECTOR];
    let after = vec![0xBBu8; SECTOR];
    let memory = Memory::with_target(after.clone());
    memory.put(
        &record_path(),
        memory.record_bytes(&[intent_frame(), preimage_frame_with(&original, &after)]),
    );
    let plan = confirmed(
        &memory,
        RecoverMode::Undo,
        vec![Region::sized(0, SECTOR as u64).unwrap()],
    );
    let replacement = memory.record_bytes(&[intent_frame(), preimage_frame(&vec![0x11u8; SECTOR])]);
    memory.put(&record_path(), replacement.clone());

    let outcome = run(&memory, Path::new("memory"), &plan);

    assert_eq!(
        outcome.recovery(),
        Some(crate::app::execute::RecoveryResult::Changed),
        "{outcome:?}"
    );
    assert_eq!(outcome.state(), ExecutionState::Unwritten);
    assert_eq!(
        outcome.failure(),
        Some(crate::app::execute::FailureKind::Refused)
    );
    assert!(
        outcome
            .reason()
            .is_some_and(|why| why.contains("changed after confirmation"))
    );
    assert_eq!(memory.target_bytes().as_slice(), after.as_slice());
    assert_eq!(memory.get(&record_path()), Some(replacement));
    assert!(!memory.events.lock().unwrap().contains(&"record-remove"));
}

#[test]
fn a_record_missing_under_the_lock_is_reported_as_not_executed() {
    let original = vec![0xAAu8; SECTOR];
    let after = vec![0xBBu8; SECTOR];
    let memory = Memory::with_target(after.clone());
    memory.put(
        &record_path(),
        memory.record_bytes(&[intent_frame(), preimage_frame_with(&original, &after)]),
    );
    let plan = confirmed(
        &memory,
        RecoverMode::Undo,
        vec![Region::sized(0, SECTOR as u64).unwrap()],
    );
    memory.files.lock().unwrap().remove(&record_path());

    let outcome = run(&memory, Path::new("memory"), &plan);

    assert_eq!(
        outcome.recovery(),
        Some(crate::app::execute::RecoveryResult::Absent),
        "{outcome:?}"
    );
    assert_eq!(outcome.state(), ExecutionState::Unwritten);
    assert_eq!(
        outcome.failure(),
        Some(crate::app::execute::FailureKind::Refused)
    );
    assert!(
        outcome
            .reason()
            .is_some_and(|why| why.contains("not executed")),
        "{:?}",
        outcome.reason()
    );
    assert_eq!(memory.target_bytes().as_slice(), after.as_slice());
    assert!(!memory.events.lock().unwrap().contains(&"record-remove"));
}

#[test]
fn rollback_barrier_precedes_record_cleanup() {
    let original = vec![0xAAu8; SECTOR];
    let after = vec![0x55u8; SECTOR];
    let memory =
        Memory::with_target(after.clone()).with_occupancy(crate::platform::Occupancy::Idle);
    memory.put(
        &record_path(),
        memory.record_bytes(&[intent_frame(), preimage_frame_with(&original, &after)]),
    );
    let plan = confirmed(
        &memory,
        RecoverMode::Undo,
        vec![Region::sized(0, SECTOR as u64).unwrap()],
    );

    let outcome = run(&memory, Path::new("memory"), &plan);

    assert!(recovered(&outcome), "{:?}", outcome.reason());
    assert_eq!(memory.barrier_calls(), 1);
    let events = memory.events.lock().unwrap();
    let barrier = events
        .iter()
        .rposition(|event| *event == "target-barrier")
        .expect("回写后应调用目标屏障");
    let remove = events
        .iter()
        .position(|event| *event == "record-remove")
        .expect("成功后应删除记录");
    assert!(barrier < remove, "次序错误：{events:?}");
}

#[test]
fn a_rollback_barrier_failure_keeps_the_record_and_reports_recovery() {
    let original = vec![0xAAu8; SECTOR];
    let after = vec![0x55u8; SECTOR];
    let memory = Memory::with_target(after.clone());
    memory.fail_barrier_at.store(1, Ordering::SeqCst);
    memory.put(
        &record_path(),
        memory.record_bytes(&[intent_frame(), preimage_frame_with(&original, &after)]),
    );
    let plan = confirmed(
        &memory,
        RecoverMode::Undo,
        vec![Region::sized(0, SECTOR as u64).unwrap()],
    );

    let outcome = run(&memory, Path::new("memory"), &plan);

    assert_eq!(outcome.state(), ExecutionState::NeedsRecovery);
    assert!(memory.get(&record_path()).is_some());
    let events = memory.events.lock().unwrap();
    assert!(!events.contains(&"record-remove"), "{events:?}");
}

#[test]
fn cleanup_of_an_already_restored_target_still_waits_for_a_barrier() {
    let original = vec![0xAAu8; SECTOR];
    let memory =
        Memory::with_target(original.clone()).with_occupancy(crate::platform::Occupancy::Idle);
    memory.put(
        &record_path(),
        memory.record_bytes(&[intent_frame(), preimage_frame(&original)]),
    );
    let plan = confirmed(&memory, RecoverMode::Undo, Vec::new());

    let outcome = run(&memory, Path::new("memory"), &plan);

    assert!(recovered(&outcome), "{:?}", outcome.reason());
    assert_eq!(memory.barrier_calls(), 1);
    assert!(memory.get(&record_path()).is_none());
}

#[test]
fn replay_of_an_already_written_target_reports_a_barrier_failure_as_recovery() {
    let original = vec![0xAAu8; SECTOR];
    let after = vec![0xBBu8; SECTOR];
    let memory = Memory::with_target(after.clone());
    memory.fail_barrier_at.store(1, Ordering::SeqCst);
    memory.put(
        &record_path(),
        memory.record_bytes(&[intent_frame(), preimage_frame_with(&original, &after)]),
    );
    let plan = confirmed(&memory, RecoverMode::ReplayTableOnly, Vec::new());

    let outcome = run(&memory, Path::new("memory"), &plan);

    assert_eq!(outcome.state(), ExecutionState::NeedsRecovery);
    assert!(memory.get(&record_path()).is_some());
    let events = memory.events.lock().unwrap();
    assert!(!events.contains(&"record-remove"), "{events:?}");
}

#[test]
fn a_mismatched_region_is_refused_and_kept() {
    let original = vec![0xAAu8; SECTOR];
    let memory = Memory::with_target(vec![0x55u8; SECTOR]);
    memory.put(
        &record_path(),
        memory.record_bytes(&[
            Frame {
                seq: 0,
                kind: FrameKind::Intent,
                completed: false,
                irreversible: false,
                intent: b"write-table".to_vec(),
                regions: Vec::new(),
            },
            preimage_frame(&original),
        ]),
    );
    let plan = confirmed(
        &memory,
        RecoverMode::Undo,
        vec![Region::sized(0, SECTOR as u64).unwrap()],
    );
    let outcome = run(&memory, Path::new("memory"), &plan);
    assert!(
        !recovered(&outcome),
        "盘面偏离原像应拒绝：{:?}",
        outcome.reason()
    );
    assert_eq!(memory.target_bytes().as_slice(), &[0x55u8; SECTOR]);
    assert!(memory.get(&record_path()).is_some(), "拒绝后必须保留记录");
}

#[test]
fn a_recorded_table_write_is_completed_to_the_postimage() {
    let original = vec![0xAAu8; SECTOR];
    let after = vec![0xBBu8; SECTOR];
    let memory =
        Memory::with_target(after.clone()).with_occupancy(crate::platform::Occupancy::Idle);
    memory.put(
        &record_path(),
        memory.record_bytes(&[intent_frame(), preimage_frame_with(&original, &after)]),
    );
    let plan = confirmed(
        &memory,
        RecoverMode::ReplayTableOnly,
        vec![Region::sized(0, SECTOR as u64).unwrap()],
    );
    let outcome = run(&memory, Path::new("memory"), &plan);
    assert!(recovered(&outcome), "{:?}", outcome.reason());
    assert_eq!(
        memory.target_bytes().as_slice(),
        after.as_slice(),
        "replay 补完记录里的表区写入，落到写后字节"
    );
    assert!(memory.get(&record_path()).is_none());
}

#[test]
fn replay_never_writes_a_data_area_postimage() {
    // 数据区步骤的帧带不可逆标记：即使记录里带了区间字节，`replay` 也只补表区，
    // 不得把数据区的写后字节当成表区原像写回。
    let table_before = vec![0xAAu8; SECTOR];
    let table_after = vec![0xBBu8; SECTOR];
    let data_before = vec![0x11u8; SECTOR];
    let data_after = vec![0x22u8; SECTOR];
    let mut target = table_before.clone();
    target.extend_from_slice(&data_before);
    let memory = Memory::with_target(target).with_occupancy(crate::platform::Occupancy::Idle);

    let mut data_digest = Hasher::new();
    data_digest.update(&data_before);
    let data_frame = Frame {
        seq: 1,
        kind: FrameKind::Progress,
        completed: true,
        irreversible: true,
        intent: b"move-partition".to_vec(),
        regions: vec![RecordPreimage {
            offset: SECTOR as u64,
            len: SECTOR as u64,
            digest: data_digest.finish(),
            data: data_before.clone(),
            after: data_after,
        }],
    };
    let mut table = preimage_frame_with(&table_before, &table_after);
    table.seq = 2;
    memory.put(
        &record_path(),
        memory.record_bytes(&[intent_frame(), data_frame, table]),
    );
    let plan = confirmed(
        &memory,
        RecoverMode::ReplayTableOnly,
        vec![Region::sized(0, SECTOR as u64).unwrap()],
    );
    let outcome = run(&memory, Path::new("memory"), &plan);
    assert!(recovered(&outcome), "{:?}", outcome.reason());
    let target = memory.target_bytes();
    assert_eq!(
        &target[..SECTOR],
        table_after.as_slice(),
        "replay 只补表区，写到表区写后字节"
    );
    assert_eq!(
        &target[SECTOR..],
        data_before.as_slice(),
        "数据区即使记录了写后字节也不得由 replay 写回"
    );
    assert!(memory.get(&record_path()).is_none());
}

#[test]
fn a_data_move_without_a_table_postimage_asks_the_user_to_finish_or_release() {
    // 数据步已不可逆地搬过，记录里只有进度、没有表区写后字节：向前无从补完，
    // 退回旧表又会丢掉唯一完整副本。这里必须给出专属提示，而不是通用的"无原像"。
    let memory = Memory::with_target(vec![0xAAu8; SECTOR]);
    let progress = Frame {
        seq: 0,
        kind: FrameKind::Progress,
        completed: true,
        irreversible: true,
        intent: Vec::new(),
        regions: Vec::new(),
    };
    memory.put(&record_path(), memory.record_bytes(&[progress]));
    let plan = confirmed(&memory, RecoverMode::ReplayTableOnly, Vec::new());
    let outcome = run(&memory, Path::new("memory"), &plan);
    assert!(!recovered(&outcome));
    assert!(
        outcome
            .reason()
            .is_some_and(|why| why.contains("rerun the same command")),
        "应保留数据搬移的专属提示：{:?}",
        outcome.reason()
    );
    assert!(memory.get(&record_path()).is_some(), "拒绝后必须保留记录");
}

#[test]
fn a_torn_record_prefix_is_kept_and_the_target_is_not_consulted() {
    // 记录停在原像帧中间：残片可能掩盖已经发生的目标写，恢复器一律交人工。
    // 执行层既不回写也不清理，目标里这段即使已被别的程序改过也不会被覆盖。
    let original = vec![0xAAu8; SECTOR];
    let after = vec![0xBBu8; SECTOR];
    let foreign = vec![0x5Au8; SECTOR];
    let memory = Memory::with_target(foreign.clone());
    let mut bytes = memory.record_bytes(&[intent_frame(), preimage_frame_with(&original, &after)]);
    let cut = bytes.len() - 8;
    bytes.truncate(cut);
    memory.put(&record_path(), bytes);
    let outcome = run_mode(&memory, RecoverMode::Undo);
    assert!(
        !recovered(&outcome),
        "截断记录不得自动回滚或清理：{:?}",
        outcome.reason()
    );
    assert_eq!(
        memory.target_bytes().as_slice(),
        foreign.as_slice(),
        "外部改动不得被当成写了一半的字节覆盖"
    );
    assert!(
        memory.get(&record_path()).is_some(),
        "记录必须保留供人工检查"
    );
}

#[test]
fn overlapping_preimage_generations_are_refused_for_manual_inspection() {
    // 同一区间被登记为两代原像：没有唯一可信的应用顺序，记录按需要人工检查处理，
    // 编码拒绝，手工拼出的盘上记录也不得自动回滚或清理。
    let a = vec![0xAAu8; SECTOR];
    let b = vec![0xBBu8; SECTOR];
    let c = vec![0xCCu8; SECTOR];
    let memory = Memory::with_target(c.clone());
    let mut second = preimage_frame_with(&b, &c);
    second.seq = 2;
    let frames = [intent_frame(), preimage_frame_with(&a, &b), second];
    assert!(matches!(
        record::encode(&body(SECTOR as u64), &frames),
        Err(RecordError::OverlappingPreimages)
    ));
    let mut payload = Vec::new();
    encode_body(&body(SECTOR as u64), &mut payload);
    for frame in &frames {
        payload.extend_from_slice(&encode_frame(frame).expect("单帧可编码"));
    }
    let header = RecordHeader::of_payload(&payload).expect("载荷可形成记录头");
    let mut bytes = header.to_bytes().to_vec();
    bytes.extend_from_slice(&payload);
    assert!(matches!(
        record::decode(&bytes),
        Err(RecordError::OverlappingPreimages)
    ));
    memory.put(&record_path(), bytes);
    let plan = confirmed(
        &memory,
        RecoverMode::Undo,
        vec![Region::sized(0, SECTOR as u64).unwrap()],
    );
    let outcome = run(&memory, Path::new("memory"), &plan);
    assert!(!recovered(&outcome), "{:?}", outcome.reason());
    assert!(
        outcome.reason().is_some_and(|why| why.contains("overlap")),
        "{:?}",
        outcome.reason()
    );
    assert_eq!(memory.target_bytes().as_slice(), c.as_slice());
    assert!(
        memory.get(&record_path()).is_some(),
        "记录必须保留供人工检查"
    );
}

#[test]
fn a_target_that_no_longer_proves_its_identity_is_not_rolled_back() {
    // 计划绑定的是一个身份，持锁后重探发现目标给出了另一个强身份：回滚必须在写
    // 任何字节之前停下，并保留记录。
    let original = vec![0xAAu8; SECTOR];
    let after = vec![0xBBu8; SECTOR];
    let mut memory = Memory::with_target(after.clone());
    memory.put(
        &record_path(),
        memory.record_bytes(&[intent_frame(), preimage_frame_with(&original, &after)]),
    );
    memory.identity = Some(Fingerprint::strong([0x99; 32]));
    let plan = confirmed(
        &memory,
        RecoverMode::Undo,
        vec![Region::sized(0, SECTOR as u64).unwrap()],
    );
    let outcome = run(&memory, Path::new("memory"), &plan);
    assert_eq!(
        outcome.state(),
        ExecutionState::Unwritten,
        "{:?}",
        outcome.reason()
    );
    assert_eq!(
        memory.target_bytes().as_slice(),
        after.as_slice(),
        "写前重读归属不符时不得写目标"
    );
    assert!(memory.get(&record_path()).is_some(), "拒绝后必须保留记录");
}

#[test]
fn a_recovery_target_without_handle_attestation_is_not_written() {
    let original = vec![0xAAu8; SECTOR];
    let after = vec![0xBBu8; SECTOR];
    let mut memory = Memory::with_target(after.clone());
    memory.handle_identity = None;
    memory.put(
        &record_path(),
        memory.record_bytes(&[intent_frame(), preimage_frame_with(&original, &after)]),
    );
    let plan = confirmed(
        &memory,
        RecoverMode::Undo,
        vec![Region::sized(0, SECTOR as u64).unwrap()],
    );

    let outcome = run(&memory, Path::new("memory"), &plan);

    assert_eq!(
        outcome.state(),
        ExecutionState::NeedsRecovery,
        "接手记录后身份核验失败必须继承待处理风险：{:?}",
        outcome.reason()
    );
    assert_eq!(
        outcome.failure(),
        Some(crate::app::execute::FailureKind::NeedsRecovery)
    );
    let reason = outcome.reason().expect("拒绝应带原因");
    assert!(reason.contains("cannot attest"), "{reason}");
    assert_eq!(memory.target_bytes(), after);
    assert!(memory.get(&record_path()).is_some());
}

#[test]
fn a_torn_table_write_is_completed_to_the_postimage() {
    let original = vec![0xAAu8; SECTOR];
    let after = vec![0xBBu8; SECTOR];
    let mut torn = original.clone();
    torn[SECTOR / 2..].copy_from_slice(&after[SECTOR / 2..]);
    let memory = Memory::with_target(torn).with_occupancy(crate::platform::Occupancy::Idle);
    memory.put(
        &record_path(),
        memory.record_bytes(&[intent_frame(), preimage_frame_with(&original, &after)]),
    );
    let plan = confirmed(
        &memory,
        RecoverMode::ReplayTableOnly,
        vec![Region::sized(0, SECTOR as u64).unwrap()],
    );
    let outcome = run(&memory, Path::new("memory"), &plan);
    assert!(recovered(&outcome), "{:?}", outcome.reason());
    assert_eq!(memory.target_bytes().as_slice(), after.as_slice());
    assert!(memory.get(&record_path()).is_none());
}

#[test]
fn a_partial_move_without_a_table_write_is_refused_by_replay() {
    // 同样没有可回写原像，帧标志决定拒绝成因：不可逆的数据搬移给出
    // “重跑或 release”提示；没有 irreversible 标记时走通用无原像拒绝。
    for irreversible in [true, false] {
        let memory = Memory::with_target(vec![0xAAu8; SECTOR]);
        let mut progress = intent_frame();
        progress.seq = 1;
        progress.kind = FrameKind::Progress;
        progress.completed = true;
        progress.irreversible = irreversible;
        memory.put(
            &record_path(),
            memory.record_bytes(&[intent_frame(), progress]),
        );
        let plan = confirmed(
            &memory,
            RecoverMode::ReplayTableOnly,
            vec![Region::sized(0, SECTOR as u64).unwrap()],
        );
        let outcome = run(&memory, Path::new("memory"), &plan);
        assert!(!recovered(&outcome), "{:?}", outcome.reason());
        let (expected, forbidden) = if irreversible {
            ("no table write to complete", "no restorable preimage")
        } else {
            ("no restorable preimage", "no table write to complete")
        };
        assert!(
            outcome.reason().is_some_and(|why| why.contains(expected)),
            "irreversible={irreversible} 应包含 {expected}：{:?}",
            outcome.reason()
        );
        assert!(
            !outcome.reason().is_some_and(|why| why.contains(forbidden)),
            "irreversible={irreversible} 不得落入另一分支 {forbidden}：{:?}",
            outcome.reason()
        );
        assert!(memory.get(&record_path()).is_some(), "拒绝后必须保留记录");
        assert_eq!(memory.target_bytes().as_slice(), &[0xAAu8; SECTOR]);
    }
}

#[test]
fn replay_writes_the_postimage_when_the_table_is_still_the_preimage() {
    // 数据步已搬完、表步只登记未写：向前完成必须把表区写成写后字节，
    // 不能因为"盘面仍是原像"就当成无需回写而清掉记录。
    let original = vec![0xAAu8; SECTOR];
    let after = vec![0xBBu8; SECTOR];
    let memory =
        Memory::with_target(original.clone()).with_occupancy(crate::platform::Occupancy::Idle);
    memory.put(
        &record_path(),
        memory.record_bytes(&[intent_frame(), preimage_frame_with(&original, &after)]),
    );
    let plan = confirmed(
        &memory,
        RecoverMode::ReplayTableOnly,
        vec![Region::sized(0, SECTOR as u64).unwrap()],
    );
    let outcome = run(&memory, Path::new("memory"), &plan);
    assert!(recovered(&outcome), "{:?}", outcome.reason());
    assert_eq!(
        memory.target_bytes().as_slice(),
        after.as_slice(),
        "向前完成必须落写后字节"
    );
    assert!(memory.get(&record_path()).is_none());
}

#[test]
fn bytes_that_match_neither_side_are_refused_before_any_write() {
    let original = vec![0xAAu8; SECTOR];
    let after = vec![0xBBu8; SECTOR];
    let memory = Memory::with_target(vec![0x5Au8; SECTOR]);
    memory.put(
        &record_path(),
        memory.record_bytes(&[intent_frame(), preimage_frame_with(&original, &after)]),
    );
    let plan = confirmed(
        &memory,
        RecoverMode::ReplayTableOnly,
        vec![Region::sized(0, SECTOR as u64).unwrap()],
    );
    let outcome = run(&memory, Path::new("memory"), &plan);
    assert!(!recovered(&outcome), "{:?}", outcome.reason());
    assert_eq!(memory.target_bytes().as_slice(), &[0x5Au8; SECTOR]);
    assert!(memory.get(&record_path()).is_some(), "拒绝后必须保留记录");
}

#[test]
fn the_second_tear_point_is_a_conflict() {
    let mut log = TearLog::default();
    assert_eq!(log.record(512), Ok(()));
    assert_eq!(log.record(512), Ok(()), "同一断点投影到多条区间不算冲突");
    assert_eq!(log.record(768), Err(512));
}

#[test]
fn recorded_write_classifies_after_torn_and_original() {
    let pre = [0xAA; 8];
    let after = [0xBB; 8];
    assert_eq!(
        RecordedWrite::of(&after, &after, &pre),
        Some(RecordedWrite::After)
    );
    assert_eq!(
        RecordedWrite::of(&pre, &after, &pre),
        Some(RecordedWrite::Original)
    );
    let mut torn = pre;
    torn[4..].copy_from_slice(&after[4..]);
    assert_eq!(
        RecordedWrite::of(&torn, &after, &pre),
        Some(RecordedWrite::Torn {
            cut: 4,
            forward: false
        })
    );
    assert_eq!(RecordedWrite::of(&[0x5A; 8], &after, &pre), None);
    assert_eq!(
        RecordedWrite::of(&[0x5A; 8], &[], &pre),
        None,
        "缺写后字节时不得猜测"
    );
}

/// 多扇区、非回文的一对表字节；在会被切点比较读到的位置保证两侧不同。
fn asymmetric_write_pair(len: usize) -> (Vec<u8>, Vec<u8>) {
    assert!(len >= 1024);
    let mut before: Vec<u8> = (0..len).map(|i| ((i * 67 + 19) % 251) as u8).collect();
    let mut after: Vec<u8> = (0..len).map(|i| ((i * 151 + 83) % 251) as u8).collect();
    before[0] = 0x10;
    before[1] = 0x11;
    before[len - 2] = 0x12;
    before[len - 1] = 0x13;
    after[0] = 0x20;
    after[1] = 0x21;
    after[len - 2] = 0x22;
    after[len - 1] = 0x23;
    let cut = len / 3;
    let first = len / 4;
    let second = len * 3 / 4;
    let reversed_join = len / 2 - 1;
    let reversed_after_join = len / 2;
    for index in [
        cut - 1,
        cut,
        first,
        second,
        reversed_join,
        reversed_after_join,
    ] {
        before[index] = 0x40 ^ (index % 32) as u8;
        after[index] = before[index] ^ 0xFF;
        assert_ne!(before[index], after[index]);
    }
    assert_ne!(before[0], before[len - 1]);
    assert_ne!(after[0], after[len - 1]);
    assert!(before.iter().zip(before.iter().rev()).any(|(a, b)| a != b));
    assert!(after.iter().zip(after.iter().rev()).any(|(a, b)| a != b));
    (before, after)
}

#[test]
fn recorded_write_accepts_single_cut_tears_on_non_palindromic_multisector_bytes() {
    let len = 1024;
    let (before, after) = asymmetric_write_pair(len);
    let cut = len / 3;

    // 正向写停在 cut：after[..cut] + before[cut..]。
    let mut forward = before.clone();
    forward[..cut].copy_from_slice(&after[..cut]);
    assert_eq!(
        RecordedWrite::of(&forward, &after, &before),
        Some(RecordedWrite::Torn { cut, forward: true })
    );

    // 反向写停在 cut：before[..cut] + after[cut..]。
    let mut backward = before.clone();
    backward[cut..].copy_from_slice(&after[cut..]);
    assert_eq!(
        RecordedWrite::of(&backward, &after, &before),
        Some(RecordedWrite::Torn {
            cut,
            forward: false
        })
    );
}

#[test]
fn recorded_write_rejects_foreign_and_two_point_splices() {
    let len = 1024;
    let (before, after) = asymmetric_write_pair(len);
    let cut = len / 3;

    // 只替换原像中间的一个字节：它不是 from/to 任一侧的连续写后前缀或后缀。
    let mut foreign = before.clone();
    foreign[cut] ^= 0x55;
    assert_ne!(foreign[cut], after[cut]);
    assert_eq!(RecordedWrite::of(&foreign, &after, &before), None);

    // 两段写后前缀夹着一段原像：两个独立切点不能当成一次写入撕裂。
    let first = len / 4;
    let second = len * 3 / 4;
    let mut two_cuts = before.clone();
    two_cuts[..first].copy_from_slice(&after[..first]);
    two_cuts[second..].copy_from_slice(&after[second..]);
    assert_eq!(RecordedWrite::of(&two_cuts, &after, &before), None);
}

#[test]
fn recorded_write_rejects_a_reversed_preimage_prefix_disguised_as_a_suffix() {
    let len = 1024;
    let (before, after) = asymmetric_write_pair(len);
    let prefix = len / 2;
    let reversed = len - prefix;

    // 反转比较方向会把 before[..reversed] 与当前尾部的逆序逐字节相等，从而把
    // after 前缀加“反转的原像前缀”误认成单切点撕裂。
    let mut forged = vec![0u8; len];
    forged[..prefix].copy_from_slice(&after[..prefix]);
    forged[prefix..].copy_from_slice(&before[..reversed].iter().rev().copied().collect::<Vec<_>>());
    assert_eq!(RecordedWrite::of(&forged, &after, &before), None);
}

#[test]
fn release_archives_instead_of_touching_the_target() {
    let memory = Memory::with_target(vec![0x55u8; SECTOR]);
    memory.put(
        &record_path(),
        memory.record_bytes(&[first_preimage_frame(&vec![0xAAu8; SECTOR])]),
    );
    let outcome = run_mode(
        &memory,
        RecoverMode::Release {
            discard_replay: true,
        },
    );
    assert!(recovered(&outcome));
    assert_eq!(memory.target_bytes().as_slice(), &[0x55u8; SECTOR]);
    assert!(memory.get(&record_path()).is_none());
    assert!(
        memory.names().contains(&"record.1.abandoned".to_owned()),
        "归档名应顺延：{:?}",
        memory.names()
    );
}

#[test]
fn a_failed_archive_write_keeps_the_active_record() {
    let original = vec![0xAAu8; SECTOR];
    let after = vec![0xBBu8; SECTOR];
    let memory = Memory::with_target(vec![0x55u8; SECTOR]);
    memory.put(
        &record_path(),
        memory.record_bytes(&[preimage_frame_at(0, &original, &after)]),
    );
    memory.fail_next_write.store(true, Ordering::SeqCst);
    let outcome = run_mode(
        &memory,
        RecoverMode::Release {
            discard_replay: true,
        },
    );
    assert_eq!(outcome.state(), ExecutionState::Unwritten);
    assert!(memory.get(&record_path()).is_some());
    assert!(!memory.names().contains(&"record.1.abandoned".to_owned()));
}

#[test]
fn a_restore_gate_failure_inherits_pending_recovery_risk() {
    let original = vec![0xAAu8; SECTOR];
    let after = vec![0xBBu8; SECTOR];
    let memory = Memory::with_target(after.clone());
    memory.put(
        &record_path(),
        memory.record_bytes(&[preimage_frame_at(0, &original, &after)]),
    );
    *memory.occupancy.lock().unwrap() = Some(crate::platform::Occupancy::Used {
        evidence: "injected owner".to_owned(),
    });
    let outcome = run_mode(&memory, RecoverMode::ReplayTableOnly);
    assert_eq!(
        outcome.state(),
        ExecutionState::NeedsRecovery,
        "{outcome:?}"
    );
    assert_eq!(
        outcome.failure(),
        Some(crate::app::execute::FailureKind::NeedsRecovery)
    );
    assert!(memory.get(&record_path()).is_some());
    assert_eq!(memory.target_bytes(), after);
}

#[test]
fn a_committed_record_cleanup_failure_needs_recovery() {
    let original = vec![0xAAu8; SECTOR];
    let memory = Memory::with_target(original.clone());
    let bytes = memory.record_bytes(&[
        Frame {
            seq: 0,
            kind: FrameKind::Intent,
            completed: false,
            irreversible: false,
            intent: b"write-table".to_vec(),
            regions: Vec::new(),
        },
        preimage_frame(&original),
        Frame {
            seq: 2,
            kind: FrameKind::Committed,
            completed: true,
            irreversible: false,
            intent: Vec::new(),
            regions: Vec::new(),
        },
    ]);
    memory.put(&record_path(), bytes);
    memory.fail_next_remove.store(true, Ordering::SeqCst);
    let outcome = run_mode(&memory, RecoverMode::Undo);
    assert_eq!(
        outcome.state(),
        ExecutionState::NeedsRecovery,
        "{outcome:?}"
    );
    assert!(memory.get(&record_path()).is_some());
    assert_eq!(memory.target_bytes(), original);
}

#[test]
fn a_failed_original_removal_after_archiving_needs_recovery() {
    let memory = Memory::with_target(vec![0x55u8; SECTOR]);
    memory.put(
        &record_path(),
        memory.record_bytes(&[first_preimage_frame(&vec![0xAAu8; SECTOR])]),
    );
    memory.fail_next_remove.store(true, Ordering::SeqCst);
    let outcome = run_mode(
        &memory,
        RecoverMode::Release {
            discard_replay: true,
        },
    );
    assert_eq!(
        outcome.state(),
        ExecutionState::NeedsRecovery,
        "{outcome:?}"
    );
    assert_eq!(
        outcome.failure(),
        Some(crate::app::execute::FailureKind::NeedsRecovery)
    );
    assert!(memory.get(&record_path()).is_some(), "原记录必须保留");
    assert!(
        memory.names().contains(&"record.1.abandoned".to_owned()),
        "归档副本已经写入：{:?}",
        memory.names()
    );
    let reason = outcome.reason().expect("保留失败原因");
    assert!(reason.contains("record.1.abandoned"), "{reason}");
    assert!(reason.contains("could not be removed"), "{reason}");
    assert_eq!(memory.target_bytes().as_slice(), &[0x55u8; SECTOR]);
}

#[test]
fn a_second_release_does_not_overwrite_the_first_archive() {
    let memory = Memory::with_target(vec![0x55u8; SECTOR]);
    memory.put(
        &record_path(),
        memory.record_bytes(&[first_preimage_frame(&vec![0xAAu8; SECTOR])]),
    );
    let first = run_mode(
        &memory,
        RecoverMode::Release {
            discard_replay: true,
        },
    );
    assert!(recovered(&first));
    memory.put(
        &record_path(),
        memory.record_bytes(&[first_preimage_frame(&vec![0xBBu8; SECTOR])]),
    );
    let second = run_mode(
        &memory,
        RecoverMode::Release {
            discard_replay: true,
        },
    );
    assert!(recovered(&second));
    let names = memory.names();
    assert!(
        names.contains(&"record.1.abandoned".to_owned()),
        "{names:?}"
    );
    assert!(
        names.contains(&"record.2.abandoned".to_owned()),
        "{names:?}"
    );
}

#[test]
fn cleanup_refuses_when_the_record_changed_under_the_lock() {
    let original = vec![0xAAu8; SECTOR];
    let memory = Memory::with_target(vec![0x55u8; SECTOR]);
    // Committed 记录：回复只清理、不写目标。
    let bytes = memory.record_bytes(&[
        Frame {
            seq: 0,
            kind: FrameKind::Intent,
            completed: false,
            irreversible: false,
            intent: b"write-table".to_vec(),
            regions: Vec::new(),
        },
        preimage_frame(&original),
        Frame {
            seq: 2,
            kind: FrameKind::Committed,
            completed: true,
            irreversible: false,
            intent: Vec::new(),
            regions: Vec::new(),
        },
    ]);
    memory.put(&record_path(), bytes);
    let outcome = run_mode(&memory, RecoverMode::Undo);
    assert!(recovered(&outcome), "{:?}", outcome.reason());
    assert!(memory.get(&record_path()).is_none());
    assert_eq!(memory.target_bytes().as_slice(), &[0x55u8; SECTOR]);
}

#[test]
fn only_the_directory_derived_from_the_identity_is_consulted() {
    let memory = Memory::with_target(vec![0x55u8; SECTOR]);
    memory.put(
        &record_path(),
        memory.record_bytes(&[first_preimage_frame(&vec![0xAAu8; SECTOR])]),
    );
    let elsewhere = PathBuf::from("/state/images/deadbeef/record");
    memory.put(
        &elsewhere,
        memory.record_bytes(&[first_preimage_frame(&vec![0xCCu8; SECTOR])]),
    );
    let outcome = run_mode(
        &memory,
        RecoverMode::Release {
            discard_replay: true,
        },
    );
    assert!(recovered(&outcome));
    assert!(memory.get(&record_path()).is_none());
    assert!(
        memory.get(&elsewhere).is_some(),
        "别的身份目录里的记录不该被这个目标处理"
    );
}

#[test]
fn a_failed_rollback_write_keeps_the_rest_of_the_record_and_reports_partial() {
    let mut before = vec![0xAAu8; SECTOR];
    before.extend(vec![0xCCu8; SECTOR]);
    let mut after = vec![0xBBu8; SECTOR];
    after.extend(vec![0xDDu8; SECTOR]);
    let mut first = Hasher::new();
    first.update(&before[..SECTOR]);
    let mut second = Hasher::new();
    second.update(&before[SECTOR..]);
    let frame = Frame {
        seq: 1,
        kind: FrameKind::Preimage,
        completed: true,
        irreversible: false,
        intent: Vec::new(),
        regions: vec![
            RecordPreimage {
                offset: 0,
                len: SECTOR as u64,
                digest: first.finish(),
                data: before[..SECTOR].to_vec(),
                after: after[..SECTOR].to_vec(),
            },
            RecordPreimage {
                offset: SECTOR as u64,
                len: SECTOR as u64,
                digest: second.finish(),
                data: before[SECTOR..].to_vec(),
                after: after[SECTOR..].to_vec(),
            },
        ],
    };
    let memory =
        Memory::with_target(after.clone()).with_occupancy(crate::platform::Occupancy::Idle);
    memory.put(
        &record_path(),
        memory.record_bytes(&[intent_frame(), frame]),
    );
    memory
        .fail_write_at
        .store(2, std::sync::atomic::Ordering::SeqCst);
    let plan = confirmed(
        &memory,
        RecoverMode::Undo,
        vec![
            Region::sized(0, SECTOR as u64).unwrap(),
            Region::sized(SECTOR as u64, SECTOR as u64).unwrap(),
        ],
    );
    let outcome = run(&memory, Path::new("memory"), &plan);
    assert_eq!(
        outcome.state(),
        ExecutionState::NeedsRecovery,
        "{:?}",
        outcome.reason()
    );
    let target = memory.target_bytes();
    let first_restored = target[..SECTOR] == before[..SECTOR];
    let second_restored = target[SECTOR..] == before[SECTOR..];
    assert!(
        first_restored ^ second_restored,
        "回滚应完成且只完成其中一段：first={first_restored} second={second_restored}"
    );
    assert!(
        memory.get(&record_path()).is_some(),
        "回滚未完成时记录必须保留"
    );
}

#[test]
fn a_record_with_non_monotonic_frames_is_refused_before_writing() {
    let bytes = vec![0xCCu8; SECTOR];
    let memory = Memory::with_target(bytes.clone());
    let mut second = preimage_frame(&bytes);
    second.seq = 0;
    let mut payload = Vec::new();
    encode_body(&body(bytes.len() as u64), &mut payload);
    payload.extend_from_slice(&encode_frame(&intent_frame()).expect("意图帧可编码"));
    payload.extend_from_slice(&encode_frame(&second).expect("序号非法不影响单帧编码"));
    let header = RecordHeader::of_payload(&payload).expect("载荷可形成记录头");
    let mut encoded = header.to_bytes().to_vec();
    encoded.extend_from_slice(&payload);
    assert!(
        matches!(
            diskedit_core::record::decode(&encoded),
            Err(RecordError::FrameSequence {
                expected: 1,
                actual: 0
            })
        ),
        "非法序号样本必须在执行前被严格解码拒绝"
    );
    memory.put(&record_path(), encoded);
    let plan = confirmed(
        &memory,
        RecoverMode::Undo,
        vec![Region::sized(0, SECTOR as u64).unwrap()],
    );
    let outcome = run(&memory, Path::new("memory"), &plan);
    assert_eq!(
        outcome.state(),
        ExecutionState::Unwritten,
        "{:?}",
        outcome.reason()
    );
    assert_eq!(
        memory.target_bytes().as_slice(),
        bytes.as_slice(),
        "记录自相矛盾时不得写目标"
    );
}

#[test]
fn a_compacted_record_still_replays_to_the_postimage() {
    // 搬移续跑把记录压回"意图 + 最新表区原像 + 最新进度"并重排序号。恢复入口
    // 按帧种类取内容，不得依赖压实前的帧序与编号：压完再崩，续跑仍须落到写后字节。
    let original = vec![0xAAu8; SECTOR];
    let after = vec![0xBBu8; SECTOR];
    let mut intent = intent_frame();
    intent.seq = 0;
    let mut preimage = preimage_frame_with(&original, &after);
    preimage.seq = 1;
    let mut progress = intent_frame();
    progress.seq = 2;
    progress.kind = FrameKind::Progress;
    progress.completed = true;
    let memory =
        Memory::with_target(original.clone()).with_occupancy(crate::platform::Occupancy::Idle);
    memory.put(
        &record_path(),
        memory.record_bytes(&[intent, preimage, progress]),
    );
    let plan = confirmed(
        &memory,
        RecoverMode::ReplayTableOnly,
        vec![Region::sized(0, SECTOR as u64).unwrap()],
    );
    let outcome = run(&memory, Path::new("memory"), &plan);
    assert!(recovered(&outcome), "{:?}", outcome.reason());
    assert_eq!(
        memory.target_bytes().as_slice(),
        after.as_slice(),
        "压实后的记录续跑仍须落到写后字节"
    );
    assert!(memory.get(&record_path()).is_none());
}

#[test]
fn an_unfinished_irreversible_record_is_not_reported_as_rollback() {
    // 不可逆步骤（建卷、改数据区）没有原像可回滚。若在外部动作之后、终态帧之前中断，
    // 记录末帧是未完成的不可逆意图：恢复不得报告"已回滚"并删掉记录，必须交人工判定。
    let memory = Memory::with_target(vec![0x55u8; SECTOR]);
    memory.put(
        &record_path(),
        memory.record_bytes(&[Frame {
            seq: 0,
            kind: FrameKind::Intent,
            completed: false,
            irreversible: true,
            intent: b"make-filesystem".to_vec(),
            regions: Vec::new(),
        }]),
    );
    let outcome = run_mode(&memory, RecoverMode::Undo);
    assert_eq!(
        outcome.state(),
        ExecutionState::NeedsRecovery,
        "已接手的不可逆记录仍可能改过目标，不得报未写：{:?}",
        outcome.reason()
    );
    assert!(
        memory.get(&record_path()).is_some(),
        "未完成的不可逆记录必须保留，不得当作已回滚清理"
    );
    assert_eq!(memory.target_bytes().as_slice(), &[0x55u8; SECTOR]);
}

#[test]
fn a_completed_irreversible_step_is_not_undone() {
    // 外部动作成功后驱动追加了完成帧；记录因此可以被识别为"不可逆步骤已完成"，
    // 但 undo 仍不能把它当作可回滚：目标字节已不可恢复，必须显式 release。
    let memory = Memory::with_target(vec![0x55u8; SECTOR]);
    memory.put(
        &record_path(),
        memory.record_bytes(&[
            Frame {
                seq: 0,
                kind: FrameKind::Intent,
                completed: false,
                irreversible: true,
                intent: b"make-filesystem".to_vec(),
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
        ]),
    );
    let outcome = run_mode(&memory, RecoverMode::Undo);
    assert_eq!(
        outcome.state(),
        ExecutionState::NeedsRecovery,
        "已完成的不可逆记录继承待处理风险，不得报未写：{:?}",
        outcome.reason()
    );
    assert!(memory.get(&record_path()).is_some(), "记录必须保留");
    assert_eq!(memory.target_bytes().as_slice(), &[0x55u8; SECTOR]);
}

#[test]
fn a_read_failure_during_admission_needs_recovery_and_keeps_the_record() {
    let original = vec![0xAAu8; SECTOR];
    let after = vec![0xBBu8; SECTOR];
    let memory = Memory::with_target(after.clone());
    let record = memory.record_bytes(&[intent_frame(), preimage_frame_with(&original, &after)]);
    memory.put(&record_path(), record.clone());
    memory.fail_read_at.store(1, Ordering::SeqCst);
    let plan = confirmed(
        &memory,
        RecoverMode::Undo,
        vec![Region::sized(0, SECTOR as u64).unwrap()],
    );
    let outcome = run(&memory, Path::new("memory"), &plan);
    assert_eq!(
        outcome.state(),
        ExecutionState::NeedsRecovery,
        "{outcome:?}"
    );
    assert_eq!(
        outcome.failure(),
        Some(crate::app::execute::FailureKind::NeedsRecovery)
    );
    let reason = outcome.reason().expect("读取失败应带原因");
    assert!(reason.contains("injected target read failure"), "{reason}");
    assert_eq!(memory.target_bytes(), after, "只读判定失败不得写目标");
    assert_eq!(memory.get(&record_path()), Some(record), "记录必须保留");
}

#[test]
fn foreign_target_bytes_inherit_the_pending_record_risk_and_keep_the_record() {
    let original = vec![0xAAu8; SECTOR];
    let after = vec![0xBBu8; SECTOR];
    let foreign = vec![0x5Au8; SECTOR];
    let memory = Memory::with_target(foreign.clone());
    let record = memory.record_bytes(&[intent_frame(), preimage_frame_with(&original, &after)]);
    memory.put(&record_path(), record.clone());
    let plan = confirmed(
        &memory,
        RecoverMode::Undo,
        vec![Region::sized(0, SECTOR as u64).unwrap()],
    );
    let outcome = run(&memory, Path::new("memory"), &plan);
    assert_eq!(
        outcome.state(),
        ExecutionState::NeedsRecovery,
        "接手记录后盘面被外部改写仍是待处理风险：{outcome:?}"
    );
    assert_eq!(
        outcome.failure(),
        Some(crate::app::execute::FailureKind::NeedsRecovery)
    );
    let reason = outcome.reason().expect("拒绝应带原因");
    assert!(reason.contains("changed outside this tool"), "{reason}");
    assert_eq!(memory.target_bytes(), foreign);
    assert_eq!(memory.get(&record_path()), Some(record));
}

#[test]
fn a_restore_open_failure_inherits_the_pending_record_risk() {
    let original = vec![0xAAu8; SECTOR];
    let after = vec![0xBBu8; SECTOR];
    let memory = Memory::with_target(after.clone());
    let record = memory.record_bytes(&[intent_frame(), preimage_frame_with(&original, &after)]);
    memory.put(&record_path(), record.clone());
    memory.fail_next_open_target.store(true, Ordering::SeqCst);
    let plan = confirmed(
        &memory,
        RecoverMode::Undo,
        vec![Region::sized(0, SECTOR as u64).unwrap()],
    );
    let outcome = run(&memory, Path::new("memory"), &plan);
    assert_eq!(
        outcome.state(),
        ExecutionState::NeedsRecovery,
        "{outcome:?}"
    );
    assert_eq!(
        outcome.failure(),
        Some(crate::app::execute::FailureKind::NeedsRecovery)
    );
    let reason = outcome.reason().expect("打开失败应带原因");
    assert!(reason.contains("injected target open failure"), "{reason}");
    assert_eq!(memory.target_bytes(), after);
    assert_eq!(memory.get(&record_path()), Some(record));
}

#[test]
fn a_read_only_open_failure_after_record_confirmation_inherits_pending_risk() {
    let original = vec![0xAAu8; SECTOR];
    let after = vec![0xBBu8; SECTOR];
    let memory = Memory::with_target(after.clone());
    let record = memory.record_bytes(&[intent_frame(), preimage_frame_with(&original, &after)]);
    memory.put(&record_path(), record.clone());
    memory
        .fail_next_open_read_only
        .store(true, Ordering::SeqCst);
    let plan = confirmed(
        &memory,
        RecoverMode::Undo,
        vec![Region::sized(0, SECTOR as u64).unwrap()],
    );
    let outcome = run(&memory, Path::new("memory"), &plan);
    assert_eq!(
        outcome.state(),
        ExecutionState::NeedsRecovery,
        "已确认待处理记录后只读打开失败不得报未写：{outcome:?}"
    );
    assert_eq!(
        outcome.failure(),
        Some(crate::app::execute::FailureKind::NeedsRecovery)
    );
    assert_eq!(
        outcome.recovery(),
        Some(crate::app::execute::RecoveryResult::NeedsRecovery)
    );
    let reason = outcome.reason().expect("只读打开失败应带原因");
    assert!(
        reason.contains("injected read-only target open failure"),
        "{reason}"
    );
    assert_eq!(memory.target_bytes(), after, "只读打开失败不得写目标");
    assert_eq!(memory.get(&record_path()), Some(record), "记录必须保留");
}

#[test]
fn remove_record_if_matches_requires_exact_readback_before_deleting() {
    let memory = Memory::default();
    let path = record_path();
    let expected = vec![0xAAu8; 32];

    memory.put(&path, vec![0xBBu8; 32]);
    let error =
        remove_record_if_matches(&memory, &path, &expected).expect_err("被改写的记录必须拒绝删除");
    assert!(
        error
            .to_string()
            .contains("the record changed before it could be cleaned up"),
        "{error}"
    );
    assert_eq!(memory.get(&path), Some(vec![0xBBu8; 32]));
    assert!(!memory.events.lock().unwrap().contains(&"record-remove"));

    memory.files.lock().unwrap().remove(&path);
    let error = remove_record_if_matches(&memory, &path, &expected)
        .expect_err("已不存在的记录不能按一致删除");
    assert!(error.to_string().contains("is gone"), "{error}");
    assert!(!memory.events.lock().unwrap().contains(&"record-remove"));

    memory.put(&path, expected.clone());
    remove_record_if_matches(&memory, &path, &expected).expect("逐字节一致才删除");
    assert_eq!(memory.get(&path), None);
    assert!(memory.events.lock().unwrap().contains(&"record-remove"));
}

#[test]
fn remove_record_if_matches_keeps_an_uncertain_removal_error() {
    let memory = Memory::default();
    let path = record_path();
    let expected = vec![0xCCu8; 16];
    memory.put(&path, expected.clone());
    memory
        .fail_next_remove_uncertain
        .store(true, Ordering::SeqCst);

    let error =
        remove_record_if_matches(&memory, &path, &expected).expect_err("删除结果不确定必须上行");

    assert!(
        matches!(
            error,
            ExecError::Platform(crate::platform::PlatformError::RecordStateUncertain { .. })
        ),
        "{error:?}"
    );
    assert_eq!(memory.get(&path), None, "删除已生效但结果不确定");
}
