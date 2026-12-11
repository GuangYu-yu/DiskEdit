//! 故障注入：用内存宿主驱动搬移执行器，覆盖写/刷盘/回读/记录落盘的失败分支。
//!
//! 全部目标写入收进唯一写通道（`app::execute::write`），搬移执行器
//! （`app::execute::relocate`）在其上先后做数据步与表步。这里用可注入失败的
//! 内存宿主覆盖同一批失败面：写前失败落 4，写过之后的失败落 5。

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use diskedit::app::decide::plan::model::PartitionGeometry;
use diskedit::app::decide::plan::step::TableSegment;
use diskedit::app::decide::{OccupancyScope, OccupancySnapshot, Plan, Step, StepKind, confirm};
use diskedit::app::execute::filesystem;
use diskedit::app::execute::relocate;
use diskedit::app::execute::resize;
use diskedit::app::execute::table;
use diskedit::app::execute::{ExecutionState, FailureKind, Outcome};
use diskedit::app::observe::TableFormat;
use diskedit::app::observe::records::{RECORD_FILE, hex16};
use diskedit::app::report::exit::{ENVIRONMENT, PARTIAL, REFUSED, SUCCESS, UNSUPPORTED, exit_of};
use diskedit::platform::{
    LoopBinding, Occupancy, PartitionMount, Platform, PlatformError, PlatformResult, RecordEntry,
    StateLock, TargetHandle, TargetKind, ToolRun,
};
use diskedit_core::evidence::{Generation, Observation, Source};
use diskedit_core::fingerprint::Fingerprint;
use diskedit_core::fs::FsKind;
use diskedit_core::record::{Disposition, FrameKind, RecoveryExpectation, decode, recover};
use diskedit_core::region::Region;
use diskedit_core::table::stamp::{stamp_regions, table_stamp};

const SECTOR: u64 = 512;
const TOTAL: u64 = 16 * SECTOR;
const IDENTITY: Fingerprint = Fingerprint::strong([0x42; 32]);

/// 一次运行里注入的失败位置（调用序号从 1 起）。
#[derive(Clone, Copy, Default)]
struct Faults {
    fail_read: Option<usize>,
    fail_write: Option<usize>,
    corrupt_write: Option<usize>,
    fail_barrier: Option<usize>,
    fail_state_write: Option<usize>,
    fail_state_remove: Option<usize>,
}

#[derive(Default)]
struct Counts {
    reads: AtomicUsize,
    writes: AtomicUsize,
    barriers: AtomicUsize,
    state_writes: AtomicUsize,
    state_removes: AtomicUsize,
}

struct Lock;
impl StateLock for Lock {}

struct FaultTarget {
    bytes: Arc<Mutex<Vec<u8>>>,
    faults: Arc<Faults>,
    counts: Arc<Counts>,
    sector: Option<u64>,
    kind: TargetKind,
    identity: Fingerprint,
}

impl TargetHandle for FaultTarget {
    fn path(&self) -> &Path {
        Path::new("memory")
    }
    fn len(&self) -> u64 {
        self.bytes.lock().unwrap().len() as u64
    }
    fn kind(&self) -> TargetKind {
        self.kind
    }
    fn sector_size(&self) -> Option<u64> {
        self.sector
    }
    fn raw_fd(&self) -> Option<i32> {
        // 内存测试句柄不持有宿主描述符，不能被载体按继承方式转交。
        None
    }
    fn identity(&self) -> PlatformResult<Fingerprint> {
        Ok(self.identity)
    }
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> PlatformResult<usize> {
        let call = self.counts.reads.fetch_add(1, Ordering::SeqCst) + 1;
        if self.faults.fail_read == Some(call) {
            return Err(PlatformError::parse("injected read failure"));
        }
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
        let call = self.counts.writes.fetch_add(1, Ordering::SeqCst) + 1;
        if self.faults.fail_write == Some(call) {
            return Err(PlatformError::parse("injected write failure"));
        }
        let mut bytes = self.bytes.lock().unwrap();
        let start = offset as usize;
        let end = start + buf.len();
        if end > bytes.len() {
            return Err(PlatformError::parse("write past the target"));
        }
        bytes[start..end].copy_from_slice(buf);
        if self.faults.corrupt_write == Some(call) {
            // 写入声称成功，但盘面被外力改掉：回读核对必须发现摘要不符。
            bytes[start] ^= 0xFF;
        }
        Ok(buf.len())
    }
    fn barrier(&mut self) -> PlatformResult<()> {
        let call = self.counts.barriers.fetch_add(1, Ordering::SeqCst) + 1;
        if self.faults.fail_barrier == Some(call) {
            return Err(PlatformError::parse("injected flush failure"));
        }
        Ok(())
    }
    fn refresh_partitions(&mut self) -> PlatformResult<()> {
        Ok(())
    }
}

struct Memory {
    files: Mutex<BTreeMap<PathBuf, Vec<u8>>>,
    target: Arc<Mutex<Vec<u8>>>,
    faults: Arc<Faults>,
    counts: Arc<Counts>,
    sector: Option<u64>,
    kind: TargetKind,
    /// 目标自身能否给出 Strong 身份；块设备无 WWN/EUI/可重复序列号时为 `false`。
    strong_identity: bool,
    /// `list_record_entries` 报告的条目（`records list --root` 用）。
    scan_files: Vec<PathBuf>,
    /// 读取记录位置时注入"读不到"（不是"不存在"）。
    read_failure: bool,
    /// 身份探测读失败：不得折成"没有身份"。
    identity_failure: bool,
    /// 计划与执行之间可改写的目标身份。
    identity: Mutex<Fingerprint>,
    /// 计划与执行之间可改写的整目标占用。
    occupancy: Mutex<Occupancy>,
    /// 挂载点反查的回报；`None` 表示这台宿主不解析挂载点。
    mount: Mutex<Option<diskedit::platform::MountFacts>>,
}

impl Memory {
    fn new(bytes: Vec<u8>, faults: Faults) -> Self {
        Self {
            files: Mutex::new(BTreeMap::new()),
            target: Arc::new(Mutex::new(bytes)),
            faults: Arc::new(faults),
            counts: Arc::new(Counts::default()),
            sector: Some(SECTOR),
            kind: TargetKind::File,
            strong_identity: true,
            scan_files: Vec::new(),
            read_failure: false,
            identity_failure: false,
            identity: Mutex::new(IDENTITY),
            occupancy: Mutex::new(Occupancy::Idle),
            mount: Mutex::new(None),
        }
    }

    /// 让挂载点反查回报指定的挂载事实；默认回报"本机不解析挂载点"。
    fn set_mount(&self, facts: diskedit::platform::MountFacts) {
        *self.mount.lock().unwrap() = Some(facts);
    }

    fn set_identity(&self, identity: Fingerprint) {
        *self.identity.lock().unwrap() = identity;
    }

    fn set_occupancy(&self, occupancy: Occupancy) {
        *self.occupancy.lock().unwrap() = occupancy;
    }

    fn current_identity(&self) -> Fingerprint {
        if self.strong_identity {
            *self.identity.lock().unwrap()
        } else {
            Fingerprint::unusable([0u8; 32])
        }
    }

    /// 以指定的内核扇区尺寸回报构造宿主；`None` 表示普通文件（无内核值）。
    fn with_sector_size(bytes: Vec<u8>, sector: u64, faults: Faults) -> Self {
        Self {
            files: Mutex::new(BTreeMap::new()),
            target: Arc::new(Mutex::new(bytes)),
            faults: Arc::new(faults),
            counts: Arc::new(Counts::default()),
            sector: Some(sector),
            ..Self::new(Vec::new(), Faults::default())
        }
    }

    /// 以"块设备但内核没回报逻辑扇区尺寸"的形态回报：没有任何可信的块大小。
    fn block_device_without_sector(bytes: Vec<u8>) -> Self {
        Self {
            target: Arc::new(Mutex::new(bytes)),
            kind: TargetKind::BlockDevice,
            sector: None,
            ..Self::new(Vec::new(), Faults::default())
        }
    }

    /// 以"块设备但无自身稳定身份"的形态回报：`--alias` 在这里才适用。
    fn weak_block_device(bytes: Vec<u8>) -> Self {
        Self {
            target: Arc::new(Mutex::new(bytes)),
            kind: TargetKind::BlockDevice,
            strong_identity: false,
            ..Self::new(Vec::new(), Faults::default())
        }
    }
}

impl diskedit::platform::RecordStore for Memory {
    fn state_root(&self) -> Option<PathBuf> {
        Some(PathBuf::from("/state"))
    }

