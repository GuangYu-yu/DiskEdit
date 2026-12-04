//! 恢复执行器的最小宿主：只实现恢复用到的那几件事，其余端口显式失败。
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use diskedit_core::record::{Frame, FrameKind, Preimage as RecordPreimage, RecordBody, encode};

use super::*;
use crate::app::decide::{Plan, Step, confirm};
use crate::app::execute::digest::Hasher;
use crate::app::execute::{ExecutionState, Outcome};
use crate::platform::{
    LoopBinding, Occupancy, PlatformError, PlatformResult, RecordEntry, StateLock, TargetHandle,
    TargetKind, ToolRun,
};

const IDENTITY: Fingerprint = Fingerprint::strong([0x42; 32]);
const SECTOR: usize = 512;

#[derive(Default)]
struct Memory {
    files: Mutex<BTreeMap<PathBuf, Vec<u8>>>,
    target: Arc<Mutex<Vec<u8>>>,
    fail_writes: Arc<std::sync::atomic::AtomicUsize>,
    /// 目标现在给出的身份；`None` 表示仍是计划绑定的那个。
    identity: Option<Fingerprint>,
}

struct Lock;

impl StateLock for Lock {}

impl Memory {
    fn with_target(bytes: Vec<u8>) -> Self {
        Self {
            files: Mutex::new(BTreeMap::new()),
            target: Arc::new(Mutex::new(bytes)),
            fail_writes: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            identity: None,
        }
    }

    fn put(&self, path: &Path, bytes: Vec<u8>) {
        self.files.lock().unwrap().insert(path.to_path_buf(), bytes);
    }

    fn get(&self, path: &Path) -> Option<Vec<u8>> {
        self.files.lock().unwrap().get(path).cloned()
    }

    /// 目标当前总字节数对应的长度代次下编码的记录。
    fn record_bytes(&self, frames: &[Frame]) -> Vec<u8> {
        let total_bytes = self.target.lock().unwrap().len() as u64;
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

struct MemoryTarget {
    bytes: Arc<Mutex<Vec<u8>>>,
    fail_writes: Arc<std::sync::atomic::AtomicUsize>,
    writes: Arc<std::sync::atomic::AtomicUsize>,
}

impl TargetHandle for MemoryTarget {
    fn path(&self) -> &Path {
        Path::new("memory")
    }
    fn len(&self) -> u64 {
        self.bytes.lock().unwrap().len() as u64
    }
    fn kind(&self) -> TargetKind {
        TargetKind::File
    }
    fn sector_size(&self) -> Option<u64> {
        Some(SECTOR as u64)
    }
    fn raw_fd(&self) -> Option<i32> {
        // 内存测试句柄不持有宿主描述符，不能被载体按继承方式转交。
        None
    }
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> PlatformResult<usize> {
        let bytes = self.bytes.lock().unwrap();
        let start = offset as usize;
        if start >= bytes.len() {
            return Ok(0);
        }
        let len = buf.len().min(bytes.len() - start);
        buf[..len].copy_from_slice(&bytes[start..start + len]);
        Ok(len)
    }
    fn write_at(&mut self, offset: u64, buf: &[u8]) -> PlatformResult<usize> {
        let call = self
            .writes
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
            + 1;
        if self.fail_writes.load(std::sync::atomic::Ordering::SeqCst) == call {
            return Err(PlatformError::parse("injected rollback write failure"));
        }
        let mut bytes = self.bytes.lock().unwrap();
        let start = offset as usize;
        let end = start + buf.len();
        if end > bytes.len() {
            return Err(PlatformError::parse("write past the target"));
        }
        bytes[start..end].copy_from_slice(buf);
        Ok(buf.len())
    }
    fn barrier(&mut self) -> PlatformResult<()> {
        Ok(())
    }
    fn refresh_partitions(&mut self) -> PlatformResult<()> {
        Ok(())
    }
}

impl crate::platform::RecordStore for Memory {
    fn state_root(&self) -> Option<PathBuf> {
        Some(PathBuf::from("/state"))
    }

    fn is_directory(&self, _path: &Path) -> bool {
        true
    }

    fn list_record_entries(&self, _root: &Path, _name: &str) -> PlatformResult<Vec<PathBuf>> {
        Ok(Vec::new())
    }

    fn read_record(&self, path: &Path) -> PlatformResult<RecordEntry> {
        Ok(match self.get(path) {
            Some(bytes) => RecordEntry::Contents(bytes),
            None => RecordEntry::Absent,
        })
    }

    fn write_record(&self, path: &Path, bytes: &[u8]) -> PlatformResult<()> {
        self.put(path, bytes.to_vec());
        Ok(())
    }

    fn append_record(&self, path: &Path, bytes: &[u8]) -> PlatformResult<()> {
        self.files
            .lock()
            .unwrap()
            .entry(path.to_path_buf())
            .or_default()
            .extend_from_slice(bytes);
        Ok(())
    }

    fn remove_record(&self, path: &Path) -> PlatformResult<()> {
        self.files.lock().unwrap().remove(path);
        Ok(())
    }

    fn rename_record(&self, from: &Path, to: &Path) -> PlatformResult<()> {
        let mut files = self.files.lock().unwrap();
        if let Some(bytes) = files.remove(from) {
            files.insert(to.to_path_buf(), bytes);
        }
        Ok(())
    }

    fn lock_state(&self, _path: &Path) -> PlatformResult<Box<dyn StateLock>> {
        Ok(Box::new(Lock))
    }
}

impl crate::platform::ToolRunner for Memory {
    fn run(
        &self,
        _program: diskedit_core::fs::Program,
        _args: &[String],
        _deadline: std::time::Duration,
    ) -> PlatformResult<ToolRun> {
        Err(PlatformError::not_supported("no tools"))
    }

    fn check_arguments(&self, _program: diskedit_core::fs::Program) -> &'static [&'static str] {
        &[]
    }

    fn tool_available(&self, _program: diskedit_core::fs::Program) -> bool {
        false
    }

    fn tool_name(&self, _program: diskedit_core::fs::Program) -> &'static str {
        "unavailable"
    }

