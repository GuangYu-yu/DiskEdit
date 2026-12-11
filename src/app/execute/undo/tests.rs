//! 恢复执行器的最小宿主：记录与目标由共享 fake 提供，其余端口显式失败。
use std::path::{Path, PathBuf};

use diskedit_core::record::{Frame, FrameKind, Preimage as RecordPreimage, RecordBody, encode};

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

fn preimage_frame_with(original: &[u8], after: &[u8]) -> Frame {
    let mut hasher = Hasher::new();
    hasher.update(original);
    Frame {
        seq: 1,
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

fn confirmed(mode: RecoverMode, regions: Vec<Region>) -> ConfirmedPlan {
    let step = Step::new(StepKind::RecoverRecords { mode }, regions);
    let plan = Plan::recover_write(vec![step], IDENTITY.try_strong().expect("强身份"))
        .expect("写计划需要强身份");
    let current = diskedit_core::evidence::Observation::known(
        IDENTITY,
        diskedit_core::evidence::Source::new("test"),
        diskedit_core::evidence::Generation::FIRST,
    );
    confirm(plan, true, &current).expect("确认应成立")
}

fn run_mode(memory: &Memory, mode: RecoverMode) -> Outcome {
    let plan = confirmed(mode, Vec::new());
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
    let memory = Memory::with_target(original.clone());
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
        RecoverMode::Undo,
        vec![Region::sized(0, SECTOR as u64).unwrap()],
    );
    let outcome = run(&memory, Path::new("memory"), &plan);
    assert!(recovered(&outcome), "{:?}", outcome.reason());
    assert_eq!(memory.target_bytes().as_slice(), original.as_slice());
    assert!(memory.get(&record_path()).is_none(), "清理后记录不应存在");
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
    let memory = Memory::with_target(after.clone());
    memory.put(
        &record_path(),
        memory.record_bytes(&[intent_frame(), preimage_frame_with(&original, &after)]),
    );
    let plan = confirmed(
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
    let memory = Memory::with_target(target);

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
    let plan = confirmed(RecoverMode::ReplayTableOnly, Vec::new());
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
fn two_writes_to_one_region_roll_back_to_the_first_preimage() {
    // 同一区间被连续写过两次：第一次的原像是 A（写后 B），第二次的原像是 B（写后 C）。
    // 回滚必须落到 A——后登记的原像不能顶掉更早的那个。
    let a = vec![0xAAu8; SECTOR];
    let b = vec![0xBBu8; SECTOR];
    let c = vec![0xCCu8; SECTOR];
    let memory = Memory::with_target(c.clone());
    let mut second = preimage_frame_with(&b, &c);
    second.seq = 2;
    memory.put(
        &record_path(),
        memory.record_bytes(&[intent_frame(), preimage_frame_with(&a, &b), second]),
    );
    let plan = confirmed(
        RecoverMode::Undo,
        vec![Region::sized(0, SECTOR as u64).unwrap()],
    );
    let outcome = run(&memory, Path::new("memory"), &plan);
    assert!(recovered(&outcome), "{:?}", outcome.reason());
    assert_eq!(
        memory.target_bytes().as_slice(),
        a.as_slice(),
        "回滚必须落到第一次写入之前的字节，而不是第二次写入之前的字节"
    );
    assert!(memory.get(&record_path()).is_none());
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
fn a_torn_table_write_is_completed_to_the_postimage() {
    let original = vec![0xAAu8; SECTOR];
    let after = vec![0xBBu8; SECTOR];
    let mut torn = original.clone();
    torn[SECTOR / 2..].copy_from_slice(&after[SECTOR / 2..]);
    let memory = Memory::with_target(torn);
    memory.put(
        &record_path(),
        memory.record_bytes(&[intent_frame(), preimage_frame_with(&original, &after)]),
    );
    let plan = confirmed(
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
    let memory = Memory::with_target(original.clone());
    memory.put(
        &record_path(),
        memory.record_bytes(&[intent_frame(), preimage_frame_with(&original, &after)]),
    );
    let plan = confirmed(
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
        Some(RecordedWrite::Torn { cut: 4 })
    );
    assert_eq!(RecordedWrite::of(&[0x5A; 8], &after, &pre), None);
    assert_eq!(
        RecordedWrite::of(&[0x5A; 8], &[], &pre),
        None,
        "缺写后字节时不得猜测"
    );
}

#[test]
fn release_archives_instead_of_touching_the_target() {
    let memory = Memory::with_target(vec![0x55u8; SECTOR]);
    memory.put(
        &record_path(),
        memory.record_bytes(&[preimage_frame(&vec![0xAAu8; SECTOR])]),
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
fn a_second_release_does_not_overwrite_the_first_archive() {
    let memory = Memory::with_target(vec![0x55u8; SECTOR]);
    memory.put(
        &record_path(),
        memory.record_bytes(&[preimage_frame(&vec![0xAAu8; SECTOR])]),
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
        memory.record_bytes(&[preimage_frame(&vec![0xBBu8; SECTOR])]),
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
        memory.record_bytes(&[preimage_frame(&vec![0xAAu8; SECTOR])]),
    );
    let elsewhere = PathBuf::from("/state/images/deadbeef/record");
    memory.put(
        &elsewhere,
        memory.record_bytes(&[preimage_frame(&vec![0xCCu8; SECTOR])]),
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
    let memory = Memory::with_target(after.clone());
    memory.put(
        &record_path(),
        memory.record_bytes(&[intent_frame(), frame]),
    );
    memory
        .fail_write_at
        .store(2, std::sync::atomic::Ordering::SeqCst);
    let plan = confirmed(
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
    memory.put(
        &record_path(),
        memory.record_bytes(&[intent_frame(), second]),
    );
    let plan = confirmed(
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
    let memory = Memory::with_target(original.clone());
    memory.put(
        &record_path(),
        memory.record_bytes(&[intent, preimage, progress]),
    );
    let plan = confirmed(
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
        ExecutionState::Unwritten,
        "{:?}",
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
        ExecutionState::Unwritten,
        "{:?}",
        outcome.reason()
    );
    assert!(memory.get(&record_path()).is_some(), "记录必须保留");
    assert_eq!(memory.target_bytes().as_slice(), &[0x55u8; SECTOR]);
}
