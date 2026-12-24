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
use diskedit::app::decide::{
    Decision, GeometryExpectation, OccupancyScope, OccupancySnapshot, Plan, Step, StepKind,
    WriteContext, confirm,
};
use diskedit::app::execute::filesystem;
use diskedit::app::execute::relocate;
use diskedit::app::execute::resize;
use diskedit::app::execute::table;
use diskedit::app::execute::{ExecutionState, FailureKind, Outcome};
use diskedit::app::observe::TableFormat;
use diskedit::app::observe::records::{RECORD_FILE, hex16};
use diskedit::app::report::exit::{
    ENVIRONMENT, PARTIAL, REFUSED, SUCCESS, UNSUPPORTED, exit_of, exit_of_diagnose,
};
use diskedit::platform::{
    Carrier, IndeterminateReason, Launched, LoopBindOutcome, LoopBinding, MountedFacts, Occupancy,
    OnlineReport, OnlineRequest, PartitionMount, Platform, PlatformError, PlatformResult,
    RecordEntry, StateLock, TargetHandle, TargetKind, ToolRun,
};
use diskedit_core::evidence::{Observation, Source};
use diskedit_core::fingerprint::Fingerprint;
use diskedit_core::fs::{ContentKind, FsKind, Program, ProgramKind};
use diskedit_core::record::{Disposition, FrameKind, RecoveryExpectation, decode, recover};
use diskedit_core::region::Region;
use diskedit_core::table::TableSnapshot;

mod fixtures;
mod support;

const SECTOR: u64 = 512;
const TOTAL: u64 = 16 * SECTOR;
const IDENTITY: Fingerprint = Fingerprint::strong([0x42; 32]);

#[derive(Clone, Copy)]
struct WriteCorruption {
    write: usize,
    offset: u64,
}

#[derive(Clone, Copy)]
struct ReadCorruption {
    offset: u64,
    len: usize,
    occurrence: usize,
}

/// 一次运行里注入的失败位置（调用序号从 1 起）。
#[derive(Clone, Copy, Default)]
struct Faults {
    fail_read: Option<usize>,
    fail_write: Option<usize>,
    /// 底层写原语先完整写入目标，再返回 Err；用于模拟错误结果无法界定副作用。
    error_after_side_effect: Option<usize>,
    corrupt_write: Option<usize>,
    fail_barrier: Option<usize>,
    fail_state_write: Option<usize>,
    fail_state_remove: Option<usize>,
    /// 第 N 次记录写先落盘再返回目录项状态不确定。
    fail_state_write_after_side_effect: Option<usize>,
    /// 第 N 次记录删除先生效再返回目录项状态不确定。
    fail_state_remove_after_side_effect: Option<usize>,
    /// 第 N 次记录写成功后把目标置为占用，驱动原像登记后的写前闸失败。
    occupy_after_state_write: Option<usize>,
    corrupt_target_after_state_write: Option<usize>,
    /// 指定“记录写调用序号、目标字节偏移”的外部改动。
    corrupt_target_byte_after_state_write: Option<(usize, usize)>,
    /// 第 N 次读取前改动指定目标字节；N 从 1 起。
    corrupt_target_byte_before_read: Option<(usize, usize)>,
    corrupt_target_before_write: Option<WriteCorruption>,
    corrupt_target_before_read: Option<ReadCorruption>,
}