    fn is_directory(&self, _path: &Path) -> bool {
        self.kind == TargetKind::File
    }

    fn list_record_entries(&self, _root: &Path, _name: &str) -> PlatformResult<Vec<PathBuf>> {
        Ok(self.scan_files.clone())
    }

    fn read_record(&self, path: &Path) -> PlatformResult<RecordEntry> {
        if self.read_failure {
            return Err(PlatformError::parse("injected record read failure"));
        }
        Ok(match self.files.lock().unwrap().get(path).cloned() {
            Some(bytes) => RecordEntry::Contents(bytes),
            None => RecordEntry::Absent,
        })
    }

    fn write_record(&self, path: &Path, bytes: &[u8]) -> PlatformResult<()> {
        let call = self.counts.state_writes.fetch_add(1, Ordering::SeqCst) + 1;
        if self.faults.fail_state_write == Some(call) {
            return Err(PlatformError::parse("injected record write failure"));
        }
        self.files
            .lock()
            .unwrap()
            .insert(path.to_path_buf(), bytes.to_vec());
        Ok(())
    }

    fn append_record(&self, path: &Path, bytes: &[u8]) -> PlatformResult<()> {
        let call = self.counts.state_writes.fetch_add(1, Ordering::SeqCst) + 1;
        if self.faults.fail_state_write == Some(call) {
            return Err(PlatformError::parse("injected record write failure"));
        }
        self.files
            .lock()
            .unwrap()
            .entry(path.to_path_buf())
            .or_default()
            .extend_from_slice(bytes);
        Ok(())
    }