    fn entropy(&self, len: usize) -> PlatformResult<Vec<u8>> {
        Ok(vec![0u8; len])
    }
}

impl crate::platform::TargetIo for Memory {
    fn open_target(&self, _path: &Path) -> PlatformResult<Box<dyn TargetHandle>> {
        Ok(Box::new(MemoryTarget {
            bytes: Arc::clone(&self.target),
            fail_writes: Arc::clone(&self.fail_writes),
            writes: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        }))
    }

    fn open_target_read_only(&self, _path: &Path) -> PlatformResult<Box<dyn TargetHandle>> {
        Ok(Box::new(MemoryTarget {
            bytes: Arc::clone(&self.target),
            fail_writes: Arc::clone(&self.fail_writes),
            writes: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        }))
    }

    fn open_target_direct(
        &self,
        _path: &std::path::Path,
    ) -> crate::platform::PlatformResult<Box<dyn crate::platform::TargetHandle>> {
        Err(crate::platform::PlatformError::not_supported(
            "this platform has no direct-I/O target backend",
        ))
    }

    fn path_kind(&self, _path: &Path) -> TargetKind {
        TargetKind::File
    }

    fn is_partition_node(&self, _path: &Path) -> bool {
        false
    }

    fn identity(&self, _path: &Path) -> PlatformResult<Fingerprint> {
        Ok(self.identity.unwrap_or(IDENTITY))
    }

    fn compare_devices(
        &self,
        _target: &std::path::Path,
        _reported: &std::path::Path,
    ) -> crate::platform::DeviceMatch {
        crate::platform::DeviceMatch::Unknown(
            "this host cannot compare device identities".to_owned(),
        )
    }
}

impl crate::platform::OccupancyProbe for Memory {
    fn occupancy(&self, _path: &Path) -> PlatformResult<Occupancy> {
        Ok(Occupancy::Idle)
    }

    fn minimum_content_bytes(
        &self,
        _path: &std::path::Path,
    ) -> crate::platform::PlatformResult<Option<u64>> {
        Ok(None)
    }

    fn content_occupancy_at(&self, _path: &Path, _offset: u64) -> PlatformResult<Occupancy> {
        Ok(Occupancy::Idle)
    }
}

impl crate::platform::MountControl for Memory {
    fn filesystem_ready(&self, _path: &std::path::Path) -> bool {
        false
    }

    fn mount_facts(
        &self,
        _path: &std::path::Path,
    ) -> crate::platform::PlatformResult<crate::platform::MountFacts> {
        Err(crate::platform::PlatformError::not_supported(
            "this host does not resolve mount points",
        ))
    }

    fn partition_mount(
        &self,
        _disk: &std::path::Path,
        _partition: u32,
    ) -> crate::platform::PlatformResult<crate::platform::PartitionMount> {
        Err(crate::platform::PlatformError::not_supported(
            "this host does not resolve partition mounts",
        ))
    }

    fn swap_active(
        &self,
        _disk: &std::path::Path,
        _partition: u32,
    ) -> crate::platform::PlatformResult<bool> {
        Err(crate::platform::PlatformError::not_supported(
            "this host does not report active swap",
        ))
    }

