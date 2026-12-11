//! 在线扩容：挂载点形态的执行路径、工具结局三态与回读先后。
//!
//! 这些用例用内存宿主驱动真实执行器，不挂载任何设备；真实挂载与来宾里的扩容由
//! `tests/carrier.rs` 在具备 QEMU 与 bundle 时执行。

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use diskedit::app::decide::plan::step::TableSegment;
use diskedit::app::decide::{Plan, Refusal, Report, Step, StepKind, confirm};
use diskedit::app::execute::{ExecutionState, filesystem, resize};
use diskedit::app::observe::records::RecordState;
use diskedit::app::observe::resize::{LvmFacts, OnlineFacts, ResizeSnapshot};
use diskedit::app::observe::table::{MbrView, PartitionView, TableView};
use diskedit::app::observe::{
    Command, MinimumSizeError, PartitionSelector, PartitionUsageFacts, PriorState, Probe, Request,
    ResizeRequest, SizeSpec, TableFacts, TableFormat, TargetFacts, TargetSpec,
};
use diskedit::app::report::exit;
use diskedit::platform::{
    Carrier, IndeterminateReason, LoopBinding, MountFacts, Occupancy, OnlineReport, OnlineRequest,
    PartitionMount, Platform, PlatformError, PlatformResult, RecordEntry, StateLock, TargetHandle,
    TargetKind, ToolOutcome, ToolRun,
};
use diskedit_core::evidence::{Generation, Observation, Source};
use diskedit_core::fingerprint::Fingerprint;
use diskedit_core::fs::{ContentKind, FsKind, Program, ProgramKind};
use diskedit_core::record::decode;
use diskedit_core::region::Region;
use diskedit_core::table::stamp::{stamp_regions, table_stamp};

const IDENTITY: Fingerprint = Fingerprint::strong([0x11; 32]);

struct Lock;
impl StateLock for Lock {}

/// 一次外部工具调用：启动并以给定退出码结束。
#[derive(Clone)]
enum Call {
    Exits(Option<i32>, String),
}

/// 把测试里的旧式"退出码或缺失"整理成平台三态结局。
fn tool_outcome(code: Option<i32>) -> ToolOutcome {
    match code {
        Some(0) => ToolOutcome::Succeeded,
        Some(code) => ToolOutcome::Failed(code),
        None => ToolOutcome::Indeterminate(IndeterminateReason::Signaled),
    }
}

struct Fake {
    calls: Mutex<Vec<Program>>,
    replies: Mutex<std::collections::VecDeque<Call>>,
    carrier: Mutex<Option<OnlineReport>>,
    carrier_calls: Mutex<usize>,
    native: bool,
    kind: TargetKind,
    files: Mutex<BTreeMap<PathBuf, Vec<u8>>>,
    /// 每次外部工具启动时，记录位置上已有的字节。
    records_at_tool: Mutex<Vec<Vec<u8>>>,
    /// 记录被清理前的最后一份字节。
    finished_record: Mutex<Option<Vec<u8>>>,
}

impl Fake {
    fn new(replies: Vec<Call>) -> Self {
        Self {
            calls: Mutex::new(Vec::new()),
            replies: Mutex::new(replies.into()),
            carrier: Mutex::new(None),
            carrier_calls: Mutex::new(0),
            native: true,
            kind: TargetKind::Other,
            files: Mutex::new(BTreeMap::new()),
            records_at_tool: Mutex::new(Vec::new()),
            finished_record: Mutex::new(None),
        }
    }

    fn with_carrier(report: OnlineReport) -> Self {
        let mut fake = Self::new(Vec::new());
        *fake.carrier.lock().unwrap() = Some(report);
        fake.native = false;
        fake
    }

    fn calls(&self) -> Vec<Program> {
        self.calls.lock().unwrap().clone()
    }

    fn carrier_calls(&self) -> usize {
        *self.carrier_calls.lock().unwrap()
    }

    fn records_at_tool(&self) -> Vec<Vec<u8>> {
        self.records_at_tool.lock().unwrap().clone()
    }

    fn finished_record(&self) -> Option<Vec<u8>> {
        self.finished_record.lock().unwrap().clone()
    }

    fn remaining_record(&self) -> Option<Vec<u8>> {
        self.files.lock().unwrap().get(&record_path()).cloned()
    }
}

/// 在线计划绑定的记录位置。
fn record_path() -> PathBuf {
    PathBuf::from("/state")
        .join("images")
        .join(diskedit::app::observe::records::hex16(IDENTITY))
        .join(diskedit::app::observe::records::RECORD_FILE)
}

impl diskedit::platform::RecordStore for Fake {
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
        Ok(match self.files.lock().unwrap().get(path).cloned() {
            Some(bytes) => RecordEntry::Contents(bytes),
            None => RecordEntry::Absent,
        })
    }

    fn write_record(&self, path: &Path, bytes: &[u8]) -> PlatformResult<()> {
        self.files
            .lock()
            .unwrap()
            .insert(path.to_path_buf(), bytes.to_vec());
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
        let bytes = self.files.lock().unwrap().remove(path);
        if let Some(bytes) = bytes {
            *self.finished_record.lock().unwrap() = Some(bytes);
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

impl diskedit::platform::ToolRunner for Fake {
    fn run(
        &self,
        program: Program,
        _args: &[String],
        _deadline: std::time::Duration,
    ) -> PlatformResult<ToolRun> {
        self.calls.lock().unwrap().push(program);
        // 工具启动的那一刻记录里必须已有内容；把它原样留作断言依据。
        if let Some(bytes) = self.files.lock().unwrap().get(&record_path()).cloned() {
            self.records_at_tool.lock().unwrap().push(bytes);
        }
        let reply = self
            .replies
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or(Call::Exits(Some(0), String::new()));
        match reply {
            Call::Exits(code, stdout) => Ok(ToolRun {
                outcome: tool_outcome(code),
                stdout,
                stderr: String::new(),
            }),
        }
    }

    fn check_arguments(&self, _program: diskedit_core::fs::Program) -> &'static [&'static str] {
        &[]
    }

    fn tool_available(&self, _program: Program) -> bool {
        self.native
    }

    fn tool_name(&self, _program: Program) -> &'static str {
        "tool"
    }

    fn entropy(&self, len: usize) -> PlatformResult<Vec<u8>> {
        Ok(vec![0u8; len])
    }
}

impl diskedit::platform::TargetIo for Fake {
    fn open_target(&self, _path: &Path) -> PlatformResult<Box<dyn TargetHandle>> {
        Err(PlatformError::not_supported("no target in this test"))
    }