    fn remove_record(&self, path: &Path) -> PlatformResult<()> {
        let call = self.counts.state_removes.fetch_add(1, Ordering::SeqCst) + 1;
        if self.faults.fail_state_remove == Some(call) {
            return Err(PlatformError::parse("injected record remove failure"));
        }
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

impl diskedit::platform::ToolRunner for Memory {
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

impl diskedit::platform::TargetIo for Memory {
    fn open_target(&self, _path: &Path) -> PlatformResult<Box<dyn TargetHandle>> {
        Ok(Box::new(FaultTarget {
            bytes: Arc::clone(&self.target),
            faults: Arc::clone(&self.faults),
            counts: Arc::clone(&self.counts),
            sector: self.sector,
            kind: self.kind,
            identity: self.current_identity(),
        }))
    }

    fn open_target_read_only(&self, _path: &Path) -> PlatformResult<Box<dyn TargetHandle>> {
        Ok(Box::new(FaultTarget {
            bytes: Arc::clone(&self.target),
            faults: Arc::clone(&self.faults),
            counts: Arc::clone(&self.counts),
            sector: self.sector,
            kind: self.kind,
            identity: self.current_identity(),
        }))
    }

    fn open_target_direct(
        &self,
        _path: &std::path::Path,
    ) -> diskedit::platform::PlatformResult<Box<dyn diskedit::platform::TargetHandle>> {
        Err(diskedit::platform::PlatformError::not_supported(
            "this platform has no direct-I/O target backend",
        ))
    }

    fn path_kind(&self, _path: &Path) -> TargetKind {
        self.kind
    }

    /// 这个假端口模拟一台可写宿主；平台能力门只应被它放过，而不是被宿主决定。
    fn supports_writes(&self) -> bool {
        true
    }

    fn is_partition_node(&self, _path: &Path) -> bool {
        false
    }

    fn identity(&self, _path: &Path) -> PlatformResult<Fingerprint> {
        if self.identity_failure {
            return Err(PlatformError::parse("injected identity read failure"));
        }
        Ok(self.current_identity())
    }

    fn compare_devices(
        &self,
        _target: &std::path::Path,
        _reported: &std::path::Path,
    ) -> diskedit::platform::DeviceMatch {
        diskedit::platform::DeviceMatch::Unknown(
            "this host cannot compare device identities".to_owned(),
        )
    }
}

impl diskedit::platform::OccupancyProbe for Memory {
    fn occupancy(&self, _path: &Path) -> PlatformResult<Occupancy> {
        Ok(self.occupancy.lock().unwrap().clone())
    }

    fn minimum_content_bytes(
        &self,
        _path: &std::path::Path,
    ) -> diskedit::platform::PlatformResult<Option<u64>> {
        Ok(None)
    }

    fn content_occupancy_at(&self, _path: &Path, _offset: u64) -> PlatformResult<Occupancy> {
        Ok(Occupancy::Idle)
    }
}

impl diskedit::platform::MountControl for Memory {
    fn filesystem_ready(&self, _path: &Path) -> bool {
        self.kind == TargetKind::BlockDevice
    }

    fn mount_facts(
        &self,
        _path: &std::path::Path,
    ) -> diskedit::platform::PlatformResult<diskedit::platform::MountFacts> {
        match self.mount.lock().unwrap().clone() {
            Some(facts) => Ok(facts),
            None => Err(diskedit::platform::PlatformError::not_supported(
                "this host does not resolve mount points",
            )),
        }
    }

    fn partition_mount(&self, _disk: &Path, _partition: u32) -> PlatformResult<PartitionMount> {
        Ok(PartitionMount::NotMounted)
    }

    fn swap_active(&self, _disk: &Path, _partition: u32) -> PlatformResult<bool> {
        Ok(false)
    }

    fn resize_partition_live(
        &self,
        _disk: &std::path::Path,
        _partition: u32,
        _start_bytes: u64,
        _len_bytes: u64,
        _expected: diskedit_core::fingerprint::Fingerprint,
    ) -> diskedit::platform::PlatformResult<()> {
        Err(diskedit::platform::PlatformError::not_supported(
            "this host cannot resize a partition in the kernel view",
        ))
    }

    fn bind_loop(&self, _path: &Path, _offset: u64, _len: u64) -> PlatformResult<LoopBinding> {
        Err(PlatformError::not_supported("no loop"))
    }

    /// 假端口模拟一台带分区节点的整盘：分区设备按真实命名规则派生（`memory1`），
    /// 其占用与整盘同源。分区级占用探测（挂载/swap/holders）因此可以如常完成。
    fn partition_device(&self, disk: &Path, number: u32) -> PlatformResult<PathBuf> {
        let name = disk
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or_else(|| PlatformError::parse("block device path has no name"))?;
        Ok(disk.with_file_name(format!("{name}{number}")))
    }
}

impl diskedit::platform::CarrierHost for Memory {
    fn carrier(
        &self,
    ) -> diskedit::platform::PlatformResult<Option<Box<dyn diskedit::platform::Carrier>>> {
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

impl diskedit::platform::PlatformRole for Memory {}

impl Platform for Memory {}

fn initial_bytes() -> Vec<u8> {
    (0..TOTAL).map(|i| (i % 251) as u8 ^ 0x5a).collect()
}

fn stamp_of(bytes: &[u8]) -> [u8; 32] {
    let parts: Vec<Vec<u8>> = stamp_regions(TOTAL, SECTOR)
        .into_iter()
        .map(|region| bytes[region.start() as usize..region.end() as usize].to_vec())
        .collect();
    let refs: Vec<&[u8]> = parts.iter().map(Vec::as_slice).collect();
    table_stamp(&refs)
}

/// 一份左移两扇区的搬移计划，外加一个单扇区的表写入步。
fn move_plan(stamp: [u8; 32]) -> diskedit::app::decide::ConfirmedPlan {
    let source = Region::sized(2 * SECTOR, 4 * SECTOR).expect("源区间");
    let destination = Region::sized(0, 4 * SECTOR).expect("目标区间");
    let data = Step::new(
        StepKind::MovePartition {
            partition: 1,
            source_lba: 2,
            offset_sectors: -2,
            chunk: 2 * SECTOR,
            ntfs_hidden: false,
        },
        vec![source, destination],
    );

    let table_region = Region::sized(8 * SECTOR, SECTOR).expect("表区间");
    let table = Step::new(
        StepKind::WriteTable {
            intent: diskedit::app::decide::TableWriteIntent::Edit,
            format: TableFormat::Mbr,
            segment_size: SECTOR,
            stamp,
            segments: vec![TableSegment {
                region: table_region,
                bytes: vec![0x33; SECTOR as usize],
            }],
        },
        vec![table_region],
    );

    let plan = Plan::write(
        vec![data, table],
        IDENTITY.try_strong().expect("强身份"),
        stamp,
    )
    .expect("写计划需要强身份");
    let current = Observation::known(IDENTITY, Source::new("test"), Generation::FIRST);
    confirm(plan, true, &current).expect("确认应成立")
}

fn run(faults: Faults) -> (Outcome, Memory) {
    let bytes = initial_bytes();
    let stamp = stamp_of(&bytes);
    let memory = Memory::new(bytes, faults);
    let plan = move_plan(stamp);
    let outcome = relocate::run(&memory, Path::new("memory"), &plan);
    (outcome, memory)
}

fn assert_partial(outcome: &Outcome, what: &str) {
    assert_eq!(
        outcome.state(),
        ExecutionState::NeedsRecovery,
        "{what}: {:?}",
        outcome.reason()
    );
    assert_eq!(exit_of(outcome), PARTIAL, "{what}");
}

#[test]
fn a_step_cannot_mint_a_second_write_token() {
    use diskedit::app::execute::transaction::RecordSession;

    let memory = Memory::new(initial_bytes(), Faults::default());
    let mut session = RecordSession::prepare(&memory, IDENTITY, TOTAL).expect("记录会话");
    let region = Region::sized(0, SECTOR).expect("区间");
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
fn a_failed_source_read_changes_nothing_and_reports_no_mutation() {
    // 写前表戳在 8 KiB 目标上只需一次读；第二次读就是数据步的第一个源块。
    let (outcome, memory) = run(Faults {
        fail_read: Some(2),
        ..Faults::default()
    });
    assert_eq!(
        outcome.state(),
        ExecutionState::Unwritten,
        "{:?}",
        outcome.reason()
    );
    assert_eq!(exit_of(&outcome), ENVIRONMENT);
    // 源读失败发生在首次写之前，目标字节不变。
    assert_eq!(*memory.target.lock().unwrap(), initial_bytes());
}

#[test]
fn a_write_failure_after_the_first_block_reports_partial() {
    // 第一块写完（目标已被改过），第二块写失败：应报待恢复。
    let (outcome, _memory) = run(Faults {
        fail_write: Some(2),
        ..Faults::default()
    });
    assert_partial(&outcome, "数据写入失败");
}

#[test]
fn a_failed_data_flush_reports_partial() {
    let (outcome, _memory) = run(Faults {
        fail_barrier: Some(1),
        ..Faults::default()
    });
    assert_partial(&outcome, "数据刷盘失败");
}

#[test]
fn data_that_does_not_read_back_reports_partial() {
    let (outcome, _memory) = run(Faults {
        corrupt_write: Some(1),
        ..Faults::default()
    });
    assert_partial(&outcome, "回读不符");
}

#[test]
fn a_failed_progress_checkpoint_reports_partial() {
    // 第一次状态写入是意图帧；第二次是数据块的进度帧。
    let (outcome, _memory) = run(Faults {
        fail_state_write: Some(2),
        ..Faults::default()
    });
    assert_partial(&outcome, "进度记录落盘失败");
}

#[test]
fn a_failed_table_write_after_the_move_reports_partial() {
    // 前两次写入是数据块，第三次是表写。
    let (outcome, _memory) = run(Faults {
        fail_write: Some(3),
        ..Faults::default()
    });
    assert_partial(&outcome, "表写失败");
}

#[test]
fn a_failed_table_flush_reports_partial() {
    // 第一次刷盘是数据步，第二次是表步。
    let (outcome, _memory) = run(Faults {
        fail_barrier: Some(2),
        ..Faults::default()
    });
    assert_partial(&outcome, "表刷盘失败");
}

#[test]
fn a_table_that_changes_after_the_write_reports_partial() {
    // 第三次写是表步；写入声称成功但盘面被外力改掉：回读核对必须发现摘要不符，
    // 按"表已落盘、待恢复"报部分完成，而不是当作成功。
    let (outcome, _memory) = run(Faults {
        corrupt_write: Some(3),
        ..Faults::default()
    });
    assert_partial(&outcome, "表回读不符");
}

/// 记录文件路径：与执行器一致的 `<state>/images/<hex16>/record`。
fn record_path() -> PathBuf {
    PathBuf::from("/state")
        .join("images")
        .join(hex16(IDENTITY))
        .join(RECORD_FILE)
}

fn read_record(memory: &Memory) -> Vec<u8> {
    memory
        .files
        .lock()
        .unwrap()
        .get(&record_path())
        .cloned()
        .expect("失败后记录必须保留")
}

#[test]
fn a_relocation_interruption_leaves_only_table_preimages_and_keeps_old_source() {
    // 第二块写失败：数据步已写过第一块，记录里只应有意图帧与进度帧，
    // 不应出现任何数据区原像；被搬走的源区此后仍保留旧字节（数据步不回滚）。
    let (outcome, memory) = run(Faults {
        fail_write: Some(2),
        ..Faults::default()
    });
    assert_partial(&outcome, "搬移中断");

    let decoded = decode(&read_record(&memory)).expect("记录应可解码");
    assert!(
        decoded
            .frames
            .iter()
            .all(|frame| frame.kind != FrameKind::Preimage),
        "中断在数据步时不应登记任何原像：{:?}",
        decoded.frames
    );

    // 源区 LBA2..6（字节 1024..3072）不参与回滚，旧字节原样保留。
    let target = memory.target.lock().unwrap();
    let initial = initial_bytes();
    assert_eq!(&target[1024..3072], &initial[1024..3072], "旧源区不得清零");
}

/// 把一次中断后的目标字节与记录原样搬到一台没有故障的宿主上，模拟重新运行。
fn resumed_memory(memory: &Memory) -> Memory {
    resumed_memory_with(memory, Faults::default())
}

/// 与 [`resumed_memory`] 相同，但允许在重跑的宿主上继续注入失败。
fn resumed_memory_with(memory: &Memory, faults: Faults) -> Memory {
    let resumed = Memory::new(memory.target.lock().unwrap().clone(), faults);
    *resumed.files.lock().unwrap() = memory.files.lock().unwrap().clone();
    resumed
}

/// "已接手盘上续跑记录，但重跑在写下任何目标字节之前停下"的通用断言。
///
/// 本次确实一个字节都没写，但盘上的未终结记录说明上一次运行可能已经动过目标；
/// 归档成"未写/目标字节未变"（退出码 4）与盘面相反，只能是待恢复。
fn assert_adopted_record_is_not_unwritten(outcome: &Outcome, what: &str) {
    assert_ne!(
        outcome.state(),
        ExecutionState::Unwritten,
        "{what}: 已接手续跑记录时不得报未写：{:?}",
        outcome.reason()
    );
    assert_ne!(
        outcome.failure(),
        Some(FailureKind::FailedBeforeWrite),
        "{what}: 已接手续跑记录时不得按「目标字节未变」归档：{:?}",
        outcome.reason()
    );
    assert_eq!(
        outcome.state(),
        ExecutionState::NeedsRecovery,
        "{what}: {:?}",
        outcome.reason()
    );
    assert_eq!(
        outcome.failure(),
        Some(FailureKind::NeedsRecovery),
        "{what}"
    );
    assert_eq!(exit_of(outcome), PARTIAL, "{what}");
}

/// 搬移区间必须落在摘要取样窗口（首尾各 1 MiB）之外，否则数据步本身就会改掉
/// 计划里的表摘要，续跑在写前核对阶段被当成"目标已变"。
const RESUME_TOTAL: u64 = 8192;
const RESUME_SOURCE_LBA: u64 = 2048;

fn resume_bytes() -> Vec<u8> {
    (0..RESUME_TOTAL * SECTOR)
        .map(|i| (i % 251) as u8 ^ 0x5a)
        .collect()
}

fn resume_stamp(bytes: &[u8]) -> [u8; 32] {
    let parts: Vec<Vec<u8>> = stamp_regions(RESUME_TOTAL * SECTOR, SECTOR)
        .into_iter()
        .map(|region| bytes[region.start() as usize..region.end() as usize].to_vec())
        .collect();
    let refs: Vec<&[u8]> = parts.iter().map(Vec::as_slice).collect();
    table_stamp(&refs)
}

/// 右移 `offset` 扇区、四个扇区的自重叠搬移，外加 LBA8 的单扇区表写入步。
fn resume_plan(stamp: [u8; 32]) -> diskedit::app::decide::ConfirmedPlan {
    resume_plan_with_offset(stamp, 2)
}

fn resume_plan_with_offset(
    stamp: [u8; 32],
    offset_sectors: i64,
) -> diskedit::app::decide::ConfirmedPlan {
    let source = Region::sized(RESUME_SOURCE_LBA * SECTOR, 4 * SECTOR).expect("源区间");
    let destination = Region::sized(
        (RESUME_SOURCE_LBA + offset_sectors as u64) * SECTOR,
        4 * SECTOR,
    )
    .expect("目标区间");
    let data = Step::new(
        StepKind::MovePartition {
            partition: 1,
            source_lba: RESUME_SOURCE_LBA,
            offset_sectors,
            chunk: 2 * SECTOR,
            ntfs_hidden: false,
        },
        vec![source, destination],
    );

    let table_region = Region::sized(8 * SECTOR, SECTOR).expect("表区间");
    let table = Step::new(
        StepKind::WriteTable {
            intent: diskedit::app::decide::TableWriteIntent::Edit,
            format: TableFormat::Mbr,
            segment_size: SECTOR,
            stamp,
            segments: vec![TableSegment {
                region: table_region,
                bytes: vec![0x33; SECTOR as usize],
            }],
        },
        vec![table_region],
    );

    let plan = Plan::write(
        vec![data, table],
        IDENTITY.try_strong().expect("强身份"),
        stamp,
    )
    .expect("写计划需要强身份");
    let current = Observation::known(IDENTITY, Source::new("test"), Generation::FIRST);
    confirm(plan, true, &current).expect("确认应成立")
}

fn run_resume(faults: Faults) -> (Outcome, Memory) {
    let bytes = resume_bytes();
    let memory = Memory::new(bytes.clone(), faults);
    let plan = resume_plan(resume_stamp(&bytes));
    let outcome = relocate::run(&memory, Path::new("memory"), &plan);
    (outcome, memory)
}

#[test]
fn an_interrupted_self_overlapping_move_resumes_to_the_uninterrupted_bytes() {
    // 两个数据块都已写过、表写入失败：源区已被自重叠的目标字节覆盖，只能从记录
    // 里的块游标续跑；从头重放会读到被覆盖的源。续跑结果必须与未中断运行逐字节相同。
    let (interrupted, memory) = run_resume(Faults {
        fail_write: Some(3),
        ..Faults::default()
    });
    assert_partial(&interrupted, "表写中断");
    let decoded = decode(&read_record(&memory)).expect("记录应可解码");
    assert!(
        decoded
            .frames
            .iter()
            .any(|frame| frame.kind == FrameKind::Progress),
        "中断前必须已落块游标：{:?}",
        decoded.frames
    );

    let (clean, clean_memory) = run_resume(Faults::default());
    assert!(clean.succeeded(), "未中断运行应完成：{:?}", clean.reason());

    let resumed = resumed_memory(&memory);
    let plan = resume_plan(resume_stamp(&resume_bytes()));
    let outcome = relocate::run(&resumed, Path::new("memory"), &plan);
    assert!(outcome.succeeded(), "续跑应完成：{:?}", outcome.reason());
    assert!(
        resumed.files.lock().unwrap().get(&record_path()).is_none(),
        "续跑成功后必须清掉记录"
    );
    assert_eq!(
        *resumed.target.lock().unwrap(),
        *clean_memory.target.lock().unwrap(),
        "续跑结果必须与未中断运行逐字节相同"
    );
}

#[test]
fn a_self_overlap_larger_than_the_chunk_resumes_byte_exact() {
    // 位移三扇区、块两扇区：源与目标错开但重叠，位移大于块长。中断后只能从记录
    // 里的块游标续跑，结果必须与未中断运行逐字节相同。
    let bytes = resume_bytes();
    let memory = Memory::new(
        bytes.clone(),
        Faults {
            fail_write: Some(3),
            ..Faults::default()
        },
    );
    let plan = resume_plan_with_offset(resume_stamp(&bytes), 3);
    let interrupted = relocate::run(&memory, Path::new("memory"), &plan);
    assert_partial(&interrupted, "表写中断");

    let clean_memory = Memory::new(bytes.clone(), Faults::default());
    let clean = relocate::run(
        &clean_memory,
        Path::new("memory"),
        &resume_plan_with_offset(resume_stamp(&bytes), 3),
    );
    assert!(clean.succeeded(), "未中断运行应完成：{:?}", clean.reason());

    let resumed = resumed_memory(&memory);
    let outcome = relocate::run(
        &resumed,
        Path::new("memory"),
        &resume_plan_with_offset(resume_stamp(&bytes), 3),
    );
    assert!(outcome.succeeded(), "续跑应完成：{:?}", outcome.reason());
    assert_eq!(
        *resumed.target.lock().unwrap(),
        *clean_memory.target.lock().unwrap(),
        "续跑结果必须与未中断运行逐字节相同"
    );
}

#[test]
fn an_adopted_move_record_is_not_reported_as_unwritten_when_the_rerun_stops_before_writing() {
    // 第一轮在表写时中断：记录里已有块游标与表区原像。把目标与记录搬到没有故障
    // 的宿主上重跑，写前重验的读失败——本次一个字节都没写，但记录说明上一次运行
    // 已经拷过块，不能再报"目标字节未变"。
    let bytes = resume_bytes();
    let plan = resume_plan(resume_stamp(&bytes));
    let memory = Memory::new(
        bytes.clone(),
        Faults {
            fail_write: Some(3),
            ..Faults::default()
        },
    );
    let first = relocate::run(&memory, Path::new("memory"), &plan);
    assert_partial(&first, "表写中断");

    let resumed = resumed_memory_with(
        &memory,
        Faults {
            fail_read: Some(1),
            ..Faults::default()
        },
    );
    let before_rerun = resumed.target.lock().unwrap().clone();
    let outcome = relocate::run(&resumed, Path::new("memory"), &plan);
    assert_adopted_record_is_not_unwritten(&outcome, "搬移续跑在写前停下");
    assert_eq!(
        *resumed.target.lock().unwrap(),
        before_rerun,
        "续跑在写前停下时不得改动目标字节"
    );
}

#[test]
fn an_adopted_table_record_is_not_reported_as_unwritten_when_the_rerun_stops_before_writing() {
    // 第一轮表写在首笔写入失败：目标字节未变，但盘上留下带原像的未终结记录。
    // 重跑在写前重验的读上失败——本次仍没写目标字节，记录却说明上一次运行已经
    // 开始写表，不能再按"目标字节未变"归档。
    let bytes = initial_bytes();
    let plan = table_only_plan(&bytes);
    let memory = Memory::new(
        bytes.clone(),
        Faults {
            fail_write: Some(1),
            ..Faults::default()
        },
    );
    let first = table::run(&memory, Path::new("memory"), &plan);
    assert_eq!(
        first.state(),
        ExecutionState::Unwritten,
        "首笔写入失败前目标字节未变：{:?}",
        first.reason()
    );
    assert!(
        memory.files.lock().unwrap().contains_key(&record_path()),
        "首笔写入之前必须已落原像记录"
    );

    let resumed = resumed_memory_with(
        &memory,
        Faults {
            fail_read: Some(1),
            ..Faults::default()
        },
    );
    let outcome = table::run(&resumed, Path::new("memory"), &plan);
    assert_adopted_record_is_not_unwritten(&outcome, "表写续跑在写前停下");
    assert_eq!(
        *resumed.target.lock().unwrap(),
        bytes,
        "续跑在写前停下时不得改动目标字节"
    );
}

#[test]
fn an_adopted_filesystem_record_is_not_reported_as_unwritten_when_the_rerun_stops_before_the_tool()
{
    // 第一轮重建 swap：不可逆意图帧落盘后工具没启动，记录留在原处，目标字节未变。
    // 重跑在写前重验的读上失败——工具同样没启动，本次没写目标字节，但盘上的意图帧
    // 说明上一次运行可能已经动过它，只能报待恢复。
    let bytes = initial_bytes();
    let plan = swap_only_plan(&bytes);
    let memory = Memory::new(bytes.clone(), Faults::default());
    let first = filesystem::run(&memory, Path::new("memory"), &plan);
    assert_eq!(
        first.state(),
        ExecutionState::NeedsRecovery,
        "工具没启动也必须把不可逆意图留在盘上：{:?}",
        first.reason()
    );
    assert!(
        memory.files.lock().unwrap().contains_key(&record_path()),
        "工具没启动时记录不得被清理"
    );

    let resumed = resumed_memory_with(
        &memory,
        Faults {
            fail_read: Some(1),
            ..Faults::default()
        },
    );
    let outcome = filesystem::run(&resumed, Path::new("memory"), &plan);
    assert_adopted_record_is_not_unwritten(&outcome, "文件系统续跑在工具启动前停下");
    assert_eq!(
        *resumed.target.lock().unwrap(),
        bytes,
        "续跑在工具启动前停下时不得改动目标字节"
    );
}

#[test]
fn the_table_preimage_is_recorded_before_the_table_write() {
    // 第三次写是表步：写失败时记录里必须已经有覆盖表区间的原像帧。
    let (outcome, memory) = run(Faults {
        fail_write: Some(3),
        ..Faults::default()
    });
    assert_partial(&outcome, "表写失败");

    let decoded = decode(&read_record(&memory)).expect("记录应可解码");
    let covered = decoded.frames.iter().any(|frame| {
        frame.kind == FrameKind::Preimage
            && frame.regions.iter().any(|region| {
                region.offset <= 8 * SECTOR && 9 * SECTOR <= region.offset + region.len
            })
    });
    assert!(covered, "搬移表写前必须已落表区原像：{:?}", decoded.frames);

    // 普通 table::run 与 relocate 各有独立的 register 调用点，必须分别驱动。
    // 第一次目标写就是表写；失败后记录保留，可直接检查原像帧。
    let bytes = initial_bytes();
    let plan = table_only_plan(&bytes);
    let table_memory = Memory::new(
        bytes.clone(),
        Faults {
            fail_write: Some(1),
            ..Faults::default()
        },
    );
    let table_outcome = table::run(&table_memory, Path::new("memory"), &plan);
    assert_eq!(
        table_outcome.state(),
        ExecutionState::Unwritten,
        "首次写调用失败时尚未写目标：{:?}",
        table_outcome.reason()
    );
    assert_eq!(exit_of(&table_outcome), ENVIRONMENT);
    assert_eq!(*table_memory.target.lock().unwrap(), bytes);
    let decoded = decode(&read_record(&table_memory)).expect("普通表写记录应可解码");
    let covered = decoded.frames.iter().any(|frame| {
        frame.kind == FrameKind::Preimage
            && frame
                .regions
                .iter()
                .any(|region| region.offset == 0 && region.len == SECTOR)
    });
    assert!(
        covered,
        "普通表写前必须已落 LBA0 原像：{:?}",
        decoded.frames
    );
}

#[test]
fn a_clean_run_commits_and_cleans_the_record() {
    let (outcome, memory) = run(Faults::default());
    assert_eq!(
        outcome.state(),
        ExecutionState::Committed,
        "{:?}",
        outcome.reason()
    );
    assert_eq!(exit_of(&outcome), SUCCESS);
    assert!(
        memory.files.lock().unwrap().is_empty(),
        "搬移提交后记录应被清理"
    );

    // 普通表写与搬移会话各有独立的 commit/remove 实现，必须分别驱动；
    // 只跑搬移路径不能证明表写事务也清理了自己的记录。
    let bytes = initial_bytes();
    let plan = table_only_plan(&bytes);
    let table_memory = Memory::new(bytes, Faults::default());
    let table_outcome = table::run(&table_memory, Path::new("memory"), &plan);
    assert_eq!(
        table_outcome.state(),
        ExecutionState::Committed,
        "{:?}",
        table_outcome.reason()
    );
    assert_eq!(exit_of(&table_outcome), SUCCESS);
    assert!(
        table_memory.files.lock().unwrap().is_empty(),
        "普通表写提交后记录应被清理"
    );
}

/// 以假端口跑一条完整命令行；用于驱动需要特定内核事实（扇区尺寸、占用、身份）的分支。
fn dispatch(memory: &Memory, argv: &[&str]) -> u8 {
    let args: Vec<std::ffi::OsString> = argv.iter().map(std::ffi::OsString::from).collect();
    diskedit::app::cli::dispatch_with(memory, args)
}

/// 一块 4 MiB、单分区 (LBA 2048 + 1024)、无自身稳定身份的块设备镜像字节。
fn weak_block_bytes() -> Vec<u8> {
    let mut bytes = vec![0u8; 8192 * SECTOR as usize];
    bytes[446 + 1..446 + 4].copy_from_slice(&[0x01, 0x01, 0x00]);
    bytes[446 + 4] = 0x83;
    bytes[446 + 5..446 + 8].copy_from_slice(&[0xFE, 0xFF, 0xFF]);
    bytes[446 + 8..446 + 12].copy_from_slice(&2048u32.to_le_bytes());
    bytes[446 + 12..446 + 16].copy_from_slice(&1024u32.to_le_bytes());
    bytes[510] = 0x55;
    bytes[511] = 0xAA;
    bytes
}

#[test]
fn a_write_naming_its_own_identity_on_an_unidentified_block_device_is_confirmed() {
    // 块设备没有 WWN/EUI/可重复序列号时，`--alias NAME` 就是它的身份。确认阶段
    // 必须用这个声明名做比较，而不是只在自动身份为 Strong 时才算数——否则所有带
    // `--alias` 的块设备写入都会被误判成"身份不可证明"。
    let memory = Memory::weak_block_device(weak_block_bytes());
    let code = dispatch(
        &memory,
        &[
            "diskedit",
            "resize",
            "memory:1",
            "--grow-to-end",
            "--no-fs",
            "--alias",
            "lab-disk",
            "--yes",
        ],
    );
    assert_eq!(code, SUCCESS, "带声明身份的块设备写入应确认并执行");
}

#[test]
fn a_target_with_an_unsupported_sector_size_is_refused_as_unsupported() {
    // 内核回报 520 字节扇区（不在 512..=65536 的 2 的幂集合内）：全部 LBA 换算失去
    // 依据，写命令必须按能力不支持拒绝（退 6），而不是静默当作 512。
    let memory = Memory::with_sector_size(vec![0u8; 8192], 520, Faults::default());
    let code = dispatch(&memory, &["diskedit", "add", "memory", "1M", "--yes"]);
    assert_eq!(code, UNSUPPORTED, "集合外扇区尺寸应按 unsupported 拒绝");
}

#[test]
fn a_block_device_without_a_reported_sector_size_is_refused() {
    // 块设备读不出逻辑扇区尺寸时没有可信的块大小；镜像的 512 回退不适用于块设备，
    // 按拒绝处理而不是猜一个值继续算 LBA。
    let memory = Memory::block_device_without_sector(vec![0u8; 8192]);
    let code = dispatch(&memory, &["diskedit", "layout", "memory"]);
    assert_eq!(code, REFUSED, "缺扇区尺寸的块设备必须拒绝");
}

#[test]
fn a_host_without_a_backend_refuses_with_the_unsupported_code() {
    // 未接入的宿主端口对每个能力都返回不支持；上层必须落 6，而不是当作目标拒绝。
    let args: Vec<std::ffi::OsString> = ["diskedit", "records", "show", "x.img"]
        .iter()
        .map(std::ffi::OsString::from)
        .collect();
    let code = diskedit::app::cli::dispatch_with(&diskedit::platform::UnsupportedPlatform, args);
    assert_eq!(code, UNSUPPORTED);
}

/// 只含一次表写的写计划；表区就是 LBA0。
fn table_plan(bytes: &[u8]) -> Plan {
    let region = Region::sized(0, SECTOR).expect("表区区间可构造");
    let step = Step::new(
        StepKind::WriteTable {
            intent: diskedit::app::decide::TableWriteIntent::Edit,
            format: TableFormat::Mbr,
            segment_size: SECTOR,
            stamp: stamp_of(bytes),
            segments: vec![TableSegment {
                region,
                bytes: vec![0x11u8; SECTOR as usize],
            }],
        },
        vec![region],
    );
    Plan::write(
        vec![step],
        IDENTITY.try_strong().expect("强身份"),
        stamp_of(bytes),
    )
    .expect("表计划可构造")
}

/// 只含一次表写的已确认计划；表区就是 LBA0。
fn table_only_plan(bytes: &[u8]) -> diskedit::app::decide::ConfirmedPlan {
    let current = Observation::known(IDENTITY, Source::new("test"), Generation::FIRST);
    confirm(table_plan(bytes), true, &current).expect("计划可确认")
}

/// 只含一次 swap 重建的已确认计划；superfloppy（分区 0、起点 0）不经 loop 绑定。
fn swap_only_plan(bytes: &[u8]) -> diskedit::app::decide::ConfirmedPlan {
    let region = Region::sized(0, TOTAL).expect("swap 区间可构造");
    let step = Step::new(
        StepKind::RebuildSwap {
            partition: 0,
            start_bytes: 0,
            bytes: TOTAL,
        },
        vec![region],
    );
    let plan = Plan::write(
        vec![step],
        IDENTITY.try_strong().expect("强身份"),
        stamp_of(bytes),
    )
    .expect("swap 计划可构造");
    let current = Observation::known(IDENTITY, Source::new("test"), Generation::FIRST);
    confirm(plan, true, &current).expect("计划可确认")
}

/// 带一条 MBR 分区（起点 LBA 8，共 8 扇区）的盘面。
///
/// 空闲条目槽位必须真实为空：残留的填充字节会被解析成"已用分区"，其残留 LBA
/// 指向介质之外，观察层按表损坏拒绝。
fn mbr_bytes() -> Vec<u8> {
    let mut bytes = initial_bytes();
    bytes[446..510].fill(0);
    let entry = 446;
    bytes[entry + 4] = 0x83;
    bytes[entry + 8..entry + 12].copy_from_slice(&8u32.to_le_bytes());
    bytes[entry + 12..entry + 16].copy_from_slice(&8u32.to_le_bytes());
    bytes[510] = 0x55;
    bytes[511] = 0xAA;
    bytes
}

fn geometry() -> Vec<PartitionGeometry> {
    vec![PartitionGeometry {
        number: 1,
        start_lba: 8,
        sectors: 8,
    }]
}

fn idle_occupancy() -> OccupancySnapshot {
    OccupancySnapshot {
        scope: OccupancyScope::Target,
        occupancy: Occupancy::Idle,
        partition: None,
        extra_partitions: Vec::new(),
    }
}

#[test]
fn a_target_that_changed_since_the_plan_is_not_written() {
    // 计划确认后盘面被外力改动：表区摘要不再一致，复用该计划必须按"未写"拒绝，
    // 而不是在已变的盘上重写。
    let bytes = initial_bytes();
    let plan = table_only_plan(&bytes);
    let memory = Memory::new(bytes, Faults::default());
    *memory.target.lock().unwrap().get_mut(0).expect("首字节") ^= 0x01;
    let outcome = table::run(&memory, Path::new("memory"), &plan);
    assert_eq!(outcome.state(), ExecutionState::Unwritten);
    assert_eq!(exit_of(&outcome), REFUSED);
}

#[test]
fn an_identity_that_changed_since_planning_is_refused_before_writing() {
    // 计划确认后目标被换成另一个对象：句柄自证身份与计划不符，必须按"未写"拒绝。
    let bytes = initial_bytes();
    let plan = table_only_plan(&bytes);
    let memory = Memory::new(bytes.clone(), Faults::default());
    memory.set_identity(Fingerprint::strong([0x99; 32]));
    let outcome = table::run(&memory, Path::new("memory"), &plan);
    assert_eq!(outcome.state(), ExecutionState::Unwritten);
    assert_eq!(exit_of(&outcome), REFUSED);
    assert_eq!(memory.target.lock().unwrap().as_slice(), bytes.as_slice());
}

#[test]
fn usage_that_changed_since_planning_is_refused_before_writing() {
    // 计划期空闲，执行前被挂载：占用快照不再成立，必须拒绝写表。
    let bytes = initial_bytes();
    let current = Observation::known(IDENTITY, Source::new("test"), Generation::FIRST);
    let plan = confirm(
        table_plan(&bytes).with_occupancy(idle_occupancy()),
        true,
        &current,
    )
    .expect("计划可确认");
    let memory = Memory::new(bytes.clone(), Faults::default());
    memory.set_occupancy(Occupancy::Used {
        evidence: "mounted".to_owned(),
    });
    let outcome = table::run(&memory, Path::new("memory"), &plan);
    assert_eq!(outcome.state(), ExecutionState::Unwritten);
    assert_eq!(exit_of(&outcome), REFUSED);
    assert_eq!(memory.target.lock().unwrap().as_slice(), bytes.as_slice());
}

#[test]
fn geometry_that_changed_since_planning_is_refused_before_writing() {
    // 计划记录分区 1 起点 LBA 8；执行前表被改成 LBA 9。摘要按改动后的盘面构造，
    // 因此只有几何一项不成立，拒绝理由必须来自几何而不是摘要。
    let mut bytes = mbr_bytes();
    bytes[446 + 8..446 + 12].copy_from_slice(&9u32.to_le_bytes());
    let current = Observation::known(IDENTITY, Source::new("test"), Generation::FIRST);
    let plan =
        confirm(table_plan(&bytes).with_geometry(geometry()), true, &current).expect("计划可确认");
    let memory = Memory::new(bytes.clone(), Faults::default());
    let outcome = table::run(&memory, Path::new("memory"), &plan);
    assert_eq!(outcome.state(), ExecutionState::Unwritten);
    assert_eq!(
        exit_of(&outcome),
        REFUSED,
        "几何变化必须按拒绝上报：{:?}",
        outcome.reason()
    );
    assert_eq!(memory.target.lock().unwrap().as_slice(), bytes.as_slice());
}

#[test]
fn unchanged_evidence_lets_the_table_write_commit() {
    // 身份、占用、摘要与几何都与计划一致时，闸放行，行为与未加闸时相同。
    let bytes = mbr_bytes();
    let current = Observation::known(IDENTITY, Source::new("test"), Generation::FIRST);
    let plan = confirm(
        table_plan(&bytes)
            .with_occupancy(idle_occupancy())
            .with_geometry(geometry()),
        true,
        &current,
    )
    .expect("计划可确认");
    let memory = Memory::new(bytes, Faults::default());
    let outcome = table::run(&memory, Path::new("memory"), &plan);
    assert_eq!(
        exit_of(&outcome),
        SUCCESS,
        "证据未变时表写应提交：{:?}",
        outcome.reason()
    );
    assert_eq!(
        &memory.target.lock().unwrap()[..SECTOR as usize],
        &[0x11u8; 512]
    );
}

#[test]
fn a_target_smaller_than_one_sector_is_refused_before_writing() {
    let bytes = initial_bytes();
    let plan = table_only_plan(&bytes);
    let memory = Memory::new(vec![0u8; 256], Faults::default());
    let outcome = table::run(&memory, Path::new("memory"), &plan);
    assert_eq!(outcome.state(), ExecutionState::Unwritten);
    assert_eq!(exit_of(&outcome), ENVIRONMENT);
}

#[test]
fn a_plan_without_a_table_write_step_never_touches_the_target() {
    let step = Step::new(StepKind::Inspect, Vec::new());
    let plan = Plan::write(vec![step], IDENTITY.try_strong().expect("强身份"), [0; 32])
        .expect("只读步骤也可装入写计划");
    let current = Observation::known(IDENTITY, Source::new("test"), Generation::FIRST);
    let plan = confirm(plan, true, &current).expect("计划可确认");
    let memory = Memory::new(initial_bytes(), Faults::default());
    let outcome = table::run(&memory, Path::new("memory"), &plan);
    assert_eq!(outcome.state(), ExecutionState::Unwritten);
    assert_eq!(exit_of(&outcome), REFUSED);
    assert_eq!(
        memory.target.lock().unwrap().as_slice(),
        initial_bytes().as_slice(),
        "计划不含表写时不得改动目标"
    );
}

#[test]
fn a_record_that_cannot_be_read_is_an_environment_failure() {
    // 记录目录里有一条以记录文件命名的条目，但读取失败：不能当作"没有记录"
    // 跳过并报告扫描完整，必须让失败上行。
    let mut memory = Memory::new(vec![0u8; 4096], Faults::default());
    memory.scan_files = vec![PathBuf::from("/root/images/key").join(RECORD_FILE)];
    memory.read_failure = true;
    let code = dispatch(&memory, &["diskedit", "records", "list", "--root", "/root"]);
    assert_eq!(code, ENVIRONMENT, "读取记录失败必须按环境失败上报");
}

#[test]
fn an_identity_that_cannot_be_read_is_not_reported_as_no_identity() {
    // 身份探测读失败不能折成"这个目标没有身份"：那会让 `--alias` 变成兜底，
    // 把读不出来的身份当成可声明的空位继续写。观察阶段的读故障按拒绝终止。
    let mut memory = Memory::new(vec![0u8; 4096], Faults::default());
    memory.identity_failure = true;
    let code = dispatch(&memory, &["diskedit", "layout", "memory"]);
    assert_eq!(code, REFUSED, "身份读失败必须拒绝，不能当作没有身份");
}

#[test]
fn a_grow_chain_naming_a_smaller_target_than_its_recorded_size_is_invalid() {
    // 决策层只会产出变大的 PV 尺寸。执行边界若看到 new < old，计划就自相矛盾：
    // 不能把差值按 0 处理再照常 pvresize，那会静默把 PV 缩小。
    let region = Region::sized(0, SECTOR).expect("区间可构造");
    let step = Step::new(
        StepKind::LvmGrowChain {
            partition: 1,
            start_bytes: 0,
            old_bytes: 2 * 1024 * 1024,
            new_bytes: 1024 * 1024,
            grow_lv: false,
            lv: None,
        },
        vec![region],
    );
    let plan = Plan::write(vec![step], IDENTITY.try_strong().expect("强身份"), [0; 32])
        .expect("计划可构造");
    let current = Observation::known(IDENTITY, Source::new("test"), Generation::FIRST);
    let plan = confirm(plan, true, &current).expect("计划可确认");
    let outcome = diskedit::app::execute::lvm::run(
        &diskedit::platform::UnsupportedPlatform,
        Path::new("memory"),
        &plan,
    );
    assert_eq!(outcome.state(), ExecutionState::Unwritten);
    let reason = outcome.reason().unwrap_or_default();
    assert!(
        reason.contains("smaller than"),
        "自相矛盾的 grow 计划应按无效计划拒绝，实际：{reason}"
    );
}

#[test]
fn a_commit_that_cannot_clear_its_record_leaves_a_terminal_record() {
    // 提交先写终态帧、再删除记录。若在两者之间崩溃，盘上的记录必须自证"已提交"，
    // 恢复器才会只清理记录；否则最后一条完整帧仍是原像帧，恢复会把已提交的写入回滚。
    let bytes = initial_bytes();
    let plan = table_only_plan(&bytes);
    let memory = Memory::new(
        bytes,
        Faults {
            fail_state_remove: Some(1),
            ..Faults::default()
        },
    );
    let outcome = table::run(&memory, Path::new("memory"), &plan);
    assert_eq!(
        outcome.state(),
        ExecutionState::NeedsRecovery,
        "记录已提交但清理失败必须按已写待恢复上报：{:?}",
        outcome.reason()
    );
    assert_eq!(exit_of(&outcome), PARTIAL);
    assert!(
        outcome
            .reason()
            .is_some_and(|why| why.contains("injected record remove failure")),
        "必须保留清理失败成因：{:?}",
        outcome.reason()
    );
    let path = PathBuf::from("/state")
        .join("images")
        .join(hex16(IDENTITY))
        .join(RECORD_FILE);
    let record = memory
        .files
        .lock()
        .unwrap()
        .get(&path)
        .cloned()
        .expect("清理失败后记录应留在原处");
    assert!(
        matches!(
            recover(&record, RecoveryExpectation::new(IDENTITY, TOTAL)),
            Disposition::Discard { .. }
        ),
        "删除记录前盘上必须已经是完整的已提交记录"
    );
}

#[test]
fn a_pending_record_for_another_target_is_not_adopted() {
    // 记录目录按身份派生，但记录本身的 `body.target` 仍可能指向别的载体（例如
    // 从另一台机器恢复目录、或记录被替换）。主写路径不得只看"末帧未终结"就接管：
    // 目标指纹不符时必须拒绝，并且不得改动目标字节或删除这条记录。
    let bytes = initial_bytes();
    let plan = table_only_plan(&bytes);
    let memory = Memory::new(bytes.clone(), Faults::default());
    let record = diskedit_core::record::encode(
        &diskedit_core::record::RecordBody {
            target: Fingerprint::strong([0x99; 32]),
            length_generation: 0,
            plan_digest: plan.request_digest(),
        },
        &[diskedit_core::record::Frame {
            seq: 0,
            kind: FrameKind::Intent,
            completed: false,
            irreversible: false,
            intent: b"write-table".to_vec(),
            regions: Vec::new(),
        }],
    )
    .expect("记录可编码");
    let path = PathBuf::from("/state")
        .join("images")
        .join(hex16(IDENTITY))
        .join(RECORD_FILE);
    memory
        .files
        .lock()
        .unwrap()
        .insert(path.clone(), record.clone());
    let outcome = table::run(&memory, Path::new("memory"), &plan);
    assert_eq!(
        outcome.state(),
        ExecutionState::Unwritten,
        "{:?}",
        outcome.reason()
    );
    assert_eq!(exit_of(&outcome), REFUSED);
    assert_eq!(
        memory.target.lock().unwrap().as_slice(),
        bytes.as_slice(),
        "不得把别的载体的记录当作本目标的原像"
    );
    assert_eq!(
        memory.files.lock().unwrap().get(&path),
        Some(&record),
        "拒绝后记录应原样保留"
    );
}

/// 与生产路径同形的几何快照，用来喂记录。
fn resume_spec() -> Vec<u8> {
    diskedit_core::record::RelocationSpec {
        resumable: true,
        source_lba: 2,
        sectors: 4,
        dest_lba: 0,
        chunk: 2 * SECTOR,
        sector_size: SECTOR,
        disk_len: TOTAL,
    }
    .encode()
}

#[test]
fn a_resumed_move_with_a_mismatched_prefix_is_refused_and_reports_recovery() {
    // 记录声称已拷过一块，但目标前缀与记录摘要不符：拒绝重跑、不写目标字节。
    // 记录本身仍说明上一次运行可能动过目标，归档只能是待恢复，不能报"未写"。
    let bytes = initial_bytes();
    let stamp = stamp_of(&bytes);
    let memory = Memory::new(bytes.clone(), Faults::default());
    let plan = move_plan(stamp);
    let mut progress = 1u64.to_le_bytes().to_vec();
    progress.extend_from_slice(&[0u8; 16]);
    let record = diskedit_core::record::encode(
        &diskedit_core::record::RecordBody {
            target: IDENTITY,
            length_generation: diskedit_core::record::length_generation(TOTAL),
            plan_digest: plan.request_digest(),
        },
        &[
            diskedit_core::record::Frame {
                seq: 0,
                kind: FrameKind::Intent,
                completed: false,
                irreversible: false,
                intent: resume_spec(),
                regions: Vec::new(),
            },
            diskedit_core::record::Frame {
                seq: 1,
                kind: FrameKind::Progress,
                completed: false,
                irreversible: true,
                intent: progress,
                regions: Vec::new(),
            },
        ],
    )
    .expect("记录可编码");
    let path = PathBuf::from("/state")
        .join("images")
        .join(hex16(IDENTITY))
        .join(RECORD_FILE);
    memory.files.lock().unwrap().insert(path, record);
    let outcome = relocate::run(&memory, Path::new("memory"), &plan);
    assert_adopted_record_is_not_unwritten(&outcome, "续跑前缀不符");
    assert!(
        outcome
            .reason()
            .is_some_and(|why| why.contains("does not match the record")),
        "拒绝理由必须指向记录里的已写前缀：{:?}",
        outcome.reason()
    );
    assert_eq!(
        memory.target.lock().unwrap().as_slice(),
        bytes.as_slice(),
        "前缀不符时不得写目标"
    );
}

#[test]
fn an_adopted_move_record_with_only_an_intent_frame_is_not_reported_as_unwritten() {
    // 第一轮在写前闸上失败：`prepare` 已落下意图帧，首块写入之后才会追加进度帧，
    // 因此盘上只剩意图帧。把目标与记录搬到没有故障的宿主上重跑，写前闸的读再次
    // 失败——本次一个字节都没写，但"只有意图帧"不能证明上一次停在动字节之前，
    // 已接手记录时只能报待恢复。
    let bytes = initial_bytes();
    let plan = move_plan(stamp_of(&bytes));
    let memory = Memory::new(
        bytes.clone(),
        Faults {
            fail_read: Some(1),
            ..Faults::default()
        },
    );
    let first = relocate::run(&memory, Path::new("memory"), &plan);
    assert_eq!(
        first.state(),
        ExecutionState::Unwritten,
        "首跑没有既有记录可接手，仍如实报未写：{:?}",
        first.reason()
    );
    let decoded = decode(&read_record(&memory)).expect("记录应可解码");
    assert!(
        decoded
            .frames
            .iter()
            .all(|frame| frame.kind == FrameKind::Intent),
        "写前闸之前只应有意图帧：{:?}",
        decoded.frames
    );

    let resumed = resumed_memory_with(
        &memory,
        Faults {
            fail_read: Some(1),
            ..Faults::default()
        },
    );
    let outcome = relocate::run(&resumed, Path::new("memory"), &plan);
    assert_adopted_record_is_not_unwritten(&outcome, "只有意图帧的搬移记录在写前闸停下");
    assert_eq!(
        *resumed.target.lock().unwrap(),
        bytes,
        "写前闸停下时不得改动目标字节"
    );
}

/// 在线扩容计划：挂载点与设备只用于对照，不落到真实挂载命名空间。
fn online_plan(bytes: &[u8]) -> diskedit::app::decide::ConfirmedPlan {
    let step = Step::new(
        StepKind::GrowFilesystemOnline {
            mount_point: PathBuf::from("/mnt"),
            device: PathBuf::from("/dev/sda1"),
            disk: PathBuf::from("/dev/sda"),
            partition: 1,
            filesystem: FsKind::Ext,
            bytes: TOTAL,
        },
        vec![Region::sized(0, TOTAL).expect("在线区间")],
    );
    let plan = Plan::write(
        vec![step],
        IDENTITY.try_strong().expect("强身份"),
        stamp_of(bytes),
    )
    .expect("在线写计划需要强身份");
    let current = Observation::known(IDENTITY, Source::new("test"), Generation::FIRST);
    confirm(plan, true, &current).expect("确认应成立")
}

#[test]
fn an_adopted_online_record_is_not_reported_as_unwritten_when_the_mount_changed() {
    // 上一次在线扩缩把不可逆意图帧留在盘上：工具可能已经动过挂载分区。重跑时挂载点
    // 已指向别的分区，本次不会启动工具，但已接手的记录说明上一次可能已写，只能报
    // 待恢复，不能按"未写"或按能力/身份拒绝归档。
    let bytes = initial_bytes();
    let plan = online_plan(&bytes);
    let memory = Memory::new(bytes.clone(), Faults::default());
    memory.set_mount(diskedit::platform::MountFacts::Mounted {
        mount_point: PathBuf::from("/mnt"),
        device: PathBuf::from("/dev/sdb1"),
        disk: PathBuf::from("/dev/sdb"),
        partition: 1,
    });
    adopt_online_record(&memory, &plan);

    let outcome = filesystem::run_online(&memory, &plan);
    assert_adopted_record_is_not_unwritten(&outcome, "在线续跑在写前复核挂载时停下");
    assert_eq!(
        *memory.target.lock().unwrap(),
        bytes,
        "写前停下时不得改动目标字节"
    );
}

/// 在记录仓里放一条"上一次在线扩缩停下"的未终结记录：只有不可逆意图帧。
fn adopt_online_record(memory: &Memory, plan: &diskedit::app::decide::ConfirmedPlan) {
    let record = diskedit_core::record::encode(
        &diskedit_core::record::RecordBody {
            target: IDENTITY,
            length_generation: diskedit_core::record::length_generation(TOTAL),
            plan_digest: plan.request_digest(),
        },
        &[diskedit_core::record::Frame {
            seq: 0,
            kind: FrameKind::Intent,
            completed: false,
            irreversible: true,
            intent: b"online-filesystem-resize\n".to_vec(),
            regions: Vec::new(),
        }],
    )
    .expect("记录可编码");
    memory.files.lock().unwrap().insert(record_path(), record);
}

#[test]
fn an_adopted_online_record_is_not_reported_as_unwritten_when_the_pre_write_gate_fails() {
    // 已接手的在线记录 + 写前闸失败：挂载与整盘身份都还相符，只有表区字节在计划之后
    // 被改过，闸在记录会话建好之后拦下。本次没启动工具，但盘上的记录说明上一次可能
    // 已经写过目标，归档只能是待恢复（退出码 5），不能是"未写/目标字节未变"（4）。
    let bytes = initial_bytes();
    let plan = online_plan(&bytes);
    let memory = Memory::new(bytes.clone(), Faults::default());
    memory.set_mount(diskedit::platform::MountFacts::Mounted {
        mount_point: PathBuf::from("/mnt"),
        device: PathBuf::from("/dev/sda1"),
        disk: PathBuf::from("/dev/sda"),
        partition: 1,
    });
    adopt_online_record(&memory, &plan);
    // 计划之后表区被外部改动：身份与挂载都对得上，只有闸里的表摘要核对拦得住。
    let mut changed = bytes.clone();
    changed[0] ^= 0xff;
    *memory.target.lock().unwrap() = changed.clone();

    let outcome = filesystem::run_online(&memory, &plan);
    assert_adopted_record_is_not_unwritten(&outcome, "已接手的在线记录在写前闸停下");
    let reason = outcome.reason().unwrap_or_default();
    assert!(
        reason.contains("changed after the plan was made"),
        "应停在写前闸的表摘要核对上，而不是更早或更晚的出口：{reason}"
    );
    assert_eq!(
        *memory.target.lock().unwrap(),
        changed,
        "写前闸停下时不得改动目标字节"
    );
}

/// 复合在线计划：写表、内核视图与在线文件系统三步，次序与判定层一致。
///
/// 扩容先写表再扩文件系统；收缩先缩文件系统再写表（收缩只有 btrfs 有在线形态）。
fn online_table_plan(bytes: &[u8], shrink: bool) -> diskedit::app::decide::ConfirmedPlan {
    let stamp = stamp_of(bytes);
    let disk = PathBuf::from("/dev/sda");
    let device = PathBuf::from("/dev/sda1");
    let mount_point = PathBuf::from("/mnt");
    let table_region = Region::sized(8 * SECTOR, SECTOR).expect("表区间");
    let table = Step::new(
        StepKind::WriteTable {
            intent: diskedit::app::decide::TableWriteIntent::Edit,
            format: TableFormat::Mbr,
            segment_size: SECTOR,
            stamp,
            segments: vec![TableSegment {
                region: table_region,
                bytes: vec![0x33; SECTOR as usize],
            }],
        },
        vec![table_region],
    );
    let refresh = Step::new(
        StepKind::RefreshKernelView {
            disk: disk.clone(),
            partition: 1,
            start_bytes: 0,
            bytes: TOTAL,
        },
        Vec::new(),
    );
    let filesystem_step = Step::new(
        if shrink {
            StepKind::ShrinkFilesystemOnline {
                mount_point: mount_point.clone(),
                device: device.clone(),
                disk: disk.clone(),
                partition: 1,
                filesystem: FsKind::Btrfs,
                bytes: TOTAL,
            }
        } else {
            StepKind::GrowFilesystemOnline {
                mount_point: mount_point.clone(),
                device: device.clone(),
                disk: disk.clone(),
                partition: 1,
                filesystem: FsKind::Ext,
                bytes: TOTAL,
            }
        },
        vec![Region::sized(0, TOTAL).expect("在线区间")],
    );
    let steps = if shrink {
        vec![filesystem_step, table, refresh]
    } else {
        vec![table, refresh, filesystem_step]
    };
    let plan = Plan::write(steps, IDENTITY.try_strong().expect("强身份"), stamp)
        .expect("在线写计划需要强身份");
    let current = Observation::known(IDENTITY, Source::new("test"), Generation::FIRST);
    confirm(plan, true, &current).expect("确认应成立")
}

#[test]
fn an_adopted_record_on_a_compound_online_grow_is_not_refused_when_the_mount_changed() {
    // 复合在线扩容（写表 → 内核视图 → 扩文件系统）的未收尾记录留在盘上时重跑，
    // 挂载点已指向别的分区：挂载/身份复核随表阶段的记录会话与续跑判定之后执行，
    // 失败按续跑归档为待恢复（退出码 5）。挪闸之前的早检会在任何会话之前拦下，
    // 同一事实被归档成"请求被拒"（3），与单步在线路径的钉住口径相反。
    let bytes = initial_bytes();
    let plan = online_table_plan(&bytes, false);
    let memory = Memory::new(bytes.clone(), Faults::default());
    memory.set_mount(diskedit::platform::MountFacts::Mounted {
        mount_point: PathBuf::from("/mnt"),
        device: PathBuf::from("/dev/sdb1"),
        disk: PathBuf::from("/dev/sdb"),
        partition: 1,
    });
    adopt_online_record(&memory, &plan);

    let outcome = resize::run_online(&memory, &plan);
    assert_adopted_record_is_not_unwritten(&outcome, "复合在线扩容在表阶段复核挂载时停下");
    assert_eq!(
        *memory.target.lock().unwrap(),
        bytes,
        "写前停下时不得改动目标字节"
    );
}

#[test]
fn an_adopted_record_on_a_compound_online_shrink_is_not_refused_when_the_mount_changed() {
    // 复合在线收缩（缩文件系统 → 写表 → 内核视图）同理：首个阶段的会话在在线
    // 文件系统步里，挂载变化在会话与续跑判定之后被复核拦下，按续跑归档为待恢复，
    // 不得退回"未写/请求被拒"。
    let bytes = initial_bytes();
    let plan = online_table_plan(&bytes, true);
    let memory = Memory::new(bytes.clone(), Faults::default());
    memory.set_mount(diskedit::platform::MountFacts::Mounted {
        mount_point: PathBuf::from("/mnt"),
        device: PathBuf::from("/dev/sdb1"),
        disk: PathBuf::from("/dev/sdb"),
        partition: 1,
    });
    adopt_online_record(&memory, &plan);

    let outcome = resize::run_online(&memory, &plan);
    assert_adopted_record_is_not_unwritten(&outcome, "复合在线收缩在文件系统步复核挂载时停下");
    assert_eq!(
        *memory.target.lock().unwrap(),
        bytes,
        "写前停下时不得改动目标字节"
    );
}