    fn resize_partition_live(
        &self,
        _disk: &std::path::Path,
        _partition: u32,
        _start_bytes: u64,
        _len_bytes: u64,
        _expected: diskedit_core::fingerprint::Fingerprint,
    ) -> crate::platform::PlatformResult<()> {
        Err(crate::platform::PlatformError::not_supported(
            "this host cannot resize a partition in the kernel view",
        ))
    }

    fn bind_loop(&self, _path: &Path, _offset: u64, _len: u64) -> PlatformResult<LoopBinding> {
        Err(PlatformError::not_supported("no loop"))
    }

    fn partition_device(&self, _disk: &Path, _number: u32) -> PlatformResult<PathBuf> {
        Err(PlatformError::not_supported("no partitions"))
    }
}

impl crate::platform::CarrierHost for Memory {
    fn carrier(
        &self,
    ) -> crate::platform::PlatformResult<Option<Box<dyn crate::platform::Carrier>>> {
        Ok(None)
    }

    fn create_directory_all(&self, _path: &Path) -> PlatformResult<()> {
        Ok(())
    }

    fn remove_directory(&self, _path: &Path) -> PlatformResult<()> {
        Ok(())
    }

    fn remove_directory_tree(&self, _path: &Path) -> PlatformResult<()> {
        Ok(())
    }

    fn temporary_directory(&self, _tag: &str) -> PlatformResult<PathBuf> {
        Err(PlatformError::not_supported("no temp"))
    }

    fn restrict_directory(&self, _path: &Path) -> PlatformResult<()> {
        // 内存替身不落盘，没有目录位可收敛。
        Ok(())
    }
}

impl Platform for Memory {}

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
    assert_eq!(
        memory.target.lock().unwrap().as_slice(),
        original.as_slice()
    );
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
    assert_eq!(memory.target.lock().unwrap().as_slice(), &[0x55u8; SECTOR]);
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
        memory.target.lock().unwrap().as_slice(),
        after.as_slice(),
        "replay 补完记录里的表区写入，落到写后字节"
    );
    assert!(memory.get(&record_path()).is_none());
}

#[test]
fn a_torn_record_prefix_is_decided_without_consulting_the_target() {
    // 记录停在原像帧中间：那一帧对应的写入尚未发生。目标里这段即使已被别的程序
    // 改过，也不能被当成"本工具写了一半"而回写；结论只由记录前缀给出。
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
        recovered(&outcome),
        "不完整的原像帧不构成回写依据，清理记录即可：{:?}",
        outcome.reason()
    );
    assert_eq!(
        memory.target.lock().unwrap().as_slice(),
        foreign.as_slice(),
        "外部改动不得被当成写了一半的字节覆盖"
    );
    assert!(memory.get(&record_path()).is_none(), "记录应被清理");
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
        memory.target.lock().unwrap().as_slice(),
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
        memory.target.lock().unwrap().as_slice(),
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
    assert_eq!(memory.target.lock().unwrap().as_slice(), after.as_slice());
    assert!(memory.get(&record_path()).is_none());
}

#[test]
fn a_partial_move_without_a_table_write_is_refused_by_replay() {
    // 数据步已经不可逆地写过，记录里却没有表区写后字节：向前完成无处可写，退回旧表
    // 又会让自重叠搬移留下的唯一副本失去指向。保留记录，交用户重跑或显式 release。
    let memory = Memory::with_target(vec![0xAAu8; SECTOR]);
    let mut progress = intent_frame();
    progress.seq = 1;
    progress.kind = FrameKind::Progress;
    progress.completed = true;
    progress.irreversible = true;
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
    assert!(memory.get(&record_path()).is_some(), "拒绝后必须保留记录");
    assert_eq!(memory.target.lock().unwrap().as_slice(), &[0xAAu8; SECTOR]);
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
        memory.target.lock().unwrap().as_slice(),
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
    assert_eq!(memory.target.lock().unwrap().as_slice(), &[0x5Au8; SECTOR]);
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
    assert_eq!(memory.target.lock().unwrap().as_slice(), &[0x55u8; SECTOR]);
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
    assert_eq!(memory.target.lock().unwrap().as_slice(), &[0x55u8; SECTOR]);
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
        .fail_writes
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
    let target = memory.target.lock().unwrap().clone();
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
        memory.target.lock().unwrap().as_slice(),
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
        memory.target.lock().unwrap().as_slice(),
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
    assert_eq!(memory.target.lock().unwrap().as_slice(), &[0x55u8; SECTOR]);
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
    assert_eq!(memory.target.lock().unwrap().as_slice(), &[0x55u8; SECTOR]);
}