    fn open_target_read_only(&self, _path: &Path) -> PlatformResult<Box<dyn TargetHandle>> {
        // 只读句柄提供磁盘的扇区事实；在线扩容经载体交接时宿主据此填写请求。
        Ok(Box::new(MemHandle {
            bytes: Arc::new(Mutex::new(Vec::new())),
            writes: Arc::new(Mutex::new(Vec::new())),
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

    fn is_partition_node(&self, _path: &Path) -> bool {
        false
    }

    fn identity(&self, _path: &Path) -> PlatformResult<Fingerprint> {
        Ok(IDENTITY)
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

impl diskedit::platform::OccupancyProbe for Fake {
    fn occupancy(&self, _path: &Path) -> PlatformResult<Occupancy> {
        Ok(Occupancy::Idle)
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

impl diskedit::platform::MountControl for Fake {
    fn filesystem_ready(&self, _path: &std::path::Path) -> bool {
        false
    }

    fn mount_facts(&self, _path: &Path) -> PlatformResult<MountFacts> {
        Ok(MountFacts::Mounted {
            mount_point: PathBuf::from("/mnt"),
            device: PathBuf::from("/dev/sda1"),
            disk: PathBuf::from("/dev/sda"),
            partition: 1,
        })
    }

    fn partition_mount(
        &self,
        _disk: &std::path::Path,
        _partition: u32,
    ) -> diskedit::platform::PlatformResult<diskedit::platform::PartitionMount> {
        Err(diskedit::platform::PlatformError::not_supported(
            "this host does not resolve partition mounts",
        ))
    }

    fn swap_active(
        &self,
        _disk: &std::path::Path,
        _partition: u32,
    ) -> diskedit::platform::PlatformResult<bool> {
        Err(diskedit::platform::PlatformError::not_supported(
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
    ) -> diskedit::platform::PlatformResult<()> {
        Err(diskedit::platform::PlatformError::not_supported(
            "this host cannot resize a partition in the kernel view",
        ))
    }

    fn bind_loop(&self, _path: &Path, _offset: u64, _len: u64) -> PlatformResult<LoopBinding> {
        Err(PlatformError::not_supported("no loop device in this test"))
    }

    fn partition_device(&self, _disk: &Path, _number: u32) -> PlatformResult<PathBuf> {
        Err(PlatformError::not_supported("no partitions in this test"))
    }
}

impl diskedit::platform::CarrierHost for Fake {
    fn carrier(&self) -> PlatformResult<Option<Box<dyn Carrier>>> {
        let Some(report) = self.carrier.lock().unwrap().clone() else {
            return Ok(None);
        };
        *self.carrier_calls.lock().unwrap() += 1;
        Ok(Some(Box::new(ReportCarrier { report })))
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
        Ok(PathBuf::from("/tmp"))
    }

    fn restrict_directory(&self, _path: &Path) -> PlatformResult<()> {
        // 内存替身不落盘，没有目录位可收敛。
        Ok(())
    }
}

impl diskedit::platform::PlatformRole for Fake {}

impl Platform for Fake {}

struct ReportCarrier {
    report: OnlineReport,
}

impl Carrier for ReportCarrier {
    fn online_grow(&self, _request: &OnlineRequest) -> PlatformResult<OnlineReport> {
        Ok(self.report.clone())
    }
}

fn plan() -> diskedit::app::decide::ConfirmedPlan {
    plan_for(FsKind::Ext)
}

fn plan_for(filesystem: FsKind) -> diskedit::app::decide::ConfirmedPlan {
    let step = Step::new(
        StepKind::GrowFilesystemOnline {
            mount_point: PathBuf::from("/mnt"),
            device: PathBuf::from("/dev/sda1"),
            disk: PathBuf::from("/dev/sda"),
            partition: 1,
            filesystem,
            bytes: 64 << 20,
        },
        vec![Region::sized(0, 64 << 20).expect("在线区间可构造")],
    );
    let plan = Plan::write(
        vec![step],
        IDENTITY.try_strong().expect("强身份"),
        image_stamp(&[]),
    )
    .expect("在线计划可构造");
    let current = Observation::known(IDENTITY, Source::new("test"), Generation::FIRST);
    confirm(plan, true, &current).expect("计划可确认")
}

fn geometry(blocks: u64, size: u64) -> String {
    format!("Block count: {blocks}\nBlock size: {size}\n")
}

#[test]
fn an_online_filesystem_step_without_declared_regions_is_refused() {
    let step = Step::new(
        StepKind::GrowFilesystemOnline {
            mount_point: PathBuf::from("/mnt"),
            device: PathBuf::from("/dev/sda1"),
            disk: PathBuf::from("/dev/sda"),
            partition: 1,
            filesystem: FsKind::Ext,
            bytes: 64 << 20,
        },
        Vec::new(),
    );
    assert!(matches!(
        Plan::external(vec![step.clone()], IDENTITY.try_strong().expect("强身份")),
        Err(Refusal::PlanWriteStepWithoutRegion)
    ));
    assert!(matches!(
        Plan::write(vec![step], IDENTITY.try_strong().expect("强身份"), [0; 32]),
        Err(Refusal::PlanWriteStepWithoutRegion)
    ));
}

#[test]
fn online_grow_succeeds_only_after_the_read_back_reaches_the_partition() {
    let fake = Fake::new(vec![
        Call::Exits(Some(0), String::new()),
        Call::Exits(Some(0), geometry(65536, 1024)),
    ]);
    let outcome = filesystem::run_online(&fake, &plan());
    assert_eq!(outcome.state(), ExecutionState::Committed);
    assert_eq!(exit::exit_of(&outcome), exit::SUCCESS);
    assert_eq!(
        fake.calls(),
        vec![
            Program::from_kind(ProgramKind::Resize2fs),
            Program::from_kind(ProgramKind::Dumpe2fs)
        ]
    );
}

#[test]
fn an_online_tool_starts_only_after_the_irreversible_intent_is_recorded() {
    let fake = Fake::new(vec![
        Call::Exits(Some(0), String::new()),
        Call::Exits(Some(0), geometry(65536, 1024)),
    ]);
    let outcome = filesystem::run_online(&fake, &plan());
    assert_eq!(outcome.state(), ExecutionState::Committed);

    let seen = fake.records_at_tool();
    assert_eq!(seen.len(), 2, "两次外部工具启动前都必须已有记录");
    for record in &seen {
        let decoded = decode(record).expect("工具启动前的记录应可解码");
        assert!(
            decoded.body.target.matches(IDENTITY),
            "记录必须绑定目标身份"
        );
        assert_eq!(decoded.frames.len(), 1, "回读确认之前不得出现完成帧");
        let intent = &decoded.frames[0];
        assert!(
            intent.irreversible && !intent.completed,
            "首帧必须是不完整的不可逆意图"
        );
        let text = String::from_utf8_lossy(&intent.intent);
        assert!(text.contains("online-filesystem-resize"), "{text}");
        assert!(
            text.contains("bytes=67108864"),
            "意图必须写明目标字节数：{text}"
        );
        assert!(
            text.lines()
                .any(|line| line.starts_with("tool=") && line.len() > "tool=".len()),
            "意图必须写明将要运行的工具：{text}"
        );
    }

    let finished = fake.finished_record().expect("完成并提交后应清理记录");
    let decoded = decode(&finished).expect("清理前的记录应可解码");
    assert_eq!(
        decoded
            .frames
            .iter()
            .filter(|frame| frame.irreversible && frame.completed)
            .count(),
        1,
        "外部动作成功后只追加一条完成帧：{:?}",
        decoded.frames
    );
}

#[test]
fn a_tool_without_an_exit_status_is_indeterminate_and_needs_recovery() {
    let fake = Fake::new(vec![Call::Exits(None, String::new())]);
    let outcome = filesystem::run_online(&fake, &plan());
    assert_eq!(outcome.state(), ExecutionState::NeedsRecovery);
    assert_eq!(exit::exit_of(&outcome), exit::PARTIAL);
    assert_eq!(
        fake.calls(),
        vec![Program::from_kind(ProgramKind::Resize2fs)]
    );
    let record = fake
        .remaining_record()
        .expect("工具已启动但没有结局时，不可逆意图记录必须留在原处");
    let decoded = decode(&record).expect("留下的记录应可解码");
    assert!(
        decoded.frames.last().is_some_and(|frame| !frame.completed),
        "外部动作结局不明时不得落完成帧：{:?}",
        decoded.frames
    );
}

#[test]
fn a_failed_read_back_is_partial_even_when_the_tool_exited_zero() {
    let fake = Fake::new(vec![
        Call::Exits(Some(0), String::new()),
        Call::Exits(Some(1), String::new()),
    ]);
    let outcome = filesystem::run_online(&fake, &plan());
    assert_eq!(outcome.state(), ExecutionState::NeedsRecovery);
    assert_eq!(exit::exit_of(&outcome), exit::PARTIAL);
    assert_eq!(
        fake.calls(),
        vec![
            Program::from_kind(ProgramKind::Resize2fs),
            Program::from_kind(ProgramKind::Dumpe2fs)
        ]
    );
}

#[test]
fn a_short_filesystem_after_the_tool_is_partial() {
    let fake = Fake::new(vec![
        Call::Exits(Some(0), String::new()),
        Call::Exits(Some(0), geometry(16384, 1024)),
    ]);
    let outcome = filesystem::run_online(&fake, &plan());
    assert_eq!(outcome.state(), ExecutionState::NeedsRecovery);
    assert_eq!(exit::exit_of(&outcome), exit::PARTIAL);
}

#[test]
fn a_sector_size_on_a_block_device_is_refused_before_it_is_opened() {
    let mut fake = Fake::new(Vec::new());
    fake.kind = TargetKind::BlockDevice;
    let code = diskedit::app::cli::dispatch_with(
        &fake,
        ["diskedit", "layout", "/dev/sda", "--sector-size", "4096"].map(std::ffi::OsString::from),
    );
    assert_eq!(code, exit::REFUSED);
    assert!(fake.calls().is_empty(), "rejection precedes any tool");
}

#[test]
fn a_host_without_the_tool_hands_the_grow_to_the_carrier() {
    let fake = Fake::with_carrier(OnlineReport {
        blocks: Some(65536),
        block_size: Some(1024),
    });
    let outcome = filesystem::run_online(&fake, &plan());
    assert_eq!(outcome.state(), ExecutionState::Committed);
    assert_eq!(fake.carrier_calls(), 1);
}

/// btrfs 的超级块探针：`total_bytes` 落在最后一个分配单元内即达标，输出里
/// `dev_item.total_bytes` 之类的同名字段不得被当成本卷尺寸。
fn superblock(total: u64, sectorsize: u64) -> String {
    format!(
        "superblock: bytenr=65536, device=/dev/sda1\n\
         sectorsize              {sectorsize}\n\
         total_bytes             {total}\n\
         dev_item.total_bytes    1099511627776\n"
    )
}

#[test]
fn an_online_btrfs_grow_is_verified_from_the_superblock() {
    let fake = Fake::new(vec![
        Call::Exits(Some(0), String::new()),
        Call::Exits(Some(0), superblock(64 << 20, 4096)),
    ]);
    let outcome = filesystem::run_online(&fake, &plan_for(FsKind::Btrfs));
    assert_eq!(outcome.state(), ExecutionState::Committed);
    assert_eq!(exit::exit_of(&outcome), exit::SUCCESS);
    assert_eq!(
        fake.calls(),
        vec![
            Program::from_kind(ProgramKind::Btrfs),
            Program::from_kind(ProgramKind::Btrfs)
        ]
    );
}

#[test]
fn an_online_btrfs_grow_that_stopped_short_is_partial() {
    let fake = Fake::new(vec![
        Call::Exits(Some(0), String::new()),
        Call::Exits(Some(0), superblock(32 << 20, 4096)),
    ]);
    let outcome = filesystem::run_online(&fake, &plan_for(FsKind::Btrfs));
    assert_eq!(outcome.state(), ExecutionState::NeedsRecovery);
    assert_eq!(exit::exit_of(&outcome), exit::PARTIAL);
}

#[test]
fn an_online_grow_the_matrix_does_not_offer_is_refused_without_running_a_tool() {
    // ntfs 在档案表里没有在线扩容方式：执行层不得凭"工具在 PATH 里"就试一把。
    let fake = Fake::new(Vec::new());
    let outcome = filesystem::run_online(&fake, &plan_for(FsKind::Ntfs));
    assert_eq!(outcome.state(), ExecutionState::Unwritten);
    assert_eq!(exit::exit_of(&outcome), exit::UNSUPPORTED);
    assert!(fake.calls().is_empty(), "档案表判不支持时不得调用任何工具");
    assert_eq!(fake.carrier_calls(), 0, "档案表判不支持时不得试探载体");
}

// --- 已挂载分区的几何调整（在线 `resize`） ---------------------------------

const DISK_BYTES: u64 = 8192 * 512;

/// 一条 MBR 主分区记录；`start`/`sectors` 都是 LBA。
fn mbr_lba0(start: u32, sectors: u32) -> Vec<u8> {
    let mut bytes = vec![0u8; 512];
    bytes[446] = 0x00;
    bytes[447..450].copy_from_slice(&[0xFE, 0xFF, 0xFF]);
    bytes[450] = 0x83;
    bytes[451..454].copy_from_slice(&[0xFE, 0xFF, 0xFF]);
    bytes[454..458].copy_from_slice(&start.to_le_bytes());
    bytes[458..462].copy_from_slice(&sectors.to_le_bytes());
    bytes[510] = 0x55;
    bytes[511] = 0xAA;
    bytes
}

fn partition_view(start: u64, sectors: u64) -> PartitionView {
    PartitionView {
        number: 1,
        first_lba: start,
        last_lba: start + sectors - 1,
        type_text: "0x83".to_owned(),
        name: String::new(),
        base_bytes: start * 512,
        bytes: sectors * 512,
        content: ContentKind::Filesystem(FsKind::Ext),
    }
}

fn absent_record() -> RecordState {
    RecordState {
        directory: None,
        directory_exists: false,
        file: None,
        bytes: None,
        unavailable: None,
    }
}

/// 已挂载分区的 MBR 表现场：分区 1 从 `start` 起占 `sectors` 个扇区。
fn online_snapshot(start: u64, sectors: u64) -> ResizeSnapshot {
    let partition = partition_view(start, sectors);
    ResizeSnapshot {
        target: TargetFacts {
            display: "/dev/sda".to_owned(),
            path: PathBuf::from("/dev/sda"),
            bytes: DISK_BYTES,
            kind: TargetKind::File,
            sector_size: 512,
            identity: Some(IDENTITY),
        },
        occupancy: Occupancy::Idle,
        record: absent_record(),
        prior: PriorState::Absent,
        view: TableView::Mbr(MbrView {
            sector_size: 512,
            partitions: vec![partition.clone()],
        }),
        facts: Some(TableFacts::Mbr {
            lba0: mbr_lba0(
                u32::try_from(start).expect("起点可表示"),
                u32::try_from(sectors).expect("长度可表示"),
            ),
            total_lba: DISK_BYTES / 512,
        }),
        whole_content: None,
        stamp: [0u8; 32],
        is_partition_node: false,
        selector: Some(PartitionSelector::Number(1)),
        selected: Some(partition),
        tools: vec![
            (Program::from_kind(ProgramKind::E2fsck), true),
            (Program::from_kind(ProgramKind::Resize2fs), true),
            (Program::from_kind(ProgramKind::Dumpe2fs), true),
        ],
        lvm: None,
        online: Some(OnlineFacts {
            mount_point: PathBuf::from("/mnt"),
            device: PathBuf::from("/dev/sda1"),
            disk: PathBuf::from("/dev/sda"),
            partition: 1,
        }),
        partition_usage: None,
        relocation_usage: Vec::new(),
        min_bytes: None,
    }
}

fn resize_command(size: Option<SizeSpec>, end: Option<u64>) -> ResizeRequest {
    ResizeRequest {
        partition: None,
        size,
        end,
        grow_to_end: false,
        align: None,
        allow_move: false,
        chunk: None,
        grow_lv: false,
        lv: None,
        no_fs: false,
        fs_only: false,
        dry_run: false,
    }
}

fn request_for(resize: ResizeRequest) -> Request {
    Request::new(TargetSpec::new("/mnt", None), Command::Resize(resize)).with_confirmation(true)
}

fn resize_request(size: Option<SizeSpec>, end: Option<u64>) -> Request {
    request_for(resize_command(size, end))
}

#[test]
fn online_resize_plans_table_then_kernel_view_then_filesystem() {
    let snapshot = online_snapshot(2048, 1024);
    let request = resize_request(Some(SizeSpec::Grow), None);
    let decision = diskedit::app::decide::command::resize::decide(&snapshot, &request);
    let diskedit::app::decide::Decision::Execute { plan, .. } = decision else {
        panic!("an online grow must plan executable steps: {decision:?}");
    };
    let kinds: Vec<&StepKind> = plan.steps().iter().map(|step| &step.kind).collect();
    assert!(matches!(kinds[0], StepKind::WriteTable { .. }), "{kinds:?}");
    let StepKind::RefreshKernelView {
        disk,
        partition,
        start_bytes,
        bytes,
    } = kinds[1]
    else {
        panic!("the second step must sync the kernel view: {kinds:?}");
    };
    assert_eq!(disk, &PathBuf::from("/dev/sda"));
    assert_eq!(*partition, 1);
    assert_eq!(*start_bytes, 2048 * 512);
    assert_eq!(*bytes, 6144 * 512);
    let StepKind::GrowFilesystemOnline {
        mount_point,
        disk,
        partition,
        bytes,
        ..
    } = kinds[2]
    else {
        panic!("the third step must grow the filesystem: {kinds:?}");
    };
    assert_eq!(mount_point, &PathBuf::from("/mnt"));
    assert_eq!(disk, &PathBuf::from("/dev/sda"));
    assert_eq!(*partition, 1);
    assert_eq!(*bytes, 6144 * 512);
    let declared = &plan.steps()[2].regions;
    assert_eq!(declared.len(), 1, "{declared:?}");
    assert!(
        declared[0].contains_region(Region::sized(2048 * 512, 6144 * 512).expect("写入区间")),
        "the grow step must declare the partition it writes: {declared:?}"
    );
}

#[test]
fn online_resize_refuses_flags_the_online_path_cannot_honour() {
    let cases: [fn(&mut ResizeRequest); 3] = [
        |resize| resize.no_fs = true,
        |resize| resize.allow_move = true,
        |resize| resize.chunk = Some(1 << 20),
    ];
    for mutate in cases {
        let snapshot = online_snapshot(2048, 1024);
        let mut resize = resize_command(Some(SizeSpec::Grow), None);
        mutate(&mut resize);
        let request = request_for(resize);
        let diskedit::app::decide::Decision::Refuse(refusal) =
            diskedit::app::decide::command::resize::decide(&snapshot, &request)
        else {
            panic!("the online path must refuse this flag: {request:?}");
        };
        assert_eq!(exit::exit_of_refusal(&refusal), exit::REFUSED);
    }
}

#[test]
fn online_resize_refuses_shrinking_a_mounted_partition_with_a_non_btrfs_filesystem() {
    let snapshot = online_snapshot(2048, 1024);
    let request = resize_request(None, Some(3000));
    let diskedit::app::decide::Decision::Refuse(refusal) =
        diskedit::app::decide::command::resize::decide(&snapshot, &request)
    else {
        panic!("only btrfs can shrink while mounted");
    };
    assert_eq!(exit::exit_of_refusal(&refusal), exit::REFUSED);
}

/// 已挂载的 btrfs：文件系统族与在线工具都具备。
fn btrfs_snapshot(start: u64, sectors: u64) -> ResizeSnapshot {
    let mut snapshot = online_snapshot(start, sectors);
    let content = ContentKind::Filesystem(FsKind::Btrfs);
    if let Some(partition) = snapshot.selected.as_mut() {
        partition.content = content;
    }
    if let TableView::Mbr(view) = &mut snapshot.view {
        view.partitions[0].content = content;
    }
    snapshot
        .tools
        .push((Program::from_kind(ProgramKind::Btrfs), true));
    snapshot
}

/// 离线 ext 现场：无挂载、无在线信息，分区 1 为 ext。
fn offline_ext_snapshot(start: u64, sectors: u64) -> ResizeSnapshot {
    let mut snapshot = online_snapshot(start, sectors);
    snapshot.online = None;
    snapshot.partition_usage = None;
    snapshot.min_bytes = None;
    snapshot
}

#[test]
fn offline_ext_shrink_below_the_probed_minimum_is_refused_before_any_write() {
    let mut snapshot = offline_ext_snapshot(2048, 1024);
    snapshot.min_bytes = Some(Ok(600_000));
    // 收缩到分区 1 的 2500 LBA：新尺寸 453 扇区 = 231936 字节 < 探针最小值。
    let decision = diskedit::app::decide::command::resize::decide(
        &snapshot,
        &resize_request(None, Some(2500)),
    );
    let diskedit::app::decide::Decision::Refuse(refusal) = decision else {
        panic!("收缩低于 resize2fs -P 的最小尺寸必须拒绝：{decision:?}");
    };
    assert!(
        matches!(
            refusal,
            diskedit::app::decide::Refusal::BelowMinimumSize {
                minimum: 600_000,
                ..
            }
        ),
        "{refusal:?}"
    );
}

#[test]
fn offline_ext_shrink_with_an_unreadable_minimum_is_refused_as_unknown() {
    let mut snapshot = offline_ext_snapshot(2048, 1024);
    snapshot.min_bytes = Some(Err(MinimumSizeError::Probe(
        "resize2fs -P exited Some(1): bad".to_owned(),
    )));
    let decision = diskedit::app::decide::command::resize::decide(
        &snapshot,
        &resize_request(None, Some(2500)),
    );
    let diskedit::app::decide::Decision::Refuse(refusal) = decision else {
        panic!("探针失败必须按最小值未知拒绝：{decision:?}");
    };
    assert!(
        matches!(
            refusal,
            diskedit::app::decide::Refusal::MinimumSizeUnknown { .. }
        ),
        "{refusal:?}"
    );
}

#[test]
fn a_missing_shrink_floor_tool_is_refused_as_tool_missing() {
    let mut btrfs = btrfs_snapshot(2048, 1024);
    btrfs.online = None;
    btrfs.partition_usage = None;
    btrfs.min_bytes = Some(Err(MinimumSizeError::ToolMissing(Program::from_kind(
        ProgramKind::Btrfs,
    ))));

    let mut ext = offline_ext_snapshot(2048, 1024);
    ext.min_bytes = Some(Err(MinimumSizeError::ToolMissing(Program::from_kind(
        ProgramKind::Resize2fs,
    ))));

    let mut ntfs = offline_ext_snapshot(2048, 1024);
    let content = ContentKind::Filesystem(FsKind::Ntfs);
    if let Some(partition) = ntfs.selected.as_mut() {
        partition.content = content;
    }
    if let TableView::Mbr(view) = &mut ntfs.view {
        view.partitions[0].content = content;
    }
    ntfs.min_bytes = Some(Err(MinimumSizeError::ToolMissing(Program::from_kind(
        ProgramKind::Ntfsresize,
    ))));

    for (snapshot, program) in [
        (btrfs, Program::from_kind(ProgramKind::Btrfs)),
        (ext, Program::from_kind(ProgramKind::Resize2fs)),
        (ntfs, Program::from_kind(ProgramKind::Ntfsresize)),
    ] {
        let decision = diskedit::app::decide::command::resize::decide(
            &snapshot,
            &resize_request(None, Some(2500)),
        );
        let diskedit::app::decide::Decision::Refuse(diskedit::app::decide::Refusal::ToolMissing {
            program: refused,
        }) = decision
        else {
            panic!("缺 {program:?} 必须按 ToolMissing 拒绝：{decision:?}");
        };
        assert_eq!(refused, program);
    }
}

#[test]
fn an_offline_ext_shrink_without_a_probed_floor_is_refused_even_with_tools() {
    let mut snapshot = offline_ext_snapshot(2048, 1024);
    snapshot
        .tools
        .push((Program::from_kind(ProgramKind::Resize2fs), true));
    snapshot
        .tools
        .push((Program::from_kind(ProgramKind::Dumpe2fs), true));
    snapshot.min_bytes = None;
    let decision = diskedit::app::decide::command::resize::decide(
        &snapshot,
        &resize_request(None, Some(2500)),
    );
    let diskedit::app::decide::Decision::Refuse(refusal) = decision else {
        panic!("工具齐全但没采到下限，必须按未知拒绝：{decision:?}");
    };
    assert!(
        matches!(
            refusal,
            diskedit::app::decide::Refusal::MinimumSizeUnknown { .. }
        ),
        "{refusal:?}"
    );
}

#[test]
fn offline_ext_shrink_above_the_probed_minimum_plans_the_shrink() {
    let mut snapshot = offline_ext_snapshot(2048, 1024);
    snapshot.min_bytes = Some(Ok(1024));
    let decision = diskedit::app::decide::command::resize::decide(
        &snapshot,
        &resize_request(None, Some(2500)),
    );
    let diskedit::app::decide::Decision::Execute { plan, .. } = decision else {
        panic!("高于最小值应可收缩：{decision:?}");
    };
    assert!(
        plan.steps()
            .iter()
            .any(|step| matches!(step.kind, StepKind::ShrinkFilesystem { .. })),
        "{:?}",
        plan.steps()
            .iter()
            .map(|step| &step.kind)
            .collect::<Vec<_>>()
    );
}

#[test]
fn offline_mbr_entry_past_last_usable_is_refused_as_self_contradictory_table() {
    let mut snapshot = offline_ext_snapshot(2048, 1024);
    // 记录末端 4095 越过 total_lba 3001 的 last usable 3000：表自身矛盾，按表损坏拒绝。
    snapshot.facts = Some(TableFacts::Mbr {
        lba0: mbr_lba0(2048, 2048),
        total_lba: 3001,
    });
    let decision = diskedit::app::decide::command::resize::decide(
        &snapshot,
        &resize_request(Some(SizeSpec::Grow), None),
    );
    let diskedit::app::decide::Decision::Refuse(refusal) = decision else {
        panic!("表自身矛盾必须拒绝，不能继续算容量：{decision:?}");
    };
    assert!(
        matches!(refusal, Refusal::TableDamaged { .. }),
        "{refusal:?}"
    );
}

#[test]
fn offline_btrfs_shrink_plans_the_temporary_mounted_shrink() {
    let mut snapshot = btrfs_snapshot(2048, 1024);
    snapshot.online = None;
    snapshot.partition_usage = None;
    snapshot.min_bytes = Some(Ok(1));
    let request = resize_request(None, Some(2500));
    // 离线 btrfs 收缩由执行器临时挂载完成：判定层放行，计划里带文件系统收缩步骤。
    let diskedit::app::decide::Decision::Execute { plan, .. } =
        diskedit::app::decide::command::resize::decide(&snapshot, &request)
    else {
        panic!("离线 btrfs 收缩应当排进计划，而不是先要求挂载");
    };
    assert!(
        plan.steps()
            .iter()
            .any(|step| matches!(step.kind, StepKind::ShrinkFilesystem { .. })),
        "{:?}",
        plan.steps()
            .iter()
            .map(|step| &step.kind)
            .collect::<Vec<_>>()
    );
}

#[test]
fn offline_multidevice_btrfs_member_is_refused_as_unsupported() {
    let mut snapshot = btrfs_snapshot(2048, 1024);
    snapshot.online = None;
    snapshot.partition_usage = None;
    snapshot.min_bytes = Some(Ok(1));
    snapshot.occupancy = diskedit::platform::Occupancy::MultiDeviceBtrfsMember {
        evidence: "member 65bf0dca62a04ac0b4ade5a7189c9149 (device 1) of a 2-device btrfs \
                   filesystem 7b9d4e15438145baaecc23b20e90560f"
            .to_owned(),
    };
    let request = resize_request(None, Some(2500));
    let diskedit::app::decide::Decision::Refuse(refusal) =
        diskedit::app::decide::command::resize::decide(&snapshot, &request)
    else {
        panic!("多设备 btrfs 成员必须按内容不支持拒绝");
    };
    assert!(
        matches!(
            refusal,
            diskedit::app::decide::Refusal::ContentUnsupported { .. }
        ),
        "{refusal:?}"
    );
    assert_eq!(exit::exit_of_refusal(&refusal), exit::UNSUPPORTED);
}

#[test]
fn an_image_partition_that_is_a_multidevice_btrfs_member_is_refused() {
    let mut snapshot = btrfs_snapshot(2048, 1024);
    snapshot.online = None;
    snapshot.min_bytes = Some(Ok(1));
    snapshot.partition_usage = Some(PartitionUsageFacts::ImageContent {
        number: 1,
        offset: 2048 * 512,
        occupancy: Probe::Known(Occupancy::MultiDeviceBtrfsMember {
            evidence: "member 65bf0dca62a04ac0b4ade5a7189c9149 (device 1) of a 2-device btrfs \
                       filesystem 7b9d4e15438145baaecc23b20e90560f"
                .to_owned(),
        }),
    });
    let diskedit::app::decide::Decision::Refuse(refusal) =
        diskedit::app::decide::command::resize::decide(
            &snapshot,
            &resize_request(None, Some(2500)),
        )
    else {
        panic!("镜像里的多设备 btrfs 成员必须按内容不支持拒绝");
    };
    assert!(
        matches!(
            refusal,
            diskedit::app::decide::Refusal::ContentUnsupported { .. }
        ),
        "{refusal:?}"
    );
    assert_eq!(exit::exit_of_refusal(&refusal), exit::UNSUPPORTED);
}

#[test]
fn an_image_partition_with_unknown_content_is_refused() {
    let mut snapshot = btrfs_snapshot(2048, 1024);
    snapshot.online = None;
    snapshot.min_bytes = Some(Ok(1));
    snapshot.partition_usage = Some(PartitionUsageFacts::ImageContent {
        number: 1,
        offset: 2048 * 512,
        occupancy: Probe::Known(Occupancy::Unknown {
            why: "the partition content usage is unreadable".to_owned(),
        }),
    });
    let diskedit::app::decide::Decision::Refuse(refusal) =
        diskedit::app::decide::command::resize::decide(
            &snapshot,
            &resize_request(None, Some(2500)),
        )
    else {
        panic!("读不出的分区内容必须拒绝");
    };
    assert!(
        matches!(
            refusal,
            diskedit::app::decide::Refusal::OccupancyUnknown { .. }
        ),
        "{refusal:?}"
    );
}

#[test]
fn an_image_partition_with_an_idle_content_probe_is_not_refused() {
    let mut snapshot = btrfs_snapshot(2048, 1024);
    snapshot.online = None;
    snapshot.min_bytes = Some(Ok(1));
    snapshot.partition_usage = Some(PartitionUsageFacts::ImageContent {
        number: 1,
        offset: 2048 * 512,
        occupancy: Probe::Known(Occupancy::Idle),
    });
    let decision = diskedit::app::decide::command::resize::decide(
        &snapshot,
        &resize_request(Some(SizeSpec::Grow), None),
    );
    assert!(
        !matches!(
            decision,
            diskedit::app::decide::Decision::Refuse(
                diskedit::app::decide::Refusal::ContentUnsupported { .. }
                    | diskedit::app::decide::Refusal::Occupied { .. }
                    | diskedit::app::decide::Refusal::OccupancyUnknown { .. }
            )
        ),
        "{decision:?}"
    );
}

#[test]
fn online_btrfs_shrink_plans_filesystem_then_table_then_kernel_view() {
    let snapshot = btrfs_snapshot(2048, 1024);
    let request = resize_request(None, Some(2500));
    let diskedit::app::decide::Decision::Execute { plan, .. } =
        diskedit::app::decide::command::resize::decide(&snapshot, &request)
    else {
        panic!("a mounted btrfs can shrink online");
    };
    let kinds: Vec<&StepKind> = plan.steps().iter().map(|step| &step.kind).collect();
    let StepKind::ShrinkFilesystemOnline {
        mount_point,
        device,
        disk,
        partition,
        filesystem,
        bytes,
    } = kinds[0]
    else {
        panic!("the shrink must happen before the table changes: {kinds:?}");
    };
    assert_eq!(mount_point, &PathBuf::from("/mnt"));
    assert_eq!(device, &PathBuf::from("/dev/sda1"));
    assert_eq!(disk, &PathBuf::from("/dev/sda"));
    assert_eq!(*partition, 1);
    assert_eq!(*filesystem, FsKind::Btrfs);
    assert_eq!(*bytes, 453 * 512);
    assert!(matches!(kinds[1], StepKind::WriteTable { .. }), "{kinds:?}");
    let StepKind::RefreshKernelView { bytes: synced, .. } = kinds[2] else {
        panic!("the kernel view must follow the table: {kinds:?}");
    };
    assert_eq!(*synced, 453 * 512);
    let declared = &plan.steps()[0].regions;
    assert_eq!(declared.len(), 1, "{declared:?}");
    assert!(
        declared[0].contains_region(Region::sized(2048 * 512, 453 * 512).expect("写入区间")),
        "the shrink step must declare the partition it writes: {declared:?}"
    );
}

#[test]
fn online_btrfs_shrink_without_the_tool_is_refused_before_any_write() {
    let mut snapshot = btrfs_snapshot(2048, 1024);
    snapshot.tools = vec![(Program::from_kind(ProgramKind::Btrfs), false)];
    let request = resize_request(None, Some(2500));
    let diskedit::app::decide::Decision::Refuse(refusal) =
        diskedit::app::decide::command::resize::decide(&snapshot, &request)
    else {
        panic!("a missing btrfs tool must refuse the shrink");
    };
    assert_eq!(exit::exit_of_refusal(&refusal), exit::UNSUPPORTED);
}

#[test]
fn an_online_btrfs_shrink_preview_reports_the_shrink_direction() {
    let snapshot = btrfs_snapshot(2048, 1024);
    let mut resize = resize_command(None, Some(2500));
    resize.dry_run = true;
    let request = request_for(resize);
    let diskedit::app::decide::Decision::Report { report, .. } =
        diskedit::app::decide::command::resize::decide(&snapshot, &request)
    else {
        panic!("a dry run must only report");
    };
    let Report::Resize(preview) = report else {
        panic!("a resize dry run reports a resize preview");
    };
    assert!(!preview.grow);
    assert_eq!(preview.new_end_lba, 2500);
    assert_eq!(
        preview.filesystem,
        Some(ContentKind::Filesystem(FsKind::Btrfs))
    );
}

#[test]
fn online_grow_without_free_space_is_refused() {
    let snapshot = online_snapshot(2048, 6144);
    let request = resize_request(Some(SizeSpec::Grow), None);
    let diskedit::app::decide::Decision::Refuse(refusal) =
        diskedit::app::decide::command::resize::decide(&snapshot, &request)
    else {
        panic!("grow with no free space must be refused");
    };
    assert_eq!(exit::exit_of_refusal(&refusal), exit::REFUSED);
}

struct MemHandle {
    bytes: Arc<Mutex<Vec<u8>>>,
    writes: Arc<Mutex<Vec<(u64, usize)>>>,
}

impl TargetHandle for MemHandle {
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
        Some(512)
    }
    fn raw_fd(&self) -> Option<i32> {
        // 内存测试句柄不持有宿主描述符，不能被载体按继承方式转交。
        None
    }
    fn identity(&self) -> PlatformResult<Fingerprint> {
        Ok(IDENTITY)
    }
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> PlatformResult<usize> {
        let bytes = self.bytes.lock().unwrap();
        let start = offset as usize;
        if start >= bytes.len() {
            return Ok(0);
        }
        let end = (start + buf.len()).min(bytes.len());
        let len = end - start;
        buf[..len].copy_from_slice(&bytes[start..end]);
        Ok(len)
    }
    fn write_at(&mut self, offset: u64, buf: &[u8]) -> PlatformResult<usize> {
        let mut bytes = self.bytes.lock().unwrap();
        let start = offset as usize;
        let end = start + buf.len();
        if end > bytes.len() {
            return Err(PlatformError::parse("write past the memory image"));
        }
        bytes[start..end].copy_from_slice(buf);
        self.writes.lock().unwrap().push((offset, buf.len()));
        Ok(buf.len())
    }
    fn barrier(&mut self) -> PlatformResult<()> {
        Ok(())
    }
    fn refresh_partitions(&mut self) -> PlatformResult<()> {
        Ok(())
    }
}

/// 内存宿主：带上表字节、记录目录与内核视图调用记录。
struct LivePlatform {
    image: Mutex<Vec<u8>>,
    files: Mutex<BTreeMap<PathBuf, Vec<u8>>>,
    live: Mutex<Vec<(u32, u64, u64)>>,
    live_result: Mutex<Result<(), String>>,
    replies: Mutex<std::collections::VecDeque<Call>>,
    calls: Mutex<Vec<Program>>,
    arg_calls: Mutex<Vec<(Program, Vec<String>)>>,
    writes: Arc<Mutex<Vec<(u64, usize)>>>,
    kind: TargetKind,
    ready: bool,
}

impl LivePlatform {
    fn new(bytes: Vec<u8>, replies: Vec<Call>) -> Self {
        Self {
            image: Mutex::new(bytes),
            files: Mutex::new(BTreeMap::new()),
            live: Mutex::new(Vec::new()),
            live_result: Mutex::new(Ok(())),
            replies: Mutex::new(replies.into()),
            calls: Mutex::new(Vec::new()),
            arg_calls: Mutex::new(Vec::new()),
            writes: Arc::new(Mutex::new(Vec::new())),
            kind: TargetKind::File,
            ready: false,
        }
    }

    /// 块设备目标：具备块层能力，`partition_device` 给出分区节点。
    fn new_block(bytes: Vec<u8>, replies: Vec<Call>) -> Self {
        let mut platform = Self::new(bytes, replies);
        platform.kind = TargetKind::BlockDevice;
        platform.ready = true;
        platform
    }

    fn calls(&self) -> Vec<Program> {
        self.calls.lock().unwrap().clone()
    }

    fn arg_calls(&self) -> Vec<(Program, Vec<String>)> {
        self.arg_calls.lock().unwrap().clone()
    }

    fn live_calls(&self) -> Vec<(u32, u64, u64)> {
        self.live.lock().unwrap().clone()
    }

    /// 经目标句柄落下的写入区间；外部工具不在此列。
    fn target_writes(&self) -> Vec<(u64, usize)> {
        self.writes.lock().unwrap().clone()
    }
}

impl diskedit::platform::RecordStore for LivePlatform {
    fn state_root(&self) -> Option<PathBuf> {
        Some(PathBuf::from("/state"))
    }

    fn is_directory(&self, path: &Path) -> bool {
        path == Path::new("/mnt")
    }

    fn list_record_entries(&self, root: &Path, name: &str) -> PlatformResult<Vec<PathBuf>> {
        Ok(self
            .files
            .lock()
            .unwrap()
            .keys()
            .filter(|path| {
                path.starts_with(root) && path.file_name().is_some_and(|entry| entry == name)
            })
            .cloned()
            .collect())
    }

    fn read_record(&self, path: &Path) -> PlatformResult<RecordEntry> {
        Ok(match self.files.lock().unwrap().get(path).cloned() {
            Some(bytes) => RecordEntry::Contents(bytes),
            None => RecordEntry::Absent,
        })
    }

    fn write_record(&self, path: &Path, bytes: &[u8]) -> PlatformResult<()> {
        self.files
            .lock()
            .unwrap()
            .insert(path.to_path_buf(), bytes.to_vec());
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

impl diskedit::platform::ToolRunner for LivePlatform {
    fn run(
        &self,
        program: Program,
        _args: &[String],
        _deadline: std::time::Duration,
    ) -> PlatformResult<ToolRun> {
        self.calls.lock().unwrap().push(program);
        self.arg_calls
            .lock()
            .unwrap()
            .push((program, _args.to_vec()));
        let reply = self
            .replies
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or(Call::Exits(Some(0), String::new()));
        match reply {
            Call::Exits(code, stdout) => Ok(ToolRun {
                outcome: tool_outcome(code),
                stdout,
                stderr: String::new(),
            }),
        }
    }

    fn check_arguments(&self, _program: diskedit_core::fs::Program) -> &'static [&'static str] {
        &[]
    }

    fn tool_available(&self, _program: Program) -> bool {
        true
    }

    fn tool_name(&self, _program: Program) -> &'static str {
        "tool"
    }

    fn entropy(&self, len: usize) -> PlatformResult<Vec<u8>> {
        Ok(vec![0u8; len])
    }
}

impl diskedit::platform::TargetIo for LivePlatform {
    fn open_target(&self, _path: &Path) -> PlatformResult<Box<dyn TargetHandle>> {
        Ok(Box::new(MemHandle {
            bytes: Arc::new(Mutex::new(self.image.lock().unwrap().clone())),
            writes: Arc::clone(&self.writes),
        }))
    }

    fn open_target_read_only(&self, _path: &Path) -> PlatformResult<Box<dyn TargetHandle>> {
        self.open_target(_path)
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

    fn is_partition_node(&self, _path: &Path) -> bool {
        false
    }

    fn identity(&self, _path: &Path) -> PlatformResult<Fingerprint> {
        Ok(IDENTITY)
    }

    fn compare_devices(
        &self,
        _target: &std::path::Path,
        _reported: &std::path::Path,
    ) -> diskedit::platform::DeviceMatch {
        // 夹具里的 `pvs` 行都描述同一个目标设备。
        diskedit::platform::DeviceMatch::Same
    }
}

impl diskedit::platform::OccupancyProbe for LivePlatform {
    fn occupancy(&self, _path: &Path) -> PlatformResult<Occupancy> {
        Ok(Occupancy::Idle)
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

impl diskedit::platform::MountControl for LivePlatform {
    fn filesystem_ready(&self, _path: &Path) -> bool {
        self.ready
    }

    fn mount_facts(&self, _path: &Path) -> PlatformResult<MountFacts> {
        Ok(MountFacts::Mounted {
            mount_point: PathBuf::from("/mnt"),
            device: PathBuf::from("/dev/sda1"),
            disk: PathBuf::from("/dev/sda"),
            partition: 1,
        })
    }

    fn partition_mount(&self, _disk: &Path, _partition: u32) -> PlatformResult<PartitionMount> {
        Ok(PartitionMount::Here {
            mount_point: PathBuf::from("/mnt"),
        })
    }

    fn swap_active(&self, _disk: &Path, _partition: u32) -> PlatformResult<bool> {
        Ok(false)
    }

    fn resize_partition_live(
        &self,
        _disk: &Path,
        partition: u32,
        start_bytes: u64,
        len_bytes: u64,
        _expected: Fingerprint,
    ) -> PlatformResult<()> {
        self.live
            .lock()
            .unwrap()
            .push((partition, start_bytes, len_bytes));
        match self.live_result.lock().unwrap().clone() {
            Ok(()) => Ok(()),
            Err(why) => Err(PlatformError::not_supported(why)),
        }
    }

    fn bind_loop(&self, _path: &Path, _offset: u64, _len: u64) -> PlatformResult<LoopBinding> {
        Err(PlatformError::not_supported("no loop device in this test"))
    }

    fn partition_device(&self, _disk: &Path, _number: u32) -> PlatformResult<PathBuf> {
        Ok(PathBuf::from("/dev/sda1"))
    }
}

impl diskedit::platform::CarrierHost for LivePlatform {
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
        Ok(PathBuf::from("/tmp"))
    }

    fn restrict_directory(&self, _path: &Path) -> PlatformResult<()> {
        // 内存替身不落盘，没有目录位可收敛。
        Ok(())
    }
}

impl diskedit::platform::PlatformRole for LivePlatform {}

impl Platform for LivePlatform {}

fn image_stamp(bytes: &[u8]) -> [u8; 32] {
    let regions = stamp_regions(bytes.len() as u64, 512);
    let parts: Vec<Vec<u8>> = regions
        .iter()
        .map(|region| bytes[region.start() as usize..region.end() as usize].to_vec())
        .collect();
    let refs: Vec<&[u8]> = parts.iter().map(Vec::as_slice).collect();
    table_stamp(&refs)
}

fn online_execution_plan(bytes: &[u8]) -> diskedit::app::decide::ConfirmedPlan {
    let region = Region::sized(0, 512).expect("表区区间可构造");
    let table = Step::new(
        StepKind::WriteTable {
            intent: diskedit::app::decide::TableWriteIntent::Edit,
            format: TableFormat::Mbr,
            segment_size: 512,
            stamp: image_stamp(bytes),
            segments: vec![TableSegment {
                region,
                bytes: vec![0xAA; 512],
            }],
        },
        vec![region],
    );
    let refresh = Step::new(
        StepKind::RefreshKernelView {
            disk: PathBuf::from("/dev/sda"),
            partition: 1,
            start_bytes: 2048 * 512,
            bytes: 6144 * 512,
        },
        Vec::new(),
    );
    let grow = Step::new(
        StepKind::GrowFilesystemOnline {
            mount_point: PathBuf::from("/mnt"),
            device: PathBuf::from("/dev/sda1"),
            disk: PathBuf::from("/dev/sda"),
            partition: 1,
            filesystem: FsKind::Ext,
            bytes: 6144 * 512,
        },
        vec![Region::sized(2048 * 512, 6144 * 512).expect("在线区间可构造")],
    );
    let plan = Plan::write(
        vec![table, refresh, grow],
        IDENTITY.try_strong().expect("强身份"),
        image_stamp(bytes),
    )
    .expect("在线计划可构造");
    let current = Observation::known(IDENTITY, Source::new("test"), Generation::FIRST);
    confirm(plan, true, &current).expect("计划可确认")
}

#[test]
fn online_resize_writes_the_table_then_resizes_the_kernel_view_then_the_filesystem() {
    let bytes = vec![0u8; DISK_BYTES as usize];
    let platform = LivePlatform::new(
        bytes.clone(),
        vec![
            Call::Exits(Some(0), String::new()),
            Call::Exits(Some(0), geometry(3072, 1024)),
        ],
    );
    let plan = online_execution_plan(&bytes);
    let outcome = resize::run_online(&platform, &plan);
    assert_eq!(outcome.state(), ExecutionState::Committed);
    assert_eq!(exit::exit_of(&outcome), exit::SUCCESS);
    assert_eq!(platform.live_calls(), vec![(1, 2048 * 512, 6144 * 512)]);
    assert_eq!(
        platform.calls(),
        vec![
            Program::from_kind(ProgramKind::Resize2fs),
            Program::from_kind(ProgramKind::Dumpe2fs)
        ]
    );
}

#[test]
fn a_failed_kernel_view_update_after_the_table_write_is_partial() {
    let bytes = vec![0u8; DISK_BYTES as usize];
    let platform = LivePlatform::new(bytes.clone(), Vec::new());
    *platform.live_result.lock().unwrap() = Err("EPERM".to_owned());
    let plan = online_execution_plan(&bytes);
    let outcome = resize::run_online(&platform, &plan);
    assert_eq!(outcome.state(), ExecutionState::CommittedUnsynced);
    assert_eq!(exit::exit_of(&outcome), exit::PARTIAL);
    assert!(
        platform.calls().is_empty(),
        "the filesystem step must not run after a failed kernel update"
    );
}

const SHRUNK_BYTES: u64 = 453 * 512;

/// 收缩计划：先缩文件系统，再写表并同步内核视图。
fn online_shrink_execution_plan(bytes: &[u8]) -> diskedit::app::decide::ConfirmedPlan {
    let region = Region::sized(0, 512).expect("表区区间可构造");
    let shrink = Step::new(
        StepKind::ShrinkFilesystemOnline {
            mount_point: PathBuf::from("/mnt"),
            device: PathBuf::from("/dev/sda1"),
            disk: PathBuf::from("/dev/sda"),
            partition: 1,
            filesystem: FsKind::Btrfs,
            bytes: SHRUNK_BYTES,
        },
        vec![Region::sized(2048 * 512, SHRUNK_BYTES).expect("在线区间可构造")],
    );
    let table = Step::new(
        StepKind::WriteTable {
            intent: diskedit::app::decide::TableWriteIntent::Edit,
            format: TableFormat::Mbr,
            segment_size: 512,
            stamp: image_stamp(bytes),
            segments: vec![TableSegment {
                region,
                bytes: vec![0xAA; 512],
            }],
        },
        vec![region],
    );
    let refresh = Step::new(
        StepKind::RefreshKernelView {
            disk: PathBuf::from("/dev/sda"),
            partition: 1,
            start_bytes: 2048 * 512,
            bytes: SHRUNK_BYTES,
        },
        Vec::new(),
    );
    let plan = Plan::write(
        vec![shrink, table, refresh],
        IDENTITY.try_strong().expect("强身份"),
        image_stamp(bytes),
    )
    .expect("在线计划可构造");
    let current = Observation::known(IDENTITY, Source::new("test"), Generation::FIRST);
    confirm(plan, true, &current).expect("计划可确认")
}

#[test]
fn online_btrfs_shrink_shrinks_the_filesystem_before_writing_the_table() {
    let bytes = vec![0u8; DISK_BYTES as usize];
    let platform = LivePlatform::new(
        bytes.clone(),
        vec![
            Call::Exits(Some(0), String::new()),
            Call::Exits(Some(0), superblock(SHRUNK_BYTES, 4096)),
        ],
    );
    let plan = online_shrink_execution_plan(&bytes);
    let outcome = resize::run_online(&platform, &plan);
    assert_eq!(outcome.state(), ExecutionState::Committed);
    assert_eq!(exit::exit_of(&outcome), exit::SUCCESS);
    assert_eq!(
        platform.calls(),
        vec![
            Program::from_kind(ProgramKind::Btrfs),
            Program::from_kind(ProgramKind::Btrfs)
        ]
    );
    assert_eq!(platform.live_calls(), vec![(1, 2048 * 512, SHRUNK_BYTES)]);
}

#[test]
fn a_failed_btrfs_shrink_leaves_the_table_and_kernel_view_alone() {
    let bytes = vec![0u8; DISK_BYTES as usize];
    let platform = LivePlatform::new(bytes.clone(), vec![Call::Exits(Some(1), String::new())]);
    let plan = online_shrink_execution_plan(&bytes);
    let outcome = resize::run_online(&platform, &plan);
    assert_eq!(outcome.state(), ExecutionState::NeedsRecovery);
    assert_eq!(exit::exit_of(&outcome), exit::PARTIAL);
    assert_eq!(
        platform.calls(),
        vec![Program::from_kind(ProgramKind::Btrfs)]
    );
    assert!(
        platform.live_calls().is_empty(),
        "the table must not shrink"
    );
}

#[test]
fn a_btrfs_shrink_that_stopped_short_never_shrinks_the_partition() {
    let bytes = vec![0u8; DISK_BYTES as usize];
    let platform = LivePlatform::new(
        bytes.clone(),
        vec![
            Call::Exits(Some(0), String::new()),
            Call::Exits(Some(0), superblock(SHRUNK_BYTES * 2, 4096)),
        ],
    );
    let plan = online_shrink_execution_plan(&bytes);
    let outcome = resize::run_online(&platform, &plan);
    assert_eq!(outcome.state(), ExecutionState::NeedsRecovery);
    assert_eq!(exit::exit_of(&outcome), exit::PARTIAL);
    assert_eq!(
        platform.calls(),
        vec![
            Program::from_kind(ProgramKind::Btrfs),
            Program::from_kind(ProgramKind::Btrfs)
        ]
    );
    assert!(
        platform.live_calls().is_empty(),
        "the table must not shrink"
    );
}

// --- 离线 ext 收缩的执行回读 -------------------------------------------------

/// 离线 ext 收缩计划：先缩文件系统，再写分区表。
fn offline_ext_shrink_execution_plan(bytes: &[u8]) -> diskedit::app::decide::ConfirmedPlan {
    let region = Region::sized(0, 512).expect("表区区间可构造");
    let shrink = Step::new(
        StepKind::ShrinkFilesystem {
            partition: 1,
            filesystem: FsKind::Ext,
            bytes: SHRUNK_BYTES,
        },
        vec![Region::sized(2048 * 512, SHRUNK_BYTES).expect("收缩区间可构造")],
    );
    let table = Step::new(
        StepKind::WriteTable {
            intent: diskedit::app::decide::TableWriteIntent::Edit,
            format: TableFormat::Mbr,
            segment_size: 512,
            stamp: image_stamp(bytes),
            segments: vec![TableSegment {
                region,
                bytes: vec![0xAA; 512],
            }],
        },
        vec![region],
    );
    let plan = Plan::write(
        vec![shrink, table],
        IDENTITY.try_strong().expect("强身份"),
        image_stamp(bytes),
    )
    .expect("离线收缩计划可构造");
    let current = Observation::known(IDENTITY, Source::new("test"), Generation::FIRST);
    confirm(plan, true, &current).expect("计划可确认")
}

#[test]
fn an_offline_ext_shrink_is_verified_against_the_landing() {
    let bytes = vec![0u8; DISK_BYTES as usize];
    // 请求 453 扇区（231936 字节）；回读 56 个 4096 字节块 = 229376 字节，落在请求值内。
    let platform = LivePlatform::new_block(
        bytes.clone(),
        vec![
            Call::Exits(Some(0), String::new()),
            Call::Exits(Some(0), String::new()),
            Call::Exits(Some(0), geometry(56, 4096)),
        ],
    );
    let plan = offline_ext_shrink_execution_plan(&bytes);
    let outcome = resize::run(&platform, Path::new("/dev/sda"), &plan);
    assert_eq!(outcome.state(), ExecutionState::Committed);
    assert_eq!(exit::exit_of(&outcome), exit::SUCCESS);
    assert_eq!(
        platform.calls(),
        vec![
            Program::from_kind(ProgramKind::E2fsck),
            Program::from_kind(ProgramKind::Resize2fs),
            Program::from_kind(ProgramKind::Dumpe2fs)
        ],
        "收缩后必须用只读探针回读落点"
    );
    assert!(
        platform
            .target_writes()
            .iter()
            .any(|(offset, len)| *offset == 0 && *len == 512),
        "收缩成功后必须写分区表：{:?}",
        platform.target_writes()
    );
}

#[test]
fn an_offline_ext_shrink_that_did_not_reach_the_request_keeps_the_table() {
    let bytes = vec![0u8; DISK_BYTES as usize];
    // 回读 57 个 4096 字节块 = 233472 字节 > 请求 231936：工具没有缩到位。
    let platform = LivePlatform::new_block(
        bytes.clone(),
        vec![
            Call::Exits(Some(0), String::new()),
            Call::Exits(Some(0), String::new()),
            Call::Exits(Some(0), geometry(57, 4096)),
        ],
    );
    let plan = offline_ext_shrink_execution_plan(&bytes);
    let outcome = resize::run(&platform, Path::new("/dev/sda"), &plan);
    assert_eq!(outcome.state(), ExecutionState::NeedsRecovery);
    assert_eq!(exit::exit_of(&outcome), exit::PARTIAL);
    assert!(
        platform
            .target_writes()
            .iter()
            .all(|(offset, _)| *offset != 0),
        "文件系统没缩到位时不得写表：{:?}",
        platform.target_writes()
    );
}

#[test]
fn an_unreadable_offline_ext_shrink_landing_is_partial() {
    let bytes = vec![0u8; DISK_BYTES as usize];
    let platform = LivePlatform::new_block(
        bytes.clone(),
        vec![
            Call::Exits(Some(0), String::new()),
            Call::Exits(Some(0), String::new()),
            Call::Exits(Some(1), String::new()),
        ],
    );
    let plan = offline_ext_shrink_execution_plan(&bytes);
    let outcome = resize::run(&platform, Path::new("/dev/sda"), &plan);
    assert_eq!(outcome.state(), ExecutionState::NeedsRecovery);
    assert_eq!(exit::exit_of(&outcome), exit::PARTIAL);
    assert!(
        platform
            .target_writes()
            .iter()
            .all(|(offset, _)| *offset != 0),
        "回读不可得时不得写表：{:?}",
        platform.target_writes()
    );
}

// --- swap 重建 -------------------------------------------------------------

/// 离线的 swap 分区现场：分区 1 的内容识别为 swap，工具只有 mkswap。
fn swap_snapshot(start: u64, sectors: u64) -> ResizeSnapshot {
    let mut snapshot = online_snapshot(start, sectors);
    snapshot.online = None;
    let content = ContentKind::Swap;
    if let Some(partition) = snapshot.selected.as_mut() {
        partition.content = content;
    }
    if let TableView::Mbr(view) = &mut snapshot.view {
        view.partitions[0].content = content;
    }
    snapshot.tools = vec![(Program::from_kind(ProgramKind::Mkswap), true)];
    snapshot
}

#[test]
fn resizing_a_swap_partition_plans_a_mkswap_rebuild_after_the_table() {
    let snapshot = swap_snapshot(2048, 1024);
    let request = resize_request(Some(SizeSpec::Grow), None);
    let diskedit::app::decide::Decision::Execute { plan, .. } =
        diskedit::app::decide::command::resize::decide(&snapshot, &request)
    else {
        panic!("a swap partition grows by rebuilding it");
    };
    let kinds: Vec<&StepKind> = plan.steps().iter().map(|step| &step.kind).collect();
    assert!(matches!(kinds[0], StepKind::WriteTable { .. }), "{kinds:?}");
    let StepKind::RebuildSwap {
        partition,
        start_bytes,
        bytes,
    } = kinds[1]
    else {
        panic!("swap must be rebuilt after the table takes effect: {kinds:?}");
    };
    assert_eq!(*partition, 1);
    assert_eq!(*start_bytes, 2048 * 512);
    assert_eq!(*bytes, 6144 * 512);
}

#[test]
fn shrinking_a_swap_partition_is_unsupported() {
    let snapshot = swap_snapshot(2048, 1024);
    let request = resize_request(None, Some(2500));
    let diskedit::app::decide::Decision::Refuse(refusal) =
        diskedit::app::decide::command::resize::decide(&snapshot, &request)
    else {
        panic!("swap has no in-place shrink");
    };
    assert_eq!(exit::exit_of_refusal(&refusal), exit::UNSUPPORTED);
}

fn swap_rebuild_plan(bytes: &[u8]) -> diskedit::app::decide::ConfirmedPlan {
    let region = Region::sized(0, DISK_BYTES).expect("整盘区间可构造");
    let step = Step::new(
        StepKind::RebuildSwap {
            partition: 0,
            start_bytes: 0,
            bytes: DISK_BYTES,
        },
        vec![region],
    );
    let plan = Plan::write(
        vec![step],
        IDENTITY.try_strong().expect("强身份"),
        image_stamp(bytes),
    )
    .expect("swap 计划可构造");
    let current = Observation::known(IDENTITY, Source::new("test"), Generation::FIRST);
    confirm(plan, true, &current).expect("计划可确认")
}

#[test]
fn a_swap_rebuild_keeps_the_old_uuid_and_label_on_the_device() {
    let mut image = vec![0u8; DISK_BYTES as usize];
    image[1036..1052].copy_from_slice(&[0x11; 16]);
    image[1052..1056].copy_from_slice(b"SWAP");
    let plan = swap_rebuild_plan(&image);
    let platform = LivePlatform::new(image, vec![Call::Exits(Some(0), String::new())]);
    let outcome = filesystem::run(&platform, Path::new("/dev/sda"), &plan);
    assert_eq!(outcome.state(), ExecutionState::Committed);
    assert_eq!(exit::exit_of(&outcome), exit::SUCCESS);
    assert_eq!(
        platform.arg_calls(),
        vec![(
            Program::from_kind(ProgramKind::Mkswap),
            vec![
                "-U".to_owned(),
                "11111111-1111-1111-1111-111111111111".to_owned(),
                "-L".to_owned(),
                "SWAP".to_owned(),
                "/dev/sda".to_owned(),
            ]
        )]
    );
}

#[test]
fn a_swap_rebuild_that_fails_keeps_the_identity_it_passed_and_needs_recovery() {
    // 工具中途失败：旧首部的 UUID 与卷标在调用前已读出并原样传给它，失败按
    // "已写、待恢复"归档，而不是悄悄换一个随机身份继续。
    let mut image = vec![0u8; DISK_BYTES as usize];
    image[1036..1052].copy_from_slice(&[0x22; 16]);
    image[1052..1056].copy_from_slice(b"SWAP");
    let plan = swap_rebuild_plan(&image);
    let platform = LivePlatform::new(image, vec![Call::Exits(Some(1), String::new())]);
    let outcome = filesystem::run(&platform, Path::new("/dev/sda"), &plan);
    assert_eq!(outcome.state(), ExecutionState::NeedsRecovery);
    assert_eq!(exit::exit_of(&outcome), exit::PARTIAL);
    let args = platform.arg_calls();
    assert_eq!(args.len(), 1, "只跑一次重建：{args:?}");
    assert_eq!(args[0].0, Program::from_kind(ProgramKind::Mkswap));
    assert!(
        args[0].1.contains(&"-U".to_owned()) && args[0].1.contains(&"-L".to_owned()),
        "重建必须带上旧首部的身份：{:?}",
        args[0].1
    );
    assert!(
        args[0].1[1] == "22222222-2222-2222-2222-222222222222",
        "UUID 必须取自旧首部：{:?}",
        args[0].1
    );
}

/// 先写表、再重建 swap 的计划；swap 首部在 `start_bytes`。
fn swap_resize_plan(bytes: &[u8], start_bytes: u64) -> diskedit::app::decide::ConfirmedPlan {
    let table_region = Region::sized(0, 512).expect("表区区间可构造");
    let table = Step::new(
        StepKind::WriteTable {
            intent: diskedit::app::decide::TableWriteIntent::Edit,
            format: TableFormat::Mbr,
            segment_size: 512,
            stamp: image_stamp(bytes),
            segments: vec![TableSegment {
                region: table_region,
                bytes: vec![0xAA; 512],
            }],
        },
        vec![table_region],
    );
    let swap_region = Region::sized(start_bytes, 512).expect("首部区间可构造");
    let swap = Step::new(
        StepKind::RebuildSwap {
            partition: 1,
            start_bytes,
            bytes: start_bytes + 512,
        },
        vec![swap_region],
    );
    let plan = Plan::write(
        vec![table, swap],
        IDENTITY.try_strong().expect("强身份"),
        image_stamp(bytes),
    )
    .expect("换区计划可构造");
    let current = Observation::known(IDENTITY, Source::new("test"), Generation::FIRST);
    confirm(plan, true, &current).expect("计划可确认")
}

#[test]
fn an_unreadable_old_swap_header_stops_before_the_table_is_written() {
    // 旧首部读不出来时不能在写表之后再发现：那会留下"表已扩、重建身份丢了"的
    // 待恢复状态。预检必须在表写入之前停下，且不留下任何记录。
    let image = vec![0u8; 512];
    let platform = LivePlatform::new(image.clone(), Vec::new());
    let plan = swap_resize_plan(&image, 4096);
    let outcome = resize::run(&platform, Path::new("/dev/sda"), &plan);
    assert_eq!(outcome.state(), ExecutionState::Unwritten);
    assert!(
        platform.calls().is_empty(),
        "首部不可读时不得调用重建工具：{:?}",
        platform.calls()
    );
    assert!(
        platform.files.lock().unwrap().is_empty(),
        "预检失败发生在写表之前，不得留下记录"
    );
}

#[test]
fn a_swap_partition_resize_plan_routes_through_the_resize_executor() {
    // 形态分派钉住：[WriteTable, RebuildSwap] 经 `execute::run` 必须落进 resize
    // 执行器。mkswap 带旧首部身份被调用证明 swap 步骤真的执行了（表执行器不调
    // 工具），表区字节真的写下证明表步骤也执行了（文件系统执行器跳过表写），
    // 两条证据合起来只有 resize 这一分支能同时给出。
    let mut image = vec![0u8; DISK_BYTES as usize];
    image[4096 + 1036..4096 + 1052].copy_from_slice(&[0x33; 16]);
    image[4096 + 1052..4096 + 1056].copy_from_slice(b"SWAP");
    let platform = LivePlatform::new_block(image.clone(), Vec::new());
    let plan = swap_resize_plan(&image, 4096);
    let outcome = diskedit::app::execute::run(&platform, Path::new("/dev/sda"), &plan);
    assert_eq!(outcome.state(), ExecutionState::Committed);
    assert_eq!(exit::exit_of(&outcome), exit::SUCCESS);
    assert_eq!(
        platform.arg_calls(),
        vec![(
            Program::from_kind(ProgramKind::Mkswap),
            vec![
                "-U".to_owned(),
                "33333333-3333-3333-3333-333333333333".to_owned(),
                "-L".to_owned(),
                "SWAP".to_owned(),
                "/dev/sda1".to_owned(),
            ]
        )],
        "swap 步骤必须经 resize 执行器带旧首部身份重建：{:?}",
        platform.arg_calls()
    );
    assert!(
        platform
            .target_writes()
            .iter()
            .any(|(offset, len)| *offset == 0 && *len == 512),
        "表写步骤也必须已执行：{:?}",
        platform.target_writes()
    );
}

// --- 在线 PV 几何（块设备上的 PV 被 dm 持有） --------------------------------

/// 块设备上的 PV 分区现场：被 device-mapper 持有（占用 `Used`）但未挂载。
fn pv_online_snapshot(start: u64, sectors: u64) -> ResizeSnapshot {
    let mut snapshot = online_snapshot(start, sectors);
    let content = ContentKind::Lvm2Pv;
    snapshot.target.kind = TargetKind::BlockDevice;
    // 整盘本身空闲；被 dm 持有的是分区设备，记录在分区级使用事实里。
    snapshot.occupancy = Occupancy::Idle;
    snapshot.online = None;
    snapshot.partition_usage = Some(PartitionUsageFacts::Device {
        number: 1,
        mount: Probe::Known(PartitionMount::NotMounted),
        swap_active: Probe::Known(false),
        occupancy: Probe::Known(Occupancy::Used {
            evidence: "held by device-mapper volumes".to_owned(),
        }),
    });
    if let Some(partition) = snapshot.selected.as_mut() {
        partition.content = content;
    }
    if let TableView::Mbr(view) = &mut snapshot.view {
        view.partitions[0].content = content;
    }
    snapshot.tools = vec![
        (Program::from_kind(ProgramKind::Pvs), true),
        (Program::from_kind(ProgramKind::Pvresize), true),
    ];
    snapshot.lvm = Some(LvmFacts {
        selection: None,
        allocated_end: Ok(0),
    });
    snapshot
}

#[test]
fn pv_online_grow_plans_table_then_kernel_view_then_pv_chain() {
    let snapshot = pv_online_snapshot(2048, 1024);
    let request = resize_request(Some(SizeSpec::Grow), None);
    let diskedit::app::decide::Decision::Execute { plan, .. } =
        diskedit::app::decide::command::resize::decide(&snapshot, &request)
    else {
        panic!("an online PV grow must plan executable steps");
    };
    let kinds: Vec<&StepKind> = plan.steps().iter().map(|step| &step.kind).collect();
    assert!(matches!(kinds[0], StepKind::WriteTable { .. }), "{kinds:?}");
    let StepKind::RefreshKernelView {
        disk,
        partition,
        start_bytes,
        bytes,
    } = kinds[1]
    else {
        panic!("the second step must sync the kernel view: {kinds:?}");
    };
    assert_eq!(disk, &PathBuf::from("/dev/sda"));
    assert_eq!(*partition, 1);
    assert_eq!(*start_bytes, 2048 * 512);
    assert_eq!(*bytes, 6144 * 512);
    let StepKind::LvmGrowChain {
        partition,
        start_bytes,
        old_bytes,
        new_bytes,
        grow_lv,
        ..
    } = kinds[2]
    else {
        panic!("the third step must grow the PV: {kinds:?}");
    };
    assert_eq!(*partition, 1);
    assert_eq!(*start_bytes, 2048 * 512);
    assert_eq!(*old_bytes, 1024 * 512);
    assert_eq!(*new_bytes, 6144 * 512);
    assert!(!*grow_lv);
}

#[test]
fn pv_online_shrink_is_refused() {
    let snapshot = pv_online_snapshot(2048, 1024);
    let request = resize_request(None, Some(2500));
    let diskedit::app::decide::Decision::Refuse(refusal) =
        diskedit::app::decide::command::resize::decide(&snapshot, &request)
    else {
        panic!("the online PV path cannot shrink");
    };
    assert_eq!(exit::exit_of_refusal(&refusal), exit::REFUSED);
}

#[test]
fn pv_online_refuses_move_chunk_and_no_fs() {
    let cases: [fn(&mut ResizeRequest); 3] = [
        |resize| resize.no_fs = true,
        |resize| resize.allow_move = true,
        |resize| resize.chunk = Some(1 << 20),
    ];
    for mutate in cases {
        let snapshot = pv_online_snapshot(2048, 1024);
        let mut resize = resize_command(Some(SizeSpec::Grow), None);
        mutate(&mut resize);
        let request = request_for(resize);
        let diskedit::app::decide::Decision::Refuse(refusal) =
            diskedit::app::decide::command::resize::decide(&snapshot, &request)
        else {
            panic!("the online PV path must refuse this flag");
        };
        assert_eq!(exit::exit_of_refusal(&refusal), exit::REFUSED);
    }
}

const PV_NEW_BYTES: u64 = 6144 * 512;

fn pv_online_execution_plan(bytes: &[u8]) -> diskedit::app::decide::ConfirmedPlan {
    let table_region = Region::sized(0, 512).expect("表区区间可构造");
    let table = Step::new(
        StepKind::WriteTable {
            intent: diskedit::app::decide::TableWriteIntent::Edit,
            format: TableFormat::Mbr,
            segment_size: 512,
            stamp: image_stamp(bytes),
            segments: vec![TableSegment {
                region: table_region,
                bytes: vec![0xAA; 512],
            }],
        },
        vec![table_region],
    );
    let refresh = Step::new(
        StepKind::RefreshKernelView {
            disk: PathBuf::from("/dev/sda"),
            partition: 1,
            start_bytes: 2048 * 512,
            bytes: PV_NEW_BYTES,
        },
        Vec::new(),
    );
    let lvm_region = Region::sized(2048 * 512, PV_NEW_BYTES).expect("PV 区间可构造");
    let lvm = Step::new(
        StepKind::LvmGrowChain {
            partition: 1,
            start_bytes: 2048 * 512,
            old_bytes: 1024 * 512,
            new_bytes: PV_NEW_BYTES,
            grow_lv: false,
            lv: None,
        },
        vec![lvm_region],
    );
    let plan = Plan::write(
        vec![table, refresh, lvm],
        IDENTITY.try_strong().expect("强身份"),
        image_stamp(bytes),
    )
    .expect("在线 PV 计划可构造");
    let current = Observation::known(IDENTITY, Source::new("test"), Generation::FIRST);
    confirm(plan, true, &current).expect("计划可确认")
}

#[test]
fn pv_online_runs_the_pv_chain_only_after_the_kernel_view() {
    let bytes = vec![0u8; DISK_BYTES as usize];
    // 写前读一次 PV 报表（吸收判据看增量），Pvresize 随后失败：表与内核视图
    // 已成，PV 链失败应归档为待恢复。
    let pvs_row = "/dev/sda1|3145728|2097152|1048576|1|0\n";
    let platform = LivePlatform::new_block(
        bytes.clone(),
        vec![
            Call::Exits(Some(0), pvs_row.to_string()),
            Call::Exits(Some(1), String::new()),
        ],
    );
    let plan = pv_online_execution_plan(&bytes);
    let outcome = resize::run_pv_online(&platform, &plan);
    assert_eq!(platform.live_calls(), vec![(1, 2048 * 512, PV_NEW_BYTES)]);
    assert_eq!(
        platform.calls(),
        vec![
            Program::from_kind(ProgramKind::Pvs),
            Program::from_kind(ProgramKind::Pvresize)
        ],
        "PV 链（含写前读数）在内核同步之后才跑"
    );
    assert_eq!(outcome.state(), ExecutionState::NeedsRecovery);
    assert_eq!(exit::exit_of(&outcome), exit::PARTIAL);
}

#[test]
fn pv_online_without_kernel_sync_skips_the_pv_chain() {
    let bytes = vec![0u8; DISK_BYTES as usize];
    let platform = LivePlatform::new_block(bytes.clone(), Vec::new());
    *platform.live_result.lock().unwrap() = Err("EPERM".to_owned());
    let plan = pv_online_execution_plan(&bytes);
    let outcome = resize::run_pv_online(&platform, &plan);
    assert_eq!(platform.live_calls(), vec![(1, 2048 * 512, PV_NEW_BYTES)]);
    assert!(platform.calls().is_empty(), "内核视图未同步时不能动 PV");
    assert_eq!(outcome.state(), ExecutionState::CommittedUnsynced);
    assert_eq!(exit::exit_of(&outcome), exit::PARTIAL);
}

// --- 三态占用：Unknown 一律拒绝，确定空闲仍放行 -------------------------------

/// 块设备上的离线分区现场：整盘空闲，分区级使用事实可逐项改写。
fn block_partition_snapshot(start: u64, sectors: u64) -> ResizeSnapshot {
    let mut snapshot = online_snapshot(start, sectors);
    snapshot.target.kind = TargetKind::BlockDevice;
    snapshot.online = None;
    snapshot.occupancy = Occupancy::Idle;
    snapshot.partition_usage = Some(PartitionUsageFacts::Device {
        number: 1,
        mount: Probe::Known(PartitionMount::NotMounted),
        swap_active: Probe::Known(false),
        occupancy: Probe::Known(Occupancy::Idle),
    });
    snapshot
}

fn refuse_of(snapshot: &ResizeSnapshot) -> Refusal {
    let decision = diskedit::app::decide::command::resize::decide(
        snapshot,
        &resize_request(Some(SizeSpec::Grow), None),
    );
    let diskedit::app::decide::Decision::Refuse(refusal) = decision else {
        panic!("未知/占用必须拒绝：{decision:?}");
    };
    refusal
}

#[test]
fn an_unknown_partition_mount_is_refused() {
    let mut snapshot = block_partition_snapshot(2048, 1024);
    if let Some(PartitionUsageFacts::Device { mount, .. }) = snapshot.partition_usage.as_mut() {
        *mount = Probe::Unknown {
            why: "permission denied".to_owned(),
        };
    }
    assert!(matches!(
        refuse_of(&snapshot),
        Refusal::OccupancyUnknown { .. }
    ));
}

#[test]
fn an_unknown_active_swap_state_is_refused() {
    let mut snapshot = block_partition_snapshot(2048, 1024);
    if let Some(PartitionUsageFacts::Device { swap_active, .. }) = snapshot.partition_usage.as_mut()
    {
        *swap_active = Probe::Unknown {
            why: "cannot read /proc/swaps".to_owned(),
        };
    }
    assert!(matches!(
        refuse_of(&snapshot),
        Refusal::OccupancyUnknown { .. }
    ));
}

#[test]
fn an_unknown_pv_usage_is_refused() {
    let mut snapshot = block_partition_snapshot(2048, 1024);
    let content = ContentKind::Lvm2Pv;
    if let Some(partition) = snapshot.selected.as_mut() {
        partition.content = content;
    }
    if let Some(PartitionUsageFacts::Device { occupancy, .. }) = snapshot.partition_usage.as_mut() {
        *occupancy = Probe::Unknown {
            why: "cannot read the holders".to_owned(),
        };
    }
    assert!(matches!(
        refuse_of(&snapshot),
        Refusal::OccupancyUnknown { .. }
    ));
}

#[test]
fn a_definitely_idle_partition_still_resizes() {
    let snapshot = block_partition_snapshot(2048, 1024);
    let decision = diskedit::app::decide::command::resize::decide(
        &snapshot,
        &resize_request(Some(SizeSpec::Grow), None),
    );
    assert!(
        matches!(decision, diskedit::app::decide::Decision::Execute { .. }),
        "确定空闲必须放行：{decision:?}"
    );
}

#[test]
fn a_definitely_held_partition_is_refused() {
    let mut snapshot = block_partition_snapshot(2048, 1024);
    if let Some(PartitionUsageFacts::Device { occupancy, .. }) = snapshot.partition_usage.as_mut() {
        *occupancy = Probe::Known(Occupancy::Used {
            evidence: "held by dm-0".to_owned(),
        });
    }
    assert!(matches!(refuse_of(&snapshot), Refusal::Occupied { .. }));
}