#[derive(Default)]
struct Counts {
    reads: AtomicUsize,
    matching_reads: AtomicUsize,
    writes: AtomicUsize,
    barriers: AtomicUsize,
    state_writes: AtomicUsize,
    state_removes: AtomicUsize,
    tool_runs: AtomicUsize,
    events: Mutex<Vec<&'static str>>,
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
    rdev: Option<u64>,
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
    fn block_device_number(&self) -> Option<u64> {
        self.rdev
    }
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> PlatformResult<usize> {
        let call = self.counts.reads.fetch_add(1, Ordering::SeqCst) + 1;
        if self.faults.fail_read == Some(call) {
            return Err(PlatformError::parse("injected read failure"));
        }
        if let Some((when, offset)) = self.faults.corrupt_target_byte_before_read
            && when == call
        {
            self.bytes.lock().unwrap()[offset] ^= 0xFF;
        }
        let mut bytes = self.bytes.lock().unwrap();
        if let Some(fault) = self.faults.corrupt_target_before_read
            && fault.offset == offset
            && fault.len == buf.len()
        {
            let occurrence = self.counts.matching_reads.fetch_add(1, Ordering::SeqCst) + 1;
            if occurrence == fault.occurrence {
                bytes[offset as usize + 7] ^= 0xFF;
            }
        }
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
        let error_after_side_effect = self.faults.error_after_side_effect == Some(call);
        if self.faults.fail_write == Some(call) && !error_after_side_effect {
            return Err(PlatformError::parse("injected write failure"));
        }
        let mut bytes = self.bytes.lock().unwrap();
        if let Some(fault) = self.faults.corrupt_target_before_write
            && fault.write == call
        {
            // 本块写入前模拟外部写者改动此前已写且不再覆盖的目标区间。
            bytes[fault.offset as usize] ^= 0xFF;
        }
        let start = offset as usize;
        let end = start + buf.len();
        if end > bytes.len() {
            return Err(PlatformError::parse("write past the target"));
        }
        self.counts.events.lock().unwrap().push("target-write");
        bytes[start..end].copy_from_slice(buf);
        if self.faults.corrupt_write == Some(call) {
            // 写入声称成功，但盘面被外力改掉：回读核对必须发现摘要不符。
            bytes[start] ^= 0xFF;
        }
        if error_after_side_effect {
            return Err(PlatformError::parse("injected post-write error"));
        }
        Ok(buf.len())
    }
    fn barrier(&mut self) -> PlatformResult<()> {
        let call = self.counts.barriers.fetch_add(1, Ordering::SeqCst) + 1;
        if self.faults.fail_barrier == Some(call) {
            return Err(PlatformError::parse("injected flush failure"));
        }
        self.counts.events.lock().unwrap().push("target-barrier");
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
    /// 只让第 N 次记录读取失败；判定层读取为第 1 次，执行会话为第 2 次。
    fail_record_read_at: Option<usize>,
    record_reads: AtomicUsize,
    /// 模拟缺少块设备分区视图能力；仅影响执行前能力门，不影响镜像采集。
    block_capability_ready: bool,
    open_failure: bool,
    tools_available: bool,
    loop_calls: Mutex<Vec<(u64, u64)>>,
    loop_ready: bool,
    /// 模拟 loop 活动映射复核失败。
    loop_verify_error: bool,
    /// 模拟显式 loop 解绑失败。
    loop_release_error: bool,
    /// 显式 loop 解绑端口的调用次数。
    loop_release_calls: AtomicUsize,
    /// 模拟在线挂载与整盘设备号核对失败。
    online_mount_error: bool,
    /// 模拟分区节点拓扑/几何核对失败。
    partition_verify_error: bool,
    /// 打开句柄回报的块设备号；`None` 表示内存目标不暴露设备号。
    block_rdev: Option<u64>,
    /// 打开句柄回报的另一种身份；用于模拟同分区号但换了设备的整盘。
    opened_identity: Option<Fingerprint>,
    /// 身份探测读失败：不得折成"没有身份"。
    identity_failure: bool,
    /// 计划与执行之间可改写的目标身份。
    identity: Mutex<Fingerprint>,
    /// 计划与执行之间可改写的整目标占用。
    occupancy: Mutex<Occupancy>,
    /// 挂载点反查的回报；`None` 表示这台宿主不解析挂载点。
    mount: Mutex<Option<diskedit::platform::MountFacts>>,
    /// 内核分区视图回报的 (起点, 长度)；`None` 表示宿主读不到内核几何。
    kernel_geometry: Mutex<Option<(u64, u64)>>,
    /// 外部工具按序回答；`None` 表示没有配置工具结果。
    tool_reply: Option<ToolRun>,
    /// 下一次外部工具 spawn 失败（不消耗 `tool_reply`）。
    tool_spawn_error: Mutex<Option<PlatformError>>,
    /// `bind_loop` 的脚本结局；空时沿用 `loop_ready`。
    loop_script: Mutex<std::collections::VecDeque<LoopBindScript>>,
    /// 载体的模拟结局；`None` 表示无载体。
    carrier_mode: Option<CarrierMode>,
    tool_args: Mutex<Vec<Vec<String>>>,
}

#[derive(Clone, Copy)]
enum LoopBindScript {
    Unstarted,
    Failed,
    Indeterminate,
}

#[derive(Clone)]
enum CarrierMode {
    UnstartedNotSupported(&'static str),
    UnstartedOther(&'static str),
    StartedFailure(&'static str),
    StartedUnsupported(&'static str),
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
            fail_record_read_at: None,
            record_reads: AtomicUsize::new(0),
            block_capability_ready: true,
            open_failure: false,
            tools_available: false,
            loop_calls: Mutex::new(Vec::new()),
            loop_ready: false,
            loop_verify_error: false,
            loop_release_error: false,
            loop_release_calls: AtomicUsize::new(0),
            online_mount_error: false,
            partition_verify_error: false,
            block_rdev: None,
            opened_identity: None,
            identity_failure: false,
            identity: Mutex::new(IDENTITY),
            occupancy: Mutex::new(Occupancy::Idle),
            mount: Mutex::new(None),
            kernel_geometry: Mutex::new(None),
            tool_reply: None,
            tool_spawn_error: Mutex::new(None),
            loop_script: Mutex::new(std::collections::VecDeque::new()),
            carrier_mode: None,
            tool_args: Mutex::new(Vec::new()),
        }
    }

    /// 让挂载点反查回报指定的挂载事实；默认回报"本机不解析挂载点"。
    fn set_mount(&self, facts: diskedit::platform::MountFacts) {
        *self.mount.lock().unwrap() = Some(facts);
    }

    /// 让内核分区查询回报给定的起止范围。
    fn set_kernel_partition(&self, start: u64, len: u64) {
        *self.kernel_geometry.lock().unwrap() = Some((start, len));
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

    fn is_directory(&self, path: &Path) -> bool {
        path != Path::new("memory")
    }

    fn list_record_entries(
        &self,
        _root: &Path,
        _name: &str,
    ) -> PlatformResult<diskedit::platform::RecordListing> {
        Ok(self.scan_files.clone().into())
    }

    fn read_record(&self, path: &Path) -> PlatformResult<RecordEntry> {
        let read = self.record_reads.fetch_add(1, Ordering::SeqCst) + 1;
        if self.read_failure || self.fail_record_read_at == Some(read) {
            return Err(PlatformError::parse(format!(
                "injected record read failure at call {read}"
            )));
        }
        Ok(match self.files.lock().unwrap().get(path).cloned() {
            Some(bytes) => RecordEntry::Contents(bytes),
            None => RecordEntry::Absent,
        })
    }

    fn create_record(&self, path: &Path, bytes: &[u8]) -> PlatformResult<()> {
        {
            let files = self.files.lock().unwrap();
            if files.contains_key(path) {
                return Err(PlatformError::io(
                    path,
                    std::io::Error::new(std::io::ErrorKind::AlreadyExists, "record exists"),
                ));
            }
        }
        self.write_record(path, bytes)
    }

    fn write_record(&self, path: &Path, bytes: &[u8]) -> PlatformResult<()> {
        let call = self.counts.state_writes.fetch_add(1, Ordering::SeqCst) + 1;
        let error_after_side_effect = self.faults.fail_state_write_after_side_effect == Some(call);
        if self.faults.fail_state_write == Some(call) && !error_after_side_effect {
            return Err(PlatformError::parse("injected record write failure"));
        }
        let event = match decode(bytes) {
            Ok(decoded) => match decoded
                .frames
                .last()
                .map(|frame| (frame.kind, frame.completed))
            {
                Some((FrameKind::Progress, true)) => "progress-record",
                Some((FrameKind::Progress, false)) => "evidence-record",
                Some((FrameKind::Committed, _)) => "commit-record",
                Some((FrameKind::Intent, _)) => "intent-record",
                Some((FrameKind::Preimage, _)) => "preimage-record",
                Some((FrameKind::Aborted, _)) => "abort-record",
                None => "empty-record",
            },
            Err(_) => "undecoded-record",
        };
        self.counts.events.lock().unwrap().push(event);
        self.files
            .lock()
            .unwrap()
            .insert(path.to_path_buf(), bytes.to_vec());
        if self.faults.corrupt_target_after_state_write == Some(call) {
            // 记录已成功落盘，模拟 checkpoint 之后、后续数据块完成之前的外部写者。
            self.target.lock().unwrap()[7] ^= 0xFF;
        }
        if let Some((when, offset)) = self.faults.corrupt_target_byte_after_state_write
            && when == call
        {
            self.target.lock().unwrap()[offset] ^= 0xFF;
        }
        if self.faults.occupy_after_state_write == Some(call) {
            *self.occupancy.lock().unwrap() = Occupancy::Used {
                evidence: "injected holder after record registration".to_owned(),
            };
        }
        if error_after_side_effect {
            return Err(PlatformError::record_state_uncertain(
                path,
                "injected record directory sync failure",
            ));
        }
        Ok(())
    }

    fn remove_record(&self, path: &Path) -> PlatformResult<()> {
        self.counts.events.lock().unwrap().push("record-remove");
        let call = self.counts.state_removes.fetch_add(1, Ordering::SeqCst) + 1;
        let error_after_side_effect = self.faults.fail_state_remove_after_side_effect == Some(call);
        if self.faults.fail_state_remove == Some(call) && !error_after_side_effect {
            return Err(PlatformError::parse("injected record remove failure"));
        }
        self.files.lock().unwrap().remove(path);
        if error_after_side_effect {
            return Err(PlatformError::record_state_uncertain(
                path,
                "injected record directory sync failure",
            ));
        }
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
        args: &[String],
        _deadline: std::time::Duration,
    ) -> Launched<ToolRun> {
        self.tool_args.lock().unwrap().push(args.to_vec());
        if let Some(error) = self.tool_spawn_error.lock().unwrap().take() {
            return Launched::Unstarted(error);
        }
        self.counts.tool_runs.fetch_add(1, Ordering::SeqCst);
        let Some(reply) = self.tool_reply.clone() else {
            return Launched::Unstarted(PlatformError::not_supported("no tools"));
        };
        self.counts.events.lock().unwrap().push("external-tool");
        self.counts.events.lock().unwrap().push("target-write");
        Launched::Started(reply)
    }

    fn check_arguments(&self, _program: diskedit_core::fs::Program) -> &'static [&'static str] {
        &[]
    }

    fn tool_available(&self, _program: diskedit_core::fs::Program) -> bool {
        self.tools_available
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
        if self.open_failure {
            return Err(PlatformError::parse("injected target open failure"));
        }
        Ok(Box::new(FaultTarget {
            bytes: Arc::clone(&self.target),
            faults: Arc::clone(&self.faults),
            counts: Arc::clone(&self.counts),
            sector: self.sector,
            kind: self.kind,
            identity: self
                .opened_identity
                .unwrap_or_else(|| self.current_identity()),
            rdev: self.block_rdev,
        }))
    }

    fn open_target_read_only(&self, _path: &Path) -> PlatformResult<Box<dyn TargetHandle>> {
        if self.open_failure {
            return Err(PlatformError::parse(
                "injected read-only target open failure",
            ));
        }
        Ok(Box::new(FaultTarget {
            bytes: Arc::clone(&self.target),
            faults: Arc::clone(&self.faults),
            counts: Arc::clone(&self.counts),
            sector: self.sector,
            kind: self.kind,
            identity: self
                .opened_identity
                .unwrap_or_else(|| self.current_identity()),
            rdev: self.block_rdev,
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

    fn partition_node_probe(&self, _path: &Path) -> PlatformResult<bool> {
        Ok(false)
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

    fn occupancy_attached_to(
        &self,
        path: &Path,
        _handle: &dyn diskedit::platform::TargetHandle,
        request: diskedit::platform::OccupancyRequest,
    ) -> PlatformResult<Occupancy> {
        match request {
            diskedit::platform::OccupancyRequest::Content { offset } => {
                self.content_occupancy_at(path, offset)
            }
            diskedit::platform::OccupancyRequest::Target
            | diskedit::platform::OccupancyRequest::Lvm => self.occupancy(path),
        }
    }

    fn partition_occupancy(
        &self,
        _disk: &std::path::Path,
        _number: u32,
    ) -> diskedit::platform::PlatformResult<diskedit::platform::Occupancy> {
        Err(diskedit::platform::PlatformError::not_supported(
            "this test host cannot enumerate partition holders",
        ))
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
        self.kind != TargetKind::BlockDevice || self.block_capability_ready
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

    fn device_mount_point(
        &self,
        _device: &Path,
    ) -> diskedit::platform::PlatformResult<Option<std::path::PathBuf>> {
        Err(diskedit::platform::PlatformError::not_supported(
            "this host does not resolve a device's mount point",
        ))
    }

    fn verify_online_mount_device(
        &self,
        _facts: &diskedit::platform::MountedFacts,
        _disk_rdev: Option<u64>,
    ) -> diskedit::platform::PlatformResult<()> {
        if self.online_mount_error {
            return Err(PlatformError::parse(
                "injected online mount device mismatch",
            ));
        }
        Ok(())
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

    fn kernel_partition(
        &self,
        _disk: &Path,
        _partition: u32,
    ) -> PlatformResult<Option<(u64, u64)>> {
        match *self.kernel_geometry.lock().unwrap() {
            Some((start, len)) => Ok(Some((start, len))),
            None => Err(PlatformError::not_supported(
                "this test host cannot read kernel partition geometry",
            )),
        }
    }

    fn kernel_partitions(&self, _disk: &Path) -> PlatformResult<Vec<u32>> {
        // 该夹具的块设备镜像只有主分区 1；需要模拟枚举失败的用例另行注入。
        Ok(vec![1])
    }

    fn bind_loop(&self, _path: &Path, offset: u64, len: u64) -> Launched<LoopBindOutcome> {
        self.loop_calls.lock().unwrap().push((offset, len));
        let script = self.loop_script.lock().unwrap().pop_front();
        match script {
            Some(LoopBindScript::Unstarted) => {
                Launched::Unstarted(PlatformError::not_supported("no loop"))
            }
            Some(LoopBindScript::Failed) => Launched::Started(LoopBindOutcome::Failed(
                PlatformError::not_applicable("losetup exited with code 1: device busy"),
            )),
            Some(LoopBindScript::Indeterminate) => {
                Launched::Started(LoopBindOutcome::Indeterminate(
                    IndeterminateReason::TimedOut,
                    "injected losetup timeout".to_owned(),
                ))
            }
            None if self.loop_ready => Launched::Started(LoopBindOutcome::Bound(LoopBinding::new(
                PathBuf::from("/dev/loop-test"),
            ))),
            None => Launched::Unstarted(PlatformError::not_supported("no loop")),
        }
    }

    fn release_loop(&self, _binding: LoopBinding) -> PlatformResult<()> {
        self.loop_release_calls.fetch_add(1, Ordering::SeqCst);
        if self.loop_release_error {
            Err(PlatformError::parse("injected loop detach failure"))
        } else {
            Ok(())
        }
    }

    fn verify_loop_binding(
        &self,
        _binding: &LoopBinding,
        _target: &Path,
        _expected_target: Fingerprint,
        _offset: u64,
        _len: u64,
    ) -> PlatformResult<()> {
        if self.loop_ready && !self.loop_verify_error {
            Ok(())
        } else if self.loop_verify_error {
            Err(PlatformError::parse(
                "injected loop binding identity mismatch",
            ))
        } else {
            Err(PlatformError::not_supported(
                "this test host cannot verify loop backing identity",
            ))
        }
    }

    fn open_verified_partition(
        &self,
        _disk: &Path,
        _expected_disk_rdev: Option<u64>,
        _partition: u32,
        _start: u64,
        _len: u64,
    ) -> PlatformResult<PathBuf> {
        if self.partition_verify_error {
            return Err(PlatformError::parse(
                "injected partition parent/geometry mismatch",
            ));
        }
        Err(PlatformError::not_supported(
            "this test host cannot verify a partition node's rdev and geometry",
        ))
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

struct FaultCarrier {
    mode: CarrierMode,
}

impl Carrier for FaultCarrier {
    fn online_grow(&self, _request: &OnlineRequest) -> Launched<PlatformResult<OnlineReport>> {
        match &self.mode {
            CarrierMode::UnstartedNotSupported(why) => {
                Launched::Unstarted(PlatformError::not_supported(*why))
            }
            CarrierMode::UnstartedOther(why) => {
                Launched::Unstarted(PlatformError::not_applicable(*why))
            }
            CarrierMode::StartedFailure(why) => Launched::Started(Err(PlatformError::io(
                Path::new("carrier-channel"),
                std::io::Error::new(std::io::ErrorKind::BrokenPipe, *why),
            ))),
            CarrierMode::StartedUnsupported(why) => {
                Launched::Started(Err(PlatformError::not_supported(*why)))
            }
        }
    }
}

impl diskedit::platform::HostEnvironment for Memory {
    fn carrier(
        &self,
    ) -> diskedit::platform::PlatformResult<Option<Box<dyn diskedit::platform::Carrier>>> {
        Ok(self
            .carrier_mode
            .clone()
            .map(|mode| Box::new(FaultCarrier { mode }) as Box<dyn Carrier>))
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
}

impl diskedit::platform::PlatformRole for Memory {}

impl Platform for Memory {}

fn initial_bytes() -> Vec<u8> {
    (0..TOTAL).map(|i| (i % 251) as u8 ^ 0x5a).collect()
}

fn stamp_of(bytes: &[u8]) -> TableSnapshot {
    let region = Region::sized(0, TOTAL).expect("完整测试目标");
    support::write_context::snapshot(bytes, &[region])
}

/// 一份左移两扇区的搬移/复制计划，外加一个单扇区的表写入步。
fn relocation_plan(stamp: TableSnapshot, copy: bool) -> diskedit::app::decide::ConfirmedPlan {
    let source = Region::sized(2 * SECTOR, 4 * SECTOR).expect("源区间");
    let destination = Region::sized(0, 4 * SECTOR).expect("目标区间");
    let (kind, regions) = if copy {
        (
            StepKind::CopyPartition {
                source: 1,
                source_lba: 2,
                start_lba: 0,
                sectors: 4,
                chunk: 2 * SECTOR,
                ntfs_hidden: false,
            },
            vec![destination],
        )
    } else {
        (
            StepKind::MovePartition {
                partition: 1,
                source_lba: 2,
                offset_sectors: -2,
                chunk: 2 * SECTOR,
                ntfs_hidden: false,
            },
            vec![source, destination],
        )
    };
    let data = Step::new(kind, regions);

    let table_region = Region::sized(8 * SECTOR, SECTOR).expect("表区间");
    let table = Step::new(
        StepKind::WriteTable {
            intent: diskedit::app::decide::TableWriteIntent::Edit,
            format: TableFormat::Mbr,
            segment_size: SECTOR,
            stamp: stamp.digest(),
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
        support::write_context::for_stamp(stamp),
    )
    .expect("写计划需要强身份");
    let current = Observation::known(IDENTITY, Source::new("test"));
    confirm(plan, true, &current).expect("确认应成立")
}

fn move_plan(stamp: TableSnapshot) -> diskedit::app::decide::ConfirmedPlan {
    relocation_plan(stamp, false)
}

#[test]
fn duplicate_table_and_data_steps_are_refused_before_execution_and_leave_the_memory_target_unchanged()
 {
    use diskedit::app::decide::Refusal;

    let bytes = initial_bytes();
    let valid = move_plan(stamp_of(&bytes));
    let data = valid
        .steps()
        .iter()
        .find(|step| {
            matches!(
                step.kind,
                StepKind::MovePartition { .. } | StepKind::CopyPartition { .. }
            )
        })
        .expect("合法搬移计划含数据步")
        .clone();
    let table = valid
        .steps()
        .iter()
        .find(|step| matches!(step.kind, StepKind::WriteTable { .. }))
        .expect("合法搬移计划含表步")
        .clone();

    let mut different_table = table.clone();
    let StepKind::WriteTable { segments, .. } = &mut different_table.kind else {
        unreachable!("表步已按 WriteTable 找到");
    };
    segments[0].bytes = vec![0x44; SECTOR as usize];

    let mut different_data = data.clone();
    let StepKind::MovePartition {
        source_lba,
        offset_sectors,
        ..
    } = &mut different_data.kind
    else {
        unreachable!("数据步已按 MovePartition 找到");
    };
    *source_lba = 10;
    *offset_sectors = -4;
    different_data.regions = vec![
        Region::sized(10 * SECTOR, 4 * SECTOR).expect("第二数据步源区间"),
        Region::sized(6 * SECTOR, 4 * SECTOR).expect("第二数据步目标区间"),
    ];

    let cases = [
        (
            vec![data.clone(), table.clone(), table.clone()],
            Refusal::PlanDuplicateStep,
        ),
        (
            vec![data.clone(), table.clone(), different_table],
            Refusal::PlanMultipleTableSteps,
        ),
        (vec![data.clone(), data.clone()], Refusal::PlanDuplicateStep),
        (vec![data, different_data], Refusal::PlanMultipleDataSteps),
    ];
    for (steps, expected) in cases {
        let memory = Memory::new(bytes.clone(), Faults::default());
        let before = memory.target.lock().unwrap().clone();
        let refusal = Plan::write(
            steps,
            IDENTITY.try_strong().expect("强身份"),
            support::write_context::for_stamp(stamp_of(&bytes)),
        )
        .expect_err("重复或同类多步计划不得通过构造");
        assert_eq!(refusal, expected);
        assert_eq!(*memory.target.lock().unwrap(), before);
        assert!(memory.files.lock().unwrap().is_empty());
    }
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

fn assert_target_is_synced_before_progress_events(memory: &Memory) {
    let events = memory.counts.events.lock().unwrap();
    let mut unsynced_writes = 0usize;
    for event in events.iter() {
        match *event {
            "target-write" => unsynced_writes += 1,
            "target-barrier" => unsynced_writes = 0,
            "progress-record" | "commit-record" | "record-remove" => {
                assert_eq!(unsynced_writes, 0, "{event} 前存在未同步目标写：{events:?}");
            }
            _ => {}
        }
    }
}

#[test]
fn a_failed_source_read_keeps_the_intent_record_and_reports_partial() {
    // 写前表戳在 8 KiB 目标上只需一次读；第二次读就是数据步的第一个源块。
    // 意图帧已在 prepare 中落盘，源读失败后记录仍在盘上，不能报未写。
    let (outcome, memory) = run(Faults {
        fail_read: Some(2),
        ..Faults::default()
    });
    assert_partial(&outcome, "源读失败但意图记录已落盘");
    // 目标字节在首次写之前保持原样，记录留给恢复流程清理。
    assert_eq!(*memory.target.lock().unwrap(), initial_bytes());
    let decoded = decode(&read_record(&memory)).expect("失败后意图记录应保留");
    assert!(
        decoded
            .frames
            .iter()
            .all(|frame| frame.kind == FrameKind::Intent),
        "源读失败前只应留下意图帧：{:?}",
        decoded.frames
    );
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
fn a_first_table_write_error_after_a_side_effect_is_not_reported_unwritten() {
    let bytes = initial_bytes();
    let plan = table_only_plan(&bytes);
    let memory = Memory::new(
        bytes,
        Faults {
            error_after_side_effect: Some(1),
            ..Faults::default()
        },
    );
    let outcome = table::run(&memory, Path::new("memory"), &plan);
    assert_partial(&outcome, "先改盘再返回 Err");
    assert_eq!(outcome.failure(), Some(FailureKind::NeedsRecovery));
    assert_eq!(exit_of(&outcome), PARTIAL);
    assert!(
        memory.target.lock().unwrap()[..SECTOR as usize].contains(&0x11),
        "故障必须真实产生目标副作用"
    );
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
fn data_changed_after_a_checkpoint_fails_final_verification_before_table_registration() {
    let (outcome, memory) = run(Faults {
        // 状态写 1 是意图帧，2 是首块成功回读后的进度帧。
        corrupt_target_after_state_write: Some(2),
        ..Faults::default()
    });
    assert_partial(&outcome, "checkpoint 后首块被外部改动");
    let reason = outcome.reason().expect("失败应说明原因");
    assert!(reason.contains("read-back digest mismatch"), "{reason}");
    assert!(reason.contains("[0, 1024)"), "{reason}");

    let events = memory.counts.events.lock().unwrap();
    let progress_frames = events
        .iter()
        .filter(|event| **event == "progress-record")
        .count();
    assert_eq!(
        progress_frames, 2,
        "两块都必须完成分段回读并推进 checkpoint：{events:?}"
    );
    assert_eq!(
        events
            .iter()
            .filter(|event| **event == "target-barrier")
            .count(),
        2,
        "每个数据块原有一次 barrier，最终全量回读不得增加同步点：{events:?}"
    );
    let preimage = events.iter().position(|event| *event == "preimage-record");
    assert!(preimage.is_none(), "终检必须在表原像登记前失败：{events:?}");
    assert!(!events.contains(&"commit-record"), "{events:?}");
    assert!(!events.contains(&"record-remove"), "{events:?}");
    drop(events);

    let decoded = decode(&read_record(&memory)).expect("失败后记录必须保留且可解码");
    assert!(
        decoded
            .frames
            .iter()
            .any(|frame| frame.kind == FrameKind::Progress),
        "已完成的 checkpoint 应保留：{:?}",
        decoded.frames
    );
    assert!(
        decoded
            .frames
            .iter()
            .all(|frame| frame.kind != FrameKind::Preimage),
        "最终数据回读失败后不得登记表原像：{:?}",
        decoded.frames
    );
}

#[test]
fn a_non_resumable_copy_rechecks_the_first_block_at_final_verification() {
    let bytes = initial_bytes();
    let memory = Memory::new(
        bytes,
        Faults {
            corrupt_target_before_write: Some(WriteCorruption {
                write: 2,
                offset: 7,
            }),
            ..Faults::default()
        },
    );
    let plan = relocation_plan(stamp_of(&initial_bytes()), true);
    let outcome = relocate::run(&memory, Path::new("memory"), &plan);
    assert_partial(&outcome, "copy 最终回读发现首块被改动");
    let reason = outcome.reason().expect("失败应说明原因");
    assert!(reason.contains("read-back digest mismatch"), "{reason}");
    assert!(reason.contains("[0, 1024)"), "{reason}");

    let events = memory.counts.events.lock().unwrap();
    assert_eq!(
        events
            .iter()
            .filter(|event| **event == "target-barrier")
            .count(),
        1,
        "数据阶段一次收尾 barrier、表阶段未开始：{events:?}"
    );
    assert!(!events.contains(&"progress-record"), "{events:?}");
    assert!(!events.contains(&"preimage-record"), "{events:?}");
    assert!(!events.contains(&"commit-record"), "{events:?}");
    assert!(!events.contains(&"record-remove"), "{events:?}");
    drop(events);

    let decoded = decode(&read_record(&memory)).expect("copy 失败后记录必须保留");
    assert!(
        decoded
            .frames
            .iter()
            .all(|frame| frame.kind != FrameKind::Preimage),
        "最终数据回读失败后不得登记表原像：{:?}",
        decoded.frames
    );
}

#[test]
fn a_failed_progress_checkpoint_reports_partial() {
    // 第一次状态写入是意图帧；第二次是数据块的进度帧。
    let (outcome, memory) = run(Faults {
        fail_state_write: Some(2),
        ..Faults::default()
    });
    assert_partial(&outcome, "进度记录落盘失败");
    assert_target_is_synced_before_progress_events(&memory);
}

#[test]
fn progress_and_commit_frames_follow_target_barriers() {
    let (outcome, memory) = run(Faults::default());
    assert!(outcome.succeeded(), "{:?}", outcome.reason());
    assert_target_is_synced_before_progress_events(&memory);
    let events = memory.counts.events.lock().unwrap();
    assert!(events.contains(&"progress-record"), "{events:?}");
    assert!(events.contains(&"commit-record"), "{events:?}");
    assert!(events.contains(&"record-remove"), "{events:?}");
}

#[test]
fn a_barrier_failure_before_a_progress_checkpoint_leaves_no_progress_frame() {
    let (outcome, memory) = run(Faults {
        fail_barrier: Some(1),
        ..Faults::default()
    });
    assert_partial(&outcome, "首个数据块同步失败");
    assert_target_is_synced_before_progress_events(&memory);
    let events = memory.counts.events.lock().unwrap();
    assert!(!events.contains(&"progress-record"), "{events:?}");
    assert!(!events.contains(&"commit-record"), "{events:?}");
    assert!(!events.contains(&"record-remove"), "{events:?}");
    let record = read_record(&memory);
    let decoded = decode(&record).expect("意图记录应可解码");
    assert!(
        decoded
            .frames
            .iter()
            .all(|frame| frame.kind != FrameKind::Progress),
        "目标同步失败时不得推进游标：{:?}",
        decoded.frames
    );
}

#[test]
fn a_table_change_after_data_verification_is_refused_before_a_new_preimage() {
    // 状态写 1 是意图，2、3 是两块进度；在最后进度落盘后改表段。
    // 数据终检不读表，但登记新原像前的快照复核必须看见这处外部改动。
    let table_offset = 8 * SECTOR as usize + 7;
    let (outcome, memory) = run(Faults {
        corrupt_target_byte_after_state_write: Some((3, table_offset)),
        ..Faults::default()
    });
    assert_partial(&outcome, "长数据阶段后的外部表改动");
    let reason = outcome.reason().expect("拒绝应说明原因");
    assert!(
        reason.contains("partition table changed during data relocation")
            || reason.contains("target bytes changed after the plan was made"),
        "{reason}"
    );
    let events = memory.counts.events.lock().unwrap();
    let preimages = events
        .iter()
        .filter(|event| **event == "preimage-record")
        .count();
    assert_eq!(preimages, 0, "不得把外部改动登记为本次原像：{events:?}");
    assert!(!events.contains(&"commit-record"), "{events:?}");
    assert!(!events.contains(&"record-remove"), "{events:?}");
    assert_eq!(
        memory.target.lock().unwrap()[table_offset],
        initial_bytes()[table_offset] ^ 0xFF,
        "外部表改动必须真实发生"
    );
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
    // 两个可续跑数据块各有一道屏障；第 3 道是表步屏障。
    let (outcome, _memory) = run(Faults {
        fail_barrier: Some(3),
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
const RESUME_SOURCE_LBA: u64 = 3000;

fn resume_bytes() -> Vec<u8> {
    (0..RESUME_TOTAL * SECTOR)
        .map(|i| (i % 251) as u8 ^ 0x5a)
        .collect()
}

fn resume_stamp(bytes: &[u8]) -> TableSnapshot {
    let regions = support::write_context::end_windows(RESUME_TOTAL * SECTOR);
    support::write_context::snapshot(bytes, &regions)
}

/// 右移 `offset` 扇区、四个扇区的自重叠搬移，外加 LBA8 的单扇区表写入步。
fn resume_plan(stamp: TableSnapshot) -> diskedit::app::decide::ConfirmedPlan {
    resume_plan_with_offset(stamp, 2)
}

/// 右移两扇区、每块两扇区的布局按尾到头拷贝，首个目标块对应源区间后半段。
fn resume_first_destination() -> Region {
    Region::sized((RESUME_SOURCE_LBA + 4) * SECTOR, 2 * SECTOR).expect("首个目标块")
}

fn resume_plan_with_offset(
    stamp: TableSnapshot,
    offset_sectors: i64,
) -> diskedit::app::decide::ConfirmedPlan {
    resume_plan_with_move(stamp, offset_sectors, 4, false)
}

fn resume_plan_with_move(
    stamp: TableSnapshot,
    offset_sectors: i64,
    sectors: u64,
    ntfs_hidden: bool,
) -> diskedit::app::decide::ConfirmedPlan {
    let source = Region::sized(RESUME_SOURCE_LBA * SECTOR, sectors * SECTOR).expect("源区间");
    let destination_lba = u64::try_from(i128::from(RESUME_SOURCE_LBA) + i128::from(offset_sectors))
        .expect("目标 LBA");
    let destination = Region::sized(destination_lba * SECTOR, sectors * SECTOR).expect("目标区间");
    let data = Step::new(
        StepKind::MovePartition {
            partition: 1,
            source_lba: RESUME_SOURCE_LBA,
            offset_sectors,
            chunk: 2 * SECTOR,
            ntfs_hidden,
        },
        vec![source, destination],
    );

    let table_region = Region::sized(8 * SECTOR, SECTOR).expect("表区间");
    let table = Step::new(
        StepKind::WriteTable {
            intent: diskedit::app::decide::TableWriteIntent::Edit,
            format: TableFormat::Mbr,
            segment_size: SECTOR,
            stamp: stamp.digest(),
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
        support::write_context::for_stamp(stamp),
    )
    .expect("写计划需要强身份");
    let current = Observation::known(IDENTITY, Source::new("test"));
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
fn a_resumed_table_rejects_bytes_changed_outside_the_recorded_segments() {
    let (interrupted, memory) = run_resume(Faults {
        fail_write: Some(3),
        ..Faults::default()
    });
    assert_partial(&interrupted, "表写中断");
    let resumed = resumed_memory(&memory);
    {
        let mut target = resumed.target.lock().unwrap();
        target[100] ^= 0xFF;
    }
    let plan = resume_plan(resume_stamp(&resume_bytes()));
    let outcome = relocate::run(&resumed, Path::new("memory"), &plan);
    assert!(
        !outcome.succeeded(),
        "续跑必须拒绝写段之外被改动的表区字节：{:?}",
        outcome.reason()
    );
    assert!(
        outcome
            .reason()
            .unwrap_or_default()
            .contains("outside the recorded preimages"),
        "拒绝原因应指明记录原像之外的改动：{:?}",
        outcome.reason()
    );
}

fn ntfs_resume_boot_sector(total_sectors: u64) -> Vec<u8> {
    let mut sector = vec![0u8; SECTOR as usize];
    sector[3..11].copy_from_slice(b"NTFS    ");
    sector[0x1c..0x20].copy_from_slice(&(RESUME_SOURCE_LBA as u32).to_le_bytes());
    sector[0x28..0x30].copy_from_slice(&total_sectors.to_le_bytes());
    sector[510..512].copy_from_slice(&[0x55, 0xaa]);
    sector
}

#[test]
fn an_ntfs_left_move_resume_reads_the_copied_primary_but_still_checks_an_uncopied_backup() {
    const SECTORS: u64 = 6;
    let mut bytes = resume_bytes();
    let primary_at = (RESUME_SOURCE_LBA * SECTOR) as usize;
    let backup_lba = RESUME_SOURCE_LBA + SECTORS - 1;
    let backup_at = (backup_lba * SECTOR) as usize;
    let boot = ntfs_resume_boot_sector(SECTORS);
    bytes[primary_at..primary_at + SECTOR as usize].copy_from_slice(&boot);
    bytes[backup_at..backup_at + SECTOR as usize].copy_from_slice(&boot);
    let plan = resume_plan_with_move(resume_stamp(&bytes), -2, SECTORS, true);
    let memory = Memory::new(
        bytes,
        Faults {
            // 三块数据中的第三块首次写失败：cursor=2，primary 已被覆盖，backup 未复制。
            fail_write: Some(3),
            ..Faults::default()
        },
    );
    let interrupted = relocate::run(&memory, Path::new("memory"), &plan);
    assert_partial(&interrupted, "第三块数据写失败");
    let decoded = decode(&read_record(&memory)).expect("记录应可解码");
    let progress = decoded
        .frames
        .iter()
        .rfind(|frame| frame.kind == FrameKind::Progress)
        .expect("应有两个 checkpoint");
    assert_eq!(&progress.intent[..8], &2u64.to_le_bytes());

    // 未复制的 backup 仍须从源 LBA 验签；不能因续跑而跳过它。
    let bad_backup = resumed_memory(&memory);
    let bad_at = backup_at + 3;
    bad_backup.target.lock().unwrap()[bad_at] ^= 0xFF;
    let writes_before = bad_backup.counts.writes.load(Ordering::SeqCst);
    let rejected = relocate::run(&bad_backup, Path::new("memory"), &plan);
    assert_partial(&rejected, "尚未复制的 backup 损坏");
    assert!(
        rejected
            .reason()
            .is_some_and(|reason| reason.contains("backup boot sector")),
        "{rejected:?}"
    );
    assert_eq!(
        bad_backup.counts.writes.load(Ordering::SeqCst),
        writes_before,
        "backup 验签失败后不得继续写"
    );

    let resumed = resumed_memory(&memory);
    let outcome = relocate::run(&resumed, Path::new("memory"), &plan);
    assert!(
        outcome.succeeded(),
        "已覆盖 primary 不得再从源地址重读：{outcome:?}"
    );
    let disk = resumed.target.lock().unwrap();
    let primary_dest = ((RESUME_SOURCE_LBA as i64 - 2) * SECTOR as i64) as usize;
    let backup_dest = ((backup_lba as i64 - 2) * SECTOR as i64) as usize;
    for at in [primary_dest + 0x1c, backup_dest + 0x1c] {
        assert_eq!(
            &disk[at..at + 4],
            &(RESUME_SOURCE_LBA as u32 - 2).to_le_bytes()
        );
    }
}

fn assert_prefix_mismatch_stops_before_preimage(
    outcome: &Outcome,
    memory: &Memory,
    region: Region,
) {
    assert_partial(outcome, "已确认前缀必须在表原像前参与最终回读");
    let reason = outcome.reason().expect("失败应说明原因");
    assert!(reason.contains("read-back digest mismatch"), "{reason}");
    assert!(
        reason.contains(&format!("[{}, {})", region.start(), region.end())),
        "应指出被改动的首块：{reason}"
    );

    let events = memory.counts.events.lock().unwrap();
    assert!(!events.contains(&"preimage-record"), "{events:?}");
    assert!(!events.contains(&"commit-record"), "{events:?}");
    assert!(!events.contains(&"record-remove"), "{events:?}");
    drop(events);

    let decoded = decode(&read_record(memory)).expect("失败后记录必须保留且可解码");
    assert!(
        decoded
            .frames
            .iter()
            .all(|frame| frame.kind != FrameKind::Preimage),
        "最终数据回读失败后不得登记表原像：{:?}",
        decoded.frames
    );
}

#[test]
fn a_resumed_prefix_changed_before_the_next_block_is_rechecked_before_preimage() {
    let bytes = resume_bytes();
    let plan = resume_plan(resume_stamp(&bytes));
    let memory = Memory::new(
        bytes,
        Faults {
            fail_write: Some(2),
            ..Faults::default()
        },
    );
    let interrupted = relocate::run(&memory, Path::new("memory"), &plan);
    assert_partial(&interrupted, "第二块首次写入失败");

    let first = resume_first_destination();
    let resumed = resumed_memory_with(
        &memory,
        Faults {
            // 续跑只写第二块；在它写入前改动已通过摘要核对的首个拷贝块。
            corrupt_target_before_write: Some(WriteCorruption {
                write: 1,
                offset: first.start() + 7,
            }),
            ..Faults::default()
        },
    );
    let outcome = relocate::run(&resumed, Path::new("memory"), &plan);
    assert_prefix_mismatch_stops_before_preimage(&outcome, &resumed, first);
    assert_eq!(
        resumed.counts.barriers.load(Ordering::SeqCst),
        1,
        "只有续跑新块的 checkpoint barrier，最终全量回读不增加 barrier"
    );
}

#[test]
fn a_complete_resumed_prefix_is_rechecked_before_preimage_when_no_block_remains() {
    let bytes = resume_bytes();
    let plan = resume_plan(resume_stamp(&bytes));
    let memory = Memory::new(
        bytes,
        Faults {
            // 状态写 1 是意图，2、3 是两块进度，4 是表原像；原像写失败后
            // 留下两块均已完成、尚无原像的记录。
            fail_state_write: Some(4),
            ..Faults::default()
        },
    );
    let interrupted = relocate::run(&memory, Path::new("memory"), &plan);
    assert_partial(&interrupted, "表原像记录写入失败");
    assert_eq!(memory.counts.state_writes.load(Ordering::SeqCst), 4);
    assert_eq!(
        memory
            .counts
            .events
            .lock()
            .unwrap()
            .iter()
            .filter(|event| **event == "progress-record")
            .count(),
        2
    );

    let first = resume_first_destination();
    let resumed = resumed_memory_with(
        &memory,
        Faults {
            // 只在首块目标的第二次完整块读取前改动字节：第一次是续跑前缀
            // 扫描，第二次是循环为空时的最终图像回读。
            corrupt_target_before_read: Some(ReadCorruption {
                offset: first.start(),
                len: usize::try_from(first.len()).expect("测试块长度可表示"),
                occurrence: 2,
            }),
            ..Faults::default()
        },
    );
    let outcome = relocate::run(&resumed, Path::new("memory"), &plan);
    assert_prefix_mismatch_stops_before_preimage(&outcome, &resumed, first);
    assert_eq!(
        resumed.counts.matching_reads.load(Ordering::SeqCst),
        2,
        "故障窗口必须同时命中前缀扫描与最终回读"
    );
    assert_eq!(
        resumed.counts.barriers.load(Ordering::SeqCst),
        0,
        "没有剩余块时终检不得增加数据 barrier"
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
    assert_partial(&first, "底层写调用失败不能证明首次写入无副作用");
    assert_eq!(
        first.failure(),
        Some(FailureKind::NeedsRecovery),
        "实际：{:?}",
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
    assert_partial(&table_outcome, "首次底层写 Err 仍须待恢复");
    assert_eq!(exit_of(&table_outcome), PARTIAL);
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
fn a_failure_after_new_preimage_registration_leaves_a_recovery_record() {
    // 首次执行原本没有任何记录。原像帧成功落盘后、写表前出现新的占用者：
    // 目标字节确实一个未写，但未终结记录已经留下，必须报待恢复而不是“未写”。
    let bytes = initial_bytes();
    let plan = table_only_plan(&bytes);
    let memory = Memory::new(
        bytes.clone(),
        Faults {
            occupy_after_state_write: Some(1),
            ..Faults::default()
        },
    );

    let outcome = table::run(&memory, Path::new("memory"), &plan);

    assert_partial(&outcome, "新原像登记后的写前闸失败");
    assert_eq!(outcome.failure(), Some(FailureKind::NeedsRecovery));
    assert_eq!(exit_of(&outcome), 5);
    assert!(
        outcome
            .reason()
            .is_some_and(|reason| reason.contains("target's usage changed after planning")),
        "故障必须来自登记后的写前占用闸：{:?}",
        outcome.reason()
    );
    assert_eq!(
        memory.counts.writes.load(Ordering::SeqCst),
        0,
        "闸失败前不得写目标"
    );
    assert_eq!(
        memory.target.lock().unwrap().as_slice(),
        bytes.as_slice(),
        "目标字节必须保持不变"
    );
    let decoded = decode(&read_record(&memory)).expect("登记后的记录必须保留且可解码");
    assert!(
        decoded
            .frames
            .iter()
            .any(|frame| frame.kind == FrameKind::Preimage),
        "记录必须包含刚登记的原像：{:?}",
        decoded.frames
    );
    assert!(
        decoded
            .frames
            .iter()
            .all(|frame| frame.kind != FrameKind::Committed),
        "不得写提交帧：{:?}",
        decoded.frames
    );
}

#[test]
fn a_create_postcondition_residue_keeps_the_recovery_record_incomplete() {
    let mut bytes = initial_bytes();
    bytes[512..520].copy_from_slice(b"EFI PART");
    let region = Region::sized(0, SECTOR).expect("表区区间可构造");
    let step = Step::new(
        StepKind::WriteTable {
            intent: diskedit::app::decide::TableWriteIntent::Create,
            format: TableFormat::Mbr,
            segment_size: SECTOR,
            stamp: stamp_of(&bytes).digest(),
            segments: vec![TableSegment {
                region,
                bytes: vec![0x11u8; SECTOR as usize],
            }],
        },
        vec![region],
    );
    let plan = Plan::write(
        vec![step],
        IDENTITY.try_strong().expect("强身份"),
        WriteContext::new(
            stamp_of(&bytes),
            idle_occupancy(),
            GeometryExpectation::NewTable(SECTOR),
        ),
    )
    .expect("建表计划可构造");
    let current = Observation::known(IDENTITY, Source::new("test"));
    let plan = confirm(plan, true, &current).expect("计划可确认");
    let memory = Memory::new(bytes, Faults::default());

    let outcome = table::run(&memory, Path::new("memory"), &plan);

    assert_partial(&outcome, "建表后仍有旧 GPT 头时必须保留恢复记录");
    assert_eq!(outcome.failure(), Some(FailureKind::NeedsRecovery));
    assert!(
        outcome.reason().is_some_and(|reason| {
            reason.contains("postcondition failed") && reason.contains("old GPT header")
        }),
        "失败原因应来自建表后置观察：{:?}",
        outcome.reason()
    );
    assert_eq!(memory.counts.writes.load(Ordering::SeqCst), 1);
    let decoded = decode(&read_record(&memory)).expect("记录必须保留且可解码");
    assert!(
        decoded
            .frames
            .iter()
            .all(|frame| frame.kind != FrameKind::Committed),
        "后置条件失败不得写提交帧：{:?}",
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
    let code = dispatch(
        &memory,
        &[
            "diskedit",
            "add",
            "memory",
            "1M",
            "--yes",
            "--type-guid",
            "0FC63DAF-8483-4772-8E79-3D69D8477DE4",
        ],
    );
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
fn table_plan_with_context(
    bytes: &[u8],
    occupancy: OccupancySnapshot,
    geometry: GeometryExpectation,
) -> Plan {
    let region = Region::sized(0, SECTOR).expect("表区区间可构造");
    let step = Step::new(
        StepKind::WriteTable {
            intent: diskedit::app::decide::TableWriteIntent::Edit,
            format: TableFormat::Mbr,
            segment_size: SECTOR,
            stamp: stamp_of(bytes).digest(),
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
        WriteContext::new(stamp_of(bytes), occupancy, geometry),
    )
    .expect("表计划可构造")
}

fn table_plan(bytes: &[u8]) -> Plan {
    table_plan_with_context(
        bytes,
        idle_occupancy(),
        GeometryExpectation::NotApplicable(512),
    )
}

/// 只含一次表写的已确认计划；表区就是 LBA0。
fn table_only_plan(bytes: &[u8]) -> diskedit::app::decide::ConfirmedPlan {
    let current = Observation::known(IDENTITY, Source::new("test"));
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
        support::write_context::for_stamp(stamp_of(bytes)),
    )
    .expect("swap 计划可构造");
    let current = Observation::known(IDENTITY, Source::new("test"));
    confirm(plan, true, &current).expect("计划可确认")
}

#[test]
fn mkfs_with_an_overlong_f2fs_label_refuses_before_erasing_any_byte() {
    use diskedit::app::observe::{
        Command, PartitionSelector, Request, TargetSpec, capture_filesystem,
    };

    let bytes = mbr_bytes();
    let before = bytes.clone();
    let mut memory = Memory::new(bytes, Faults::default());
    memory.tools_available = true;
    let request = Request::new(
        TargetSpec::new("memory", Some(PartitionSelector::Number(1))),
        Command::Mkfs {
            partition: Some(PartitionSelector::Number(1)),
            filesystem: diskedit_core::fs::MkfsKind::F2fs,
            label: Some("x".repeat(513)),
        },
    )
    .with_confirmation(true);
    let snapshot = capture_filesystem(&memory, &request).expect("f2fs mkfs 现场可采集");
    let decision = diskedit::app::decide::command::mkfs::decide(&snapshot, &request);
    let Decision::Refuse(diskedit::app::decide::Refusal::PropertyRefused { why }) = decision else {
        panic!("513-byte f2fs label must be refused before planning: {decision:?}");
    };
    assert!(why.contains("512"), "{why}");
    assert_eq!(
        *memory.target.lock().unwrap(),
        before,
        "a refused label must not erase or write any target byte"
    );
    assert_eq!(*memory.loop_calls.lock().unwrap(), Vec::new());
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

/// 经真实采集、mkfs 判定和 prior 准入生成计划；返回确认值供 `execute::run` 分派。
fn admitted_mkfs_plan(memory: &Memory) -> diskedit::app::decide::ConfirmedPlan {
    use diskedit::app::observe::{
        Command, PartitionSelector, Request, TargetSpec, capture_filesystem,
    };

    let request = Request::new(
        TargetSpec::new("memory", Some(PartitionSelector::Number(1))),
        Command::Mkfs {
            partition: Some(PartitionSelector::Number(1)),
            filesystem: diskedit_core::fs::MkfsKind::Ext4,
            label: None,
        },
    )
    .with_confirmation(true);
    let snapshot = capture_filesystem(memory, &request).expect("mkfs 现场可采集");
    let decision = diskedit::app::decide::command::mkfs::decide(&snapshot, &request);
    let Decision::Execute { plan, .. } = decision else {
        panic!("mkfs 应生成执行计划：{decision:?}");
    };
    let current = Observation::known(IDENTITY, Source::new("test"));
    confirm(plan, true, &current).expect("计划可确认")
}

fn install_pending_record(memory: &Memory, digest: [u8; 32]) {
    let record = diskedit_core::record::encode(
        &diskedit_core::record::RecordBody {
            target: IDENTITY,
            length_generation: diskedit_core::record::length_generation(TOTAL),
            plan_digest: digest,
        },
        &[diskedit_core::record::Frame {
            seq: 0,
            kind: FrameKind::Intent,
            completed: false,
            irreversible: true,
            intent: b"filesystem".to_vec(),
            regions: Vec::new(),
        }],
    )
    .expect("pending 记录可编码");
    memory.files.lock().unwrap().insert(record_path(), record);
}

const MBR_4KN_START: u32 = 2048;
const MBR_4KN_OLD_SECTORS: u32 = 1024;
const MBR_4KN_NEW_END: u64 = 6143;

fn mbr_4kn_swap_image() -> Vec<u8> {
    const SECTOR_4K: usize = 4096;
    let mut bytes = vec![0u8; 8192 * SECTOR_4K];
    let entry = 446;
    bytes[entry + 4] = 0x82;
    bytes[entry + 8..entry + 12].copy_from_slice(&MBR_4KN_START.to_le_bytes());
    bytes[entry + 12..entry + 16].copy_from_slice(&MBR_4KN_OLD_SECTORS.to_le_bytes());
    bytes[510] = 0x55;
    bytes[511] = 0xAA;
    let partition = MBR_4KN_START as usize * SECTOR_4K;
    let page = 4096;
    let info = partition + 1024;
    bytes[info..info + 4].copy_from_slice(&1u32.to_le_bytes());
    bytes[info + 4..info + 8].copy_from_slice(&100u32.to_le_bytes());
    bytes[partition + page - 10..partition + page].copy_from_slice(b"SWAPSPACE2");
    bytes
}

fn resize_4kn_request() -> diskedit::app::observe::Request {
    use diskedit::app::observe::{Command, PartitionSelector, Request, ResizeRequest, TargetSpec};
    let resize = ResizeRequest {
        partition: Some(PartitionSelector::Number(1)),
        size: None,
        end: Some(MBR_4KN_NEW_END),
        grow_to_end: false,
        align: None,
        allow_move: false,
        chunk: None,
        grow_lv: false,
        lv: None,
        no_fs: false,
        fs_only: false,
        dry_run: false,
    };
    Request::new(
        TargetSpec::new("memory", Some(PartitionSelector::Number(1))),
        Command::Resize(resize),
    )
    .with_confirmation(true)
    .with_sector_size(Some(4096))
}

fn admitted_4kn_resize(memory: &Memory) -> diskedit::app::decide::ConfirmedPlan {
    use diskedit::app::observe::capture_resize;
    let request = resize_4kn_request();
    let snapshot = capture_resize(memory, &request).expect("4Kn 现场可采集");
    assert_eq!(snapshot.target.sector_size(), 4096);
    assert_eq!(
        snapshot.selected.as_ref().map(|p| p.content),
        Some(diskedit_core::fs::ContentKind::Swap)
    );
    let decision = diskedit::app::decide::command::resize::decide(&snapshot, &request);
    let Decision::Execute { plan, .. } = decision else {
        panic!("4Kn swap 扩容应生成计划：{decision:?}");
    };
    assert!(matches!(
        plan.context().expect("写上下文").geometry(),
        GeometryExpectation::Compare(4096, geometry)
            if geometry[0].start_lba == u64::from(MBR_4KN_START)
    ));
    confirm(
        plan,
        true,
        &Observation::known(IDENTITY, Source::new("test")),
    )
    .expect("计划可确认")
}

#[test]
fn a_4kn_mbr_grow_relocates_the_content_with_the_planned_sector_size() {
    let bytes = mbr_4kn_swap_image();
    let mut memory = Memory::with_sector_size(bytes, 4096, Faults::default());
    memory.sector = None;
    memory.tools_available = true;
    memory.loop_ready = true;
    memory.tool_reply = Some(ToolRun {
        outcome: diskedit::platform::ToolOutcome::Succeeded,
        stdout: String::new(),
        stderr: String::new(),
    });
    let code = dispatch(
        &memory,
        &[
            "diskedit",
            "resize",
            "memory:1",
            "--end",
            "6143",
            "--sector-size",
            "4096",
            "--yes",
        ],
    );
    assert_eq!(code, SUCCESS, "真实 CLI 的 4Kn MBR grow 应成功");
    let new_sectors = MBR_4KN_NEW_END - u64::from(MBR_4KN_START) + 1;
    let expected_offset = u64::from(MBR_4KN_START) * 4096;
    let expected_len = new_sectors * 4096;
    assert_eq!(
        *memory.loop_calls.lock().unwrap(),
        vec![(expected_offset, expected_len)],
        "loop 必须使用 4Kn 表项对应的真实字节区间"
    );
    let args = memory.tool_args.lock().unwrap();
    assert_eq!(args.len(), 1, "只应启动一次 mkswap：{args:?}");
    assert_eq!(args[0].last().map(String::as_str), Some("/dev/loop-test"));
    assert_eq!(memory.counts.tool_runs.load(Ordering::SeqCst), 1);
}

#[test]
fn a_512_sector_geometry_claim_does_not_pass_on_a_4kn_mbr() {
    let bytes = mbr_4kn_swap_image();
    let mut memory = Memory::with_sector_size(bytes, 4096, Faults::default());
    memory.tools_available = true;
    let planned = admitted_4kn_resize(&memory);
    let context = planned.context().expect("写上下文");
    let diskedit::app::decide::plan::TableStamp::Sampled(stamp) = context.stamp() else {
        panic!("真实 resize 必须有表摘要");
    };
    let wrong = Plan::write(
        planned.steps().to_vec(),
        IDENTITY.try_strong().expect("强身份"),
        WriteContext::new(
            stamp.clone(),
            context.occupancy().clone(),
            GeometryExpectation::Compare(
                512,
                vec![PartitionGeometry {
                    number: 1,
                    start_lba: u64::from(MBR_4KN_START),
                    sectors: u64::from(MBR_4KN_OLD_SECTORS),
                }],
            ),
        ),
    )
    .expect("错误口径本身仍是可构造计划");
    let plan = confirm(
        wrong,
        true,
        &Observation::known(IDENTITY, Source::new("test")),
    )
    .expect("确认只绑定摘要与身份");

    let outcome = diskedit::app::execute::run(&memory, Path::new("memory"), &plan);
    assert_eq!(
        outcome.state(),
        ExecutionState::NeedsRecovery,
        "{outcome:?}"
    );
    assert_eq!(outcome.failure(), Some(FailureKind::NeedsRecovery));
    assert!(
        outcome.reason().is_some_and(|reason| {
            reason.contains("does not match the authorized content range")
        }),
        "MBR LBA 自身不能证明扇区大小；错误口径必须由表后绝对字节区间拦下：{:?}",
        outcome.reason()
    );
    assert!(memory.loop_calls.lock().unwrap().is_empty());
    assert_eq!(memory.counts.tool_runs.load(Ordering::SeqCst), 0);
}

#[test]
fn a_512_geometry_cannot_read_a_4kn_gpt_before_the_table_write() {
    let total = 8192 * 4096;
    let content = diskedit_core::table::create::gpt_content(
        total,
        4096,
        diskedit_core::table::Guid([0x5A; 16]),
    )
    .expect("4Kn GPT 可生成");
    let mut bytes = vec![0u8; total as usize];
    for segment in &content.segments {
        let start = segment.region.start() as usize;
        let end = segment.region.end() as usize;
        bytes[start..end].copy_from_slice(&segment.bytes);
    }
    let memory = Memory::with_sector_size(bytes.clone(), 4096, Faults::default());
    let region = Region::sized(0, 512).expect("表区");
    let step = Step::new(
        StepKind::WriteTable {
            intent: diskedit::app::decide::TableWriteIntent::Edit,
            format: TableFormat::Gpt,
            segment_size: 4096,
            stamp: [0; 32],
            segments: vec![TableSegment {
                region,
                bytes: vec![0; 512],
            }],
        },
        vec![region],
    );
    let context = WriteContext::new(
        support::write_context::snapshot(&bytes, &[region]),
        idle_occupancy(),
        GeometryExpectation::Compare(512, geometry()),
    );
    let plan = Plan::write(vec![step], IDENTITY.try_strong().expect("强身份"), context)
        .expect("错误口径计划可构造");
    let plan = confirm(
        plan,
        true,
        &Observation::known(IDENTITY, Source::new("test")),
    )
    .expect("计划可确认");

    let outcome = diskedit::app::execute::run(&memory, Path::new("memory"), &plan);
    assert_eq!(outcome.state(), ExecutionState::Unwritten, "{outcome:?}");
    assert_eq!(outcome.failure(), Some(FailureKind::Refused));
    assert!(
        outcome
            .reason()
            .is_some_and(|reason| { reason.contains("not the planned 512-byte geometry") }),
        "4Kn GPT 不得按 512 口径被接受：{:?}",
        outcome.reason()
    );
    assert_eq!(memory.counts.writes.load(Ordering::SeqCst), 0);
}

#[test]
fn an_accepted_resume_scene_covers_capability_open_and_record_prepare_failures() {
    for failure in ["capability", "open", "prepare"] {
        let bytes = mbr_bytes();
        let mut fresh = Memory::new(bytes.clone(), Faults::default());
        fresh.tools_available = true;
        let plan = admitted_mkfs_plan(&fresh);
        let digest = plan.request_digest();

        let mut resumed = Memory::new(bytes.clone(), Faults::default());
        resumed.tools_available = true;
        install_pending_record(&resumed, digest);
        if failure == "prepare" {
            resumed.fail_record_read_at = Some(2);
        }
        let plan = admitted_mkfs_plan(&resumed);
        if failure == "capability" {
            resumed.kind = TargetKind::BlockDevice;
            resumed.block_capability_ready = false;
        } else if failure == "open" {
            resumed.open_failure = true;
        }
        let outcome = diskedit::app::execute::run(&resumed, Path::new("memory"), &plan);
        match failure {
            "capability" => assert_early_resume_outcome(
                &outcome,
                FailureKind::Unsupported,
                "cannot adjust a block device's partition view",
            ),
            "open" => assert_early_resume_outcome(
                &outcome,
                FailureKind::FailedBeforeWrite,
                "injected read-only target open failure",
            ),
            "prepare" => assert_early_resume_outcome(
                &outcome,
                FailureKind::FailedBeforeWrite,
                "injected record read failure at call 2",
            ),
            _ => unreachable!(),
        }
        assert_eq!(resumed.counts.tool_runs.load(Ordering::SeqCst), 0);
        assert_eq!(*resumed.target.lock().unwrap(), bytes);

        let mut first = Memory::new(bytes.clone(), Faults::default());
        first.tools_available = true;
        if failure == "prepare" {
            first.fail_record_read_at = Some(2);
        }
        let first_plan = admitted_mkfs_plan(&first);
        if failure == "capability" {
            first.kind = TargetKind::BlockDevice;
            first.block_capability_ready = false;
        } else if failure == "open" {
            first.open_failure = true;
        }
        let baseline = diskedit::app::execute::run(&first, Path::new("memory"), &first_plan);
        assert_eq!(
            baseline.state(),
            ExecutionState::Unwritten,
            "无记录首次故障必须保持 Unwritten：{failure}: {baseline:?}"
        );
        let expected = if failure == "capability" {
            (FailureKind::Unsupported, UNSUPPORTED)
        } else {
            (FailureKind::FailedBeforeWrite, ENVIRONMENT)
        };
        assert_eq!(baseline.failure(), Some(expected.0));
        assert_eq!(exit_of(&baseline), expected.1);
    }
}

fn assert_early_resume_outcome(outcome: &Outcome, failure: FailureKind, fragment: &str) {
    assert_eq!(
        outcome.state(),
        ExecutionState::NeedsRecovery,
        "已接受 pending 时早期失败不得报 Unwritten：{:?}",
        outcome.reason()
    );
    assert_eq!(outcome.failure(), Some(failure), "原始失败类别必须保留");
    assert_eq!(exit_of(outcome), PARTIAL, "{outcome:?}");
    assert!(
        outcome
            .reason()
            .is_some_and(|reason| reason.contains(fragment)),
        "原始失败原因必须保留：{:?}",
        outcome.reason()
    );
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
fn a_complete_table_after_image_resumes_without_the_old_stamp_but_still_verifies_the_record() {
    let bytes = initial_bytes();
    let plan = table_only_plan(&bytes);
    let memory = Memory::new(
        bytes,
        Faults {
            // 状态写 1 是意图+原像的新记录，2 是提交帧；让提交帧失败，留下完整后像。
            fail_state_write: Some(2),
            ..Faults::default()
        },
    );
    let first = table::run(&memory, Path::new("memory"), &plan);
    assert_partial(&first, "表已写完但提交帧未落盘");
    assert_eq!(
        &memory.target.lock().unwrap()[..SECTOR as usize],
        &[0x11; SECTOR as usize],
        "故障前必须已留下完整表后像"
    );

    let resumed = resumed_memory(&memory);
    let outcome = table::run(&resumed, Path::new("memory"), &plan);
    assert!(
        outcome.succeeded(),
        "已有原像时不得拿计划旧 stamp 拒绝完整后像：{outcome:?}"
    );
    assert!(
        !resumed.files.lock().unwrap().contains_key(&record_path()),
        "续跑提交后应清理记录"
    );

    // 同一后像若不属于记录授权的 before/after，仍须由 verify_resumed_table 拒绝。
    let foreign = resumed_memory(&memory);
    foreign.target.lock().unwrap()[7] ^= 0xFF;
    let rejected = table::run(&foreign, Path::new("memory"), &plan);
    assert_partial(&rejected, "后像被第三方改动");
    assert!(
        rejected
            .reason()
            .is_some_and(|reason| reason.contains("changed outside this transaction")),
        "{rejected:?}"
    );
}

#[test]
fn a_table_change_after_record_preparation_is_refused_before_reading_a_new_preimage() {
    let bytes = initial_bytes();
    let plan = table_only_plan(&bytes);
    let table_offset = 7usize;
    let memory = Memory::new(
        bytes.clone(),
        Faults {
            // 首次表窗读取发生在会话准备之后、读表原像与创建记录之前。
            corrupt_target_byte_before_read: Some((1, table_offset)),
            ..Faults::default()
        },
    );
    let outcome = table::run(&memory, Path::new("memory"), &plan);
    assert_eq!(
        outcome.state(),
        ExecutionState::Unwritten,
        "首次闸在本会话写意图帧之前失败：{outcome:?}"
    );
    assert!(
        outcome
            .reason()
            .is_some_and(|reason| reason.contains("changed after the plan was made")),
        "{outcome:?}"
    );
    assert!(
        !memory.files.lock().unwrap().contains_key(&record_path()),
        "复核失败不得创建记录或登记原像"
    );
    assert_ne!(
        memory.target.lock().unwrap()[..SECTOR as usize],
        bytes[..SECTOR as usize]
    );
}

#[test]
fn a_first_table_registration_reuses_the_verified_snapshot_bytes() {
    let bytes = initial_bytes();
    let plan = table_only_plan(&bytes);
    let memory = Memory::new(bytes, Faults::default());

    let outcome = table::run(&memory, Path::new("memory"), &plan);

    assert!(outcome.succeeded(), "{outcome:?}");
    assert_eq!(
        memory.counts.reads.load(Ordering::SeqCst),
        3,
        "首次表窗、写前复核与写后回读各一次；登记原像不得再次读取同一区间"
    );
}

#[test]
fn a_table_change_after_preimage_registration_is_refused_before_the_first_write() {
    // 原像帧落盘后、第一笔表字节之前目标表区被外部改写：写前复核必须重新比对
    // 计划摘要并拒绝，而不是用已经过期的原像继续覆盖外部改动。
    let bytes = initial_bytes();
    let plan = table_only_plan(&bytes);
    let memory = Memory::new(
        bytes,
        Faults {
            corrupt_target_byte_after_state_write: Some((1, 7)),
            ..Faults::default()
        },
    );
    let outcome = table::run(&memory, Path::new("memory"), &plan);
    assert_partial(&outcome, "原像登记后的外部表改动必须拒绝写盘");
    assert_eq!(outcome.failure(), Some(FailureKind::NeedsRecovery));
    assert!(
        outcome
            .reason()
            .is_some_and(|reason| reason.contains("changed after the plan was made")),
        "拒绝应来自写前表摘要复核：{:?}",
        outcome.reason()
    );
    assert_eq!(
        memory.counts.writes.load(Ordering::SeqCst),
        0,
        "复核失败前不得写目标字节"
    );
    let decoded = decode(&read_record(&memory)).expect("登记后的记录必须保留");
    assert!(
        decoded
            .frames
            .iter()
            .all(|frame| frame.kind != FrameKind::Committed),
        "写前复核失败不得写提交帧：{:?}",
        decoded.frames
    );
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
    let current = Observation::known(IDENTITY, Source::new("test"));
    let plan = confirm(
        table_plan_with_context(
            &bytes,
            idle_occupancy(),
            GeometryExpectation::NotApplicable(512),
        ),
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
    let current = Observation::known(IDENTITY, Source::new("test"));
    let plan = confirm(
        table_plan_with_context(
            &bytes,
            idle_occupancy(),
            GeometryExpectation::Compare(SECTOR, geometry()),
        ),
        true,
        &current,
    )
    .expect("计划可确认");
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
    let current = Observation::known(IDENTITY, Source::new("test"));
    let plan = confirm(
        table_plan_with_context(
            &bytes,
            idle_occupancy(),
            GeometryExpectation::Compare(SECTOR, geometry()),
        ),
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
fn a_write_constructor_refuses_a_plan_without_an_executable_step() {
    let step = Step::new(StepKind::Inspect, Vec::new());
    let error = Plan::write(
        vec![step],
        IDENTITY.try_strong().expect("强身份"),
        support::write_context::for_stamp([0; 32]),
    )
    .expect_err("只读步骤必须使用只读计划构造口");
    assert!(matches!(
        error,
        diskedit::app::decide::Refusal::PlanIncompatibleSteps { .. }
    ));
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
    let region = Region::sized(0, 1024 * 1024).expect("区间可构造");
    let step = Step::new(
        StepKind::LvmGrowChain {
            partition: 1,
            start_bytes: 0,
            old_bytes: 2 * 1024 * 1024,
            new_bytes: 1024 * 1024,
            lv_target: None,
        },
        vec![region],
    );
    let plan = Plan::write(
        vec![step],
        IDENTITY.try_strong().expect("强身份"),
        support::write_context::for_stamp([0; 32]),
    )
    .expect("计划可构造");
    let current = Observation::known(IDENTITY, Source::new("test"));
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
fn a_table_barrier_failure_prevents_the_commit_frame_and_cleanup() {
    let bytes = initial_bytes();
    let plan = table_only_plan(&bytes);
    let memory = Memory::new(
        bytes,
        Faults {
            fail_barrier: Some(1),
            ..Faults::default()
        },
    );
    let outcome = table::run(&memory, Path::new("memory"), &plan);
    assert_partial(&outcome, "表写目标同步失败");
    let events = memory.counts.events.lock().unwrap();
    assert!(!events.contains(&"commit-record"), "{events:?}");
    assert!(!events.contains(&"record-remove"), "{events:?}");
    let decoded = decode(&read_record(&memory)).expect("原像记录应保留");
    assert!(
        decoded
            .frames
            .iter()
            .all(|frame| frame.kind != FrameKind::Committed),
        "目标同步失败时不得写提交帧：{:?}",
        decoded.frames
    );
}

#[test]
fn a_short_file_superfloppy_region_is_rejected_before_any_mkfs_or_outside_write() {
    let bytes = initial_bytes();
    // 公开 Plan::write 允许 MakeFilesystem 不携带显式长度；授权区间是唯一边界。
    let region = Region::sized(0, SECTOR).expect("只授权第一个扇区");
    let step = Step::new(
        StepKind::MakeFilesystem {
            partition: 0,
            filesystem: diskedit_core::fs::MkfsKind::Ext4,
            label: None,
        },
        vec![region],
    );
    let plan = Plan::write(
        vec![step],
        IDENTITY.try_strong().expect("强身份"),
        support::write_context::for_stamp(stamp_of(&bytes)),
    )
    .expect("MakeFilesystem 没有显式长度，计划构造仍合法");
    let current = Observation::known(IDENTITY, Source::new("test"));
    let plan = confirm(plan, true, &current).expect("计划可确认");
    let mut memory = Memory::new(bytes.clone(), Faults::default());
    memory.tool_reply = Some(ToolRun {
        outcome: diskedit::platform::ToolOutcome::Succeeded,
        stdout: String::new(),
        stderr: String::new(),
    });

    let outcome = filesystem::run(&memory, Path::new("memory"), &plan);

    assert_eq!(
        outcome.state(),
        ExecutionState::Unwritten,
        "本次未写且没有续跑记录：{:?}",
        outcome.reason()
    );
    assert_eq!(diskedit::app::report::exit::exit_of(&outcome), REFUSED);
    assert!(
        outcome.reason().is_some_and(
            |reason| reason.contains("authorizes 512 bytes") && reason.contains("whole file")
        ),
        "{:?}",
        outcome.reason()
    );
    assert_eq!(memory.counts.tool_runs.load(Ordering::SeqCst), 0);
    assert!(memory.counts.writes.load(Ordering::SeqCst) == 0);
    assert_eq!(*memory.target.lock().unwrap(), bytes);
}

#[test]
fn mkfs_syncs_erasure_before_the_tool_and_the_device_before_completion() {
    let bytes = initial_bytes();
    let region = Region::sized(0, TOTAL).expect("mkfs 区间");
    let step = Step::new(
        StepKind::MakeFilesystem {
            partition: 0,
            filesystem: diskedit_core::fs::MkfsKind::Ext4,
            label: None,
        },
        vec![region],
    );
    let plan = Plan::write(
        vec![step],
        IDENTITY.try_strong().expect("强身份"),
        support::write_context::for_stamp(stamp_of(&bytes)),
    )
    .expect("mkfs 计划可构造");
    let current = Observation::known(IDENTITY, Source::new("test"));
    let plan = confirm(plan, true, &current).expect("计划可确认");
    let mut memory = Memory::new(bytes, Faults::default());
    memory.tools_available = true;
    memory.tool_reply = Some(ToolRun {
        outcome: diskedit::platform::ToolOutcome::Succeeded,
        stdout: "ext4\n".to_owned(),
        stderr: String::new(),
    });

    let outcome = filesystem::run(&memory, Path::new("memory"), &plan);

    assert!(outcome.succeeded(), "{:?}", outcome.reason());
    let events = memory.counts.events.lock().unwrap();
    let tool = events
        .iter()
        .position(|event| *event == "external-tool")
        .expect("mkfs 工具应启动");
    let barriers_before_tool = events[..tool]
        .iter()
        .filter(|event| **event == "target-barrier")
        .count();
    assert!(barriers_before_tool >= 1, "{events:?}");
    let last_barrier = events
        .iter()
        .rposition(|event| *event == "target-barrier")
        .expect("工具成功后应同步");
    let completion = events
        .iter()
        .position(|event| *event == "progress-record")
        .expect("应写完成帧");
    assert!(last_barrier < completion, "{events:?}");
}

#[test]
fn mkfs_reports_failure_when_the_read_back_content_type_does_not_match() {
    let bytes = initial_bytes();
    let region = Region::sized(0, TOTAL).expect("mkfs 区间");
    let step = Step::new(
        StepKind::MakeFilesystem {
            partition: 0,
            filesystem: diskedit_core::fs::MkfsKind::Ext4,
            label: None,
        },
        vec![region],
    );
    let plan = Plan::write(
        vec![step],
        IDENTITY.try_strong().expect("强身份"),
        support::write_context::for_stamp(stamp_of(&bytes)),
    )
    .expect("mkfs 计划可构造");
    let current = Observation::known(IDENTITY, Source::new("test"));
    let plan = confirm(plan, true, &current).expect("计划可确认");
    let mut memory = Memory::new(bytes, Faults::default());
    memory.tools_available = true;
    memory.tool_reply = Some(ToolRun {
        outcome: diskedit::platform::ToolOutcome::Succeeded,
        stdout: "xfs\n".to_owned(),
        stderr: String::new(),
    });

    let outcome = filesystem::run(&memory, Path::new("memory"), &plan);

    assert!(!outcome.succeeded());
    assert!(
        outcome.reason().is_some_and(|reason| {
            reason.contains("identifies as \"xfs\"") && reason.contains("expected \"ext4\"")
        }),
        "{:?}",
        outcome.reason()
    );
    assert_eq!(
        memory.counts.tool_runs.load(Ordering::SeqCst),
        2,
        "建卷工具之后必须再运行一次内容类型回读探针"
    );
}

#[test]
fn an_external_writer_is_synced_before_completion_and_commit_records() {
    let mut bytes = initial_bytes();
    bytes[1036..1052].fill(0);
    bytes[1052..1056].fill(0);
    let plan = swap_only_plan(&bytes);
    let mut memory = Memory::new(bytes, Faults::default());
    memory.tool_reply = Some(ToolRun {
        outcome: diskedit::platform::ToolOutcome::Succeeded,
        stdout: String::new(),
        stderr: String::new(),
    });
    let outcome = filesystem::run(&memory, Path::new("memory"), &plan);
    assert!(outcome.succeeded(), "{:?}", outcome.reason());
    assert_target_is_synced_before_progress_events(&memory);
    let events = memory.counts.events.lock().unwrap();
    assert!(events.contains(&"progress-record"), "{events:?}");
    assert!(events.contains(&"commit-record"), "{events:?}");
}

#[test]
fn an_external_writer_barrier_failure_leaves_no_completion_frame() {
    let mut bytes = initial_bytes();
    bytes[1036..1052].fill(0);
    bytes[1052..1056].fill(0);
    let plan = swap_only_plan(&bytes);
    let mut memory = Memory::new(
        bytes,
        Faults {
            fail_barrier: Some(1),
            ..Faults::default()
        },
    );
    memory.tool_reply = Some(ToolRun {
        outcome: diskedit::platform::ToolOutcome::Succeeded,
        stdout: String::new(),
        stderr: String::new(),
    });
    let outcome = filesystem::run(&memory, Path::new("memory"), &plan);
    assert_partial(&outcome, "外部写入后的目标同步失败");
    assert_target_is_synced_before_progress_events(&memory);
    let events = memory.counts.events.lock().unwrap();
    assert!(!events.contains(&"progress-record"), "{events:?}");
    assert!(!events.contains(&"commit-record"), "{events:?}");
    assert!(!events.contains(&"record-remove"), "{events:?}");
    let decoded = decode(&read_record(&memory)).expect("意图记录应可解码");
    assert!(
        decoded.frames.iter().all(|frame| !frame.completed),
        "目标同步失败时不得写完成帧：{:?}",
        decoded.frames
    );
}

#[test]
fn an_adopted_intent_frame_without_preimage_still_checks_the_old_stamp() {
    let bytes = initial_bytes();
    let plan = table_only_plan(&bytes);
    let memory = Memory::new(bytes.clone(), Faults::default());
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
            irreversible: false,
            intent: b"edit-table".to_vec(),
            regions: Vec::new(),
        }],
    )
    .expect("记录可编码");
    let path = record_path();
    memory.files.lock().unwrap().insert(path, record);
    memory.target.lock().unwrap()[7] ^= 0xFF;

    let outcome = table::run(&memory, Path::new("memory"), &plan);
    assert_partial(&outcome, "仅有非不可逆意图帧的续跑仍按接手记录归档");
    assert!(
        outcome
            .reason()
            .is_some_and(|reason| reason.contains("changed after the plan was made")),
        "{outcome:?}"
    );
    let decoded = decode(&read_record(&memory)).expect("原意图记录应保留");
    assert!(
        decoded
            .frames
            .iter()
            .all(|frame| frame.kind != FrameKind::Preimage),
        "旧 stamp 不符时不得登记新原像"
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
        "指向别的载体的记录不是本目标确认后的并发记录，不得算作本目标待恢复：{:?}",
        outcome.reason()
    );
    assert_eq!(exit_of(&outcome), REFUSED);
    assert!(
        outcome
            .reason()
            .is_some_and(|reason| reason.contains("targets a different device")),
        "{:?}",
        outcome.reason()
    );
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

fn assert_checkpoint_mismatch_stops_before_write(
    outcome: &Outcome,
    memory: &Memory,
    target_before: &[u8],
    record_before: &[u8],
    what: &str,
) {
    assert_adopted_record_is_not_unwritten(outcome, what);
    let reason = outcome.reason().expect("失败应说明原因");
    assert!(
        reason.contains("changed after the checkpoint") && reason.contains("inspect it manually"),
        "必须说明检查点后目标变化并要求人工检查：{reason}"
    );
    assert_eq!(
        memory.counts.writes.load(Ordering::SeqCst),
        0,
        "拒绝前不得写目标"
    );
    assert_eq!(
        memory.counts.state_writes.load(Ordering::SeqCst),
        0,
        "拒绝前不得追加或压实记录"
    );
    assert_eq!(
        memory.counts.tool_runs.load(Ordering::SeqCst),
        0,
        "拒绝前不得启动外部工具"
    );
    let events = memory.counts.events.lock().unwrap();
    for event in [
        "preimage-record",
        "commit-record",
        "record-remove",
        "external-tool",
    ] {
        assert!(
            !events.contains(&event),
            "{what}: 不得发生 {event}: {events:?}"
        );
    }
    drop(events);
    assert_eq!(
        memory.target.lock().unwrap().as_slice(),
        target_before,
        "检查点后的外部改动必须原样保留"
    );
    assert_eq!(
        memory
            .files
            .lock()
            .unwrap()
            .get(&record_path())
            .map(Vec::as_slice),
        Some(record_before),
        "拒绝后原记录必须逐字节保留"
    );
    let decoded = decode(record_before).expect("保留的记录必须可解码");
    assert!(
        decoded
            .frames
            .iter()
            .all(|frame| frame.kind != FrameKind::Preimage),
        "不得登记新的表原像：{:?}",
        decoded.frames
    );
}

fn one_checkpoint_move(offset_sectors: i64) -> (diskedit::app::decide::ConfirmedPlan, Memory, u64) {
    let bytes = resume_bytes();
    let plan = resume_plan_with_move(resume_stamp(&bytes), offset_sectors, 4, false);
    let memory = Memory::new(
        bytes,
        Faults {
            // 第二块首次写失败，只留下首块的进度与摘要。
            fail_write: Some(2),
            ..Faults::default()
        },
    );
    let interrupted = relocate::run(&memory, Path::new("memory"), &plan);
    assert_partial(&interrupted, "首块 checkpoint 后中断");
    let decoded = decode(&read_record(&memory)).expect("中断记录应可解码");
    let progress = decoded
        .frames
        .iter()
        .find(|frame| frame.kind == FrameKind::Progress)
        .expect("应有首块 checkpoint");
    assert_eq!(&progress.intent[..8], &1u64.to_le_bytes());

    let first_source_lba = if offset_sectors > 0 {
        RESUME_SOURCE_LBA + 2
    } else {
        RESUME_SOURCE_LBA
    };
    let first_destination_lba =
        u64::try_from(first_source_lba as i64 + offset_sectors).expect("首个目标 LBA");
    (plan, memory, first_destination_lba)
}

#[test]
fn a_non_overlapping_move_with_a_mismatched_prefix_is_refused_before_any_write() {
    let (plan, memory, first_destination_lba) = one_checkpoint_move(-4);
    let resumed = resumed_memory(&memory);
    let record_before = read_record(&resumed);
    let changed_at = first_destination_lba * SECTOR + 7;
    resumed.target.lock().unwrap()[changed_at as usize] ^= 0xFF;
    let target_before = resumed.target.lock().unwrap().clone();

    let outcome = relocate::run(&resumed, Path::new("memory"), &plan);

    assert_checkpoint_mismatch_stops_before_write(
        &outcome,
        &resumed,
        &target_before,
        &record_before,
        "非重叠搬移续跑前缀不符",
    );
}

#[test]
fn a_self_overlapping_move_with_a_mismatched_prefix_is_refused_before_any_write() {
    let (plan, memory, first_destination_lba) = one_checkpoint_move(2);
    let resumed = resumed_memory(&memory);
    let record_before = read_record(&resumed);
    let changed_at = first_destination_lba * SECTOR + 7;
    resumed.target.lock().unwrap()[changed_at as usize] ^= 0xFF;
    let target_before = resumed.target.lock().unwrap().clone();

    let outcome = relocate::run(&resumed, Path::new("memory"), &plan);

    assert_checkpoint_mismatch_stops_before_write(
        &outcome,
        &resumed,
        &target_before,
        &record_before,
        "自重叠搬移续跑前缀不符",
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
fn a_zero_cursor_record_with_a_mismatched_prefix_digest_is_not_a_fresh_start() {
    let bytes = initial_bytes();
    let plan = move_plan(stamp_of(&bytes));
    let memory = Memory::new(bytes, Faults::default());
    let mut progress = 0u64.to_le_bytes().to_vec();
    progress.extend_from_slice(&[0x5a; 16]);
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
    memory.files.lock().unwrap().insert(record_path(), record);
    let record_before = read_record(&memory);
    let target_before = memory.target.lock().unwrap().clone();

    let outcome = relocate::run(&memory, Path::new("memory"), &plan);

    assert_checkpoint_mismatch_stops_before_write(
        &outcome,
        &memory,
        &target_before,
        &record_before,
        "游标为零但摘要不符",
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
        ExecutionState::NeedsRecovery,
        "意图帧已落盘，首跑在写前闸失败也不能报未写：{:?}",
        first.reason()
    );
    assert_eq!(exit_of(&first), PARTIAL);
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
        support::write_context::for_stamp(stamp_of(bytes)),
    )
    .expect("在线写计划需要强身份");
    let current = Observation::known(IDENTITY, Source::new("test"));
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
    memory.set_mount(diskedit::platform::MountFacts::Mounted(MountedFacts::new(
        PathBuf::from("/mnt"),
        PathBuf::from("/dev/sdb1"),
        PathBuf::from("/dev/sdb"),
        1,
    )));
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
    memory.set_mount(diskedit::platform::MountFacts::Mounted(MountedFacts::new(
        PathBuf::from("/mnt"),
        PathBuf::from("/dev/sda1"),
        PathBuf::from("/dev/sda"),
        1,
    )));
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

fn mounted_online_memory(bytes: Vec<u8>, faults: Faults) -> Memory {
    let mut memory = Memory::new(bytes, faults);
    memory.tools_available = true;
    memory.set_mount(diskedit::platform::MountFacts::Mounted(MountedFacts::new(
        PathBuf::from("/mnt"),
        PathBuf::from("/dev/sda1"),
        PathBuf::from("/dev/sda"),
        1,
    )));
    // 与在线扩容计划声明的分区区间一致，使写前几何闸通过。
    memory.set_kernel_partition(0, TOTAL);
    memory
}

#[test]
fn an_online_intent_write_that_lands_but_reports_uncertain_needs_recovery() {
    let bytes = initial_bytes();
    let plan = online_plan(&bytes);
    let memory = mounted_online_memory(
        bytes.clone(),
        Faults {
            fail_state_write_after_side_effect: Some(1),
            ..Faults::default()
        },
    );

    let outcome = filesystem::run_online(&memory, &plan);

    assert_eq!(
        outcome.state(),
        ExecutionState::NeedsRecovery,
        "{outcome:?}"
    );
    assert_eq!(outcome.failure(), Some(FailureKind::NeedsRecovery));
    assert_eq!(exit_of(&outcome), PARTIAL);
    assert!(
        outcome
            .reason()
            .is_some_and(|reason| reason.contains("final state is uncertain")),
        "{:?}",
        outcome.reason()
    );
    let record = read_record(&memory);
    let decoded = decode(&record).expect("落盘的意图记录应可解码");
    assert_eq!(decoded.frames.len(), 1, "只应写下一条意图帧");
    assert_eq!(decoded.frames[0].kind, FrameKind::Intent);
    assert!(decoded.frames[0].irreversible && !decoded.frames[0].completed);
    assert_eq!(memory.counts.tool_runs.load(Ordering::SeqCst), 0);
    assert_eq!(*memory.target.lock().unwrap(), bytes);
}

#[test]
fn an_online_tool_that_does_not_start_with_a_failed_withdrawal_needs_recovery() {
    let bytes = initial_bytes();
    let plan = online_plan(&bytes);
    let memory = mounted_online_memory(
        bytes.clone(),
        Faults {
            fail_state_remove: Some(1),
            ..Faults::default()
        },
    );

    let outcome = filesystem::run_online(&memory, &plan);

    assert_eq!(
        outcome.state(),
        ExecutionState::NeedsRecovery,
        "{outcome:?}"
    );
    assert_eq!(outcome.failure(), Some(FailureKind::NeedsRecovery));
    assert_eq!(exit_of(&outcome), PARTIAL);
    let reason = outcome.reason().unwrap_or_default();
    assert!(
        reason.contains("did not start") && reason.contains("injected record remove failure"),
        "{reason}"
    );
    assert_eq!(*memory.target.lock().unwrap(), bytes, "目标字节不得改变");
    let record = read_record(&memory);
    let decoded = decode(&record).expect("未撤回的意图记录应可解码");
    assert_eq!(decoded.frames.len(), 1);
    assert_eq!(decoded.frames[0].kind, FrameKind::Intent);
}

#[test]
fn an_online_tool_that_does_not_start_after_an_uncertain_removal_needs_recovery() {
    let bytes = initial_bytes();
    let plan = online_plan(&bytes);
    let memory = mounted_online_memory(
        bytes.clone(),
        Faults {
            fail_state_remove_after_side_effect: Some(1),
            ..Faults::default()
        },
    );

    let outcome = filesystem::run_online(&memory, &plan);

    assert_eq!(
        outcome.state(),
        ExecutionState::NeedsRecovery,
        "{outcome:?}"
    );
    assert_eq!(outcome.failure(), Some(FailureKind::NeedsRecovery));
    assert_eq!(exit_of(&outcome), PARTIAL);
    let reason = outcome.reason().unwrap_or_default();
    assert!(
        reason.contains("did not start") && reason.contains("final state is uncertain"),
        "{reason}"
    );
    assert!(
        !memory.files.lock().unwrap().contains_key(&record_path()),
        "删除已经生效，但返回 Err 不能当成已确认撤回"
    );
    assert_eq!(*memory.target.lock().unwrap(), bytes, "目标字节不得改变");
}

#[test]
fn an_online_tool_that_does_not_start_after_a_completed_withdrawal_stays_unwritten() {
    let bytes = initial_bytes();
    let plan = online_plan(&bytes);
    let memory = mounted_online_memory(bytes.clone(), Faults::default());

    let outcome = filesystem::run_online(&memory, &plan);

    assert_eq!(outcome.state(), ExecutionState::Unwritten, "{outcome:?}");
    assert_eq!(outcome.failure(), Some(FailureKind::FailedBeforeWrite));
    assert_eq!(exit_of(&outcome), ENVIRONMENT);
    assert!(
        !memory.files.lock().unwrap().contains_key(&record_path()),
        "撤回成功后记录应被清理"
    );
    assert_eq!(*memory.target.lock().unwrap(), bytes, "目标字节不得改变");
}

/// 接手一条不带不可逆未完成意图、且摘要匹配当前计划的既有记录（模拟上一阶段交接）。
fn adopt_non_irreversible_record(memory: &Memory, plan: &diskedit::app::decide::ConfirmedPlan) {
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
            irreversible: false,
            intent: b"stage-handoff-intent".to_vec(),
            regions: Vec::new(),
        }],
    )
    .expect("既有记录可编码");
    memory.files.lock().unwrap().insert(record_path(), record);
}

fn assert_recovery_guidance(outcome: &Outcome, what: &str) {
    let code = exit_of(outcome);
    assert_eq!(code, PARTIAL, "{what}: {outcome:?}");
    assert!(diskedit::app::report::exit::is_partial(code));
    let guidance =
        diskedit::app::report::text::recovery(outcome.reason().expect("待恢复结果必须给出原因"));
    assert!(guidance.contains("diskedit undo"), "{what}: {guidance}");
    assert!(guidance.contains("diskedit release"), "{what}: {guidance}");
    assert!(
        guidance.contains("diskedit records show"),
        "{what}: {guidance}"
    );
}

#[test]
fn a_spawn_failure_of_online_tool_or_carrier_withdraws_fresh_record_and_keeps_target() {
    let bytes = initial_bytes();

    // 本机工具 spawn 失败：外部进程未建立，fresh 意图记录撤回，报环境失败 4。
    let plan = online_plan(&bytes);
    let memory = mounted_online_memory(
        bytes.clone(),
        Faults {
            fail_state_remove: None,
            ..Faults::default()
        },
    );
    *memory.tool_spawn_error.lock().unwrap() = Some(PlatformError::io(
        Path::new("resize2fs"),
        std::io::Error::from(std::io::ErrorKind::PermissionDenied),
    ));
    let outcome = diskedit::app::execute::run(&memory, Path::new("/dev/sda"), &plan);
    assert_eq!(outcome.state(), ExecutionState::Unwritten, "{outcome:?}");
    assert_eq!(outcome.failure(), Some(FailureKind::FailedBeforeWrite));
    assert_eq!(exit_of(&outcome), ENVIRONMENT, "{outcome:?}");
    assert!(
        !memory.files.lock().unwrap().contains_key(&record_path()),
        "启动前失败且撤回成功后盘上不得残留记录"
    );
    assert_eq!(*memory.target.lock().unwrap(), bytes);
    assert_eq!(memory.counts.tool_runs.load(Ordering::SeqCst), 0);

    // 载体启动前能力拒绝：fresh 记录撤回，报不支持 6。
    let mut unsupported_memory = mounted_online_memory(bytes.clone(), Faults::default());
    unsupported_memory.tools_available = false;
    unsupported_memory.carrier_mode = Some(CarrierMode::UnstartedNotSupported(
        "carrier block device fd was not opened with O_DIRECT",
    ));
    let outcome = diskedit::app::execute::run(&unsupported_memory, Path::new("/dev/sda"), &plan);
    assert_eq!(outcome.state(), ExecutionState::Unwritten, "{outcome:?}");
    assert_eq!(outcome.failure(), Some(FailureKind::Unsupported));
    assert_eq!(exit_of(&outcome), UNSUPPORTED, "{outcome:?}");
    assert!(
        !unsupported_memory
            .files
            .lock()
            .unwrap()
            .contains_key(&record_path())
    );
    assert_eq!(*unsupported_memory.target.lock().unwrap(), bytes);

    // 载体槽位占用发生在 spawn 前：撤回 fresh 记录，按环境失败 4。
    let mut busy_memory = mounted_online_memory(bytes.clone(), Faults::default());
    busy_memory.tools_available = false;
    busy_memory.carrier_mode = Some(CarrierMode::UnstartedOther(
        "another carrier request is already in progress for this target",
    ));
    let outcome = diskedit::app::execute::run(&busy_memory, Path::new("/dev/sda"), &plan);
    assert_eq!(outcome.state(), ExecutionState::Unwritten, "{outcome:?}");
    assert_eq!(outcome.failure(), Some(FailureKind::FailedBeforeWrite));
    assert_eq!(exit_of(&outcome), ENVIRONMENT, "{outcome:?}");
    assert!(
        !busy_memory
            .files
            .lock()
            .unwrap()
            .contains_key(&record_path())
    );
    assert_eq!(*busy_memory.target.lock().unwrap(), bytes);
}

#[test]
fn a_spawn_failure_with_an_adopted_record_keeps_that_record_and_reports_recovery() {
    let bytes = initial_bytes();
    let plan = online_plan(&bytes);

    let native = mounted_online_memory(bytes.clone(), Faults::default());
    adopt_non_irreversible_record(&native, &plan);
    *native.tool_spawn_error.lock().unwrap() =
        Some(PlatformError::not_applicable("tool vanished before exec"));
    let outcome = diskedit::app::execute::run(&native, Path::new("/dev/sda"), &plan);
    assert_recovery_guidance(&outcome, "接手记录后本机工具未启动");
    let kept = native
        .files
        .lock()
        .unwrap()
        .get(&record_path())
        .cloned()
        .expect("接手记录必须保留，不得删除");
    let decoded = decode(&kept).expect("保留的记录仍可解码");
    assert_eq!(decoded.frames[0].intent, b"stage-handoff-intent");
    assert_eq!(*native.target.lock().unwrap(), bytes);

    let carrier = {
        let mut m = mounted_online_memory(bytes.clone(), Faults::default());
        m.tools_available = false;
        m.carrier_mode = Some(CarrierMode::UnstartedNotSupported(
            "this host's target handle exposes no descriptor for the VM carrier",
        ));
        adopt_non_irreversible_record(&m, &plan);
        m
    };
    let outcome = diskedit::app::execute::run(&carrier, Path::new("/dev/sda"), &plan);
    assert_recovery_guidance(&outcome, "接手记录后载体启动前拒绝");
    assert!(
        carrier.files.lock().unwrap().contains_key(&record_path()),
        "载体未启动但已接手的记录必须保留"
    );
    assert_eq!(*carrier.target.lock().unwrap(), bytes);
}

#[test]
fn started_online_tools_and_carrier_failures_keep_record_and_report_partial() {
    let bytes = initial_bytes();
    let plan = online_plan(&bytes);

    // 工具启动后超时 Indeterminate：记录保留、待恢复 exit 5、输出恢复指引。
    let mut indeterminate = mounted_online_memory(bytes.clone(), Faults::default());
    indeterminate.tool_reply = Some(ToolRun {
        outcome: diskedit::platform::ToolOutcome::Indeterminate(IndeterminateReason::TimedOut),
        stdout: String::new(),
        stderr: "timed out".to_owned(),
    });
    let outcome = diskedit::app::execute::run(&indeterminate, Path::new("/dev/sda"), &plan);
    assert_recovery_guidance(&outcome, "在线工具启动后 Indeterminate");
    assert!(
        indeterminate
            .files
            .lock()
            .unwrap()
            .contains_key(&record_path())
    );
    assert_eq!(*indeterminate.target.lock().unwrap(), bytes);

    // 来宾握手/管道失败：Started(Err(Io)) -> 待恢复 exit 5，记录保留。
    let mut pipe_failure = mounted_online_memory(bytes.clone(), Faults::default());
    pipe_failure.tools_available = false;
    pipe_failure.carrier_mode = Some(CarrierMode::StartedFailure(
        "guest handshake channel closed unexpectedly",
    ));
    let outcome = diskedit::app::execute::run(&pipe_failure, Path::new("/dev/sda"), &plan);
    assert_recovery_guidance(&outcome, "来宾启动后握手管道失败");
    assert!(
        pipe_failure
            .files
            .lock()
            .unwrap()
            .contains_key(&record_path())
    );
    assert_eq!(*pipe_failure.target.lock().unwrap(), bytes);

    // 来宾启动后报告 NotSupported（例如 worker 摘要或版本不符）：必须按已启动待恢复 5，
    // 不得凭 NotSupported 变体退回不支持 6 或撤回记录。
    let mut digest_mismatch = mounted_online_memory(bytes.clone(), Faults::default());
    digest_mismatch.tools_available = false;
    digest_mismatch.carrier_mode = Some(CarrierMode::StartedUnsupported(
        "the running guest worker does not match the bundle's worker digest",
    ));
    let outcome = diskedit::app::execute::run(&digest_mismatch, Path::new("/dev/sda"), &plan);
    assert_recovery_guidance(&outcome, "来宾启动后 worker 摘要不符");
    assert!(
        digest_mismatch
            .files
            .lock()
            .unwrap()
            .contains_key(&record_path())
    );
    assert_eq!(*digest_mismatch.target.lock().unwrap(), bytes);
}

fn partition_one_mkfs_plan(bytes: &[u8]) -> diskedit::app::decide::ConfirmedPlan {
    let start = 8 * SECTOR;
    let len = 8 * SECTOR;
    let region = Region::sized(start, len).expect("分区一区间");
    let step = Step::new(
        StepKind::MakeFilesystem {
            partition: 1,
            filesystem: diskedit_core::fs::MkfsKind::Ext4,
            label: None,
        },
        vec![region],
    );
    let context = WriteContext::new(
        stamp_of(bytes),
        support::write_context::idle_occupancy(),
        GeometryExpectation::Compare(512, geometry()),
    );
    let plan = Plan::write(vec![step], IDENTITY.try_strong().expect("强身份"), context)
        .expect("分区 mkfs 计划可构造");
    confirm(
        plan,
        true,
        &Observation::known(IDENTITY, Source::new("test")),
    )
    .expect("计划可确认")
}

#[test]
fn loop_bind_outcomes_drive_record_retention_and_exit_codes_through_real_executor() {
    let bytes = mbr_bytes();
    let plan = partition_one_mkfs_plan(&bytes);

    // 1. losetup 未启动：fresh 会话未落记录、不推写发出，报环境失败 4，无残留记录。
    let mut unstarted = Memory::new(bytes.clone(), Faults::default());
    unstarted.tools_available = true;
    unstarted
        .loop_script
        .lock()
        .unwrap()
        .push_back(LoopBindScript::Unstarted);
    let outcome = diskedit::app::execute::run(&unstarted, Path::new("memory"), &plan);
    assert_eq!(outcome.state(), ExecutionState::Unwritten, "{outcome:?}");
    assert_eq!(outcome.failure(), Some(FailureKind::FailedBeforeWrite));
    assert_eq!(exit_of(&outcome), ENVIRONMENT, "{outcome:?}");
    assert!(!unstarted.files.lock().unwrap().contains_key(&record_path()));
    assert_eq!(*unstarted.target.lock().unwrap(), bytes);

    // 2. losetup 已启动但退出非零：不得报 Unwritten；非不可逆占位记录落盘保留，写发出记账，exit 5。
    let mut failed = Memory::new(bytes.clone(), Faults::default());
    failed.tools_available = true;
    failed
        .loop_script
        .lock()
        .unwrap()
        .push_back(LoopBindScript::Failed);
    let outcome = diskedit::app::execute::run(&failed, Path::new("memory"), &plan);
    assert_recovery_guidance(&outcome, "losetup 明确退出非零");
    assert!(
        outcome.reason().is_some_and(
            |why| why.contains("loop binding failed") && why.contains("leftover loop mapping")
        ),
        "{:?}",
        outcome.reason()
    );
    let record = failed
        .files
        .lock()
        .unwrap()
        .get(&record_path())
        .cloned()
        .expect("loop 绑定失败后必须保留恢复记录");
    let decoded = decode(&record).expect("保留记录可解码");
    assert!(
        decoded
            .frames
            .iter()
            .any(|f| f.kind == FrameKind::Intent && !f.irreversible && !f.completed),
        "loop 绑定失败时尚未执行内容工具，盘上应留非不可逆占位意图：{:?}",
        decoded.frames
    );
    assert!(
        !decoded
            .frames
            .iter()
            .any(|f| f.kind == FrameKind::Intent && f.irreversible),
        "loop 绑定失败时不得落无基线的不可逆意图：{:?}",
        decoded.frames
    );
    assert_eq!(*failed.target.lock().unwrap(), bytes);
    assert_eq!(
        failed.counts.writes.load(Ordering::SeqCst),
        0,
        "目标扇区不得被直接写"
    );

    // 3. losetup 结局不明（超时）：note_write_uncertain + 恢复记录保留 + exit 5 + 明确残留提示。
    let mut uncertain = Memory::new(bytes.clone(), Faults::default());
    uncertain.tools_available = true;
    uncertain
        .loop_script
        .lock()
        .unwrap()
        .push_back(LoopBindScript::Indeterminate);
    let outcome = diskedit::app::execute::run(&uncertain, Path::new("memory"), &plan);
    assert_recovery_guidance(&outcome, "losetup 结局不明");
    assert!(
        outcome.reason().is_some_and(|why| why.contains("uncertain")
            && why.contains("may remain attached")
            && why.contains("leftover loop mapping")),
        "{:?}",
        outcome.reason()
    );
    assert!(uncertain.files.lock().unwrap().contains_key(&record_path()));
    assert_eq!(*uncertain.target.lock().unwrap(), bytes);
}

#[test]
fn a_foreign_device_record_is_refused_with_exit_three_on_both_table_and_relocation() {
    let bytes = initial_bytes();
    let foreign_owner = Fingerprint::strong([0x99; 32]);
    assert_ne!(foreign_owner.bytes(), IDENTITY.bytes());

    let relocate_plan = move_plan(stamp_of(&bytes));
    let table_plan = table_only_plan(&bytes);

    for (kind, plan) in [("relocate", relocate_plan), ("table", table_plan)] {
        let total_len = TOTAL;
        let foreign_record = diskedit_core::record::encode(
            &diskedit_core::record::RecordBody {
                target: foreign_owner,
                length_generation: diskedit_core::record::length_generation(total_len),
                plan_digest: plan.request_digest(),
            },
            &[diskedit_core::record::Frame {
                seq: 0,
                kind: FrameKind::Intent,
                completed: false,
                irreversible: true,
                intent: b"foreign-device-intent".to_vec(),
                regions: Vec::new(),
            }],
        )
        .expect("他设备记录可编码");
        let memory = Memory::new(bytes.clone(), Faults::default());
        memory
            .files
            .lock()
            .unwrap()
            .insert(record_path(), foreign_record.clone());

        let outcome = diskedit::app::execute::run(&memory, Path::new("memory"), &plan);
        assert_eq!(
            outcome.state(),
            ExecutionState::Unwritten,
            "{kind}: 他设备记录必须按未写拒绝：{outcome:?}"
        );
        assert_eq!(
            outcome.failure(),
            Some(FailureKind::Refused),
            "{kind}: 他设备记录必须归 Refused 而非 NeedsRecovery：{outcome:?}"
        );
        assert_eq!(
            exit_of(&outcome),
            REFUSED,
            "{kind}: 他设备记录退出码必须为 3，实际 {:?} ({outcome:?})",
            exit_of(&outcome)
        );
        assert_eq!(
            diskedit::app::report::exit::failure_prefix(exit_of(&outcome)),
            "refused"
        );
        assert!(!diskedit::app::report::exit::is_partial(exit_of(&outcome)));
        assert_eq!(
            *memory.target.lock().unwrap(),
            bytes,
            "{kind}: 拒绝他设备记录不得改动目标字节"
        );
        assert_eq!(
            memory.files.lock().unwrap().get(&record_path()),
            Some(&foreign_record),
            "{kind}: 拒绝他设备记录不得改写或删除外来记录"
        );
    }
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
            stamp: stamp.digest(),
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
    let plan = Plan::write(
        steps,
        IDENTITY.try_strong().expect("强身份"),
        support::write_context::for_stamp(stamp),
    )
    .expect("在线写计划需要强身份");
    let current = Observation::known(IDENTITY, Source::new("test"));
    confirm(plan, true, &current).expect("确认应成立")
}

#[test]
fn a_table_handoff_record_write_failure_after_table_write_needs_recovery() {
    let bytes = initial_bytes();
    let plan = online_table_plan(&bytes, false);
    let memory = mounted_online_memory(
        bytes.clone(),
        Faults {
            fail_state_write: Some(2),
            ..Faults::default()
        },
    );

    let outcome = resize::run_online(&memory, &plan);

    assert_eq!(
        outcome.state(),
        ExecutionState::NeedsRecovery,
        "表已写入后阶段交接记录写失败必须按待恢复归档：{outcome:?}"
    );
    assert_eq!(exit_of(&outcome), PARTIAL);
    assert_ne!(*memory.target.lock().unwrap(), bytes, "表段应已写入目标");
    assert_eq!(memory.counts.tool_runs.load(Ordering::SeqCst), 0);
    assert!(
        memory.files.lock().unwrap().contains_key(&record_path()),
        "交接失败时表阶段记录仍必须留在盘上供恢复"
    );
}

#[test]
fn an_adopted_record_on_a_compound_online_grow_is_not_refused_when_the_mount_changed() {
    // 复合在线扩容（写表 → 内核视图 → 扩文件系统）的未收尾记录留在盘上时重跑，
    // 挂载点已指向别的分区：挂载/身份复核位于表阶段的记录会话与续跑判定之后，
    // 失败按续跑归档为待恢复（退出码 5），而不是未写请求拒绝（3）。
    let bytes = initial_bytes();
    let plan = online_table_plan(&bytes, false);
    let memory = Memory::new(bytes.clone(), Faults::default());
    memory.set_mount(diskedit::platform::MountFacts::Mounted(MountedFacts::new(
        PathBuf::from("/mnt"),
        PathBuf::from("/dev/sdb1"),
        PathBuf::from("/dev/sdb"),
        1,
    )));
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
    memory.set_mount(diskedit::platform::MountFacts::Mounted(MountedFacts::new(
        PathBuf::from("/mnt"),
        PathBuf::from("/dev/sdb1"),
        PathBuf::from("/dev/sdb"),
        1,
    )));
    adopt_online_record(&memory, &plan);

    let outcome = resize::run_online(&memory, &plan);
    assert_adopted_record_is_not_unwritten(&outcome, "复合在线收缩在文件系统步复核挂载时停下");
    assert_eq!(
        *memory.target.lock().unwrap(),
        bytes,
        "写前停下时不得改动目标字节"
    );
}

#[test]
fn check_interruption_and_inconclusive_exit_are_unavailable_refusals() {
    fixtures::prepare();
    let image = std::fs::read("target/fixtures/s1/ext.img").expect("ext 夹具可读");
    for outcome in [
        diskedit::platform::ToolOutcome::Indeterminate(
            diskedit::platform::IndeterminateReason::TimedOut,
        ),
        diskedit::platform::ToolOutcome::Failed(8),
    ] {
        let mut memory = Memory::new(image.clone(), Faults::default());
        memory.tools_available = true;
        memory.loop_ready = true;
        memory.tool_reply = Some(ToolRun {
            outcome: outcome.clone(),
            stdout: String::new(),
            stderr: String::new(),
        });
        let query = diskedit::app::decide::report_value::CheckQuery {
            program: Program::from_kind(ProgramKind::E2fsck),
            partition: 1,
            content: ContentKind::Filesystem(FsKind::Ext),
            target: diskedit::app::decide::report_value::CheckTarget::ImageRegion {
                path: PathBuf::from("memory"),
                identity: Some(IDENTITY),
                offset: 2048 * SECTOR,
                len: 1024 * SECTOR,
            },
        };
        let result = diskedit::app::execute::diagnose::run(&memory, &query);
        assert!(
            matches!(
                result,
                diskedit::app::execute::diagnose::DiagnoseResult::CheckUnavailable { .. }
            ),
            "工具结局 {outcome:?} 必须是未完成而非确定问题或环境退出：{result:?}"
        );
        assert_eq!(exit_of_diagnose(&result), REFUSED, "{outcome:?}");
        assert_eq!(exit_of_diagnose(&result), 3, "{outcome:?}");
        let json = diskedit::app::report::json::check(&result);
        let value: serde_json::Value = serde_json::from_str(&json).expect("检查 JSON 可解析");
        assert_eq!(value["status"], "check_unavailable");
        assert_eq!(value["completed"], false);
        assert!(value["conclusion"].is_null());
        assert_eq!(memory.counts.tool_runs.load(Ordering::SeqCst), 1);
        assert_eq!(
            *memory.target.lock().unwrap(),
            image,
            "只读检查不得修改目标字节"
        );
    }
}

#[test]
fn check_refuses_when_the_bound_loop_no_longer_matches_the_snapshot_region() {
    fixtures::prepare();
    let image = std::fs::read("target/fixtures/s1/ext.img").expect("ext 夹具可读");
    let mut memory = Memory::new(image, Faults::default());
    memory.tools_available = true;
    memory.loop_ready = true;
    memory.loop_verify_error = true;
    memory.tool_reply = Some(ToolRun {
        outcome: diskedit::platform::ToolOutcome::Succeeded,
        stdout: "No errors detected\n".to_owned(),
        stderr: String::new(),
    });
    let query = diskedit::app::decide::report_value::CheckQuery {
        program: Program::from_kind(ProgramKind::E2fsck),
        partition: 1,
        content: ContentKind::Filesystem(FsKind::Ext),
        target: diskedit::app::decide::report_value::CheckTarget::ImageRegion {
            path: PathBuf::from("memory"),
            identity: Some(IDENTITY),
            offset: 2048 * SECTOR,
            len: 1024 * SECTOR,
        },
    };
    let result = diskedit::app::execute::diagnose::run(&memory, &query);
    assert!(
        matches!(
            result,
            diskedit::app::execute::diagnose::DiagnoseResult::Refused { .. }
        ),
        "loop 绑定区间复核失败时不得继续检查并给出 clean 结论：{result:?}"
    );
    assert_eq!(memory.counts.tool_runs.load(Ordering::SeqCst), 0);
}

#[test]
fn check_refuses_a_partition_opened_on_a_different_disk_device() {
    let mut memory = Memory::new(initial_bytes(), Faults::default());
    memory.tools_available = true;
    memory.kind = TargetKind::BlockDevice;
    memory.block_rdev = Some(8 << 8);
    memory.opened_identity = Some(Fingerprint::strong([0x99; 32]));
    memory.tool_reply = Some(ToolRun {
        outcome: diskedit::platform::ToolOutcome::Succeeded,
        stdout: "No errors detected\n".to_owned(),
        stderr: String::new(),
    });
    let query = diskedit::app::decide::report_value::CheckQuery {
        program: Program::from_kind(ProgramKind::E2fsck),
        partition: 1,
        content: ContentKind::Filesystem(FsKind::Ext),
        target: diskedit::app::decide::report_value::CheckTarget::PartitionDevice {
            disk: PathBuf::from("memory"),
            disk_identity: Some(IDENTITY),
            number: 1,
            start: 8 * SECTOR,
            len: 8 * SECTOR,
        },
    };
    let result = diskedit::app::execute::diagnose::run(&memory, &query);
    assert!(
        matches!(
            result,
            diskedit::app::execute::diagnose::DiagnoseResult::Refused { .. }
        ),
        "同分区号但换了整盘设备时必须拒绝检查：{result:?}"
    );
    assert_eq!(memory.counts.tool_runs.load(Ordering::SeqCst), 0);
}

#[test]
fn check_refuses_a_partition_whose_kernel_topology_disagrees() {
    let mut memory = Memory::new(initial_bytes(), Faults::default());
    memory.tools_available = true;
    memory.kind = TargetKind::BlockDevice;
    memory.block_rdev = Some(8 << 8);
    memory.partition_verify_error = true;
    memory.tool_reply = Some(ToolRun {
        outcome: diskedit::platform::ToolOutcome::Succeeded,
        stdout: "No errors detected\n".to_owned(),
        stderr: String::new(),
    });
    let query = diskedit::app::decide::report_value::CheckQuery {
        program: Program::from_kind(ProgramKind::E2fsck),
        partition: 1,
        content: ContentKind::Filesystem(FsKind::Ext),
        target: diskedit::app::decide::report_value::CheckTarget::PartitionDevice {
            disk: PathBuf::from("memory"),
            disk_identity: Some(IDENTITY),
            number: 1,
            start: 8 * SECTOR,
            len: 8 * SECTOR,
        },
    };
    let result = diskedit::app::execute::diagnose::run(&memory, &query);
    assert!(
        matches!(
            result,
            diskedit::app::execute::diagnose::DiagnoseResult::Refused { .. }
        ),
        "内核分区父子/编号几何不一致时必须拒绝检查：{result:?}"
    );
    assert_eq!(memory.counts.tool_runs.load(Ordering::SeqCst), 0);
}

#[test]
fn mounted_resize_observation_refuses_when_the_mount_device_check_fails() {
    use diskedit::app::observe::{
        Command, PartitionSelector, Request, ResizeRequest, SizeSpec, TargetSpec, capture_resize,
    };

    let bytes = mbr_bytes();
    let mut memory = Memory::new(bytes, Faults::default());
    memory.kind = TargetKind::BlockDevice;
    memory.online_mount_error = true;
    memory.set_mount(diskedit::platform::MountFacts::Mounted(MountedFacts::new(
        PathBuf::from("/mnt"),
        PathBuf::from("/dev/sda1"),
        PathBuf::from("/dev/sda"),
        1,
    )));
    let request = Request::new(
        TargetSpec::new("/mnt", None),
        Command::Resize(ResizeRequest {
            partition: Some(PartitionSelector::Number(1)),
            size: Some(SizeSpec::Grow),
            end: None,
            grow_to_end: false,
            align: None,
            allow_move: false,
            chunk: None,
            grow_lv: false,
            lv: None,
            no_fs: true,
            fs_only: false,
            dry_run: true,
        }),
    );
    let error = capture_resize(&memory, &request).expect_err("挂载设备号核对失败时观察必须拒绝");
    let text = error.to_string();
    assert!(
        text.contains("injected online mount device mismatch"),
        "拒绝应来自挂载设备核对：{text}"
    );
}

#[test]
fn filesystem_probes_and_recovery_use_the_explicit_4k_mbr_sector_geometry() {
    use diskedit::app::observe::{
        Command, PartitionSelector, Request, TargetSpec, capture_filesystem, capture_recover,
    };

    let bytes = mbr_4kn_swap_image();
    let mut memory = Memory::with_sector_size(bytes, 4096, Faults::default());
    memory.sector = None;
    let filesystem = Request::new(
        TargetSpec::new("memory", Some(PartitionSelector::Number(1))),
        Command::Mkfs {
            partition: Some(PartitionSelector::Number(1)),
            filesystem: diskedit_core::fs::MkfsKind::Ext4,
            label: None,
        },
    )
    .with_sector_size(Some(4096));
    let snapshot = capture_filesystem(&memory, &filesystem).expect("4K MBR 文件系统现场可采集");
    assert_eq!(snapshot.target.sector_size(), 4096);
    let selected = snapshot.selected.as_ref().expect("应选中分区 1");
    assert_eq!(selected.base_bytes, u64::from(MBR_4KN_START) * 4096);
    assert_eq!(selected.bytes, u64::from(MBR_4KN_OLD_SECTORS) * 4096);

    let recovery = Request::new(TargetSpec::new("memory", None), Command::Undo)
        .with_sector_size(Some(4096))
        .with_confirmation(true);
    let snapshot = capture_recover(&memory, &recovery).expect("4K MBR 恢复现场可采集");
    let diskedit::app::observe::Probe::Known(facts) = &snapshot.partition_usage else {
        panic!("应能读出 4K MBR 分区占用：{:?}", snapshot.partition_usage);
    };
    let diskedit::app::observe::PartitionUsageFacts::ImageContent { offset, .. } = &facts[0] else {
        panic!("镜像分区应按字节偏移探测：{facts:?}");
    };
    assert_eq!(*offset, u64::from(MBR_4KN_START) * 4096);
}

#[test]
fn mkfs_on_a_4kn_mbr_image_uses_the_requested_sector_size() {
    let bytes = mbr_4kn_swap_image();
    let mut memory = Memory::with_sector_size(bytes, 4096, Faults::default());
    memory.sector = None;
    memory.tools_available = true;
    memory.loop_ready = true;
    memory.tool_reply = Some(ToolRun {
        outcome: diskedit::platform::ToolOutcome::Succeeded,
        stdout: "ext4\n".to_owned(),
        stderr: String::new(),
    });
    let code = dispatch(
        &memory,
        &[
            "diskedit",
            "mkfs",
            "memory:1",
            "ext4",
            "--sector-size",
            "4096",
            "--yes",
        ],
    );
    assert_eq!(code, SUCCESS, "显式 4096 扇区的 MBR mkfs 应成功");
    assert_eq!(
        *memory.loop_calls.lock().unwrap(),
        vec![(
            u64::from(MBR_4KN_START) * 4096,
            u64::from(MBR_4KN_OLD_SECTORS) * 4096
        )],
        "loop 必须使用显式 4096 扇区换算出的真实字节区间"
    );
}

#[test]
fn interrupted_cursor_relocation_guides_rerun_and_blocks_waiverless_release() {
    use diskedit::app::decide::admission::{replay, undo};
    use diskedit::app::decide::plan::records;
    use diskedit::app::observe::{
        Command, Request, TargetSpec, capture_record_site, capture_recover,
    };
    use diskedit::app::report::text;

    let initial = resume_bytes();
    let stamp = resume_stamp(&initial);
    let plan = resume_plan_with_move(stamp, -2, 6, false);
    let memory = Memory::new(
        initial.clone(),
        Faults {
            fail_write: Some(3),
            ..Faults::default()
        },
    );
    let interrupted = relocate::run(&memory, Path::new("memory"), &plan);
    assert_partial(&interrupted, "左移第三块写入失败");

    let decoded = decode(&read_record(&memory)).expect("中断记录可解码");
    assert!(
        !decoded
            .frames
            .iter()
            .any(|frame| frame.is_restorable_preimage()),
        "数据阶段中断尚未登记表原像: {:?}",
        decoded.frames
    );
    assert!(
        decoded
            .frames
            .iter()
            .any(|frame| frame.kind == FrameKind::Progress && frame.intent.len() == 24),
        "数据阶段中断已落 24 字节游标: {:?}",
        decoded.frames
    );
    // 第 2 块目标正好覆盖第 1 块源区：源前部已被搬移覆写，从头重读源不再无损。
    let src_start = (RESUME_SOURCE_LBA * SECTOR) as usize;
    let chunk_bytes = (2 * SECTOR) as usize;
    assert_ne!(
        &memory.target.lock().unwrap()[src_start..src_start + chunk_bytes],
        &initial[src_start..src_start + chunk_bytes],
        "前两块写完后源前部必须已被目标覆写"
    );

    let undo_req =
        Request::new(TargetSpec::new("memory", None), Command::Undo).with_confirmation(true);
    let replay_req =
        Request::new(TargetSpec::new("memory", None), Command::Replay).with_confirmation(true);
    let recover_snap = capture_recover(&memory, &undo_req).expect("采集恢复现场应成功");
    assert!(
        recover_snap
            .target
            .identity
            .is_some_and(|identity| identity.matches(IDENTITY))
    );

    let show_req = Request::new(TargetSpec::new("memory", None), Command::RecordsShow);
    let site = capture_record_site(&memory, &show_req).expect("采集 show 现场应成功");
    let Decision::Report { report, .. } = records::show(&site) else {
        panic!("游标可续记录 records show 必须给出报告");
    };
    let diskedit::app::decide::Report::Show(show_report) = report else {
        panic!("必须是 Show 报告");
    };
    let rendered = text::show(&show_report);
    assert!(
        rendered.contains("rerun the original command")
            && !rendered.contains("run undo before writing"),
        "records show 必须指引重跑原命令而不是先 undo: {rendered}"
    );

    let undo_decision = undo::decide(&recover_snap, &undo_req);
    let Decision::Refuse(diskedit::app::decide::Refusal::RecoveryRefused { why }) = undo_decision
    else {
        panic!("游标可续记录的 undo 必须拒绝: {undo_decision:?}");
    };
    assert!(why.contains("rerun the same command"), "{why}");
    assert!(!why.contains("to abandon"), "{why}");
    assert!(!why.contains("release"), "{why}");
    assert!(!why.contains("diskedit replay"), "{why}");

    let replay_decision = replay::decide(&recover_snap, &replay_req);
    let Decision::Refuse(diskedit::app::decide::Refusal::RecoveryRefused { why }) = replay_decision
    else {
        panic!("游标可续记录的 replay 必须拒绝: {replay_decision:?}");
    };
    assert!(why.contains("rerun the same command"), "{why}");
    assert!(!why.contains("to abandon"), "{why}");
    assert!(!why.contains("release"), "{why}");

    // 真实 CLI 分派路径：无 waiver 的 release 必须拒绝且不消费记录；带 waiver 放行。
    let probe = resumed_memory(&memory);
    let code = dispatch(&probe, &["diskedit", "release", "memory", "--yes"]);
    assert_eq!(
        code, REFUSED,
        "持有游标的记录无 --discard-replay 不得 release（修前为 SUCCESS 且游标被归档）"
    );
    assert_eq!(
        read_record(&probe),
        read_record(&memory),
        "拒绝不得改动原记录"
    );
    let code = dispatch(
        &probe,
        &["diskedit", "release", "memory", "--yes", "--discard-replay"],
    );
    assert_eq!(code, SUCCESS, "显式 --discard-replay 可放弃游标: {code}");

    // 正例：按原命令重跑，从游标核对已写前缀并续跑，结果与不中断执行逐字节一致。
    let clean_memory = Memory::new(initial.clone(), Faults::default());
    let clean_plan = resume_plan_with_move(resume_stamp(&initial), -2, 6, false);
    let clean = relocate::run(&clean_memory, Path::new("memory"), &clean_plan);
    assert!(clean.succeeded(), "未中断运行应成功: {:?}", clean.reason());

    let resumed = resumed_memory(&memory);
    let rerun_plan = resume_plan_with_move(resume_stamp(&initial), -2, 6, false);
    let rerun = relocate::run(&resumed, Path::new("memory"), &rerun_plan);
    assert!(rerun.succeeded(), "从游标续跑应成功: {:?}", rerun.reason());
    assert_eq!(
        *resumed.target.lock().unwrap(),
        *clean_memory.target.lock().unwrap(),
        "从游标续跑结果必须与未中断运行逐字节一致"
    );
    assert!(resumed.files.lock().unwrap().get(&record_path()).is_none());
}

fn table_rerun_gpt_image(total_bytes: u64, entries: &[(u64, u64)]) -> Vec<u8> {
    use diskedit_core::table::Guid;
    use diskedit_core::table::create::gpt_content;
    use diskedit_core::table::edit::{GptTable, new_entry};
    use diskedit_core::table::gpt::entries::PartitionEntry;
    use diskedit_core::table::gpt::header::GptHeader;

    let sector = SECTOR;
    let content = gpt_content(total_bytes, sector, Guid([9; 16])).expect("GPT 内容可生成");
    let mut bytes = vec![0u8; total_bytes as usize];
    for segment in &content.segments {
        let start = segment.region.start() as usize;
        let end = segment.region.end() as usize;
        bytes[start..end].copy_from_slice(&segment.bytes);
    }
    let pmbr =
        diskedit_core::table::create::protective_mbr_image(&[0u8; 512], total_bytes / sector);
    bytes[..512].copy_from_slice(&pmbr);
    let header =
        GptHeader::parse(&bytes[sector as usize..(sector as usize) * 2]).expect("主头可解析");
    let mut all = vec![PartitionEntry::EMPTY; header.number_of_partition_entries as usize];
    for (index, &(start, end)) in entries.iter().enumerate() {
        all[index] = new_entry(
            start,
            end,
            Guid([0x83; 16]),
            Guid([index as u8 + 1; 16]),
            "",
        );
    }
    let table = GptTable {
        header,
        entries: all.clone(),
        sector_size: sector,
        total_bytes,
    };
    for segment in table.segments(&all).expect("GPT 表段可生成") {
        let start = segment.region.start() as usize;
        let end = segment.region.end() as usize;
        bytes[start..end].copy_from_slice(&segment.bytes);
    }
    bytes
}

fn run_table_plan_on(memory: &Memory, plan: Plan) -> Outcome {
    let confirmed = confirm(
        plan,
        true,
        &Observation::known(IDENTITY, Source::new("test")),
    )
    .expect("判定层给出的计划应可确认");
    diskedit::app::execute::run(memory, Path::new("memory"), &confirmed)
}

#[test]
fn new_rerun_after_commit_frame_failure_commits_with_pre_write_stamp() {
    use diskedit::app::observe::{Command, Request, TargetSpec, capture_new};

    let request = Request::new(
        TargetSpec::new("memory", None),
        Command::New {
            table: TableFormat::Gpt,
            overwrite: false,
        },
    )
    .with_sector_size(Some(SECTOR))
    .with_confirmation(true);

    let first_mem = Memory::new(
        vec![0u8; 16 << 20],
        Faults {
            fail_state_write: Some(2),
            ..Faults::default()
        },
    );
    let snap1 = capture_new(&first_mem, &request).expect("首轮建表现场应可采集");
    let decision1 = diskedit::app::decide::command::new::decide(&snap1, &request);
    let Decision::Execute { plan: plan1, .. } = decision1 else {
        panic!("首轮空白盘建表应给出执行计划：{decision1:?}");
    };
    let outcome1 = run_table_plan_on(&first_mem, plan1);
    assert_eq!(
        outcome1.state(),
        ExecutionState::NeedsRecovery,
        "{outcome1:?}"
    );
    assert!(
        !first_mem
            .files
            .lock()
            .unwrap()
            .get(&record_path())
            .is_none()
    );
    let recorded = decode(&read_record(&first_mem)).expect("首轮中断记录可解码");
    assert!(
        recorded
            .frames
            .iter()
            .any(|frame| frame.is_restorable_preimage()),
        "首轮提交帧写失败时记录必须带表原像"
    );
    let post_image = first_mem.target.lock().unwrap().clone();

    let second_mem = resumed_memory(&first_mem);
    let snap2 = capture_new(&second_mem, &request).expect("第二轮建表现场应可重新采集");
    let decision2 = diskedit::app::decide::command::new::decide(&snap2, &request);
    let Decision::Execute { plan: plan2, .. } = decision2 else {
        panic!("第二轮同参数建表续跑应给出执行计划：{decision2:?}");
    };
    let outcome2 = run_table_plan_on(&second_mem, plan2);
    assert_eq!(outcome2.state(), ExecutionState::Committed, "{outcome2:?}");
    assert_eq!(exit_of(&outcome2), SUCCESS, "{outcome2:?}");
    assert!(
        !second_mem
            .files
            .lock()
            .unwrap()
            .contains_key(&record_path()),
        "续跑提交成功后恢复记录必须清理"
    );
    let final_bytes = second_mem.target.lock().unwrap().clone();
    assert_eq!(
        final_bytes, post_image,
        "续跑应完成同一份写后表段，不得改出不同后像"
    );
    assert_eq!(
        &final_bytes[SECTOR as usize..SECTOR as usize + 8],
        b"EFI PART",
        "提交后盘首必须有有效 GPT 头签名"
    );
    let handle =
        diskedit::platform::TargetIo::open_target_read_only(&second_mem, Path::new("memory"))
            .expect("只读句柄可打开");
    let geometry =
        diskedit::app::observe::GeometryContext::resolve_override(handle.as_ref(), Some(SECTOR))
            .expect("几何可解析");
    let observed =
        diskedit::app::observe::table::observe(handle.as_ref(), &geometry).expect("表可观察");
    assert!(
        matches!(
            observed.view,
            diskedit::app::observe::table::TableView::Gpt(_)
        ),
        "{:?}",
        observed.view
    );
}

#[test]
fn set_name_rerun_after_commit_frame_failure_commits_with_pre_write_stamp() {
    use diskedit::app::observe::{
        Command, PartitionSelector, Request, SetKey, SetRequest, TargetSpec, capture_edit,
    };

    let request = Request::new(
        TargetSpec::new("memory", Some(PartitionSelector::Number(1))),
        Command::Set(SetRequest {
            partition: PartitionSelector::Number(1),
            key: SetKey::Name,
            value: "rescued".to_owned(),
            state: String::new(),
            random: false,
            type_guid: None,
        }),
    )
    .with_sector_size(Some(SECTOR))
    .with_confirmation(true);

    let initial = table_rerun_gpt_image(16 << 20, &[(2048, 4095)]);
    let first_mem = Memory::new(
        initial,
        Faults {
            fail_state_write: Some(2),
            ..Faults::default()
        },
    );
    let snap1 = capture_edit(&first_mem, &request).expect("首轮改名现场应可采集");
    let decision1 = diskedit::app::decide::command::edit::set(&snap1, &request);
    let Decision::Execute { plan: plan1, .. } = decision1 else {
        panic!("首轮表属性 set name 应给出执行计划：{decision1:?}");
    };
    let outcome1 = run_table_plan_on(&first_mem, plan1);
    assert_eq!(
        outcome1.state(),
        ExecutionState::NeedsRecovery,
        "{outcome1:?}"
    );
    let recorded = decode(&read_record(&first_mem)).expect("首轮中断记录可解码");
    assert!(
        recorded
            .frames
            .iter()
            .any(|frame| frame.is_restorable_preimage()),
        "set name 提交帧写失败时记录必须带表原像"
    );

    let second_mem = resumed_memory(&first_mem);
    let snap2 = capture_edit(&second_mem, &request).expect("第二轮改名现场应可重新采集");
    let decision2 = diskedit::app::decide::command::edit::set(&snap2, &request);
    let Decision::Execute { plan: plan2, .. } = decision2 else {
        panic!("第二轮同参数 set name 续跑应给出执行计划：{decision2:?}");
    };
    let outcome2 = run_table_plan_on(&second_mem, plan2);
    assert_eq!(outcome2.state(), ExecutionState::Committed, "{outcome2:?}");
    assert_eq!(exit_of(&outcome2), SUCCESS, "{outcome2:?}");
    assert!(
        !second_mem
            .files
            .lock()
            .unwrap()
            .contains_key(&record_path()),
        "set name 续跑提交后记录必须删除"
    );

    let handle =
        diskedit::platform::TargetIo::open_target_read_only(&second_mem, Path::new("memory"))
            .expect("只读句柄可打开");
    let geometry =
        diskedit::app::observe::GeometryContext::resolve_override(handle.as_ref(), Some(SECTOR))
            .expect("几何可解析");
    let observed =
        diskedit::app::observe::table::observe(handle.as_ref(), &geometry).expect("改名后表可观察");
    let diskedit::app::observe::table::TableView::Gpt(view) = observed.view else {
        panic!("改名后仍是有效 GPT");
    };
    assert_eq!(view.partitions.len(), 1);
    assert_eq!(view.partitions[0].name, "rescued");
}

#[test]
fn resumed_table_write_refuses_external_change_outside_record_preimages() {
    use diskedit::app::decide::plan::TableStamp;
    use diskedit::app::observe::{Command, Request, TargetSpec, capture_new};

    let request = Request::new(
        TargetSpec::new("memory", None),
        Command::New {
            table: TableFormat::Gpt,
            overwrite: false,
        },
    )
    .with_sector_size(Some(SECTOR))
    .with_confirmation(true);

    // 用一个带非预写段残留签名的 MBR 区域让 new 的 stamp 窗口比写段更宽：
    // 主数组之外的非原像 stamp 字节取分区项数组之外的备份头尾部之外的 LBA0 引导码；
    // 直接选记录原像覆盖不到的任一 stamp 字节。
    let initial = vec![0u8; 16 << 20];
    let first_mem = Memory::new(
        initial,
        Faults {
            fail_state_write: Some(2),
            ..Faults::default()
        },
    );
    let snap1 = capture_new(&first_mem, &request).expect("首轮采集");
    let Decision::Execute { plan: plan1, .. } =
        diskedit::app::decide::command::new::decide(&snap1, &request)
    else {
        panic!("首轮应可执行");
    };
    let _ = run_table_plan_on(&first_mem, plan1);

    let second_mem = resumed_memory(&first_mem);
    let snap2 = capture_new(&second_mem, &request).expect("第二轮采集");
    let decision2 = diskedit::app::decide::command::new::decide(&snap2, &request);
    let Decision::Execute { plan: plan2, .. } = decision2 else {
        panic!("第二轮同参数续跑应给出执行计划：{decision2:?}");
    };
    let preimages: Vec<(u64, u64)> = decode(&read_record(&first_mem))
        .expect("记录可解码")
        .frames
        .iter()
        .filter(|frame| frame.is_restorable_preimage())
        .flat_map(|frame| &frame.regions)
        .map(|region| (region.offset, region.offset + region.len))
        .collect();
    let TableStamp::Sampled(stamp) = plan2.context().expect("写计划必须带上下文").stamp()
    else {
        panic!("普通续跑计划必须带已采样表摘要");
    };
    let mut offset = None;
    'outer: for window in stamp.regions() {
        for candidate in window.start()..window.end() {
            if preimages
                .iter()
                .all(|&(a, b)| candidate < a || candidate >= b)
            {
                offset = Some(candidate);
                break 'outer;
            }
        }
    }
    let offset = offset.expect("stamp 窗口必须存在未被原像覆盖的字节");
    second_mem.target.lock().unwrap()[offset as usize] ^= 0x40;

    let outcome = run_table_plan_on(&second_mem, plan2);
    assert_eq!(
        outcome.state(),
        ExecutionState::NeedsRecovery,
        "非原像覆盖的 stamp 字节在判后被改必须按写后待恢复拒绝：{outcome:?}"
    );
    assert_eq!(exit_of(&outcome), PARTIAL, "{outcome:?}");
    assert!(
        second_mem
            .files
            .lock()
            .unwrap()
            .contains_key(&record_path()),
        "身份/摘要拒绝后原记录必须保留"
    );
}
