//! 在线扩容：挂载点形态的执行路径、工具结局三态与回读先后。
//!
//! 这些用例用内存宿主驱动真实执行器，不挂载任何设备；真实挂载与来宾里的扩容由
//! `tests/carrier.rs` 在具备 QEMU 与 bundle 时执行。

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use diskedit::app::decide::plan::step::TableSegment;
use diskedit::app::decide::{Decision, Plan, Refusal, Report, Step, StepKind, confirm};
use diskedit::app::execute::{ExecutionState, FailureKind, filesystem, resize};
use diskedit::app::observe::records::RecordState;
use diskedit::app::observe::resize::{LvmFacts, OnlineFacts, ResizeSnapshot};
use diskedit::app::observe::table::{MbrView, PartitionView, TableView};
use diskedit::app::observe::{
    Command, ContentSize, MinimumSizeError, PartitionSelector, PartitionUsageFacts, PriorRecord,
    PriorState, Probe, Request, ResizeRequest, SizeSpec, TableFacts, TableFormat, TargetFacts,
    TargetSpec,
};
use diskedit::app::report::exit;
use diskedit::platform::{
    Carrier, IndeterminateReason, LoopBinding, MountFacts, MountedFacts, Occupancy, OnlineReport,
    OnlineRequest, PartitionMount, Platform, PlatformError, PlatformResult, RecordEntry, StateLock,
    TargetHandle, TargetKind, ToolOutcome, ToolRun,
};
use diskedit_core::evidence::{Observation, Source};
use diskedit_core::fingerprint::Fingerprint;
use diskedit_core::fs::{ContentKind, FsKind, Program, ProgramKind};
use diskedit_core::record::decode;
use diskedit_core::region::Region;
use diskedit_core::table::TableSnapshot;

mod support;

const IDENTITY: Fingerprint = Fingerprint::strong([0x11; 32]);

struct Lock;
impl StateLock for Lock {}

/// 一次外部工具调用：启动并以给定退出码结束。
#[derive(Clone)]
enum Call {
    Exits(Option<i32>, String),
}

/// 将 `Option<i32>` 退出码转换为工具成功、失败或结局不确定三态。
fn tool_outcome(code: Option<i32>) -> ToolOutcome {
    match code {
        Some(0) => ToolOutcome::Succeeded,
        Some(code) => ToolOutcome::Failed(code),
        None => ToolOutcome::Indeterminate(IndeterminateReason::Signaled),
    }
}

type KernelGeometry = Option<Result<Option<(u64, u64)>, String>>;

struct Fake {
    calls: Mutex<Vec<Program>>,
    kernel: Mutex<KernelGeometry>,
    image: Arc<Mutex<Vec<u8>>>,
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
    /// 目标屏障、完成帧、提交帧与删除记录的次序。
    durability_events: Arc<Mutex<Vec<&'static str>>>,
    barrier_failures: Arc<Mutex<usize>>,
}

impl Fake {
    fn new(replies: Vec<Call>) -> Self {
        Self {
            calls: Mutex::new(Vec::new()),
            kernel: Mutex::new(None),
            image: Arc::new(Mutex::new(Vec::new())),
            replies: Mutex::new(replies.into()),
            carrier: Mutex::new(None),
            carrier_calls: Mutex::new(0),
            native: true,
            kind: TargetKind::Other,
            files: Mutex::new(BTreeMap::new()),
            records_at_tool: Mutex::new(Vec::new()),
            finished_record: Mutex::new(None),
            durability_events: Arc::new(Mutex::new(Vec::new())),
            barrier_failures: Arc::new(Mutex::new(0)),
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

    fn fail_next_barrier(&self) {
        *self.barrier_failures.lock().unwrap() += 1;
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

    fn list_record_entries(
        &self,
        _root: &Path,
        _name: &str,
    ) -> PlatformResult<diskedit::platform::RecordListing> {
        Ok(Vec::new().into())
    }

    fn read_record(&self, path: &Path) -> PlatformResult<RecordEntry> {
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
        if let Ok(decoded) = decode(bytes) {
            let event = match decoded.frames.last().map(|frame| frame.kind) {
                Some(diskedit_core::record::FrameKind::Progress) => "completion-record",
                Some(diskedit_core::record::FrameKind::Committed) => "commit-record",
                _ => "earlier-record",
            };
            self.durability_events.lock().unwrap().push(event);
        }
        self.files
            .lock()
            .unwrap()
            .insert(path.to_path_buf(), bytes.to_vec());
        Ok(())
    }

    fn remove_record(&self, path: &Path) -> PlatformResult<()> {
        self.durability_events.lock().unwrap().push("record-remove");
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
    ) -> diskedit::platform::Launched<ToolRun> {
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
            Call::Exits(code, stdout) => diskedit::platform::Launched::Started(ToolRun {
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

struct DurabilityHandle {
    events: Arc<Mutex<Vec<&'static str>>>,
    failures: Arc<Mutex<usize>>,
}

impl TargetHandle for DurabilityHandle {
    fn path(&self) -> &Path {
        Path::new("memory")
    }

    fn len(&self) -> u64 {
        64 << 20
    }

    fn kind(&self) -> TargetKind {
        TargetKind::File
    }

    fn sector_size(&self) -> Option<u64> {
        Some(512)
    }

    fn raw_fd(&self) -> Option<i32> {
        None
    }

    fn read_at(&self, _offset: u64, _buf: &mut [u8]) -> PlatformResult<usize> {
        Err(PlatformError::not_supported("durability-only handle"))
    }

    fn write_at(&mut self, _offset: u64, _buf: &[u8]) -> PlatformResult<usize> {
        Err(PlatformError::not_supported("durability-only handle"))
    }

    fn barrier(&mut self) -> PlatformResult<()> {
        {
            let mut remaining = self.failures.lock().unwrap();
            if *remaining > 0 {
                *remaining -= 1;
                return Err(PlatformError::parse("injected online barrier failure"));
            }
        }
        self.events.lock().unwrap().push("target-barrier");
        Ok(())
    }

    fn refresh_partitions(&mut self) -> PlatformResult<()> {
        Ok(())
    }
}

impl diskedit::platform::TargetIo for Fake {
    fn open_target(&self, _path: &Path) -> PlatformResult<Box<dyn TargetHandle>> {
        Ok(Box::new(DurabilityHandle {
            events: Arc::clone(&self.durability_events),
            failures: Arc::clone(&self.barrier_failures),
        }))
    }

    fn open_target_read_only(&self, _path: &Path) -> PlatformResult<Box<dyn TargetHandle>> {
        // 只读句柄提供磁盘的扇区与表字节；在线扩容经载体交接时宿主据此填写请求。
        Ok(Box::new(MemHandle {
            bytes: Arc::clone(&self.image),
            writes: Arc::new(Mutex::new(Vec::new())),
            refresh_ok: Arc::new(Mutex::new(true)),
            barrier_calls: Arc::new(Mutex::new(0)),
            fail_barrier_at: Arc::new(Mutex::new(0)),
            kind: TargetKind::File,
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

    fn partition_node_probe(&self, _path: &Path) -> PlatformResult<bool> {
        Ok(false)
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

    fn occupancy_attached_to(
        &self,
        _path: &Path,
        _handle: &dyn diskedit::platform::TargetHandle,
        _request: diskedit::platform::OccupancyRequest,
    ) -> PlatformResult<Occupancy> {
        Ok(Occupancy::Idle)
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

impl diskedit::platform::MountControl for Fake {
    fn filesystem_ready(&self, _path: &std::path::Path) -> bool {
        false
    }

    fn mount_facts(&self, _path: &Path) -> PlatformResult<MountFacts> {
        Ok(MountFacts::Mounted(MountedFacts::new(
            PathBuf::from("/mnt"),
            PathBuf::from("/dev/sda1"),
            PathBuf::from("/dev/sda"),
            1,
        )))
    }

    fn device_mount_point(&self, _device: &Path) -> PlatformResult<Option<PathBuf>> {
        Ok(Some(PathBuf::from("/mnt")))
    }

    fn verify_online_mount_device(
        &self,
        _facts: &diskedit::platform::MountedFacts,
        _disk_rdev: Option<u64>,
    ) -> PlatformResult<()> {
        Ok(())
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

    fn kernel_partition(
        &self,
        _disk: &Path,
        _partition: u32,
    ) -> PlatformResult<Option<(u64, u64)>> {
        match self.kernel.lock().unwrap().clone() {
            Some(Ok(geometry)) => Ok(geometry),
            Some(Err(why)) => Err(PlatformError::not_supported(why)),
            // 未显式设置内核几何的用例使用 0..64 MiB 的默认区间；验证内核视图滞后
            // 或不可读的用例会显式覆盖该默认值。
            None => Ok(Some((0, 64 << 20))),
        }
    }

    fn kernel_partitions(&self, _disk: &Path) -> PlatformResult<Vec<u32>> {
        Err(PlatformError::not_supported(
            "this test host cannot enumerate kernel partitions",
        ))
    }

    fn bind_loop(
        &self,
        _path: &Path,
        _offset: u64,
        _len: u64,
    ) -> diskedit::platform::Launched<diskedit::platform::LoopBindOutcome> {
        diskedit::platform::Launched::Unstarted(PlatformError::not_supported(
            "no loop device in this test",
        ))
    }

    fn release_loop(&self, _binding: diskedit::platform::LoopBinding) -> PlatformResult<()> {
        Err(PlatformError::not_supported("no loop device in this test"))
    }

    fn verify_loop_binding(
        &self,
        _binding: &LoopBinding,
        _target: &Path,
        _expected_target: Fingerprint,
        _offset: u64,
        _len: u64,
    ) -> PlatformResult<()> {
        Err(PlatformError::not_supported(
            "no loop verification in this test",
        ))
    }

    fn open_verified_partition(
        &self,
        _disk: &Path,
        _expected_disk_rdev: Option<u64>,
        _partition: u32,
        _start: u64,
        _len: u64,
    ) -> PlatformResult<PathBuf> {
        Err(PlatformError::not_supported(
            "no partition verification in this test",
        ))
    }

    fn partition_device(&self, _disk: &Path, _number: u32) -> PlatformResult<PathBuf> {
        Err(PlatformError::not_supported("no partitions in this test"))
    }
}

impl diskedit::platform::HostEnvironment for Fake {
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
}

impl diskedit::platform::PlatformRole for Fake {}

impl Platform for Fake {}

struct ReportCarrier {
    report: OnlineReport,
}

impl Carrier for ReportCarrier {
    fn online_grow(
        &self,
        _request: &OnlineRequest,
    ) -> diskedit::platform::Launched<PlatformResult<OnlineReport>> {
        diskedit::platform::Launched::Started(Ok(self.report.clone()))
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
        support::write_context::for_stamp(image_stamp(&[])),
    )
    .expect("在线计划可构造");
    let current = Observation::known(IDENTITY, Source::new("test"));
    confirm(plan, true, &current).expect("计划可确认")
}

fn independent_online_grow_plan(bytes: &[u8], len: u64) -> diskedit::app::decide::ConfirmedPlan {
    let step = Step::new(
        StepKind::GrowFilesystemOnline {
            mount_point: PathBuf::from("/mnt"),
            device: PathBuf::from("/dev/sda1"),
            disk: PathBuf::from("/dev/sda"),
            partition: 1,
            filesystem: FsKind::Ext,
            bytes: len,
        },
        vec![Region::sized(2048 * 512, len).expect("在线分区区间")],
    );
    let geometry = vec![diskedit::app::decide::plan::model::PartitionGeometry {
        number: 1,
        start_lba: 2048,
        sectors: len / 512,
    }];
    let context = diskedit::app::decide::WriteContext::new(
        image_stamp(bytes),
        support::write_context::idle_occupancy(),
        diskedit::app::decide::GeometryExpectation::Compare(512, geometry),
    );
    let plan = Plan::write(vec![step], IDENTITY.try_strong().expect("强身份"), context)
        .expect("独立 fs-only 在线计划可构造");
    confirm(
        plan,
        true,
        &Observation::known(IDENTITY, Source::new("test")),
    )
    .expect("计划可确认")
}

fn independent_online_image() -> Vec<u8> {
    let mut bytes = vec![0u8; DISK_BYTES as usize];
    bytes[..512].copy_from_slice(&mbr_lba0(2048, 6144));
    bytes
}

#[test]
fn independent_online_grow_refuses_stale_or_unreadable_kernel_before_intent_and_tools() {
    let bytes = independent_online_image();
    let len = 6144 * 512;
    for kernel in [
        Some(Ok(Some((2048 * 512, 1024 * 512)))),
        Some(Err("injected kernel read failure".to_owned())),
    ] {
        let mut fake = Fake::new(Vec::new());
        fake.image = Arc::new(Mutex::new(bytes.clone()));
        *fake.kernel.lock().unwrap() = kernel;
        let plan = independent_online_grow_plan(&bytes, len);

        let outcome = filesystem::run_online(&fake, &plan);
        assert_eq!(
            outcome.state(),
            ExecutionState::Unwritten,
            "独立 fs-only 未写表、未接手记录，不得误报 CommittedUnsynced：reason={:?}",
            outcome.reason()
        );
        assert_eq!(exit::exit_of(&outcome), exit::REFUSED);
        let reason = outcome.reason().expect("拒绝原因");
        assert!(
            reason.contains("current table and kernel geometry disagree")
                && reason.contains("synchronize the kernel partition view")
                && !reason.contains("the table is committed")
                && !reason.contains("the partition table is committed")
                && !reason.contains("post-table"),
            "{reason}"
        );
        assert!(
            fake.calls().is_empty(),
            "内核视图滞后或不可读时不得启动 FS 工具"
        );
        for bytes in fake.files.lock().unwrap().values() {
            let record = decode(bytes).expect("测试记录应可解码");
            assert!(
                record
                    .frames
                    .iter()
                    .all(|frame| frame.kind != diskedit_core::record::FrameKind::Intent),
                "内核闸失败后不得留下新的 Intent 帧：{record:?}"
            );
        }
        assert!(
            !fake
                .durability_events
                .lock()
                .unwrap()
                .contains(&"earlier-record"),
            "内核闸必须先于不可逆 Intent：{:?}",
            fake.durability_events.lock().unwrap()
        );
    }
}

#[test]
fn a_single_step_pending_record_cannot_pretend_to_prove_an_earlier_table_commit() {
    let bytes = satisfied_ext_image(2048);
    let target_bytes = 2048 * 512;
    let mut snapshot = online_snapshot(2048, 2048);
    snapshot.content_size = Some(Ok(ContentSize::Filesystem {
        bytes: 1024 * 512,
        unit: 4096,
    }));
    snapshot.kernel_partition = Some(Ok(Some((2048 * 512, target_bytes))));

    // 单步在线内容计划的原始摘要与阶段摘要可以相同；该事实只授权继续剩余内容
    // 阶段，不能证明更早的表提交。
    let step = Step::new(
        StepKind::GrowFilesystemOnline {
            mount_point: PathBuf::from("/mnt"),
            device: PathBuf::from("/dev/sda1"),
            disk: PathBuf::from("/dev/sda"),
            partition: 1,
            filesystem: FsKind::Ext,
            bytes: target_bytes,
        },
        vec![Region::sized(2048 * 512, target_bytes).expect("在线区间")],
    );
    let stage = diskedit::app::decide::plan::digest::request_digest(
        Some(IDENTITY),
        std::slice::from_ref(&step),
    );
    let intent = diskedit::app::recovery::bind_stage_intent_parts(
        b"online-filesystem-resize\ndirection=grow\n",
        stage,
        stage,
        0,
    );
    let record = diskedit_core::record::encode(
        &diskedit_core::record::RecordBody {
            target: IDENTITY,
            length_generation: diskedit_core::record::length_generation(bytes.len() as u64),
            plan_digest: stage,
        },
        &[diskedit_core::record::Frame {
            seq: 0,
            kind: diskedit_core::record::FrameKind::Intent,
            completed: false,
            irreversible: true,
            intent: intent.clone(),
            regions: Vec::new(),
        }],
    )
    .expect("pending 记录可编码");
    snapshot.prior = pending_content_record(IDENTITY, stage, &intent);
    snapshot.record.file = Some(record_path());
    snapshot.record.bytes = Some(record.clone());
    diskedit::app::decide::admit_prior_plan_with_stage(
        &snapshot.prior,
        stage,
        Some(IDENTITY),
        Some(stage),
        Some(stage),
        || "test-record".to_owned(),
    )
    .expect("手工计算的 original=stage 记录应满足公开阶段准入");

    let decision = diskedit::app::decide::command::resize::decide(
        &snapshot,
        &resize_request(None, Some(4095)),
    );
    let diskedit::app::decide::Decision::Execute { plan, .. } = decision else {
        panic!("单步 pending+stage 应通过真实 resize 授权：{decision:?}");
    };
    assert_eq!(plan.steps().len(), 1);
    assert!(
        matches!(plan.steps()[0].kind, StepKind::GrowFilesystemOnline { .. }),
        "{:?}",
        plan.steps()
    );
    assert_eq!(plan.request_digest(), stage);
    let plan = confirm(
        plan,
        true,
        &Observation::known(IDENTITY, Source::new("test")),
    )
    .expect("计划可确认");

    let mut fake = Fake::new(Vec::new());
    fake.image = Arc::new(Mutex::new(bytes.clone()));
    *fake.kernel.lock().unwrap() = Some(Ok(Some((2048 * 512, 1024 * 512))));
    fake.files.lock().unwrap().insert(record_path(), record);

    let outcome = filesystem::run_online(&fake, &plan);
    assert_eq!(
        outcome.state(),
        ExecutionState::NeedsRecovery,
        "continued=true 只能按现有记录恢复，不得猜成 CommittedUnsynced：{:?}",
        outcome.reason()
    );
    assert_eq!(exit::exit_of(&outcome), exit::PARTIAL);
    let reason = outcome.reason().expect("NeedsRecovery 原因");
    assert!(
        reason.contains("current table and kernel geometry disagree")
            && reason.contains("follow the existing recovery record")
            && !reason.contains("the partition table was committed by this execution")
            && !reason.contains("post-table")
            && !reason.contains("the table is committed"),
        "{reason}"
    );
    assert!(fake.calls().is_empty(), "内核 gate 必须先于 FS 工具");
}

#[test]
fn independent_online_grow_with_matching_kernel_geometry_starts_the_tool() {
    let bytes = independent_online_image();
    let len = 6144 * 512;
    let mut fake = Fake::new(vec![
        Call::Exits(Some(0), String::new()),
        Call::Exits(Some(0), geometry(6144 * 512 / 1024, 1024)),
    ]);
    fake.image = Arc::new(Mutex::new(bytes.clone()));
    *fake.kernel.lock().unwrap() = Some(Ok(Some((2048 * 512, len))));
    let plan = independent_online_grow_plan(&bytes, len);

    let outcome = filesystem::run_online(&fake, &plan);
    assert_eq!(
        outcome.state(),
        ExecutionState::Committed,
        "reason={:?}",
        outcome.reason()
    );
    assert_eq!(fake.calls().len(), 2, "扩容与尺寸回读均应执行");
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
        Plan::write(
            vec![step.clone()],
            IDENTITY.try_strong().expect("强身份"),
            support::write_context::for_stamp([0; 32]),
        ),
        Err(Refusal::PlanWriteStepWithoutRegion)
    ));
    assert!(matches!(
        Plan::write(
            vec![step],
            IDENTITY.try_strong().expect("强身份"),
            support::write_context::for_stamp([0; 32]),
        ),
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
fn online_completion_and_commit_frames_follow_the_target_barrier() {
    let fake = Fake::new(vec![
        Call::Exits(Some(0), String::new()),
        Call::Exits(Some(0), geometry(65536, 1024)),
    ]);
    let outcome = filesystem::run_online(&fake, &plan());
    assert_eq!(outcome.state(), ExecutionState::Committed);
    let events = fake.durability_events.lock().unwrap();
    let barrier = events
        .iter()
        .position(|event| *event == "target-barrier")
        .expect("在线工具成功后必须同步目标");
    for later in ["completion-record", "commit-record", "record-remove"] {
        let at = events
            .iter()
            .position(|event| *event == later)
            .unwrap_or_else(|| panic!("缺少 {later}：{events:?}"));
        assert!(barrier < at, "{later} 早于目标 barrier：{events:?}");
    }
}

#[test]
fn an_online_barrier_failure_leaves_no_completion_frame() {
    let fake = Fake::new(vec![
        Call::Exits(Some(0), String::new()),
        Call::Exits(Some(0), geometry(65536, 1024)),
    ]);
    fake.fail_next_barrier();
    let outcome = filesystem::run_online(&fake, &plan());
    assert_eq!(outcome.state(), ExecutionState::NeedsRecovery);
    let events = fake.durability_events.lock().unwrap();
    assert!(!events.contains(&"completion-record"), "{events:?}");
    assert!(!events.contains(&"commit-record"), "{events:?}");
    assert!(!events.contains(&"record-remove"), "{events:?}");
    let record = fake.remaining_record().expect("意图记录应保留");
    let decoded = decode(&record).expect("记录应可解码");
    assert!(decoded.frames.iter().all(|frame| !frame.completed));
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
    fake.replies
        .lock()
        .unwrap()
        .push_back(Call::Exits(Some(0), geometry(65536, 1024)));
    let outcome = filesystem::run_online(&fake, &plan());
    assert_eq!(outcome.state(), ExecutionState::Committed);
    assert_eq!(fake.carrier_calls(), 1);
}

#[test]
fn a_carrier_reply_the_host_readback_contradicts_is_not_committed() {
    let fake = Fake::with_carrier(OnlineReport {
        blocks: Some(65536),
        block_size: Some(1024),
    });
    // 宿主读回的真实几何比 guest 自报短：不得凭 guest 帧报告完成。
    fake.replies
        .lock()
        .unwrap()
        .push_back(Call::Exits(Some(0), geometry(16384, 1024)));
    let outcome = filesystem::run_online(&fake, &plan());
    assert_eq!(
        outcome.state(),
        ExecutionState::NeedsRecovery,
        "宿主独立读回不达标时必须按待恢复失败报告：{:?}",
        outcome.reason()
    );
    assert_eq!(exit::exit_of(&outcome), exit::PARTIAL);
}

#[test]
fn a_carrier_reply_without_host_readback_is_not_committed() {
    let fake = Fake::with_carrier(OnlineReport {
        blocks: Some(65536),
        block_size: Some(1024),
    });
    // Fake 的探针默认成功但输出为空：宿主无法解析独立读回，不得报告完成。
    let outcome = filesystem::run_online(&fake, &plan());
    assert_eq!(
        outcome.state(),
        ExecutionState::NeedsRecovery,
        "宿主没有独立读回证据时不得报告完成：{:?}",
        outcome.reason()
    );
    assert_eq!(exit::exit_of(&outcome), exit::PARTIAL);
}

#[test]
fn a_carrier_reply_that_differs_from_the_host_readback_pair_is_not_committed() {
    let fake = Fake::with_carrier(OnlineReport {
        blocks: Some(65536),
        block_size: Some(1024),
    });
    // 总量相同但块数/块大小与宿主读回不一致：不能把两套几何当作同一事实。
    fake.replies
        .lock()
        .unwrap()
        .push_back(Call::Exits(Some(0), geometry(32768, 2048)));
    let outcome = filesystem::run_online(&fake, &plan());
    assert_eq!(
        outcome.state(),
        ExecutionState::NeedsRecovery,
        "guest 自报几何与宿主读回不一致时不得报告完成：{:?}",
        outcome.reason()
    );
    assert_eq!(exit::exit_of(&outcome), exit::PARTIAL);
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
            geometry: diskedit::app::observe::GeometryContext::fixed(
                512,
                diskedit::app::observe::SectorSource::ImageDefault,
            )
            .expect("测试扇区应合法"),
            identity: Some(IDENTITY),
            is_partition_node: Some(false),
        },
        occupancy: Occupancy::Idle,
        record: absent_record(),
        prior: PriorState::Absent,
        view: TableView::Mbr(MbrView {
            sector_size: 512,
            partitions: vec![partition.clone()],
            damage: None,
            stamp_regions: vec![Region::sized(0, 512).expect("主引导扇区")],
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
        pre_write_stamp: TableSnapshot::from_digest([0; 32], Vec::new()),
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
        kernel_partition: None,
        content_size: None,
        partition_usage: None,
        table_partitions: Probe::Known(Vec::new()),
        relocation_usage: Vec::new(),
        min_bytes: None,
        carrier: diskedit::app::observe::CarrierStatus::Absent,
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

fn assert_table_edit(decision: Decision, expected_fragment: &str) {
    let Decision::Refuse(Refusal::TableEdit { why }) = decision else {
        panic!("应为 TableEdit 拒绝：{decision:?}");
    };
    assert!(why.contains(expected_fragment), "{why}");
}

fn resize_request(size: Option<SizeSpec>, end: Option<u64>) -> Request {
    request_for(resize_command(size, end))
}

/// 已提交到 LBA 4095 的 ext 分区；请求 `--end 4095` 时表几何已经满足。
fn satisfied_ext_snapshot(content_bytes: u64) -> ResizeSnapshot {
    let mut snapshot = offline_ext_snapshot(2048, 2048);
    snapshot.content_size = Some(Ok(diskedit::app::observe::ContentSize::Filesystem {
        bytes: content_bytes,
        unit: 4096,
    }));
    snapshot
}

fn satisfied_online_ext_snapshot(content_bytes: u64) -> ResizeSnapshot {
    let target_bytes = 2048 * 512;
    let mut snapshot = online_snapshot(2048, 2048);
    snapshot.content_size = Some(Ok(ContentSize::Filesystem {
        bytes: content_bytes,
        unit: 4096,
    }));
    snapshot.kernel_partition = Some(Ok(Some((2048 * 512, target_bytes))));
    snapshot
}

#[test]
fn rerun_after_table_commit_plans_only_the_remaining_filesystem_grow() {
    let target_bytes = 2048 * 512;
    for request in [
        resize_request(None, Some(4095)),
        resize_request(Some(SizeSpec::Absolute(target_bytes)), None),
    ] {
        let snapshot = satisfied_ext_snapshot(1024 * 512);
        let decision = diskedit::app::decide::command::resize::decide(&snapshot, &request);
        let diskedit::app::decide::Decision::Execute { plan, note } = decision else {
            panic!("显式 END/SIZE 达标而 FS 仍旧时应只补内容阶段：{decision:?}");
        };
        assert_eq!(
            plan.steps().len(),
            1,
            "不得再构造 WriteTable：{:?}",
            plan.steps()
        );
        assert!(
            matches!(
                &plan.steps()[0].kind,
                StepKind::GrowFilesystem {
                    partition: 1,
                    bytes: actual_bytes,
                    ..
                } if *actual_bytes == target_bytes
            ),
            "{:?}",
            plan.steps()
        );
        assert!(
            note.contains("partition table already at requested geometry"),
            "{note}"
        );
    }
}

fn attach_record_bytes(snapshot: &mut ResizeSnapshot) {
    snapshot.record.file = Some(PathBuf::from("/state/images/pending/record"));
    snapshot.record.bytes = Some(b"pending-record-bytes".to_vec());
}

fn pending_content_record(target: Fingerprint, digest: [u8; 32], intent: &[u8]) -> PriorState {
    PriorState::Present(PriorRecord {
        target,
        plan_digest: digest,
        pending: true,
        intent: Some(intent.to_vec()),
        table_preimage: false,
        create_intent: false,
        relocation_chunk: None,
    })
}

fn fs_remaining_step(partition: u32, start_bytes: u64, bytes: u64) -> Step {
    Step::new(
        StepKind::GrowFilesystem {
            partition,
            filesystem: FsKind::Ext,
            bytes,
        },
        vec![Region::sized(start_bytes, bytes).expect("FS 区间")],
    )
}

fn bound_fs_intent(step: &Step) -> Vec<u8> {
    bound_fs_intent_for_original(step, [0xD; 32])
}

fn bound_fs_intent_for_original(step: &Step, original: [u8; 32]) -> Vec<u8> {
    let digest = diskedit::app::decide::plan::digest::request_digest(
        Some(IDENTITY),
        std::slice::from_ref(step),
    );
    diskedit::app::recovery::bind_stage_intent_parts(b"filesystem", digest, original, 0)
}

fn online_fs_remaining_step(bytes: u64) -> Step {
    Step::new(
        StepKind::GrowFilesystemOnline {
            mount_point: PathBuf::from("/mnt"),
            device: PathBuf::from("/dev/sda1"),
            disk: PathBuf::from("/dev/sda"),
            partition: 1,
            filesystem: FsKind::Ext,
            bytes,
        },
        vec![Region::sized(2048 * 512, bytes).expect("在线 FS 区间")],
    )
}

fn bound_online_fs_intent(step: &Step, original: [u8; 32]) -> Vec<u8> {
    diskedit::app::recovery::bind_stage_intent_parts(
        b"online-filesystem-resize\ndirection=grow\n",
        stage_digest(step),
        original,
        0,
    )
}

#[test]
fn rerun_after_table_commit_adopts_only_a_matching_stage_digest() {
    let target_bytes = 2048 * 512;
    let original_digest = [0xD; 32];
    let step = fs_remaining_step(1, 2048 * 512, target_bytes);
    let current_digest = diskedit::app::decide::plan::digest::request_digest(
        Some(IDENTITY),
        std::slice::from_ref(&step),
    );
    assert_ne!(current_digest, original_digest);
    let mut snapshot = satisfied_ext_snapshot(1024 * 512);
    snapshot.prior = pending_content_record(IDENTITY, original_digest, &bound_fs_intent(&step));
    attach_record_bytes(&mut snapshot);

    let decision = diskedit::app::decide::command::resize::decide(
        &snapshot,
        &resize_request(None, Some(4095)),
    );
    let diskedit::app::decide::Decision::Execute { plan, .. } = decision else {
        panic!("同目标、pending、同一步骤附件的剩余阶段应通过：{decision:?}");
    };
    assert_eq!(plan.request_digest(), current_digest);
    assert_ne!(plan.request_digest(), original_digest);
    assert!(plan.digest_is_current());
}

#[test]
fn online_content_resume_preview_and_execute_adopt_the_same_online_stage_intent() {
    let target_bytes = 2048 * 512;
    let original_digest = [0xD; 32];
    let step = online_fs_remaining_step(target_bytes);
    let intent = bound_online_fs_intent(&step, original_digest);

    for dry_run in [false, true] {
        let mut snapshot = satisfied_online_ext_snapshot(1024 * 512);
        snapshot.prior = pending_content_record(IDENTITY, original_digest, &intent);
        attach_record_bytes(&mut snapshot);
        let mut resize = resize_command(None, Some(4095));
        resize.dry_run = dry_run;
        let decision =
            diskedit::app::decide::command::resize::decide(&snapshot, &request_for(resize));

        if dry_run {
            let Decision::Report {
                report: Report::Resize(preview),
                ..
            } = decision
            else {
                panic!("匹配在线 intent 的预览不得 RecordConflict：{decision:?}");
            };
            assert!(preview.grow);
            continue;
        }

        let Decision::Execute { plan, .. } = decision else {
            panic!("匹配在线 intent 的正式续跑应通过：{decision:?}");
        };
        assert_eq!(plan.steps().len(), 1, "{:?}", plan.steps());
        assert!(
            matches!(
                &plan.steps()[0].kind,
                StepKind::GrowFilesystemOnline {
                    partition: 1,
                    bytes: actual_bytes,
                    ..
                } if *actual_bytes == target_bytes
            ),
            "正式步骤必须与预览使用同一在线阶段：{:?}",
            plan.steps()
        );
        assert_eq!(plan.request_digest(), stage_digest(&step));
    }
}

#[test]
fn online_content_resume_plans_with_a_verified_carrier_when_offline_tools_are_absent() {
    let target_bytes = 2048 * 512;
    let original_digest = [0xD; 32];
    let step = online_fs_remaining_step(target_bytes);
    let intent = bound_online_fs_intent(&step, original_digest);
    let mut snapshot = satisfied_online_ext_snapshot(1024 * 512);
    snapshot.tools = vec![
        (Program::from_kind(ProgramKind::Resize2fs), false),
        (Program::from_kind(ProgramKind::Dumpe2fs), true),
    ];
    snapshot.carrier = diskedit::app::observe::CarrierStatus::Available;
    snapshot.prior = pending_content_record(IDENTITY, original_digest, &intent);
    attach_record_bytes(&mut snapshot);
    let decision = diskedit::app::decide::command::resize::decide(
        &snapshot,
        &request_for(resize_command(None, Some(4095))),
    );
    let Decision::Execute { plan, .. } = decision else {
        panic!("在线续跑阶段同样应按载体加宿主回读放行：{decision:?}");
    };
    assert!(matches!(
        plan.steps()[0].kind,
        StepKind::GrowFilesystemOnline {
            partition: 1,
            bytes,
            ..
        } if bytes == target_bytes
    ));
}

#[test]
fn online_content_resume_preview_and_execute_reject_a_mismatched_stage_intent() {
    let original_digest = [0xD; 32];
    let recorded = online_fs_remaining_step(3072 * 512);
    let intent = bound_online_fs_intent(&recorded, original_digest);

    for dry_run in [false, true] {
        let mut snapshot = satisfied_online_ext_snapshot(1024 * 512);
        snapshot.prior = pending_content_record(IDENTITY, original_digest, &intent);
        let mut resize = resize_command(None, Some(4095));
        resize.dry_run = dry_run;
        let decision =
            diskedit::app::decide::command::resize::decide(&snapshot, &request_for(resize));
        assert!(
            matches!(
                decision,
                diskedit::app::decide::Decision::Refuse(Refusal::RecordConflict { .. })
            ),
            "dry_run={dry_run} 时不同在线步骤的 intent 仍必须拒绝：{decision:?}"
        );
    }
}

#[test]
fn rerun_after_table_commit_rejects_a_mismatched_content_intent() {
    let original_digest = [0xD; 32];
    let step = fs_remaining_step(1, 2048 * 512, 2048 * 512);
    let mut snapshot = satisfied_ext_snapshot(1024 * 512);
    let lvm = diskedit::app::recovery::bind_stage_intent_parts(
        b"lvm-pv",
        diskedit::app::decide::plan::digest::request_digest(
            Some(IDENTITY),
            std::slice::from_ref(&step),
        ),
        original_digest,
        0,
    );
    snapshot.prior = pending_content_record(IDENTITY, original_digest, &lvm);
    let decision = diskedit::app::decide::command::resize::decide(
        &snapshot,
        &resize_request(None, Some(4095)),
    );
    assert!(
        matches!(
            decision,
            diskedit::app::decide::Decision::Refuse(Refusal::RecordConflict { .. })
        ),
        "LVM 意图不得为 FS 剩余步骤授权：{decision:?}"
    );
}

#[test]
fn rerun_after_table_commit_rejects_a_matching_intent_on_a_different_target() {
    let other = Fingerprint::strong([0x99; 32]);
    let original_digest = [0xD; 32];
    let step = fs_remaining_step(1, 2048 * 512, 2048 * 512);
    let mut snapshot = satisfied_ext_snapshot(1024 * 512);
    snapshot.prior = pending_content_record(other, original_digest, &bound_fs_intent(&step));
    let decision = diskedit::app::decide::command::resize::decide(
        &snapshot,
        &resize_request(None, Some(4095)),
    );
    assert!(
        matches!(
            decision,
            diskedit::app::decide::Decision::Refuse(Refusal::RecordConflict { .. })
        ),
        "即使意图相同，不同目标也不得采纳记录摘要：{decision:?}"
    );
}

fn stage_digest(step: &Step) -> [u8; 32] {
    diskedit::app::decide::plan::digest::request_digest(Some(IDENTITY), std::slice::from_ref(step))
}

fn assert_stage_is_not_adopted(recorded: &Step, current: &Step) {
    let prior = pending_content_record(IDENTITY, [0xD; 32], &bound_fs_intent(recorded));
    let current_digest = stage_digest(current);
    let refusal = diskedit::app::decide::admit_prior_plan_with_stage(
        &prior,
        current_digest,
        Some(IDENTITY),
        Some([0xD; 32]),
        Some(current_digest),
        || "record".to_owned(),
    )
    .expect_err("不同步骤的摘要不得通过阶段授权");
    assert!(matches!(refusal, Refusal::RecordConflict { .. }));
}

#[test]
fn rerun_binds_the_stage_to_partition_start_and_region_not_a_coarse_label() {
    let p = fs_remaining_step(1, 2048 * 512, 2048 * 512);
    // 同一整盘上的 Q：分区号、起点与 region 全部不同。
    let q = fs_remaining_step(2, 4096 * 512, 2048 * 512);
    assert_ne!(stage_digest(&p), stage_digest(&q));
    assert_stage_is_not_adopted(&p, &q);
}

#[test]
fn rerun_binds_the_stage_to_target_bytes_b1_to_b2() {
    let b1 = fs_remaining_step(1, 2048 * 512, 2048 * 512);
    let b2 = fs_remaining_step(1, 2048 * 512, 3072 * 512);
    assert_ne!(stage_digest(&b1), stage_digest(&b2));
    assert_stage_is_not_adopted(&b1, &b2);
}

#[test]
fn a_same_step_rebuild_with_identical_parameters_is_admitted() {
    let original = [0xD; 32];
    let step = fs_remaining_step(1, 2048 * 512, 2048 * 512);
    let prior = pending_content_record(
        IDENTITY,
        original,
        &bound_fs_intent_for_original(&step, original),
    );
    let digest = stage_digest(&step);
    diskedit::app::decide::admit_prior_plan_with_stage(
        &prior,
        digest,
        Some(IDENTITY),
        Some(original),
        Some(digest),
        || "record".to_owned(),
    )
    .expect("参数完全一致的同一步骤重建应通过");
}

#[test]
fn a_stage_authorization_requires_the_record_body_original_digest() {
    let step = fs_remaining_step(1, 2048 * 512, 2048 * 512);
    let original = [0xD; 32];
    let prior = pending_content_record(
        IDENTITY,
        [0xE; 32],
        &bound_fs_intent_for_original(&step, original),
    );
    let digest = stage_digest(&step);
    let refusal = diskedit::app::decide::admit_prior_plan_with_stage(
        &prior,
        digest,
        Some(IDENTITY),
        Some(original),
        Some(digest),
        || "record".to_owned(),
    )
    .expect_err("记录体原计划摘要不符时不得授权剩余阶段");
    assert!(matches!(refusal, Refusal::RecordConflict { .. }));
}

#[test]
fn a_record_without_stage_binding_is_refused() {
    let original_digest = [0xD; 32];
    let mut snapshot = satisfied_ext_snapshot(1024 * 512);
    snapshot.prior = pending_content_record(IDENTITY, original_digest, b"filesystem");
    let decision = diskedit::app::decide::command::resize::decide(
        &snapshot,
        &resize_request(None, Some(4095)),
    );
    let diskedit::app::decide::Decision::Refuse(Refusal::RecordConflict { .. }) = decision else {
        panic!("记录没有阶段附件时必须拒绝自动续跑并走 undo/replay/release：{decision:?}");
    };
}

#[test]
fn no_fs_with_a_pending_missing_content_record_refuses_with_recovery_guidance() {
    let original_digest = [0xD; 32];
    let mut snapshot = satisfied_ext_snapshot(1024 * 512);
    snapshot.prior = pending_content_record(IDENTITY, original_digest, b"filesystem");
    let mut request = resize_command(None, Some(4095));
    request.no_fs = true;
    let decision = diskedit::app::decide::command::resize::decide(&snapshot, &request_for(request));
    let Decision::Refuse(refusal) = decision else {
        panic!("pending + 内容 Missing + --no-fs 不得报 Unchanged：{decision:?}");
    };
    assert!(
        matches!(refusal, Refusal::RecoveryRefused { .. }),
        "无完成帧的 pending --no-fs 应给 RecoveryRefused 而不是谎称异计划：{refusal:?}"
    );
    assert_eq!(
        exit::exit_of_refusal(&refusal),
        exit::REFUSED,
        "{refusal:?}"
    );
    let text = refusal.describe();
    assert!(
        text.contains("records show") && !text.contains("different plan"),
        "拒绝须指引 records show 且不出现 different plan：{text}"
    );
}

#[test]
fn no_fs_with_a_different_target_pending_record_refuses_with_recovery_guidance() {
    let other = Fingerprint::strong([0x99; 32]);
    let original_digest = [0xD; 32];
    let mut snapshot = satisfied_ext_snapshot(1024 * 512);
    snapshot.prior = pending_content_record(other, original_digest, b"filesystem");
    let mut request = resize_command(None, Some(4095));
    request.no_fs = true;
    let decision = diskedit::app::decide::command::resize::decide(&snapshot, &request_for(request));
    let Decision::Refuse(refusal) = decision else {
        panic!("异目标 pending + --no-fs 不得被 no-op 掩盖：{decision:?}");
    };
    assert!(
        matches!(refusal, Refusal::RecoveryRefused { .. }),
        "异目标 pending --no-fs 应给准确恢复拒绝：{refusal:?}"
    );
    assert_eq!(
        exit::exit_of_refusal(&refusal),
        exit::REFUSED,
        "{refusal:?}"
    );
    let text = refusal.describe();
    assert!(
        text.contains("different target identity") && text.contains("records show"),
        "拒绝须点明记录属于另一目标并指引 records show：{text}"
    );
}

#[test]
fn rerun_with_table_and_filesystem_satisfied_is_unchanged() {
    let target_bytes = 2048 * 512;
    let snapshot = satisfied_ext_snapshot(target_bytes);
    let decision = diskedit::app::decide::command::resize::decide(
        &snapshot,
        &resize_request(None, Some(4095)),
    );
    assert!(
        matches!(decision, diskedit::app::decide::Decision::Unchanged { .. }),
        "{decision:?}"
    );
}

#[test]
fn bare_grow_at_table_end_with_pending_content_enters_resume() {
    let target_bytes = 6144 * 512;
    let original_digest = [0xD; 32];
    let step = fs_remaining_step(1, 2048 * 512, target_bytes);
    let mut snapshot = satisfied_ext_snapshot(1024 * 512);
    snapshot.selected = Some(partition_view(2048, 6144));
    if let TableView::Mbr(view) = &mut snapshot.view {
        view.partitions[0] = partition_view(2048, 6144);
    }
    snapshot.prior = pending_content_record(IDENTITY, original_digest, &bound_fs_intent(&step));
    attach_record_bytes(&mut snapshot);

    let decision = diskedit::app::decide::command::resize::decide(
        &snapshot,
        &resize_request(Some(SizeSpec::Grow), None),
    );
    let diskedit::app::decide::Decision::Execute { plan, .. } = decision else {
        panic!("裸 grow 不应被无右侧空间的特殊拒绝吞掉：{decision:?}");
    };
    assert_eq!(plan.steps().len(), 1, "只续跑剩余内容：{:?}", plan.steps());
    assert!(matches!(
        plan.steps()[0].kind,
        StepKind::GrowFilesystem { .. }
    ));
}

fn write_ext_superblock(image: &mut [u8], start_lba: u32) {
    let sb = start_lba as usize * 512 + 1024;
    image[sb..sb + 4].copy_from_slice(&16u32.to_le_bytes());
    image[sb + 4..sb + 8].copy_from_slice(&256u32.to_le_bytes());
    image[sb + 24..sb + 28].copy_from_slice(&0u32.to_le_bytes());
    image[sb + 32..sb + 36].copy_from_slice(&8192u32.to_le_bytes());
    image[sb + 40..sb + 44].copy_from_slice(&16u32.to_le_bytes());
    image[sb + 56..sb + 58].copy_from_slice(&0xEF53u16.to_le_bytes());
}

fn satisfied_ext_image(sectors: u32) -> Vec<u8> {
    let mut image = vec![0u8; DISK_BYTES as usize];
    image[..512].copy_from_slice(&mbr_lba0(2048, sectors));
    write_ext_superblock(&mut image, 2048);
    image
}

#[test]
fn capture_absent_plain_grow_at_the_table_end_skips_the_content_probe() {
    let image = satisfied_ext_image(6144);
    let platform = LivePlatform::new_block(image, Vec::new());
    platform.permit_partition(1, 2048 * 512, 6144 * 512);
    let mut resize = resize_command(Some(SizeSpec::Grow), None);
    resize.partition = Some(PartitionSelector::Number(1));
    let request = Request::new(
        TargetSpec::new("/dev/sda", Some(PartitionSelector::Number(1))),
        Command::Resize(resize),
    );

    let snapshot =
        diskedit::app::observe::capture_resize(&platform, &request).expect("只读观察应成功");
    assert!(matches!(snapshot.prior, PriorState::Absent));
    assert_eq!(snapshot.content_size, None);
    assert!(
        platform.calls().is_empty(),
        "原 TableEdit 拒绝不需要 FS 尺寸"
    );

    let decision = diskedit::app::decide::command::resize::decide(&snapshot, &request);
    assert_table_edit(decision, "already ends at last_usable_lba");
    assert!(platform.calls().is_empty(), "拒绝后不得启动 FS 工具");
    assert!(
        platform.files.lock().unwrap().is_empty(),
        "TableEdit 拒绝不得写记录"
    );
}

#[test]
fn capture_grow_to_end_and_prior_grow_keep_the_content_probe() {
    for (grow_to_end, prior_present) in [(true, false), (false, true)] {
        let image = satisfied_ext_image(6144);
        let platform = LivePlatform::new_block(
            image.clone(),
            vec![Call::Exits(Some(0), geometry(512, 4096))],
        );
        platform.permit_partition(1, 2048 * 512, 6144 * 512);
        if prior_present {
            let record = diskedit_core::record::encode(
                &diskedit_core::record::RecordBody {
                    target: IDENTITY,
                    length_generation: diskedit_core::record::length_generation(image.len() as u64),
                    plan_digest: [0xD; 32],
                },
                &[diskedit_core::record::Frame {
                    seq: 0,
                    kind: diskedit_core::record::FrameKind::Intent,
                    completed: false,
                    irreversible: true,
                    intent: b"filesystem".to_vec(),
                    regions: Vec::new(),
                }],
            )
            .expect("pending 记录可编码");
            platform.files.lock().unwrap().insert(record_path(), record);
        }
        let mut resize = resize_command((!grow_to_end).then_some(SizeSpec::Grow), None);
        resize.grow_to_end = grow_to_end;
        resize.partition = Some(PartitionSelector::Number(1));
        let request = Request::new(
            TargetSpec::new("/dev/sda", Some(PartitionSelector::Number(1))),
            Command::Resize(resize),
        );

        let snapshot =
            diskedit::app::observe::capture_resize(&platform, &request).expect("只读观察应成功");
        assert_eq!(
            matches!(snapshot.prior, PriorState::Present(_)),
            prior_present
        );
        assert!(
            matches!(
                snapshot.content_size,
                Some(Ok(ContentSize::Filesystem { bytes, .. })) if bytes == 512 * 4096
            ),
            "grow_to_end={grow_to_end}, prior_present={prior_present} 仍需采集 FS 尺寸：{:?}",
            snapshot.content_size
        );
        assert_eq!(platform.calls().len(), 1, "只增加一次只读尺寸探针");
    }
}

#[test]
fn capture_absent_plain_grow_with_changed_kernel_and_free_space_skips_content_probe() {
    let image = satisfied_ext_image(1024);
    let platform = LivePlatform::new_block(image, Vec::new());
    platform.permit_partition(1, 2048 * 512, 1024 * 512);
    *platform.kernel.lock().unwrap() = Some((2048 * 512, 512 * 512));
    let mut resize = resize_command(Some(SizeSpec::Grow), None);
    resize.partition = Some(PartitionSelector::Number(1));
    let request = Request::new(
        TargetSpec::new("/dev/sda", Some(PartitionSelector::Number(1))),
        Command::Resize(resize),
    );

    let snapshot =
        diskedit::app::observe::capture_resize(&platform, &request).expect("只读观察应成功");
    assert!(matches!(snapshot.prior, PriorState::Absent));
    assert!(snapshot.content_size.is_none());
    assert!(platform.calls().is_empty());
}

#[test]
fn captured_swap_without_prior_keeps_plain_grow_table_edit_and_grow_to_end_recovery() {
    for grow_to_end in [false, true] {
        let mut image = satisfied_ext_image(6144);
        let partition_start = 2048 * 512;
        image[partition_start..].fill(0);
        image[partition_start + 4096 - 10..partition_start + 4096].copy_from_slice(b"SWAPSPACE2");
        image[partition_start + 1024..partition_start + 1028].copy_from_slice(&1u32.to_le_bytes());
        let platform = LivePlatform::new_block(image, Vec::new());
        platform.permit_partition(1, 2048 * 512, 6144 * 512);
        let mut resize = resize_command((!grow_to_end).then_some(SizeSpec::Grow), None);
        resize.grow_to_end = grow_to_end;
        resize.partition = Some(PartitionSelector::Number(1));
        let request = Request::new(
            TargetSpec::new("/dev/sda", Some(PartitionSelector::Number(1))),
            Command::Resize(resize),
        );
        let snapshot =
            diskedit::app::observe::capture_resize(&platform, &request).expect("只读观察应成功");
        assert_eq!(
            snapshot.selected.as_ref().map(|p| p.content),
            Some(ContentKind::Swap)
        );
        if grow_to_end {
            assert!(matches!(
                snapshot.content_size,
                Some(Ok(ContentSize::Unverifiable))
            ));
        } else {
            assert_eq!(snapshot.content_size, None);
        }

        let decision = diskedit::app::decide::command::resize::decide(&snapshot, &request);
        if !grow_to_end {
            assert_table_edit(decision, "already ends at last_usable_lba");
        } else {
            let diskedit::app::decide::Decision::Refuse(refusal) = decision else {
                panic!("grow_to_end 的无 prior swap 必须拒绝：{decision:?}");
            };
            let text = refusal.describe();
            let next = refusal.next_step();
            assert!(
                text.contains("no recovery record is present")
                    && text.contains("do not replay or release an absent record"),
                "无在场记录的具体成因须说明无记录且不得对缺席记录 replay/release：{text}"
            );
            assert!(
                next.contains("follow the specific recovery guidance in the error before writing")
                    && !next.contains("records show")
                    && !next.contains("replay")
                    && !next.contains("release"),
                "次行须指向错误内的具体恢复指引，不得指示 replay/release 缺席记录：{next}"
            );
        }
        assert!(platform.calls().is_empty(), "不得启动 mkswap 或其他写工具");
    }
}

#[test]
fn plain_grow_predicate_excludes_explicit_end_and_mixed_grow_to_end() {
    let plain = resize_command(Some(SizeSpec::Grow), None);
    assert!(plain.is_plain_grow());

    let mut mixed = plain.clone();
    mixed.grow_to_end = true;
    assert!(!mixed.is_plain_grow());

    let mut explicit_end = plain;
    explicit_end.end = Some(4095);
    assert!(!explicit_end.is_plain_grow());

    assert!(!resize_command(None, None).is_plain_grow());
    assert!(!resize_command(Some(SizeSpec::Absolute(1)), None).is_plain_grow());
}

#[test]
fn ordinary_bare_grow_with_right_free_space_adds_no_content_size_probe() {
    let image = satisfied_ext_image(1024);
    let platform = LivePlatform::new(image, Vec::new());
    let mut resize = resize_command(Some(SizeSpec::Grow), None);
    resize.partition = Some(PartitionSelector::Number(1));
    let request = Request::new(
        TargetSpec::new("/dev/sda", Some(PartitionSelector::Number(1))),
        Command::Resize(resize),
    );
    let snapshot =
        diskedit::app::observe::capture_resize(&platform, &request).expect("只读观察应成功");
    assert!(snapshot.content_size.is_none());
    assert!(platform.calls().is_empty(), "普通 grow 不应运行尺寸探针");
}

fn full_ext_grow_snapshot(content_size: ContentSize) -> ResizeSnapshot {
    let mut snapshot = block_partition_snapshot(2048, 6144);
    let partition = partition_view(2048, 6144);
    snapshot.selected = Some(partition.clone());
    if let TableView::Mbr(view) = &mut snapshot.view {
        view.partitions[0] = partition;
    }
    snapshot.facts = Some(TableFacts::Mbr {
        lba0: mbr_lba0(2048, 6144),
        total_lba: DISK_BYTES / 512,
    });
    snapshot.prior = PriorState::Absent;
    snapshot.content_size = Some(Ok(content_size));
    snapshot.kernel_partition = Some(Ok(Some((2048 * 512, 1024 * 512))));
    snapshot
}

#[test]
fn absent_plain_grow_at_last_usable_end_keeps_the_original_table_edit() {
    let missing = ContentSize::Filesystem {
        bytes: 1024 * 512,
        unit: 4096,
    };
    let complete = ContentSize::Filesystem {
        bytes: 6144 * 512,
        unit: 4096,
    };
    let cases = [
        ("missing", missing, false),
        ("complete", complete, false),
        ("unverifiable", ContentSize::Unverifiable, false),
        ("no-fs", missing, true),
    ];
    for (name, content_size, no_fs) in cases {
        let snapshot = full_ext_grow_snapshot(content_size);
        let mut request = resize_command(Some(SizeSpec::Grow), None);
        request.no_fs = no_fs;
        let decision =
            diskedit::app::decide::command::resize::decide(&snapshot, &request_for(request));
        assert_table_edit(decision, "already ends at last_usable_lba");
        assert!(
            matches!(snapshot.prior, PriorState::Absent),
            "用例必须保持 Absent：{name}"
        );
    }

    let kernels: [KernelGeometry; 2] = [Some(Err("injected kernel read failure".to_owned())), None];
    for kernel in kernels {
        let mut snapshot = full_ext_grow_snapshot(missing);
        snapshot.kernel_partition = kernel;
        let decision = diskedit::app::decide::command::resize::decide(
            &snapshot,
            &resize_request(Some(SizeSpec::Grow), None),
        );
        assert_table_edit(decision, "already ends at last_usable_lba");
    }

    let mut snapshot = full_ext_grow_snapshot(missing);
    snapshot.content_size = Some(Err("injected content read failure".to_owned()));
    let decision = diskedit::app::decide::command::resize::decide(
        &snapshot,
        &resize_request(Some(SizeSpec::Grow), None),
    );
    assert_table_edit(decision, "already ends at last_usable_lba");
}

#[test]
fn absent_plain_grow_with_a_right_side_blocker_keeps_the_occupied_table_edit() {
    let mut snapshot = block_partition_snapshot(2048, 2048);
    snapshot.prior = PriorState::Absent;
    snapshot.content_size = Some(Ok(ContentSize::Filesystem {
        bytes: 1024 * 512,
        unit: 4096,
    }));
    snapshot.kernel_partition = Some(Ok(Some((2048 * 512, 1024 * 512))));
    let TableFacts::Mbr { lba0, .. } = snapshot.facts.as_mut().expect("MBR facts") else {
        unreachable!()
    };
    let offset = 462;
    lba0[offset + 4] = 0x83;
    lba0[offset + 8..offset + 12].copy_from_slice(&4096u32.to_le_bytes());
    lba0[offset + 12..offset + 16].copy_from_slice(&2048u32.to_le_bytes());

    let decision = diskedit::app::decide::command::resize::decide(
        &snapshot,
        &resize_request(Some(SizeSpec::Grow), None),
    );
    assert_table_edit(decision, "right side is occupied");
}

#[test]
fn unreadable_prior_is_not_exempt_as_absent_for_plain_grow() {
    let mut snapshot = full_ext_grow_snapshot(ContentSize::Filesystem {
        bytes: 1024 * 512,
        unit: 4096,
    });
    snapshot.prior = PriorState::Unreadable {
        why: diskedit::app::observe::new::PriorReadError {
            message: "injected unreadable record".to_owned(),
            foreign: false,
        },
    };
    let decision = diskedit::app::decide::command::resize::decide(
        &snapshot,
        &resize_request(Some(SizeSpec::Grow), None),
    );
    assert!(
        matches!(decision, Decision::Refuse(Refusal::RecordUnreadable { .. })),
        "Unreadable 必须由 prior_admission 拒绝，不能当成 Absent：{decision:?}"
    );
}

#[test]
fn present_plain_grow_with_stale_kernel_keeps_recovery_refusal() {
    let mut snapshot = full_ext_grow_snapshot(ContentSize::Filesystem {
        bytes: 1024 * 512,
        unit: 4096,
    });
    snapshot.prior = pending_content_record(IDENTITY, [0xD; 32], b"filesystem");
    let decision = diskedit::app::decide::command::resize::decide(
        &snapshot,
        &resize_request(Some(SizeSpec::Grow), None),
    );
    let Decision::Refuse(Refusal::RecoveryRefused { why }) = decision else {
        panic!("Present 不得适用 Absent 豁免：{decision:?}");
    };
    assert!(why.contains("old partition length"), "{why}");
}

#[test]
fn grow_to_end_without_prior_keeps_content_completion_and_refusal() {
    let mut snapshot = full_ext_grow_snapshot(ContentSize::Filesystem {
        bytes: 1024 * 512,
        unit: 4096,
    });
    snapshot.kernel_partition = Some(Ok(Some((2048 * 512, 6144 * 512))));
    let request = {
        let mut request = resize_command(None, None);
        request.grow_to_end = true;
        request_for(request)
    };

    let decision = diskedit::app::decide::command::resize::decide(&snapshot, &request);
    let Decision::Execute { plan, .. } = decision else {
        panic!("grow_to_end 的 Missing 内容仍应进入剩余阶段：{decision:?}");
    };
    assert_eq!(plan.steps().len(), 1);
    assert!(matches!(
        plan.steps()[0].kind,
        StepKind::GrowFilesystem { .. }
    ));

    snapshot.content_size = Some(Ok(ContentSize::Unverifiable));
    let decision = diskedit::app::decide::command::resize::decide(&snapshot, &request);
    assert!(
        matches!(decision, Decision::Refuse(Refusal::RecoveryRefused { .. })),
        "grow_to_end + Unverifiable 仍是安全恢复拒绝：{decision:?}"
    );

    snapshot.content_size = Some(Ok(ContentSize::Filesystem {
        bytes: 6144 * 512,
        unit: 4096,
    }));
    let decision = diskedit::app::decide::command::resize::decide(&snapshot, &request);
    assert!(
        matches!(decision, Decision::Unchanged { .. }),
        "grow_to_end + Complete 保持内容已完成时的 Unchanged：{decision:?}"
    );
}

#[test]
fn explicit_current_end_with_unverifiable_content_is_reported_as_unverified_not_unchanged() {
    let mut snapshot = satisfied_ext_snapshot(1024 * 512);
    snapshot.prior = PriorState::Absent;
    snapshot.content_size = Some(Ok(ContentSize::Unverifiable));
    let decision = diskedit::app::decide::command::resize::decide(
        &snapshot,
        &resize_request(None, Some(4095)),
    );
    let diskedit::app::decide::Decision::Refuse(Refusal::RecoveryRefused { why }) = decision else {
        panic!("不可验证的内容不能折叠成 Unchanged 或内容写入：{decision:?}");
    };
    assert!(
        why.contains("cannot be proven") || why.contains("unverified"),
        "拒绝文案必须如实说明内容状态无法证明：{why}"
    );
    assert!(!why.contains("nothing to resize"), "{why}");
}

#[test]
fn explicit_current_end_with_table_after_evidence_and_unverifiable_content_is_refused() {
    let mut snapshot = satisfied_ext_snapshot(1024 * 512);
    snapshot.prior = PriorState::Absent;
    snapshot.content_size = Some(Ok(ContentSize::Unverifiable));
    snapshot.kernel_partition = Some(Ok(Some((2048 * 512, 1024 * 512))));
    let decision = diskedit::app::decide::command::resize::decide(
        &snapshot,
        &resize_request(None, Some(4095)),
    );
    assert!(
        matches!(
            decision,
            diskedit::app::decide::Decision::Refuse(Refusal::RecoveryRefused { .. })
        ),
        "内核旧长度证明可能存在表后剩余阶段，不能报 Unchanged：{decision:?}"
    );
}

#[test]
fn swap_at_satisfied_table_without_prior_is_not_rebuilt_or_reported_unchanged() {
    let mut snapshot = swap_snapshot(2048, 2048);
    snapshot.prior = PriorState::Absent;
    snapshot.content_size = Some(Ok(ContentSize::Unverifiable));
    snapshot.kernel_partition = Some(Ok(Some((2048 * 512, 1024 * 512))));
    let decision = diskedit::app::decide::command::resize::decide(
        &snapshot,
        &resize_request(None, Some(4095)),
    );
    let diskedit::app::decide::Decision::Refuse(refusal @ Refusal::RecoveryRefused { .. }) =
        decision
    else {
        panic!("无法证明 swap 是否重建时必须拒绝：{decision:?}");
    };
    let Refusal::RecoveryRefused { why } = &refusal else {
        unreachable!()
    };
    assert!(why.contains("swap"), "{why}");
    assert!(why.contains("explicitly"), "{why}");
    assert!(!why.contains("existing record"), "{why}");
    assert!(!why.contains("diskedit release"), "{why}");
    assert!(
        why.contains("no recovery record is present")
            && why.contains("do not replay or release an absent record"),
        "无 prior 的具体成因须说明无在场记录且不得对缺席记录 replay/release：{why}"
    );
    let next = refusal.next_step();
    assert!(
        next.contains("follow the specific recovery guidance in the error before writing")
            && !next.contains("records show")
            && !next.contains("replay")
            && !next.contains("release"),
        "无 prior 的下一步文案须指向错误内指引，不得给出 records show/replay/release 指令：{next}"
    );
}

#[test]
fn unverifiable_pending_content_points_to_record_recovery_without_a_new_plan() {
    let original = [0xD; 32];
    let mut snapshot = satisfied_ext_snapshot(1024 * 512);
    snapshot.prior = pending_content_record(IDENTITY, original, b"filesystem");
    snapshot.content_size = Some(Ok(ContentSize::Unverifiable));
    let decision = diskedit::app::decide::command::resize::decide(
        &snapshot,
        &resize_request(None, Some(4095)),
    );
    let diskedit::app::decide::Decision::Refuse(Refusal::RecoveryRefused { why }) = decision else {
        panic!("pending + Unverifiable 必须给恢复拒绝而非 Unchanged：{decision:?}");
    };
    assert!(why.contains("diskedit records show"), "{why}");
    assert!(why.contains("diskedit replay"), "{why}");
    assert!(why.contains("diskedit release"), "{why}");
}

#[test]
fn explicit_current_end_on_a_block_device_with_unreadable_kernel_is_not_unchanged() {
    let mut snapshot = block_partition_snapshot(2048, 2048);
    snapshot.prior = PriorState::Absent;
    snapshot.content_size = None;
    snapshot.kernel_partition = Some(Err("kernel read failed".to_owned()));
    let decision = diskedit::app::decide::command::resize::decide(
        &snapshot,
        &resize_request(None, Some(4095)),
    );
    assert!(
        matches!(
            decision,
            diskedit::app::decide::Decision::Refuse(Refusal::RecoveryRefused { .. })
        ),
        "块设备内核几何不可读时不能把显式等值请求当成已证明的 no-op：{decision:?}"
    );
}

#[test]
fn explicit_current_end_without_a_content_observation_remains_an_unchanged_noop() {
    for request in [
        resize_request(None, Some(4095)),
        resize_request(Some(SizeSpec::Absolute(2048 * 512)), None),
    ] {
        let mut snapshot = satisfied_ext_snapshot(1024 * 512);
        snapshot.prior = PriorState::Absent;
        snapshot.content_size = None;
        let decision = diskedit::app::decide::command::resize::decide(&snapshot, &request);
        assert!(
            matches!(decision, diskedit::app::decide::Decision::Unchanged { .. }),
            "未进入剩余内容判定的普通显式等值 END/SIZE no-op 应保留：{decision:?}"
        );
    }
}

#[test]
fn explicit_noop_flags_are_refused_instead_of_silently_ignored() {
    for (name, mutate) in [
        (
            "--allow-move",
            (|resize: &mut ResizeRequest| resize.allow_move = true) as fn(&mut ResizeRequest),
        ),
        ("--chunk", |resize: &mut ResizeRequest| {
            resize.chunk = Some(1 << 20)
        }),
    ] {
        let mut snapshot = satisfied_ext_snapshot(2048 * 512);
        snapshot.prior = PriorState::Absent;
        let mut resize = resize_command(None, Some(4095));
        mutate(&mut resize);
        let decision =
            diskedit::app::decide::command::resize::decide(&snapshot, &request_for(resize));
        let diskedit::app::decide::Decision::Refuse(refusal) = decision else {
            panic!("{name} 在显式等值 no-op 上不得被静默忽略：{decision:?}");
        };
        assert!(
            refusal.describe().contains(name),
            "{name} 的拒绝文案必须点名旗标：{}",
            refusal.describe()
        );
    }

    let mut pv = satisfied_ext_snapshot(2048 * 512);
    pv.prior = PriorState::Absent;
    pv.content_size = Some(Ok(ContentSize::Pv(diskedit::app::observe::LvmCurrent {
        dev_size: 2048 * 512,
        pv_size: 2048 * 512,
        pv_pe_count: 512,
    })));
    if let Some(partition) = pv.selected.as_mut() {
        partition.content = ContentKind::Lvm2Pv;
    }
    if let TableView::Mbr(view) = &mut pv.view {
        view.partitions[0].content = ContentKind::Lvm2Pv;
    }
    for (name, mutate) in [
        (
            "--grow-lv",
            (|resize: &mut ResizeRequest| resize.grow_lv = true) as fn(&mut ResizeRequest),
        ),
        ("--lv", |resize: &mut ResizeRequest| {
            resize.grow_lv = true;
            resize.lv = Some("root".to_owned());
        }),
    ] {
        let mut resize = resize_command(None, Some(4095));
        mutate(&mut resize);
        let decision = diskedit::app::decide::command::resize::decide(&pv, &request_for(resize));
        let diskedit::app::decide::Decision::Refuse(refusal) = decision else {
            panic!("{name} 在无新增空间的等值请求上不得被静默忽略：{decision:?}");
        };
        assert!(
            refusal.describe().contains("--grow-lv") || refusal.describe().contains("--lv"),
            "拒绝文案必须点名 LV 旗标：{}",
            refusal.describe()
        );
    }
}

#[test]
fn explicit_zero_increment_does_not_become_a_content_write() {
    for size in [
        SizeSpec::Delta {
            grow: true,
            bytes: 0,
        },
        SizeSpec::Percent {
            grow: true,
            num: 0,
            denom: 100,
        },
    ] {
        let mut snapshot = satisfied_ext_snapshot(512 * 512);
        snapshot.prior = PriorState::Absent;
        let request = resize_request(Some(size), None);
        let decision = diskedit::app::decide::command::resize::decide(&snapshot, &request);
        assert!(
            matches!(decision, diskedit::app::decide::Decision::Unchanged { .. }),
            "显式零增量只能按无变化报告，不能偷换成内容写入：{decision:?}"
        );
    }
}

#[test]
fn explicit_shrink_zero_or_before_start_is_refused_with_direction() {
    let snapshot = offline_ext_snapshot(2048, 1024);
    let current = 1024 * 512;
    for (name, request) in [
        (
            "absolute zero",
            resize_request(Some(SizeSpec::Absolute(0)), None),
        ),
        (
            "below one sector",
            resize_request(Some(SizeSpec::Absolute(1)), None),
        ),
        (
            "delta to zero",
            resize_request(
                Some(SizeSpec::Delta {
                    grow: false,
                    bytes: current,
                }),
                None,
            ),
        ),
        ("end before start", resize_request(None, Some(1000))),
    ] {
        let decision = diskedit::app::decide::command::resize::decide(&snapshot, &request);
        let diskedit::app::decide::Decision::Refuse(refusal) = decision else {
            panic!("{name} 的显式收缩必须拒绝：{decision:?}");
        };
        let text = refusal.describe();
        assert!(
            text.contains("shrink"),
            "{name} 的拒绝必须说明方向（收缩），不能只报笼统尺寸错误：{text}"
        );
        assert!(
            !text.contains("nothing to resize"),
            "{name} 不得报成功 no-op：{text}"
        );
    }
}

#[test]
fn online_rerun_with_a_stale_kernel_view_refuses_before_a_filesystem_step() {
    let mut snapshot = online_snapshot(2048, 2048);
    snapshot.content_size = Some(Ok(diskedit::app::observe::ContentSize::Filesystem {
        bytes: 1024 * 512,
        unit: 4096,
    }));
    snapshot.target.kind = TargetKind::BlockDevice;
    snapshot.partition_usage = Some(PartitionUsageFacts::Device {
        number: 1,
        mount: Probe::Known(PartitionMount::Here {
            mount_point: PathBuf::from("/mnt"),
        }),
        swap_active: Probe::Known(false),
        occupancy: Probe::Known(Occupancy::Idle),
    });
    snapshot.table_partitions = Probe::Known(vec![]);
    snapshot.kernel_partition = Some(Ok(Some((2048 * 512, 1024 * 512))));
    let decision = diskedit::app::decide::command::resize::decide(
        &snapshot,
        &resize_request(None, Some(4095)),
    );
    let diskedit::app::decide::Decision::Refuse(Refusal::RecoveryRefused { why }) = decision else {
        panic!("旧内核视图必须拒绝：{decision:?}");
    };
    assert!(
        why.contains("re-read the partition table or reboot"),
        "{why}"
    );
    assert!(!why.contains("GrowFilesystem"), "{why}");
}

#[test]
fn shrink_rerun_with_filesystem_above_the_new_boundary_is_a_manual_recovery_refusal() {
    // 当前表已经缩到 1024 扇区，FS 仍按旧的 2048 扇区报告。
    let mut snapshot = offline_ext_snapshot(2048, 1024);
    snapshot.content_size = Some(Ok(diskedit::app::observe::ContentSize::Filesystem {
        bytes: 2048 * 512,
        unit: 4096,
    }));
    let decision = diskedit::app::decide::command::resize::decide(
        &snapshot,
        &resize_request(None, Some(3071)),
    );
    assert!(
        matches!(
            decision,
            diskedit::app::decide::Decision::Refuse(Refusal::RecoveryRefused { .. })
        ),
        "不得反向再缩 FS 或生成写计划：{decision:?}"
    );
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
fn online_grow_plans_with_a_verified_carrier_when_local_tool_lacks_but_readback_exists() {
    let mut snapshot = online_snapshot(2048, 1024);
    snapshot.tools = vec![
        (Program::from_kind(ProgramKind::Resize2fs), false),
        (Program::from_kind(ProgramKind::Dumpe2fs), true),
    ];
    snapshot.carrier = diskedit::app::observe::CarrierStatus::Available;
    let request = resize_request(Some(SizeSpec::Grow), None);
    let diskedit::app::decide::Decision::Execute { plan, .. } =
        diskedit::app::decide::command::resize::decide(&snapshot, &request)
    else {
        panic!("本地缺 resize2fs 但载体已校验且宿主可回读时应给出执行计划");
    };
    let online = plan
        .steps()
        .iter()
        .find_map(|step| {
            if let StepKind::GrowFilesystemOnline { filesystem, .. } = &step.kind {
                Some(*filesystem)
            } else {
                None
            }
        })
        .expect("计划中应包含在线扩容步骤");
    assert_eq!(online, FsKind::Ext);
}

#[test]
fn online_grow_without_a_carrier_still_refuses_a_missing_local_tool() {
    let mut snapshot = online_snapshot(2048, 1024);
    snapshot.tools = vec![
        (Program::from_kind(ProgramKind::Resize2fs), false),
        (Program::from_kind(ProgramKind::Dumpe2fs), true),
    ];
    snapshot.carrier = diskedit::app::observe::CarrierStatus::Absent;
    let request = resize_request(Some(SizeSpec::Grow), None);
    let diskedit::app::decide::Decision::Refuse(Refusal::ToolMissing { program }) =
        diskedit::app::decide::command::resize::decide(&snapshot, &request)
    else {
        panic!("没有载体时缺本地工具必须拒绝");
    };
    assert_eq!(program, Program::from_kind(ProgramKind::Resize2fs));
}

#[test]
fn online_grow_reports_a_rejected_carrier_bundle_instead_of_silently_falling_back() {
    let mut snapshot = online_snapshot(2048, 1024);
    snapshot.tools = vec![
        (Program::from_kind(ProgramKind::Resize2fs), false),
        (Program::from_kind(ProgramKind::Dumpe2fs), true),
    ];
    snapshot.carrier =
        diskedit::app::observe::CarrierStatus::Rejected("bundle digest mismatch".to_owned());
    let request = resize_request(Some(SizeSpec::Grow), None);
    let diskedit::app::decide::Decision::Refuse(Refusal::PlatformCannotRunTools { why }) =
        diskedit::app::decide::command::resize::decide(&snapshot, &request)
    else {
        panic!("载体校验失败且本地缺工具时必须如实拒绝");
    };
    assert!(why.contains("bundle digest mismatch"), "{why}");
}

#[test]
fn online_grow_requires_the_host_readback_probe_even_with_a_verified_carrier() {
    let mut snapshot = online_snapshot(2048, 1024);
    snapshot.tools = vec![
        (Program::from_kind(ProgramKind::Resize2fs), false),
        (Program::from_kind(ProgramKind::Dumpe2fs), false),
    ];
    snapshot.carrier = diskedit::app::observe::CarrierStatus::Available;
    let request = resize_request(Some(SizeSpec::Grow), None);
    let diskedit::app::decide::Decision::Refuse(Refusal::ToolMissing { program }) =
        diskedit::app::decide::command::resize::decide(&snapshot, &request)
    else {
        panic!("载体可用但宿主没有独立回读探针时必须拒绝");
    };
    assert_eq!(program, Program::from_kind(ProgramKind::Dumpe2fs));
}

#[test]
fn online_grow_stays_local_when_the_local_tool_exists_even_if_the_bundle_is_rejected() {
    let mut snapshot = online_snapshot(2048, 1024);
    snapshot.carrier =
        diskedit::app::observe::CarrierStatus::Rejected("bundle digest mismatch".to_owned());
    let request = resize_request(Some(SizeSpec::Grow), None);
    assert!(
        matches!(
            diskedit::app::decide::command::resize::decide(&snapshot, &request),
            diskedit::app::decide::Decision::Execute { .. }
        ),
        "本地在线工具齐全时走原生路径，不因未使用的载体配置被拒绝"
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
        .tools
        .push((Program::from_kind(ProgramKind::Mount), true));
    snapshot
        .tools
        .push((Program::from_kind(ProgramKind::Umount), true));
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
fn an_offline_mounted_tool_resize_without_mount_or_umount_is_refused_before_writing() {
    for (family, program) in [
        (FsKind::Xfs, Program::from_kind(ProgramKind::XfsGrowfs)),
        (FsKind::Btrfs, Program::from_kind(ProgramKind::Btrfs)),
    ] {
        let mut snapshot = offline_ext_snapshot(2048, 1024);
        let content = ContentKind::Filesystem(family);
        if let Some(partition) = snapshot.selected.as_mut() {
            partition.content = content;
        }
        if let TableView::Mbr(view) = &mut snapshot.view {
            view.partitions[0].content = content;
        }
        snapshot.tools = vec![(program, true)];
        let decision = diskedit::app::decide::command::resize::decide(
            &snapshot,
            &resize_request(Some(SizeSpec::Grow), None),
        );
        let diskedit::app::decide::Decision::Refuse(diskedit::app::decide::Refusal::ToolMissing {
            program: missing,
        }) = decision
        else {
            panic!(
                "{family:?}: missing mount/umount must refuse before the table write: {decision:?}"
            );
        };
        assert_eq!(
            missing,
            Program::from_kind(ProgramKind::Mount),
            "{family:?}"
        );
    }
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
    let decision = diskedit::app::decide::command::resize::decide(&snapshot, &request);
    let diskedit::app::decide::Decision::Execute { plan, .. } = decision else {
        panic!("离线 btrfs 收缩应当排进计划，而不是先要求挂载：{decision:?}");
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
    assert_eq!(
        declared,
        &[Region::sized(2048 * 512, 1024 * 512).expect("收缩前旧分区区间")],
        "the pre-BLKPG shrink step must authorize the kernel's old partition length"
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
    refresh_ok: Arc<Mutex<bool>>,
    barrier_calls: Arc<Mutex<usize>>,
    fail_barrier_at: Arc<Mutex<usize>>,
    kind: TargetKind,
}

impl TargetHandle for MemHandle {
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
        let mut calls = self.barrier_calls.lock().unwrap();
        *calls += 1;
        if *self.fail_barrier_at.lock().unwrap() == *calls {
            return Err(PlatformError::parse("injected live barrier failure"));
        }
        Ok(())
    }
    fn refresh_partitions(&mut self) -> PlatformResult<()> {
        if *self.refresh_ok.lock().unwrap() {
            Ok(())
        } else {
            Err(PlatformError::not_supported(
                "injected whole-disk refresh failure",
            ))
        }
    }
}

type RunHook = std::sync::Arc<dyn Fn(Program, &[String]) -> Option<ToolRun> + Send + Sync>;

/// 内存宿主：带上表字节、记录目录与内核视图调用记录。
struct LivePlatform {
    image: Arc<Mutex<Vec<u8>>>,
    files: Mutex<BTreeMap<PathBuf, Vec<u8>>>,
    live: Mutex<Vec<(u32, u64, u64)>>,
    live_result: Mutex<Result<(), String>>,
    replies: Mutex<std::collections::VecDeque<Call>>,
    run_hook: Option<RunHook>,
    calls: Mutex<Vec<Program>>,
    arg_calls: Mutex<Vec<(Program, Vec<String>)>>,
    writes: Arc<Mutex<Vec<(u64, usize)>>>,
    kind: TargetKind,
    ready: bool,
    /// 注入的内核子分区几何；`None` 表示无法证明（测试默认拒绝）。
    kernel: Mutex<Option<(u64, u64)>>,
    /// 严格分区节点核验允许的区间；`None` 表示后端不能提供该事实。
    verified_partition: Mutex<Option<(u32, u64, u64)>>,
    partition_mount: Mutex<PartitionMount>,
    refresh_ok: Arc<Mutex<bool>>,
    barrier_calls: Arc<Mutex<usize>>,
    fail_barrier_at: Arc<Mutex<usize>>,
}

impl LivePlatform {
    fn new(bytes: Vec<u8>, replies: Vec<Call>) -> Self {
        Self {
            image: Arc::new(Mutex::new(bytes)),
            files: Mutex::new(BTreeMap::new()),
            live: Mutex::new(Vec::new()),
            live_result: Mutex::new(Ok(())),
            replies: Mutex::new(replies.into()),
            run_hook: None,
            calls: Mutex::new(Vec::new()),
            arg_calls: Mutex::new(Vec::new()),
            writes: Arc::new(Mutex::new(Vec::new())),
            kind: TargetKind::File,
            ready: false,
            kernel: Mutex::new(None),
            verified_partition: Mutex::new(None),
            partition_mount: Mutex::new(PartitionMount::NotMounted),
            refresh_ok: Arc::new(Mutex::new(true)),
            barrier_calls: Arc::new(Mutex::new(0)),
            fail_barrier_at: Arc::new(Mutex::new(0)),
        }
    }

    /// 块设备目标：具备块层能力，`partition_device` 给出分区节点。
    fn new_block(bytes: Vec<u8>, replies: Vec<Call>) -> Self {
        let mut platform = Self::new(bytes, replies);
        platform.kind = TargetKind::BlockDevice;
        platform.ready = true;
        platform
    }

    /// 注入当前内核与已打开分区节点的匹配事实。
    fn permit_partition(&self, number: u32, start: u64, len: u64) {
        *self.kernel.lock().unwrap() = Some((start, len));
        *self.verified_partition.lock().unwrap() = Some((number, start, len));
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

    fn list_record_entries(
        &self,
        root: &Path,
        name: &str,
    ) -> PlatformResult<diskedit::platform::RecordListing> {
        let files = self
            .files
            .lock()
            .unwrap()
            .keys()
            .filter(|path| {
                path.starts_with(root) && path.file_name().is_some_and(|entry| entry == name)
            })
            .cloned()
            .collect::<Vec<_>>();
        Ok(files.into())
    }

    fn read_record(&self, path: &Path) -> PlatformResult<RecordEntry> {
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
        self.files
            .lock()
            .unwrap()
            .insert(path.to_path_buf(), bytes.to_vec());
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
    ) -> diskedit::platform::Launched<ToolRun> {
        self.calls.lock().unwrap().push(program);
        self.arg_calls
            .lock()
            .unwrap()
            .push((program, _args.to_vec()));
        if let Some(hook) = &self.run_hook
            && let Some(reply) = hook(program, _args)
        {
            return diskedit::platform::Launched::Started(reply);
        }
        let reply = self
            .replies
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or(Call::Exits(Some(0), String::new()));
        match reply {
            Call::Exits(code, stdout) => diskedit::platform::Launched::Started(ToolRun {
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
            bytes: Arc::clone(&self.image),
            writes: Arc::clone(&self.writes),
            refresh_ok: Arc::clone(&self.refresh_ok),
            barrier_calls: Arc::clone(&self.barrier_calls),
            fail_barrier_at: Arc::clone(&self.fail_barrier_at),
            kind: self.kind,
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

    fn partition_node_probe(&self, _path: &Path) -> PlatformResult<bool> {
        Ok(false)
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

    fn occupancy_attached_to(
        &self,
        _path: &Path,
        _handle: &dyn diskedit::platform::TargetHandle,
        _request: diskedit::platform::OccupancyRequest,
    ) -> PlatformResult<Occupancy> {
        Ok(Occupancy::Idle)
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

impl diskedit::platform::MountControl for LivePlatform {
    fn filesystem_ready(&self, _path: &Path) -> bool {
        self.ready
    }

    fn mount_facts(&self, _path: &Path) -> PlatformResult<MountFacts> {
        Ok(MountFacts::Mounted(MountedFacts::new(
            PathBuf::from("/mnt"),
            PathBuf::from("/dev/sda1"),
            PathBuf::from("/dev/sda"),
            1,
        )))
    }

    fn device_mount_point(&self, _device: &Path) -> PlatformResult<Option<PathBuf>> {
        Ok(Some(PathBuf::from("/mnt")))
    }

    fn verify_online_mount_device(
        &self,
        _facts: &diskedit::platform::MountedFacts,
        _disk_rdev: Option<u64>,
    ) -> PlatformResult<()> {
        Ok(())
    }

    fn partition_mount(&self, _disk: &Path, _partition: u32) -> PlatformResult<PartitionMount> {
        Ok(self.partition_mount.lock().unwrap().clone())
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

    fn kernel_partition(
        &self,
        _disk: &Path,
        _partition: u32,
    ) -> PlatformResult<Option<(u64, u64)>> {
        match *self.kernel.lock().unwrap() {
            Some(geometry) => Ok(Some(geometry)),
            None => Err(PlatformError::not_supported(
                "this test host has no injected kernel partition geometry",
            )),
        }
    }

    fn kernel_partitions(&self, _disk: &Path) -> PlatformResult<Vec<u32>> {
        match *self.kernel.lock().unwrap() {
            Some(_) => Ok(vec![1]),
            None => Err(PlatformError::not_supported(
                "this test host cannot enumerate kernel partitions",
            )),
        }
    }

    fn bind_loop(
        &self,
        _path: &Path,
        _offset: u64,
        _len: u64,
    ) -> diskedit::platform::Launched<diskedit::platform::LoopBindOutcome> {
        diskedit::platform::Launched::Unstarted(PlatformError::not_supported(
            "no loop device in this test",
        ))
    }

    fn release_loop(&self, _binding: diskedit::platform::LoopBinding) -> PlatformResult<()> {
        Err(PlatformError::not_supported("no loop device in this test"))
    }

    fn verify_loop_binding(
        &self,
        _binding: &LoopBinding,
        _target: &Path,
        _expected_target: Fingerprint,
        _offset: u64,
        _len: u64,
    ) -> PlatformResult<()> {
        Err(PlatformError::not_supported(
            "this test host has no loop mapping to verify",
        ))
    }

    fn open_verified_partition(
        &self,
        _disk: &Path,
        _expected_disk_rdev: Option<u64>,
        partition: u32,
        start: u64,
        len: u64,
    ) -> PlatformResult<PathBuf> {
        match *self.verified_partition.lock().unwrap() {
            Some((number, authorized_start, authorized_len))
                if number == partition && authorized_start == start && authorized_len == len =>
            {
                Ok(PathBuf::from("/dev/sda1"))
            }
            Some((number, observed_start, observed_len)) => Err(PlatformError::parse(format!(
                "injected partition #{number} geometry {observed_start}+{observed_len} does not match #{partition} {start}+{len}"
            ))),
            None => Err(PlatformError::not_supported(
                "this test host cannot verify the opened partition node",
            )),
        }
    }

    fn partition_device(&self, _disk: &Path, _number: u32) -> PlatformResult<PathBuf> {
        Ok(PathBuf::from("/dev/sda1"))
    }
}

impl diskedit::platform::HostEnvironment for LivePlatform {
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
}

impl diskedit::platform::PlatformRole for LivePlatform {}

impl Platform for LivePlatform {}

fn image_stamp(bytes: &[u8]) -> TableSnapshot {
    let regions = support::write_context::end_windows(bytes.len() as u64);
    support::write_context::snapshot(bytes, &regions)
}

fn online_execution_plan(bytes: &[u8]) -> diskedit::app::decide::ConfirmedPlan {
    let region = Region::sized(0, 512).expect("表区区间可构造");
    let table = Step::new(
        StepKind::WriteTable {
            intent: diskedit::app::decide::TableWriteIntent::Edit,
            format: TableFormat::Mbr,
            segment_size: 512,
            stamp: image_stamp(bytes).digest(),
            segments: vec![TableSegment {
                region,
                bytes: mbr_lba0(2048, 6144),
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
        support::write_context::for_stamp(image_stamp(bytes)),
    )
    .expect("在线计划可构造");
    let current = Observation::known(IDENTITY, Source::new("test"));
    confirm(plan, true, &current).expect("计划可确认")
}

#[test]
fn online_resize_writes_the_table_then_resizes_the_kernel_view_then_the_filesystem() {
    let bytes = vec![0u8; DISK_BYTES as usize];
    let platform = LivePlatform::new_block(
        bytes.clone(),
        vec![
            Call::Exits(Some(0), String::new()),
            Call::Exits(Some(0), geometry(3072, 1024)),
        ],
    );
    platform.permit_partition(1, 2048 * 512, 6144 * 512);
    let plan = online_execution_plan(&bytes);
    let outcome = resize::run_online(&platform, &plan);
    assert_eq!(
        outcome.state(),
        ExecutionState::Committed,
        "reason={:?}",
        outcome.reason()
    );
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

#[test]
fn online_block_grow_still_requires_the_new_partition_node_after_blkpg() {
    let bytes = vec![0u8; DISK_BYTES as usize];
    let platform = LivePlatform::new_block(bytes.clone(), Vec::new());
    platform.permit_partition(1, 2048 * 512, 6144 * 512);
    // BLKPG 与独立内核回读都报告新长度，只有实际打开的分区节点仍是旧区间。
    *platform.verified_partition.lock().unwrap() = Some((1, 2048 * 512, 1024 * 512));
    let plan = online_execution_plan(&bytes);

    let outcome = resize::run_online(&platform, &plan);

    assert_eq!(
        outcome.state(),
        ExecutionState::NeedsRecovery,
        "{outcome:?}"
    );
    assert_eq!(outcome.failure(), Some(FailureKind::NeedsRecovery));
    assert!(
        outcome.reason().is_some_and(|reason| {
            reason.contains("does not match") && reason.contains("3145728")
        }),
        "grow 必须按 BLKPG 后的新长度核验节点：{outcome:?}"
    );
    assert_eq!(platform.live_calls().len(), 1, "表与 BLKPG 已执行");
    assert!(platform.calls().is_empty(), "节点不符时不得启动 grow 工具");
}

#[test]
fn online_blkpg_success_with_stale_kernel_geometry_stops_before_fs() {
    let bytes = vec![0u8; DISK_BYTES as usize];
    let platform = LivePlatform::new(bytes.clone(), Vec::new());
    *platform.kernel.lock().unwrap() = Some((2048 * 512, 1024 * 512));
    let plan = online_execution_plan(&bytes);

    let outcome = resize::run_online(&platform, &plan);
    assert_eq!(outcome.state(), ExecutionState::CommittedUnsynced);
    assert_eq!(platform.live_calls().len(), 1, "BLKPG 已尝试并返回成功");
    assert!(
        platform.calls().is_empty(),
        "读回旧几何时不得启动在线 FS 工具"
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
        vec![Region::sized(2048 * 512, 1024 * 512).expect("收缩前旧分区区间")],
    );
    let table = Step::new(
        StepKind::WriteTable {
            intent: diskedit::app::decide::TableWriteIntent::Edit,
            format: TableFormat::Mbr,
            segment_size: 512,
            stamp: image_stamp(bytes).digest(),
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
        support::write_context::for_stamp(image_stamp(bytes)),
    )
    .expect("在线计划可构造");
    let current = Observation::known(IDENTITY, Source::new("test"));
    confirm(plan, true, &current).expect("计划可确认")
}

#[test]
fn online_block_btrfs_shrink_binds_the_old_partition_before_writing_the_table() {
    let bytes = vec![0u8; DISK_BYTES as usize];
    let platform = LivePlatform::new_block(
        bytes.clone(),
        vec![
            Call::Exits(Some(0), String::new()),
            Call::Exits(Some(0), superblock(SHRUNK_BYTES, 4096)),
        ],
    );
    platform.permit_partition(1, 2048 * 512, 1024 * 512);
    *platform.kernel.lock().unwrap() = Some((2048 * 512, SHRUNK_BYTES));
    let plan = online_shrink_execution_plan(&bytes);
    let outcome = resize::run_online(&platform, &plan);
    assert_eq!(
        outcome.state(),
        ExecutionState::Committed,
        "reason={:?}; calls={:?}",
        outcome.reason(),
        platform.calls()
    );
    assert_eq!(exit::exit_of(&outcome), exit::SUCCESS);
    assert_eq!(
        platform.calls(),
        vec![
            Program::from_kind(ProgramKind::Btrfs),
            Program::from_kind(ProgramKind::Btrfs)
        ]
    );
    assert_eq!(platform.live_calls(), vec![(1, 2048 * 512, SHRUNK_BYTES)]);
    assert_eq!(
        platform.arg_calls()[0].1,
        vec![
            "filesystem".to_owned(),
            "resize".to_owned(),
            SHRUNK_BYTES.to_string(),
            "/mnt".to_owned()
        ],
        "非整 KiB 的扇区目标必须按字节精确传给 btrfs"
    );
}

#[test]
fn online_block_btrfs_shrink_rejects_an_unauthorized_partition_before_tool_start() {
    for (name, start, len) in [
        ("new length before BLKPG", 2048 * 512, SHRUNK_BYTES),
        ("wrong start", 2049 * 512, 1024 * 512),
        ("larger length", 2048 * 512, 2048 * 512),
    ] {
        let bytes = vec![0u8; DISK_BYTES as usize];
        let platform = LivePlatform::new_block(
            bytes.clone(),
            vec![Call::Exits(Some(0), superblock(SHRUNK_BYTES, 4096))],
        );
        platform.permit_partition(1, start, len);
        let plan = online_shrink_execution_plan(&bytes);

        let outcome = resize::run_online(&platform, &plan);

        assert_eq!(
            outcome.state(),
            ExecutionState::Unwritten,
            "{name}: 在线工具未启动且 pre-spawn 复核拒绝时 Fresh 意图撤回，退回未写：{outcome:?}"
        );
        assert_eq!(
            outcome.failure(),
            Some(FailureKind::FailedBeforeWrite),
            "{name}: 设备绑定几何错误的 Platform 类失败撤回后按环境失败归类：{outcome:?}"
        );
        assert_eq!(exit::exit_of(&outcome), exit::ENVIRONMENT, "{name}");
        assert!(
            outcome.reason().is_some_and(|reason| {
                reason.contains("does not match") && reason.contains("1048576+524288")
            }),
            "{name}: 必须保留设备几何拒绝原因：{outcome:?}"
        );
        assert!(platform.calls().is_empty(), "{name}: 工具不得启动");
        assert!(platform.live_calls().is_empty(), "{name}: 不得写表或 BLKPG");
        assert!(
            !platform.files.lock().unwrap().contains_key(&record_path()),
            "{name}: Fresh 未启动意图撤回后盘上记录文件必须删除"
        );
        assert_eq!(
            *platform.image.lock().unwrap(),
            bytes,
            "{name}: 撤回后目标字节必须逐字节未变"
        );
    }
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

// --- 表后扩容必须先证明当前表/内核几何 ---------------------------------------

/// 离线扩容：表后区间是新长度；与收缩计划不同，工具目标为新分区。
fn offline_ext_grow_execution_plan(bytes: &[u8]) -> diskedit::app::decide::ConfirmedPlan {
    let table_region = Region::sized(0, 512).expect("表区区间可构造");
    let table = Step::new(
        StepKind::WriteTable {
            intent: diskedit::app::decide::TableWriteIntent::Edit,
            format: TableFormat::Mbr,
            segment_size: 512,
            stamp: image_stamp(bytes).digest(),
            segments: vec![TableSegment {
                region: table_region,
                bytes: mbr_lba0(2048, 6144),
            }],
        },
        vec![table_region],
    );
    let grow = Step::new(
        StepKind::GrowFilesystem {
            partition: 1,
            filesystem: FsKind::Ext,
            bytes: 6144 * 512,
        },
        vec![Region::sized(2048 * 512, 6144 * 512).expect("新分区区间")],
    );
    let plan = Plan::write(
        vec![table, grow],
        IDENTITY.try_strong().expect("强身份"),
        support::write_context::for_stamp(image_stamp(bytes)),
    )
    .expect("离线扩容计划可构造");
    let current = Observation::known(IDENTITY, Source::new("test"));
    confirm(plan, true, &current).expect("计划可确认")
}

#[test]
fn offline_grow_stops_before_fs_tools_when_whole_disk_refresh_fails() {
    let bytes = mbr_lba0(2048, 1024);
    let mut disk = vec![0u8; DISK_BYTES as usize];
    disk[..512].copy_from_slice(&bytes);
    let platform = LivePlatform::new_block(disk.clone(), Vec::new());
    *platform.refresh_ok.lock().unwrap() = false;
    platform.permit_partition(1, 2048 * 512, 6144 * 512);
    let plan = offline_ext_grow_execution_plan(&disk);

    let outcome = resize::run(&platform, Path::new("/dev/sda"), &plan);
    assert_eq!(outcome.state(), ExecutionState::CommittedUnsynced);
    assert!(
        platform.calls().is_empty(),
        "refresh 失败后不得启动 e2fsck/resize2fs"
    );
    assert!(
        outcome
            .reason()
            .is_some_and(|why| why.contains("no filesystem/PV tool"))
    );
}

#[test]
fn offline_grow_stops_before_fs_tools_when_kernel_geometry_is_stale() {
    let bytes = mbr_lba0(2048, 1024);
    let mut disk = vec![0u8; DISK_BYTES as usize];
    disk[..512].copy_from_slice(&bytes);
    let platform = LivePlatform::new_block(disk.clone(), Vec::new());
    // 表后节点核验给出新几何，但 gate 的独立 kernel 读取仍是旧长度。
    *platform.verified_partition.lock().unwrap() = Some((1, 2048 * 512, 6144 * 512));
    *platform.kernel.lock().unwrap() = Some((2048 * 512, 1024 * 512));
    let plan = offline_ext_grow_execution_plan(&disk);

    let outcome = resize::run(&platform, Path::new("/dev/sda"), &plan);
    assert_eq!(outcome.state(), ExecutionState::CommittedUnsynced);
    assert_eq!(exit::exit_of(&outcome), exit::PARTIAL);
    let reason = outcome.reason().expect("committed-unsynced 原因");
    assert!(
        reason.contains("the partition table was committed by this execution")
            && reason.contains("the current table and kernel geometry disagree")
            && !reason.contains("post-table")
            && !reason.contains("the table is committed but"),
        "只有本次真实表提交才使用 committed-unsynced 上下文：{reason}"
    );
    assert!(
        platform.calls().is_empty(),
        "真实表提交后的旧内核几何仍按 committed-unsynced 停止，且不得启动 FS 工具"
    );
    assert_eq!(platform.live_calls().len(), 0, "离线表路径不走 BLKPG");
}

#[test]
fn offline_grow_keeps_an_unfinished_intent_record_when_the_partition_node_mismatches() {
    let bytes = mbr_lba0(2048, 1024);
    let mut disk = vec![0u8; DISK_BYTES as usize];
    disk[..512].copy_from_slice(&bytes);
    let platform = LivePlatform::new_block(disk.clone(), Vec::new());
    // 内核 geometry 已新，但打开的分区节点仍指向旧长度（或另一对象）。
    *platform.kernel.lock().unwrap() = Some((2048 * 512, 6144 * 512));
    *platform.verified_partition.lock().unwrap() = Some((1, 2048 * 512, 1024 * 512));
    let plan = offline_ext_grow_execution_plan(&disk);

    let outcome = resize::run(&platform, Path::new("/dev/sda"), &plan);
    assert_eq!(
        outcome.state(),
        ExecutionState::NeedsRecovery,
        "表已提交，失败按已写归档"
    );
    assert!(platform.calls().is_empty(), "rdev/几何不符不得启动 FS 工具");
    let files = platform.files.lock().unwrap();
    assert_eq!(
        files.len(),
        1,
        "表提交后、内容完成前必须保留一条阶段意图记录"
    );
    let decoded = decode(files.values().next().unwrap()).expect("记录可解码");
    assert!(
        decoded
            .frames
            .iter()
            .all(|frame| !frame.completed && frame.kind == diskedit_core::record::FrameKind::Intent),
        "设备核验失败时只能留下未完成的阶段意图，不得有内容完成帧：{:?}",
        decoded.frames
    );
}

#[test]
fn offline_grow_continues_only_after_table_kernel_and_node_match() {
    let bytes = mbr_lba0(2048, 1024);
    let mut disk = vec![0u8; DISK_BYTES as usize];
    disk[..512].copy_from_slice(&bytes);
    let platform = LivePlatform::new_block(
        disk.clone(),
        vec![
            Call::Exits(Some(0), String::new()),
            Call::Exits(Some(0), String::new()),
            Call::Exits(Some(0), geometry(3072, 1024)),
        ],
    );
    platform.permit_partition(1, 2048 * 512, 6144 * 512);
    let plan = offline_ext_grow_execution_plan(&disk);

    let outcome = resize::run(&platform, Path::new("/dev/sda"), &plan);
    assert_eq!(
        outcome.state(),
        ExecutionState::Committed,
        "reason={:?}",
        outcome.reason()
    );
    assert_eq!(
        platform.calls(),
        vec![
            Program::from_kind(ProgramKind::E2fsck),
            Program::from_kind(ProgramKind::Resize2fs),
            Program::from_kind(ProgramKind::Dumpe2fs),
        ]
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
        vec![Region::sized(2048 * 512, 1024 * 512).expect("收缩前旧分区区间")],
    );
    let table = Step::new(
        StepKind::WriteTable {
            intent: diskedit::app::decide::TableWriteIntent::Edit,
            format: TableFormat::Mbr,
            segment_size: 512,
            stamp: image_stamp(bytes).digest(),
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
        support::write_context::for_stamp(image_stamp(bytes)),
    )
    .expect("离线收缩计划可构造");
    let current = Observation::known(IDENTITY, Source::new("test"));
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
    platform.permit_partition(1, 2048 * 512, 1024 * 512);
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
    platform.permit_partition(1, 2048 * 512, 1024 * 512);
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
    platform.permit_partition(1, 2048 * 512, 1024 * 512);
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
        support::write_context::for_stamp(image_stamp(bytes)),
    )
    .expect("swap 计划可构造");
    let current = Observation::known(IDENTITY, Source::new("test"));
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
            stamp: image_stamp(bytes).digest(),
            segments: vec![TableSegment {
                region: table_region,
                bytes: mbr_lba0(u32::try_from(start_bytes / 512).expect("起点"), 1),
            }],
        },
        vec![table_region],
    );
    let swap_region = Region::sized(start_bytes, 512).expect("首部区间可构造");
    let swap = Step::new(
        StepKind::RebuildSwap {
            partition: 1,
            start_bytes,
            // `bytes` 与声明区域一样是分区长度，不是分区终点。
            bytes: 512,
        },
        vec![swap_region],
    );
    let plan = Plan::write(
        vec![table, swap],
        IDENTITY.try_strong().expect("强身份"),
        support::write_context::for_stamp(image_stamp(bytes)),
    )
    .expect("换区计划可构造");
    let current = Observation::known(IDENTITY, Source::new("test"));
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
    platform.permit_partition(1, 4096, 512);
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
        occupancy: Probe::Known(Occupancy::UsedByDeviceMapper {
            evidence: "held by dm-0".to_owned(),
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
        (Program::from_kind(ProgramKind::Vgs), true),
        (Program::from_kind(ProgramKind::Pvresize), true),
    ];
    snapshot.lvm = Some(LvmFacts {
        selection: None,
        allocated_end: Ok(0),
        current: None,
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
        lv_target,
        ..
    } = kinds[2]
    else {
        panic!("the third step must grow the PV: {kinds:?}");
    };
    assert_eq!(*partition, 1);
    assert_eq!(*start_bytes, 2048 * 512);
    assert_eq!(*old_bytes, 1024 * 512);
    assert_eq!(*new_bytes, 6144 * 512);
    assert!(lv_target.is_none());
}

#[test]
fn rerun_after_pv_table_commit_plans_only_the_lvm_grow_chain() {
    let target_bytes = 2048 * 512;
    let mut snapshot = pv_online_snapshot(2048, 2048);
    // 镜像离线 PV 路径；在线 held 路径不允许凭空重建 LV 增量。
    snapshot.target.kind = TargetKind::File;
    // 这两例只重建判定计划；Losetup 仅需通过镜像 PV 的工具可用性检查。
    snapshot
        .tools
        .push((Program::from_kind(ProgramKind::Losetup), true));
    snapshot.partition_usage = None;
    snapshot.online = None;
    snapshot.content_size = Some(Ok(diskedit::app::observe::ContentSize::Pv(
        diskedit::app::observe::LvmCurrent {
            dev_size: target_bytes,
            pv_size: 1024 * 512,
            pv_pe_count: 1,
        },
    )));
    let decision = diskedit::app::decide::command::resize::decide(
        &snapshot,
        &resize_request(None, Some(4095)),
    );
    let diskedit::app::decide::Decision::Execute { plan, .. } = decision else {
        panic!("PV 未吸收空间时应只补 LvmGrowChain：{decision:?}");
    };
    assert_eq!(plan.steps().len(), 1, "{:?}", plan.steps());
    assert!(
        matches!(plan.steps()[0].kind, StepKind::LvmGrowChain { new_bytes, .. } if new_bytes == target_bytes),
        "{:?}",
        plan.steps()
    );
}

#[test]
fn rerun_after_pv_table_commit_rejects_a_pv_above_the_partition_boundary() {
    let mut snapshot = pv_online_snapshot(2048, 2048);
    snapshot.target.kind = TargetKind::File;
    snapshot
        .tools
        .push((Program::from_kind(ProgramKind::Losetup), true));
    snapshot.partition_usage = None;
    snapshot.online = None;
    snapshot.content_size = Some(Ok(diskedit::app::observe::ContentSize::Pv(
        diskedit::app::observe::LvmCurrent {
            dev_size: 3072 * 512,
            pv_size: 3072 * 512,
            pv_pe_count: 2048,
        },
    )));
    let decision = diskedit::app::decide::command::resize::decide(
        &snapshot,
        &resize_request(None, Some(4095)),
    );
    assert!(
        matches!(
            decision,
            diskedit::app::decide::Decision::Refuse(
                diskedit::app::decide::Refusal::RecoveryRefused { .. }
            )
        ),
        "PV 的 pv_size 大于分区边界时不得折叠成 Unchanged/Complete：{decision:?}"
    );
}

#[test]
fn rerun_after_pv_table_commit_adopts_only_a_bound_lvm_stage() {
    let target_bytes = 2048 * 512;
    let old_bytes = target_bytes / 2;
    let original_digest = [0xD; 32];
    let mut snapshot = pv_online_snapshot(2048, 2048);
    snapshot.target.kind = TargetKind::File;
    // 这两例只重建判定计划；Losetup 仅需通过镜像 PV 的工具可用性检查。
    snapshot
        .tools
        .push((Program::from_kind(ProgramKind::Losetup), true));
    snapshot.partition_usage = None;
    snapshot.online = None;
    snapshot.content_size = Some(Ok(diskedit::app::observe::ContentSize::Pv(
        diskedit::app::observe::LvmCurrent {
            dev_size: target_bytes,
            pv_size: old_bytes,
            pv_pe_count: 1,
        },
    )));
    let lvm_step = Step::new(
        StepKind::LvmGrowChain {
            partition: 1,
            start_bytes: 2048 * 512,
            old_bytes,
            new_bytes: target_bytes,
            lv_target: None,
        },
        vec![Region::sized(2048 * 512, target_bytes).expect("PV 区间")],
    );
    let stage = diskedit::app::decide::plan::digest::request_digest(
        Some(IDENTITY),
        std::slice::from_ref(&lvm_step),
    );
    let lvm_intent = diskedit::app::recovery::bind_stage_intent_parts(
        b"lvm-pv",
        stage,
        original_digest,
        old_bytes,
    );
    snapshot.prior = pending_content_record(IDENTITY, original_digest, &lvm_intent);
    attach_record_bytes(&mut snapshot);
    let decision = diskedit::app::decide::command::resize::decide(
        &snapshot,
        &resize_request(None, Some(4095)),
    );
    let diskedit::app::decide::Decision::Execute { plan, .. } = decision else {
        panic!("LVM 意图与阶段摘要应匹配唯一剩余 LvmGrowChain：{decision:?}");
    };
    assert_eq!(plan.request_digest(), stage);

    let fs_intent =
        diskedit::app::recovery::bind_stage_intent_parts(b"filesystem", stage, original_digest, 0);
    snapshot.prior = pending_content_record(IDENTITY, original_digest, &fs_intent);
    let decision = diskedit::app::decide::command::resize::decide(
        &snapshot,
        &resize_request(None, Some(4095)),
    );
    assert!(
        matches!(
            decision,
            diskedit::app::decide::Decision::Refuse(Refusal::RecordConflict { .. })
        ),
        "FS 标签不得为 LVM 剩余步骤授权：{decision:?}"
    );
}

#[test]
fn pv_online_requires_structured_dm_evidence_not_any_used_holder() {
    for (kind, evidence) in [
        ("md", "held by md0"),
        ("mount", "mounted from /dev/sda1"),
        ("other", "held by some-holder"),
        // 即使文案声称 dm，普通 Used 也不能通过解析字符串升级。
        ("misleading", "held by dm-0"),
    ] {
        let mut snapshot = pv_online_snapshot(2048, 1024);
        let Some(PartitionUsageFacts::Device { occupancy, .. }) = snapshot.partition_usage.as_mut()
        else {
            unreachable!();
        };
        *occupancy = Probe::Known(Occupancy::Used {
            evidence: evidence.to_owned(),
        });
        let request = resize_request(Some(SizeSpec::Grow), None);
        assert!(
            !matches!(
                diskedit::app::decide::command::resize::decide(&snapshot, &request),
                diskedit::app::decide::Decision::Execute { .. }
            ),
            "{kind}: 非结构化 DM 证据不得进入在线 PV 路径"
        );
        assert!(
            matches!(refuse_of(&snapshot), Refusal::Occupied { .. }),
            "{kind}: 其他 Used 必须交回普通占用准入拒绝"
        );
    }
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
            stamp: image_stamp(bytes).digest(),
            segments: vec![TableSegment {
                region: table_region,
                bytes: mbr_lba0(2048, 6144),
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
            lv_target: None,
        },
        vec![lvm_region],
    );
    let plan = Plan::write(
        vec![table, refresh, lvm],
        IDENTITY.try_strong().expect("强身份"),
        support::write_context::for_stamp(image_stamp(bytes)),
    )
    .expect("在线 PV 计划可构造");
    let current = Observation::known(IDENTITY, Source::new("test"));
    confirm(plan, true, &current).expect("计划可确认")
}

#[test]
fn pv_online_runs_the_pv_chain_only_after_the_kernel_view() {
    let bytes = vec![0u8; DISK_BYTES as usize];
    // 写前读一次 PV 报表（设备视图仍未到目标边界，必须 apply），Pvresize
    // 随后失败：表与内核视图已成，PV 链失败应归档为待恢复。
    let pvs_row = "/dev/sda1|2097152|1572864|1048576|1|0\n";
    let platform = LivePlatform::new_block(
        bytes.clone(),
        vec![
            Call::Exits(Some(0), pvs_row.to_string()),
            Call::Exits(Some(1), String::new()),
        ],
    );
    platform.permit_partition(1, 2048 * 512, PV_NEW_BYTES);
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
fn pv_online_lvm_device_failure_after_table_commit_is_not_reported_unwritten() {
    let bytes = vec![0u8; DISK_BYTES as usize];
    let platform = LivePlatform::new_block(bytes.clone(), Vec::new());
    platform.permit_partition(1, 2048 * 512, PV_NEW_BYTES);
    // 表与 BLKPG/内核几何均成功，仅让随后的 LVM 设备绑定在自身意图帧前失败。
    *platform.verified_partition.lock().unwrap() = None;
    let plan = pv_online_execution_plan(&bytes);

    let outcome = resize::run_pv_online(&platform, &plan);

    assert_eq!(platform.live_calls().len(), 1);
    assert!(
        platform.calls().is_empty(),
        "设备核验失败时不得启动 pvs/pvresize：{:?}",
        platform.calls()
    );
    assert_eq!(
        outcome.state(),
        ExecutionState::NeedsRecovery,
        "表已提交且阶段意图记录仍在，不能报 Unwritten：{:?}",
        outcome.reason()
    );
    assert_eq!(exit::exit_of(&outcome), exit::PARTIAL);
    let files = platform.files.lock().unwrap();
    assert_eq!(
        files.len(),
        1,
        "表提交后、LVM 内容完成前必须保留阶段意图记录供续跑或人工恢复"
    );
    let decoded = decode(files.values().next().unwrap()).expect("记录可解码");
    assert!(
        decoded.frames.iter().all(
            |frame| frame.kind == diskedit_core::record::FrameKind::Intent && !frame.completed
        ),
        "前置失败只留下未完成的阶段意图：{:?}",
        decoded.frames
    );
}

const SATISFIED_START_BYTES: u64 = 2048 * 512;
const SATISFIED_OLD_BYTES: u64 = 20 << 20;
const SATISFIED_NEW_BYTES: u64 = 40 << 20;
const SATISFIED_DISK_BYTES: u64 = 64 << 20;
const SATISFIED_NEW_SECTORS: u32 = (SATISFIED_NEW_BYTES / 512) as u32;
/// 已吸收目标的 `pvs` 行：40 MiB 设备、1 MiB pe_start、4 MiB extent、9 个 extent。
const SATISFIED_PVS_ROW: &str = "/dev/sda1|41943040|37748736|1048576|9|0\n";

fn pv_online_already_satisfied_image() -> Vec<u8> {
    let mut bytes = vec![0u8; SATISFIED_DISK_BYTES as usize];
    bytes[..512].copy_from_slice(&mbr_lba0(2048, SATISFIED_NEW_SECTORS));
    bytes
}

/// 复合计划：写表 → 同步内核视图 → LVM 扩容；表段与当前盘面字节相同，
/// 使同一计划可重复执行到 LVM 阶段。
fn pv_online_already_satisfied_plan(bytes: &[u8]) -> diskedit::app::decide::ConfirmedPlan {
    let table_region = Region::sized(0, 512).expect("表区区间可构造");
    let table = Step::new(
        StepKind::WriteTable {
            intent: diskedit::app::decide::TableWriteIntent::Edit,
            format: TableFormat::Mbr,
            segment_size: 512,
            stamp: image_stamp(bytes).digest(),
            segments: vec![TableSegment {
                region: table_region,
                bytes: mbr_lba0(2048, SATISFIED_NEW_SECTORS),
            }],
        },
        vec![table_region],
    );
    let refresh = Step::new(
        StepKind::RefreshKernelView {
            disk: PathBuf::from("/dev/sda"),
            partition: 1,
            start_bytes: SATISFIED_START_BYTES,
            bytes: SATISFIED_NEW_BYTES,
        },
        Vec::new(),
    );
    let lvm_region =
        Region::sized(SATISFIED_START_BYTES, SATISFIED_NEW_BYTES).expect("PV 区间可构造");
    let lvm = Step::new(
        StepKind::LvmGrowChain {
            partition: 1,
            start_bytes: SATISFIED_START_BYTES,
            old_bytes: SATISFIED_OLD_BYTES,
            new_bytes: SATISFIED_NEW_BYTES,
            lv_target: None,
        },
        vec![lvm_region],
    );
    let plan = Plan::write(
        vec![table, refresh, lvm],
        IDENTITY.try_strong().expect("强身份"),
        support::write_context::for_stamp(image_stamp(bytes)),
    )
    .expect("在线 PV 计划可构造");
    let current = Observation::known(IDENTITY, Source::new("test"));
    confirm(plan, true, &current).expect("计划可确认")
}

#[test]
fn a_satisfied_pv_step_after_the_table_stage_skips_pvresize_on_composite_rerun() {
    let bytes = pv_online_already_satisfied_image();
    let plan = pv_online_already_satisfied_plan(&bytes);
    // 目标与旧的 PV 布局同属一个 4 MiB extent：首跑前设备仍停在旧目标
    // 20 MiB / 4 个 extent，pvresize 后到达 40 MiB / 9 个 extent。
    let old_row = "/dev/sda1|20971520|16777216|1048576|4|0\n";
    let platform = LivePlatform::new_block(
        bytes,
        vec![
            Call::Exits(Some(0), old_row.to_owned()),
            Call::Exits(Some(0), String::new()),
            Call::Exits(Some(0), SATISFIED_PVS_ROW.to_owned()),
        ],
    );
    platform.permit_partition(1, SATISFIED_START_BYTES, SATISFIED_NEW_BYTES);
    // 第一次运行在 LVM 阶段的目标屏障（第 2 次 barrier：表写收尾、PV 外部动作收尾）
    // 失败，保留阶段记录供同一复合计划重跑。
    *platform.fail_barrier_at.lock().unwrap() = 2;

    let first = resize::run_pv_online(&platform, &plan);
    assert_eq!(
        first.state(),
        ExecutionState::NeedsRecovery,
        "屏障失败后必须保留待恢复记录：{first:?}"
    );
    assert_eq!(
        platform.calls(),
        vec![
            Program::from_kind(ProgramKind::Pvs),
            Program::from_kind(ProgramKind::Pvresize),
            Program::from_kind(ProgramKind::Pvs)
        ],
        "首跑即使表已提交，也必须执行 pvresize 并由吸收证明复核：{:?}",
        platform.arg_calls()
    );
    assert_eq!(
        platform.files.lock().unwrap().len(),
        1,
        "LVM 阶段未收尾时阶段记录必须保留"
    );

    *platform.fail_barrier_at.lock().unwrap() = 0;
    platform
        .replies
        .lock()
        .unwrap()
        .push_back(Call::Exits(Some(0), SATISFIED_PVS_ROW.to_owned()));
    let second = resize::run_pv_online(&platform, &plan);
    assert_eq!(
        second.state(),
        ExecutionState::Committed,
        "接手续跑记录的同一计划重跑必须收敛成功：{second:?}"
    );
    assert_eq!(
        platform.calls(),
        vec![
            Program::from_kind(ProgramKind::Pvs),
            Program::from_kind(ProgramKind::Pvresize),
            Program::from_kind(ProgramKind::Pvs),
            Program::from_kind(ProgramKind::Pvs)
        ],
        "复合计划续跑时表步已记账，已满足目标的 PV 步骤只读回一次，不得重跑 pvresize：{:?}",
        platform.arg_calls()
    );
    assert!(
        platform.files.lock().unwrap().is_empty(),
        "收敛完成后记录应已提交并清理"
    );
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

#[test]
fn pv_online_stale_kernel_geometry_skips_all_pv_tools() {
    let bytes = vec![0u8; DISK_BYTES as usize];
    let platform = LivePlatform::new_block(bytes.clone(), Vec::new());
    *platform.kernel.lock().unwrap() = Some((2048 * 512, 1024 * 512));
    let plan = pv_online_execution_plan(&bytes);

    let outcome = resize::run_pv_online(&platform, &plan);
    assert_eq!(outcome.state(), ExecutionState::CommittedUnsynced);
    assert_eq!(platform.live_calls().len(), 1);
    assert!(
        platform.calls().is_empty(),
        "旧内核几何时连只读 pvs 都不应作为 PV 链的一部分启动：{:?}",
        platform.calls()
    );
}

// --- 三态占用：Unknown 一律拒绝，确定空闲仍放行 -------------------------------

/// 块设备上的离线分区现场：整盘空闲，分区级使用事实可逐项改写。
fn relative_plus_one_mib_request() -> Request {
    let mut resize = resize_command(
        Some(SizeSpec::Delta {
            grow: true,
            bytes: 1 << 20,
        }),
        None,
    );
    resize.partition = Some(PartitionSelector::Number(1));
    Request::new(
        TargetSpec::new("/dev/sda", Some(PartitionSelector::Number(1))),
        Command::Resize(resize),
    )
    .with_confirmation(true)
}

fn ext_partition_image(start: u32, sectors: u32) -> Vec<u8> {
    let mut image = vec![0u8; DISK_BYTES as usize];
    image[..512].copy_from_slice(&mbr_lba0(start, sectors));
    write_ext_superblock(&mut image, start);
    image
}

#[test]
fn rerunning_the_same_relative_resize_after_table_commit_keeps_the_bound_target() {
    let start = 2048u32;
    let old_sectors = 1024u32;
    let image = ext_partition_image(start, old_sectors);
    let request = relative_plus_one_mib_request();
    let target_bytes = (old_sectors as u64 + 2048) * 512;
    let target_end = start as u64 + old_sectors as u64 + 2048 - 1;

    let first = LivePlatform::new_block(image, vec![Call::Exits(Some(0), geometry(128, 4096))]);
    first.permit_partition(1, start as u64 * 512, old_sectors as u64 * 512);
    *first.kernel.lock().unwrap() = Some((start as u64 * 512, old_sectors as u64 * 512));
    let snapshot =
        diskedit::app::observe::capture_resize(&first, &request).expect("首次观察应成功");
    let Decision::Execute { plan, .. } =
        diskedit::app::decide::command::resize::decide(&snapshot, &request)
    else {
        panic!("首次相对扩容应给出执行计划");
    };
    let current = Observation::known(IDENTITY, Source::new("test"));
    let plan = confirm(plan, true, &current).expect("首次计划可确认");
    let first_outcome = diskedit::app::execute::run(&first, Path::new("/dev/sda"), &plan);
    assert_eq!(
        first_outcome.state(),
        ExecutionState::CommittedUnsynced,
        "内核视图仍旧时必须在内容阶段前停下：{first_outcome:?}"
    );

    let record = first
        .files
        .lock()
        .unwrap()
        .get(&record_path())
        .cloned()
        .expect("表提交后、内容完成前必须保留阶段意图记录");
    assert!(!record.is_empty());

    let saved_image = first.image.lock().unwrap().clone();
    let second =
        LivePlatform::new_block(saved_image, vec![Call::Exits(Some(0), geometry(128, 4096))]);
    *second.files.lock().unwrap() = first.files.lock().unwrap().clone();
    second.permit_partition(1, start as u64 * 512, target_bytes);
    *second.kernel.lock().unwrap() = Some((start as u64 * 512, target_bytes));

    let snapshot =
        diskedit::app::observe::capture_resize(&second, &request).expect("重跑观察应成功");
    let Decision::Execute { plan, .. } =
        diskedit::app::decide::command::resize::decide(&snapshot, &request)
    else {
        panic!("重跑同一相对 argv 应继续原目标并补完内容阶段");
    };
    assert_eq!(
        plan.steps().len(),
        1,
        "表已提交后不得按新当前尺寸再次写表：{:?}",
        plan.steps()
    );
    assert!(
        matches!(
            plan.steps()[0].kind,
            StepKind::GrowFilesystem { bytes, .. } if bytes == target_bytes
        ),
        "剩余内容必须绑定原绝对目标 {target_bytes} 字节：{:?}",
        plan.steps()
    );

    second.replies.lock().unwrap().extend([
        Call::Exits(Some(0), String::new()),
        Call::Exits(Some(0), String::new()),
        Call::Exits(Some(0), geometry(target_bytes / 4096, 4096)),
    ]);
    let plan = confirm(plan, true, &current).expect("剩余阶段计划可确认");
    let outcome = diskedit::app::execute::run(&second, Path::new("/dev/sda"), &plan);
    assert_eq!(
        outcome.state(),
        ExecutionState::Committed,
        "完成剩余内容后应提交：{outcome:?}"
    );
    assert!(
        !second.files.lock().unwrap().contains_key(&record_path()),
        "内容完成并核验后必须清理记录"
    );
    let bytes = second.image.lock().unwrap().clone();
    let first_lba = u32::from_le_bytes(bytes[454..458].try_into().unwrap());
    let sectors = u32::from_le_bytes(bytes[458..462].try_into().unwrap());
    assert_eq!(first_lba as u64, start as u64);
    assert_eq!(
        first_lba as u64 + sectors as u64 - 1,
        target_end,
        "重跑不得把分区终点二次扩张"
    );
}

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

fn idle_device_usage(number: u32) -> PartitionUsageFacts {
    PartitionUsageFacts::Device {
        number,
        mount: Probe::Known(PartitionMount::NotMounted),
        swap_active: Probe::Known(false),
        occupancy: Probe::Known(Occupancy::Idle),
    }
}

#[test]
fn table_extras_reach_the_execution_snapshot_and_unknown_sets_are_refused() {
    let mut snapshot = block_partition_snapshot(2048, 1024);
    snapshot.table_partitions = Probe::Known(vec![idle_device_usage(7)]);
    let decision = diskedit::app::decide::command::resize::decide(
        &snapshot,
        &resize_request(Some(SizeSpec::Grow), None),
    );
    let Decision::Execute { plan, .. } = decision else {
        panic!("空闲表外分区不应阻止扩容：{decision:?}");
    };
    let extra = &plan
        .context()
        .expect("写计划带占用快照")
        .occupancy()
        .extra_partitions;
    assert_eq!(
        extra
            .iter()
            .map(PartitionUsageFacts::number)
            .collect::<Vec<_>>(),
        vec![7],
        "表外内核分区必须进入执行期重探列表"
    );

    snapshot.table_partitions = Probe::Unknown {
        why: "kernel enumeration incomplete".to_owned(),
    };
    assert!(matches!(
        refuse_of(&snapshot),
        Refusal::OccupancyUnknown { .. }
    ));

    let mut occupied_extra = idle_device_usage(7);
    let PartitionUsageFacts::Device { occupancy, .. } = &mut occupied_extra else {
        unreachable!();
    };
    *occupancy = Probe::Known(Occupancy::Used {
        evidence: "old kernel child is mounted".to_owned(),
    });
    snapshot.table_partitions = Probe::Known(vec![occupied_extra]);
    assert!(matches!(refuse_of(&snapshot), Refusal::Occupied { .. }));
}

#[test]
fn online_selected_mount_exception_does_not_cover_other_partitions() {
    let selected = PartitionUsageFacts::Device {
        number: 1,
        mount: Probe::Known(PartitionMount::Here {
            mount_point: PathBuf::from("/mnt"),
        }),
        swap_active: Probe::Known(false),
        occupancy: Probe::Known(Occupancy::Idle),
    };
    let mut snapshot = online_snapshot(2048, 1024);
    snapshot.partition_usage = Some(selected.clone());
    snapshot.table_partitions = Probe::Known(vec![selected.clone(), idle_device_usage(7)]);
    let decision = diskedit::app::decide::command::resize::decide(
        &snapshot,
        &resize_request(Some(SizeSpec::Grow), None),
    );
    let Decision::Execute { .. } = decision else {
        panic!("选中号 Here 应保留在线例外，其他空闲号码不得被连带拒绝：{decision:?}");
    };

    let mut occupied_extra = idle_device_usage(7);
    let PartitionUsageFacts::Device { occupancy, .. } = &mut occupied_extra else {
        unreachable!();
    };
    *occupancy = Probe::Known(Occupancy::Used {
        evidence: "old kernel child is mounted".to_owned(),
    });
    snapshot.table_partitions = Probe::Known(vec![selected, occupied_extra]);
    assert!(matches!(refuse_of(&snapshot), Refusal::Occupied { .. }));

    snapshot.table_partitions = Probe::Unknown {
        why: "kernel #7 disappeared".to_owned(),
    };
    assert!(matches!(
        refuse_of(&snapshot),
        Refusal::OccupancyUnknown { .. }
    ));
}

#[test]
fn online_selected_partition_incompatible_occupancy_is_refused() {
    let mut snapshot = online_snapshot(2048, 1024);
    let selected = PartitionUsageFacts::Device {
        number: 1,
        mount: Probe::Known(PartitionMount::Here {
            mount_point: PathBuf::from("/mnt"),
        }),
        swap_active: Probe::Known(false),
        occupancy: Probe::Known(Occupancy::Mounted {
            evidence: "mounted from /mnt".to_owned(),
        }),
    };
    snapshot.partition_usage = Some(selected.clone());
    snapshot.table_partitions = Probe::Known(vec![selected.clone()]);
    let Decision::Execute { .. } = diskedit::app::decide::command::resize::decide(
        &snapshot,
        &resize_request(Some(SizeSpec::Grow), None),
    ) else {
        panic!("仅挂载占用的选中分区应走在线路径");
    };

    for occupancy in [
        Occupancy::Used {
            evidence: "held by md0".to_owned(),
        },
        Occupancy::UsedByDeviceMapper {
            evidence: "held by dm-0".to_owned(),
        },
        Occupancy::MultiDeviceBtrfsMember {
            evidence: "member of a 2-device btrfs filesystem".to_owned(),
        },
    ] {
        let mut facts = selected.clone();
        let PartitionUsageFacts::Device {
            occupancy: slot, ..
        } = &mut facts
        else {
            unreachable!();
        };
        *slot = Probe::Known(occupancy);
        snapshot.partition_usage = Some(facts.clone());
        snapshot.table_partitions = Probe::Known(vec![facts]);
        assert!(
            matches!(
                refuse_of(&snapshot),
                Refusal::Occupied { .. } | Refusal::ContentUnsupported { .. }
            ),
            "incompatible holder on the selected partition must be refused"
        );
    }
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

fn pv_pvs_pipe_row(dev_size: u64, pv_size: u64, pe_count: u64) -> String {
    format!("/dev/sda1|{dev_size}|{pv_size}|1048576|{pe_count}|0\n")
}

fn prior_state_from_record_bytes(bytes: &[u8]) -> PriorState {
    let decoded = decode(bytes).expect("记录可解码");
    PriorState::Present(diskedit::app::observe::PriorRecord {
        target: decoded.body.target,
        plan_digest: decoded.body.plan_digest,
        pending: decoded
            .frames
            .last()
            .is_none_or(|frame| !frame.kind.is_terminal()),
        intent: decoded
            .frames
            .iter()
            .rev()
            .find(|frame| frame.kind == diskedit_core::record::FrameKind::Intent)
            .map(|frame| frame.intent.clone()),
        table_preimage: false,
        create_intent: false,
        relocation_chunk: None,
    })
}

fn handoff_pv_composite_plan(
    start_lba: u64,
    old_sectors: u32,
    new_sectors: u32,
    image_before: &[u8],
) -> diskedit::app::decide::ConfirmedPlan {
    let table_region = Region::sized(0, 512).expect("表区");
    let table = Step::new(
        StepKind::WriteTable {
            intent: diskedit::app::decide::TableWriteIntent::Edit,
            format: TableFormat::Mbr,
            segment_size: 512,
            stamp: image_stamp(image_before).digest(),
            segments: vec![TableSegment {
                region: table_region,
                bytes: mbr_lba0(start_lba as u32, new_sectors),
            }],
        },
        vec![table_region],
    );
    let start_bytes = start_lba * 512;
    let target_bytes = new_sectors as u64 * 512;
    let lvm = Step::new(
        StepKind::LvmGrowChain {
            partition: 1,
            start_bytes,
            old_bytes: old_sectors as u64 * 512,
            new_bytes: target_bytes,
            lv_target: None,
        },
        vec![Region::sized(start_bytes, target_bytes).expect("PV 区间")],
    );
    let plan = Plan::write(
        vec![table, lvm],
        IDENTITY.try_strong().expect("强身份"),
        support::write_context::for_stamp(image_stamp(image_before)),
    )
    .expect("表 + PV 复合计划可构造");
    confirm(
        plan,
        true,
        &Observation::known(IDENTITY, Source::new("test")),
    )
    .expect("复合计划可确认")
}

#[test]
fn a_table_handoff_pv_grow_records_baseline_evidence_with_its_intent() {
    let start_lba = 2048u64;
    let old_sectors = 37 * 2048u32;
    let new_sectors = 41 * 2048u32;
    let target_bytes = new_sectors as u64 * 512;
    let old_pv = 36u64 << 20;
    let mut image = vec![0u8; 64 << 20];
    image[..512].copy_from_slice(&mbr_lba0(start_lba as u32, old_sectors));
    let plan = handoff_pv_composite_plan(start_lba, old_sectors, new_sectors, &image);

    let mut platform = LivePlatform::new_block(image, Vec::new());
    platform.permit_partition(1, start_lba * 512, target_bytes);
    let pvs_row = pv_pvs_pipe_row(target_bytes, old_pv, 9);
    platform.run_hook = Some(std::sync::Arc::new(move |program, _args| {
        if program.kind() == ProgramKind::Pvs {
            return Some(ToolRun {
                outcome: ToolOutcome::Succeeded,
                stdout: pvs_row.clone(),
                stderr: String::new(),
            });
        }
        if program.kind() == ProgramKind::Pvresize {
            return Some(ToolRun {
                outcome: ToolOutcome::Succeeded,
                stdout: String::new(),
                stderr: String::new(),
            });
        }
        None
    }));

    let outcome = diskedit::app::execute::run(&platform, Path::new("/dev/sda"), &plan);
    assert_eq!(
        exit::exit_of(&outcome),
        exit::PARTIAL,
        "表已提交、PV 未吸收必须按待恢复保留记录：{outcome:?}"
    );
    let files = platform.files.lock().unwrap();
    assert_eq!(files.len(), 1, "记录必须保留：{outcome:?}");
    let decoded = decode(files.values().next().expect("记录文件")).expect("记录可解码");
    drop(files);

    assert_eq!(
        platform
            .calls()
            .iter()
            .filter(|program| program.kind() == ProgramKind::Pvresize)
            .count(),
        1,
        "首跑必须实际调用一次 pvresize"
    );
    let intent_count = decoded
        .frames
        .iter()
        .filter(|frame| {
            frame.kind == diskedit_core::record::FrameKind::Intent && frame.irreversible
        })
        .count();
    assert_eq!(intent_count, 1, "内容意图帧不得重复：{:?}", decoded.frames);
    assert!(
        decoded.frames.iter().any(|frame| {
            frame.kind == diskedit_core::record::FrameKind::Progress
                && frame.irreversible
                && !frame.completed
                && frame.intent.starts_with(b"lvm-pv-baseline-v1:")
        }),
        "盘上交接后的记录必须带写前 PV 基线证据 Progress 帧：{:?}",
        decoded.frames
    );
}

#[derive(Clone, Copy)]
struct PvResumeGeom {
    start_lba: u64,
    new_sectors: u32,
    disk_bytes: u64,
}

#[derive(Clone, Copy)]
struct PvSample {
    pv_size: u64,
    pe_count: u64,
}

struct PvResumeCase {
    record: Vec<u8>,
    image: Vec<u8>,
    geom: PvResumeGeom,
}

fn pv_resume_snapshot_for_record(
    record_bytes: &[u8],
    geom: PvResumeGeom,
    pv: PvSample,
    committed_image: &[u8],
) -> ResizeSnapshot {
    let PvResumeGeom {
        start_lba,
        new_sectors,
        disk_bytes,
    } = geom;
    let target_bytes = new_sectors as u64 * 512;
    let current_pv_size = pv.pv_size;
    let pv_pe_count = pv.pe_count;
    let mut snapshot = block_partition_snapshot(start_lba, new_sectors as u64);
    snapshot.target.bytes = disk_bytes;
    snapshot.stamp = image_stamp(committed_image).digest();
    if let Some(part) = snapshot.selected.as_mut() {
        part.content = ContentKind::Lvm2Pv;
        part.bytes = target_bytes;
    }
    if let TableView::Mbr(view) = &mut snapshot.view {
        view.partitions[0].content = ContentKind::Lvm2Pv;
        view.partitions[0].bytes = target_bytes;
        view.partitions[0].last_lba = start_lba + new_sectors as u64 - 1;
    }
    if let Some(TableFacts::Mbr { lba0, total_lba }) = snapshot.facts.as_mut() {
        *lba0 = mbr_lba0(start_lba as u32, new_sectors);
        *total_lba = disk_bytes / 512;
    }
    snapshot.kernel_partition = Some(Ok(Some((start_lba * 512, target_bytes))));
    snapshot.content_size = Some(Ok(diskedit::app::observe::ContentSize::Pv(
        diskedit::app::observe::LvmCurrent {
            dev_size: target_bytes,
            pv_size: current_pv_size,
            pv_pe_count,
        },
    )));
    snapshot.lvm = Some(diskedit::app::observe::resize::LvmFacts {
        selection: None,
        allocated_end: Ok(1_048_576),
        current: Some(Ok(diskedit::app::observe::LvmCurrent {
            dev_size: target_bytes,
            pv_size: current_pv_size,
            pv_pe_count,
        })),
    });
    snapshot.tools = vec![
        (Program::from_kind(ProgramKind::Pvs), true),
        (Program::from_kind(ProgramKind::Vgs), true),
        (Program::from_kind(ProgramKind::Pvresize), true),
    ];
    snapshot.prior = prior_state_from_record_bytes(record_bytes);
    snapshot.record.file = Some(record_path());
    snapshot.record.bytes = Some(record_bytes.to_vec());
    snapshot
}

fn run_pv_resume_case(
    case: PvResumeCase,
    before: PvSample,
    after: PvSample,
    pvresize_outcome: ToolOutcome,
) -> (
    diskedit::app::execute::Outcome,
    usize,
    u64,
    bool,
    usize,
    Option<Vec<u8>>,
) {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let PvResumeCase {
        record,
        image: committed_image,
        geom,
    } = case;
    let PvResumeGeom {
        start_lba,
        new_sectors,
        ..
    } = geom;
    let start_bytes = start_lba * 512;
    let target_bytes = new_sectors as u64 * 512;
    let mut second = LivePlatform::new_block(committed_image.clone(), Vec::new());
    second
        .files
        .lock()
        .unwrap()
        .insert(record_path(), record.clone());
    second.permit_partition(1, start_bytes, target_bytes);

    let pvs_reads = std::sync::Arc::new(AtomicUsize::new(0));
    let last_pv_size = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
    let pvresize_calls = std::sync::Arc::new(AtomicUsize::new(0));
    let reads = std::sync::Arc::clone(&pvs_reads);
    let last_seen = std::sync::Arc::clone(&last_pv_size);
    let resize_count = std::sync::Arc::clone(&pvresize_calls);
    second.run_hook = Some(std::sync::Arc::new(move |program, _args| {
        let kind = program.kind();
        if kind == ProgramKind::Pvs {
            let n = reads.fetch_add(1, Ordering::SeqCst);
            let sample = if n == 0 { before } else { after };
            last_seen.store(sample.pv_size, Ordering::SeqCst);
            Some(ToolRun {
                outcome: ToolOutcome::Succeeded,
                stdout: pv_pvs_pipe_row(target_bytes, sample.pv_size, sample.pe_count),
                stderr: String::new(),
            })
        } else if kind == ProgramKind::Pvresize {
            resize_count.fetch_add(1, Ordering::SeqCst);
            Some(ToolRun {
                outcome: pvresize_outcome.clone(),
                stdout: String::new(),
                stderr: String::new(),
            })
        } else {
            None
        }
    }));

    let snapshot = pv_resume_snapshot_for_record(&record, geom, before, committed_image.as_slice());
    let last_lba = start_lba + new_sectors as u64 - 1;
    let decision = diskedit::app::decide::command::resize::decide(
        &snapshot,
        &resize_request(None, Some(last_lba)),
    );
    let Decision::Execute { plan, .. } = decision else {
        panic!("无证据绑定意图经真实 grow_remaining 应给出剩余 LVM 执行计划：{decision:?}");
    };
    assert_eq!(plan.steps().len(), 1, "只续跑剩余单步 LVM 计划");
    let plan = confirm(
        plan,
        true,
        &Observation::known(IDENTITY, Source::new("test")),
    )
    .expect("阶段续跑计划可确认");
    let outcome = diskedit::app::execute::run(&second, Path::new("/dev/sda"), &plan);
    let calls = pvresize_calls.load(Ordering::SeqCst);
    let last_pv = last_pv_size.load(Ordering::SeqCst);
    let remaining = second.files.lock().unwrap().get(&record_path()).cloned();
    let cleaned = remaining.is_none();
    (
        outcome,
        calls,
        last_pv,
        cleaned,
        platform_call_total(&second),
        remaining,
    )
}

fn platform_call_total(platform: &LivePlatform) -> usize {
    platform.calls().len()
}

#[test]
fn a_cross_process_handoff_placeholder_admits_and_upgrades_atomically() {
    let start_lba = 2048u64;
    let old_sectors = 37 * 2048u32;
    let new_sectors = 41 * 2048u32;
    let target_bytes = new_sectors as u64 * 512;

    let mut image = vec![0u8; 64 << 20];
    image[..512].copy_from_slice(&mbr_lba0(start_lba as u32, old_sectors));
    let plan = handoff_pv_composite_plan(start_lba, old_sectors, new_sectors, &image);
    let mut first = LivePlatform::new_block(image, Vec::new());
    first.permit_partition(1, start_lba * 512, target_bytes);
    // 交接落盘后、读取内容基线前让只读 pvs 失败：盘上留下 commit_stage_handoff 写出的原样占位记录。
    first.run_hook = Some(std::sync::Arc::new(move |program, _args| {
        if program.kind() == ProgramKind::Pvs {
            Some(ToolRun {
                outcome: ToolOutcome::Failed(1),
                stdout: String::new(),
                stderr: String::new(),
            })
        } else {
            None
        }
    }));
    let first_outcome = diskedit::app::execute::run(&first, Path::new("/dev/sda"), &plan);
    assert_ne!(exit::exit_of(&first_outcome), 0, "{first_outcome:?}");
    let committed_image = first.image.lock().unwrap().clone();
    let placeholder_bytes = first
        .files
        .lock()
        .unwrap()
        .values()
        .next()
        .cloned()
        .expect("交接记录存在");
    let decoded = decode(&placeholder_bytes).expect("交接占位记录可完整解码");
    let placeholder_intent = decoded
        .frames
        .iter()
        .find(|frame| {
            frame.kind == diskedit_core::record::FrameKind::Intent
                && !frame.irreversible
                && frame.intent.starts_with(b"lvm-pv")
        })
        .map(|frame| frame.intent.clone())
        .expect("非不可逆内容占位意图存在");
    assert!(
        decoded.frames.iter().all(|frame| !(frame.kind
            == diskedit_core::record::FrameKind::Intent
            && frame.irreversible)),
        "纯交接占位记录不得携带不可逆内容 Intent：{decoded:?}"
    );
    assert!(
        !decoded
            .frames
            .iter()
            .any(|frame| frame.kind == diskedit_core::record::FrameKind::Preimage),
        "交接占位记录不携带表原像"
    );
    let prior = prior_state_from_record_bytes(&placeholder_bytes);
    let PriorState::Present(prior_record) = &prior else {
        panic!("占位记录应判为存在：{prior:?}");
    };
    assert_eq!(
        prior_record.intent.as_deref(),
        Some(placeholder_intent.as_slice())
    );

    let resume_geom = PvResumeGeom {
        start_lba,
        new_sectors,
        disk_bytes: committed_image.len() as u64,
    };
    let before_pv = PvSample {
        pv_size: 36u64 << 20,
        pe_count: 9,
    };
    // 跨进程接手非不可逆占位：经真实 grow_remaining 准入后原子升级并执行首跑基线证明。
    let (outcome, pvresize_calls, last_pv, cleaned, _, _) = run_pv_resume_case(
        PvResumeCase {
            record: placeholder_bytes.clone(),
            image: committed_image.clone(),
            geom: resume_geom,
        },
        before_pv,
        PvSample {
            pv_size: 40u64 << 20,
            pe_count: 10,
        },
        ToolOutcome::Succeeded,
    );
    assert_eq!(
        pvresize_calls, 1,
        "占位证明内容工具未启动，必须执行 pvresize：{outcome:?}"
    );
    assert_eq!(outcome.state(), ExecutionState::Committed, "{outcome:?}");
    assert_eq!(exit::exit_of(&outcome), 0, "{outcome:?}");
    assert!(last_pv > before_pv.pv_size);
    assert!(cleaned, "完成后记录必须清理");

    // 占位升级后工具失败：盘上只剩一条该不可逆 Intent 与一条配对基线 Progress，不留占位副本。
    let (failed_outcome, failed_calls, _, failed_cleaned, _, kept) = run_pv_resume_case(
        PvResumeCase {
            record: placeholder_bytes,
            image: committed_image,
            geom: resume_geom,
        },
        before_pv,
        before_pv,
        ToolOutcome::Failed(1),
    );
    assert_eq!(failed_calls, 1);
    assert_eq!(
        exit::exit_of(&failed_outcome),
        exit::PARTIAL,
        "{failed_outcome:?}"
    );
    assert!(!failed_cleaned);
    let kept = kept.expect("失败后记录保留");
    let kept_decoded = decode(&kept).expect("保留记录可解码");
    let content_irreversible: Vec<_> = kept_decoded
        .frames
        .iter()
        .filter(|frame| {
            frame.kind == diskedit_core::record::FrameKind::Intent && frame.irreversible
        })
        .collect();
    assert_eq!(content_irreversible.len(), 1, "{kept_decoded:?}");
    assert_eq!(content_irreversible[0].intent, placeholder_intent);
    assert!(
        !kept_decoded.frames.iter().any(|frame| {
            frame.kind == diskedit_core::record::FrameKind::Intent
                && !frame.irreversible
                && frame.intent == placeholder_intent
        }),
        "占位必须被原位替换而非保留两条同载荷 Intent"
    );
    let baseline_progress = kept_decoded
        .frames
        .iter()
        .filter(|frame| {
            frame.kind == diskedit_core::record::FrameKind::Progress
                && frame.irreversible
                && !frame.completed
                && frame.intent.starts_with(b"lvm-pv-baseline-v1:")
        })
        .count();
    assert_eq!(baseline_progress, 1, "{kept_decoded:?}");
}

fn swap_resume_snapshot(
    record_bytes: &[u8],
    start_lba: u64,
    new_sectors: u32,
    target_bytes: u64,
    disk_bytes: u64,
    committed_image: &[u8],
) -> ResizeSnapshot {
    let mut snapshot = block_partition_snapshot(start_lba, new_sectors as u64);
    snapshot.target.bytes = disk_bytes;
    snapshot.stamp = image_stamp(committed_image).digest();
    if let Some(part) = snapshot.selected.as_mut() {
        part.content = ContentKind::Swap;
        part.bytes = target_bytes;
    }
    if let TableView::Mbr(view) = &mut snapshot.view {
        view.partitions[0].content = ContentKind::Swap;
        view.partitions[0].bytes = target_bytes;
        view.partitions[0].last_lba = start_lba + new_sectors as u64 - 1;
    }
    if let Some(TableFacts::Mbr { lba0, total_lba }) = snapshot.facts.as_mut() {
        *lba0 = mbr_lba0(start_lba as u32, new_sectors);
        *total_lba = disk_bytes / 512;
    }
    snapshot.kernel_partition = Some(Ok(Some((start_lba * 512, target_bytes))));
    snapshot.content_size = Some(Ok(ContentSize::Unverifiable));
    let mut tools: Vec<(Program, bool)> = Vec::new();
    for program in diskedit_core::fs::swap_rebuild_programs() {
        if !tools.iter().any(|(known, _)| *known == program) {
            tools.push((program, true));
        }
    }
    snapshot.tools = tools;
    snapshot.prior = prior_state_from_record_bytes(record_bytes);
    snapshot.record.file = Some(record_path());
    snapshot.record.bytes = Some(record_bytes.to_vec());
    snapshot
}

fn write_swap_uuid_label_in_image(
    image: &std::sync::Arc<std::sync::Mutex<Vec<u8>>>,
    start_bytes: u64,
    args: &[String],
) {
    let mut bytes = image.lock().unwrap();
    let at = start_bytes as usize;
    bytes[at + 1036..at + 1068].fill(0);
    bytes[at + 4096 - 10..at + 4096].copy_from_slice(b"SWAPSPACE2");
    if let Some(pos) = args.iter().position(|arg| arg == "-U") {
        let hex: String = args[pos + 1].chars().filter(|c| *c != '-').collect();
        for i in 0..16 {
            bytes[at + 1036 + i] = u8::from_str_radix(&hex[2 * i..2 * i + 2], 16).unwrap();
        }
    }
    if let Some(pos) = args.iter().position(|arg| arg == "-L") {
        let label = args[pos + 1].as_bytes();
        bytes[at + 1052..at + 1052 + label.len()].copy_from_slice(label);
    }
}

#[test]
fn swap_rebuild_resume_is_admitted_by_grow_remaining_and_converges() {
    let start_lba = 2048u64;
    let start_bytes = start_lba * 512;
    let old_sectors = 2048u32;
    let new_sectors = 4096u32;
    let target_bytes = new_sectors as u64 * 512;
    let uuid_bytes: [u8; 16] = [
        0xde, 0xad, 0xbe, 0xef, 0xca, 0xfe, 0x4b, 0xab, 0x8d, 0xef, 0x01, 0x23, 0x45, 0x67, 0x89,
        0xab,
    ];
    let mut image = vec![0u8; 16 << 20];
    image[..512].copy_from_slice(&mbr_lba0(start_lba as u32, old_sectors));
    image[start_bytes as usize + 1036..start_bytes as usize + 1052].copy_from_slice(&uuid_bytes);
    image[start_bytes as usize + 1052..start_bytes as usize + 1058].copy_from_slice(b"SWAPME");
    image[start_bytes as usize + 4096 - 10..start_bytes as usize + 4096]
        .copy_from_slice(b"SWAPSPACE2");

    let table_region = Region::sized(0, 512).expect("表区");
    let table = Step::new(
        StepKind::WriteTable {
            intent: diskedit::app::decide::TableWriteIntent::Edit,
            format: TableFormat::Mbr,
            segment_size: 512,
            stamp: image_stamp(&image).digest(),
            segments: vec![TableSegment {
                region: table_region,
                bytes: mbr_lba0(start_lba as u32, new_sectors),
            }],
        },
        vec![table_region],
    );
    let swap = Step::new(
        StepKind::RebuildSwap {
            partition: 1,
            start_bytes,
            bytes: target_bytes,
        },
        vec![Region::sized(start_bytes, target_bytes).expect("swap 区间")],
    );
    let plan = Plan::write(
        vec![table, swap],
        IDENTITY.try_strong().expect("强身份"),
        support::write_context::for_stamp(image_stamp(&image)),
    )
    .expect("表 + swap 计划可构造");
    let plan = confirm(
        plan,
        true,
        &Observation::known(IDENTITY, Source::new("test")),
    )
    .expect("计划可确认");

    let mut first = LivePlatform::new_block(image, Vec::new());
    first.permit_partition(1, start_bytes, target_bytes);
    let first_image = std::sync::Arc::clone(&first.image);
    first.run_hook = Some(std::sync::Arc::new(move |program, _args| {
        if program == diskedit_core::fs::SWAP_REBUILD_STEP.program {
            first_image.lock().unwrap()[start_bytes as usize + 1036..start_bytes as usize + 1068]
                .fill(0);
            return Some(ToolRun {
                outcome: ToolOutcome::Failed(1),
                stdout: String::new(),
                stderr: String::new(),
            });
        }
        None
    }));
    let first_outcome = diskedit::app::execute::run(&first, Path::new("/dev/sda"), &plan);
    assert_eq!(
        exit::exit_of(&first_outcome),
        exit::PARTIAL,
        "{first_outcome:?}"
    );
    let committed_image = first.image.lock().unwrap().clone();
    let pending_bytes = first
        .files
        .lock()
        .unwrap()
        .values()
        .next()
        .cloned()
        .expect("首跑留下交接记录");

    // 跨进程重跑 A：两轮之间盘头 UUID/label 已被擦花，经真实 grow_remaining 准入后按绑定身份重建。
    let mut second = LivePlatform::new_block(committed_image.clone(), Vec::new());
    second
        .files
        .lock()
        .unwrap()
        .insert(record_path(), pending_bytes.clone());
    second.permit_partition(1, start_bytes, target_bytes);
    let second_image = std::sync::Arc::clone(&second.image);
    let mkswap_count = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let mkswap_counter = std::sync::Arc::clone(&mkswap_count);
    second.run_hook = Some(std::sync::Arc::new(move |program, args| {
        if program == diskedit_core::fs::SWAP_REBUILD_STEP.program {
            mkswap_counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            write_swap_uuid_label_in_image(&second_image, start_bytes, args);
            return Some(ToolRun {
                outcome: ToolOutcome::Succeeded,
                stdout: String::new(),
                stderr: String::new(),
            });
        }
        None
    }));
    let snapshot_a = swap_resume_snapshot(
        &pending_bytes,
        start_lba,
        new_sectors,
        target_bytes,
        committed_image.len() as u64,
        &committed_image,
    );
    let last_lba = start_lba + new_sectors as u64 - 1;
    let decision_a = diskedit::app::decide::command::resize::decide(
        &snapshot_a,
        &resize_request(None, Some(last_lba)),
    );
    assert!(
        matches!(decision_a, Decision::Execute { .. }),
        "带绑定意图的 swap 剩余阶段必须经 grow_remaining 准入为 Execute 而非 RecoveryRefused：{decision_a:?}"
    );
    let Decision::Execute { plan, .. } = decision_a else {
        unreachable!();
    };
    let plan_a = confirm(
        plan,
        true,
        &Observation::known(IDENTITY, Source::new("test")),
    )
    .expect("swap 续跑计划可确认");
    let outcome_a = diskedit::app::execute::run(&second, Path::new("/dev/sda"), &plan_a);
    assert_eq!(
        outcome_a.state(),
        ExecutionState::Committed,
        "擦花盘头后按绑定身份重建应成功提交：{outcome_a:?}"
    );
    assert_eq!(exit::exit_of(&outcome_a), 0, "{outcome_a:?}");
    assert_eq!(
        mkswap_count.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "盘头被擦花时必须调用一次 mkswap"
    );
    assert!(second.files.lock().unwrap().is_empty(), "成功后记录清理");
    {
        let bytes = second.image.lock().unwrap();
        assert_eq!(
            &bytes[start_bytes as usize + 1036..start_bytes as usize + 1052],
            &uuid_bytes
        );
        assert_eq!(
            &bytes[start_bytes as usize + 1052..start_bytes as usize + 1058],
            b"SWAPME"
        );
    }

    // 跨进程重跑 B：盘头 UUID/label 与魔数均已匹配绑定身份时跳过 mkswap 并收尾清理。
    let mut third = LivePlatform::new_block(second.image.lock().unwrap().clone(), Vec::new());
    third
        .files
        .lock()
        .unwrap()
        .insert(record_path(), pending_bytes.clone());
    third.permit_partition(1, start_bytes, target_bytes);
    third.run_hook = Some(std::sync::Arc::new(|program, _args| {
        if program == diskedit_core::fs::SWAP_REBUILD_STEP.program {
            return Some(ToolRun {
                outcome: ToolOutcome::Failed(99),
                stdout: String::new(),
                stderr: String::new(),
            });
        }
        None
    }));
    let snapshot_b = swap_resume_snapshot(
        &pending_bytes,
        start_lba,
        new_sectors,
        target_bytes,
        committed_image.len() as u64,
        &committed_image,
    );
    let decision_b = diskedit::app::decide::command::resize::decide(
        &snapshot_b,
        &resize_request(None, Some(last_lba)),
    );
    let Decision::Execute { plan, .. } = decision_b else {
        panic!("已重建盘头的绑定记录同样经准入进入只读核对：{decision_b:?}");
    };
    let plan_b = confirm(
        plan,
        true,
        &Observation::known(IDENTITY, Source::new("test")),
    )
    .expect("计划可确认");
    let outcome_b = diskedit::app::execute::run(&third, Path::new("/dev/sda"), &plan_b);
    assert_eq!(
        outcome_b.state(),
        ExecutionState::Committed,
        "{outcome_b:?}"
    );
    assert_eq!(
        third
            .calls()
            .iter()
            .filter(|program| **program == diskedit_core::fs::SWAP_REBUILD_STEP.program)
            .count(),
        0,
        "身份与魔数均已匹配时不得重跑 mkswap"
    );
    assert!(third.files.lock().unwrap().is_empty());
}

#[test]
fn an_unpaired_irreversible_pv_intent_is_refused_without_tools_or_fake_commit() {
    let start_lba = 2048u64;
    let old_sectors = 33 * 2048u32;
    let new_sectors = 49 * 2048u32;
    let target_bytes = new_sectors as u64 * 512;
    let mut image = vec![0u8; 64usize << 20];
    image[..512].copy_from_slice(&mbr_lba0(start_lba as u32, old_sectors));
    let plan = handoff_pv_composite_plan(start_lba, old_sectors, new_sectors, &image);
    let partial_pv = 36u64 << 20;

    let mut first = LivePlatform::new_block(image, Vec::new());
    first.permit_partition(1, start_lba * 512, target_bytes);
    let first_row = pv_pvs_pipe_row(target_bytes, partial_pv, 9);
    first.run_hook = Some(std::sync::Arc::new(move |program, _args| {
        let kind = program.kind();
        if kind == ProgramKind::Pvs {
            Some(ToolRun {
                outcome: ToolOutcome::Succeeded,
                stdout: first_row.clone(),
                stderr: String::new(),
            })
        } else if kind == ProgramKind::Pvresize {
            Some(ToolRun {
                outcome: ToolOutcome::Failed(1),
                stdout: String::new(),
                stderr: String::new(),
            })
        } else {
            None
        }
    }));
    let first_outcome = diskedit::app::execute::run(&first, Path::new("/dev/sda"), &plan);
    assert_eq!(
        exit::exit_of(&first_outcome),
        exit::PARTIAL,
        "{first_outcome:?}"
    );
    let committed_image = first.image.lock().unwrap().clone();
    let recorded = first
        .files
        .lock()
        .unwrap()
        .values()
        .next()
        .cloned()
        .expect("首跑留下带基线的记录");

    // 手工构造损坏形态：不可逆内容 Intent 在盘上但没有配对基线 Progress。
    let decoded = decode(&recorded).expect("记录可解码");
    let mut unpaired_frames: Vec<_> = decoded
        .frames
        .iter()
        .filter(|frame| {
            !(frame.kind == diskedit_core::record::FrameKind::Progress
                && frame.intent.starts_with(b"lvm-pv-baseline-v1:"))
        })
        .cloned()
        .collect();
    assert!(
        unpaired_frames.iter().any(
            |frame| frame.kind == diskedit_core::record::FrameKind::Intent && frame.irreversible
        )
    );
    for (seq, frame) in unpaired_frames.iter_mut().enumerate() {
        frame.seq = u32::try_from(seq).expect("帧序号");
    }
    let unpaired =
        diskedit_core::record::encode(&decoded.body, &unpaired_frames).expect("损坏样本可编码");

    let geom = PvResumeGeom {
        start_lba,
        new_sectors,
        disk_bytes: committed_image.len() as u64,
    };
    // 经真实 grow_remaining 准入后进入执行层：缺基线的不可逆意图在执行入口失败关闭。
    let low = PvSample {
        pv_size: partial_pv,
        pe_count: 9,
    };
    let (outcome, pvresize_calls, _, cleaned, _, kept) = run_pv_resume_case(
        PvResumeCase {
            record: unpaired.clone(),
            image: committed_image.clone(),
            geom,
        },
        low,
        low,
        ToolOutcome::Succeeded,
    );
    assert_eq!(
        pvresize_calls, 0,
        "缺基线拒绝前不得运行 pvresize：{outcome:?}"
    );
    assert_eq!(
        outcome.state(),
        ExecutionState::NeedsRecovery,
        "接手记录暴露已持久化，损坏记录失败关闭按待恢复报告：{outcome:?}"
    );
    assert_eq!(exit::exit_of(&outcome), exit::PARTIAL, "{outcome:?}");
    assert!(!cleaned, "不得删除损坏记录");
    assert_eq!(kept, Some(unpaired.clone()), "原记录逐字节保留");

    // 即使当前 pv_size 已落在目标区间或更高，也只能拒绝或只读收尾，绝不运行 pvresize 或删除记录。
    use std::sync::atomic::{AtomicUsize, Ordering};
    for sample in [
        PvSample {
            pv_size: 44u64 << 20,
            pe_count: 11,
        },
        PvSample {
            pv_size: 48u64 << 20,
            pe_count: 12,
        },
    ] {
        let mut second = LivePlatform::new_block(committed_image.clone(), Vec::new());
        second
            .files
            .lock()
            .unwrap()
            .insert(record_path(), unpaired.clone());
        second.permit_partition(1, start_lba * 512, target_bytes);
        let calls = std::sync::Arc::new(AtomicUsize::new(0));
        let counter = std::sync::Arc::clone(&calls);
        let row = pv_pvs_pipe_row(target_bytes, sample.pv_size, sample.pe_count);
        second.run_hook = Some(std::sync::Arc::new(move |program, _args| {
            if program.kind() == ProgramKind::Pvresize {
                counter.fetch_add(1, Ordering::SeqCst);
                return Some(ToolRun {
                    outcome: ToolOutcome::Failed(99),
                    stdout: String::new(),
                    stderr: String::new(),
                });
            }
            if program.kind() == ProgramKind::Pvs {
                return Some(ToolRun {
                    outcome: ToolOutcome::Succeeded,
                    stdout: row.clone(),
                    stderr: String::new(),
                });
            }
            None
        }));
        let snapshot =
            pv_resume_snapshot_for_record(&unpaired, geom, sample, committed_image.as_slice());
        let last_lba = start_lba + new_sectors as u64 - 1;
        let decision = diskedit::app::decide::command::resize::decide(
            &snapshot,
            &resize_request(None, Some(last_lba)),
        );
        if let Decision::Execute { plan, .. } = decision {
            let confirmed = confirm(
                plan,
                true,
                &Observation::known(IDENTITY, Source::new("test")),
            )
            .expect("计划可确认");
            let outcome = diskedit::app::execute::run(&second, Path::new("/dev/sda"), &confirmed);
            assert_ne!(
                outcome.state(),
                ExecutionState::Committed,
                "损坏记录不得提交成功：{outcome:?}"
            );
        }
        assert_eq!(calls.load(Ordering::SeqCst), 0, "不得下发 pvresize");
        assert_eq!(
            second.files.lock().unwrap().get(&record_path()),
            Some(&unpaired),
            "损坏记录逐字节保留"
        );
    }
}

fn completion_record_bytes(plan_digest: [u8; 32], intent: &[u8]) -> Vec<u8> {
    use diskedit_core::record::{self, Frame, FrameKind, RecordBody, length_generation};

    record::encode(
        &RecordBody {
            target: IDENTITY,
            length_generation: length_generation(DISK_BYTES),
            plan_digest,
        },
        &[
            Frame {
                seq: 0,
                kind: FrameKind::Intent,
                completed: false,
                irreversible: true,
                intent: intent.to_vec(),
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
        ],
    )
    .expect("带完成帧的交接记录可编码")
}

fn attach_completion_prior(
    snapshot: &mut ResizeSnapshot,
    original_digest: [u8; 32],
    intent: &[u8],
) {
    let bytes = completion_record_bytes(original_digest, intent);
    snapshot.prior = pending_content_record(IDENTITY, original_digest, intent);
    snapshot.record.file = Some(record_path());
    snapshot.record.bytes = Some(bytes);
}

#[test]
fn resize_complete_with_completion_frame_plans_single_remaining_step() {
    let target_bytes = 2048 * 512;
    let original_digest = [0xD; 32];
    let step = fs_remaining_step(1, 2048 * 512, target_bytes);
    let intent = bound_fs_intent_for_original(&step, original_digest);
    let mut snapshot = satisfied_ext_snapshot(target_bytes);
    attach_completion_prior(&mut snapshot, original_digest, &intent);

    let decision = diskedit::app::decide::command::resize::decide(
        &snapshot,
        &resize_request(None, Some(4095)),
    );

    let Decision::Execute { plan, .. } = decision else {
        panic!("记录已带剩余内容完成帧时应进入执行器只读核对与提交，而不是拒绝：{decision:?}");
    };
    assert_eq!(plan.steps().len(), 1, "{:?}", plan.steps());
    assert!(
        matches!(plan.steps()[0].kind, StepKind::GrowFilesystem { .. }),
        "{:?}",
        plan.steps()[0].kind
    );
}

#[test]
fn resize_unverifiable_with_completion_frame_plans_completion_step() {
    let target_bytes = 2048 * 512;
    let original_digest = [0xD; 32];
    let step = fs_remaining_step(1, 2048 * 512, target_bytes);
    let intent = bound_fs_intent_for_original(&step, original_digest);
    let mut snapshot = offline_ext_snapshot(2048, 2048);
    snapshot.content_size = Some(Ok(ContentSize::Unverifiable));
    attach_completion_prior(&mut snapshot, original_digest, &intent);

    let decision = diskedit::app::decide::command::resize::decide(
        &snapshot,
        &resize_request(None, Some(4095)),
    );

    let Decision::Execute { plan, .. } = decision else {
        panic!(
            "带完成帧时只读探针不可验证应交执行器完成帧核对收敛，而不是在判定层误拒：{decision:?}"
        );
    };
    assert_eq!(plan.steps().len(), 1, "{:?}", plan.steps());
}

#[test]
fn resize_completion_frame_record_commits_without_rerunning_write_tool() {
    let target_bytes = 2048 * 512;
    let original_digest = [0xD; 32];
    let step = fs_remaining_step(1, 2048 * 512, target_bytes);
    let intent = bound_fs_intent_for_original(&step, original_digest);

    let mut image = vec![0u8; DISK_BYTES as usize];
    image[..512].copy_from_slice(&mbr_lba0(2048, 2048));
    let platform = LivePlatform::new_block(
        image,
        vec![Call::Exits(Some(0), geometry(target_bytes / 1024, 1024))],
    );
    platform.permit_partition(1, 2048 * 512, target_bytes);

    let mut snapshot = offline_ext_snapshot(2048, 2048);
    snapshot.content_size = Some(Ok(ContentSize::Filesystem {
        bytes: target_bytes,
        unit: 4096,
    }));
    snapshot.target.kind = TargetKind::BlockDevice;
    snapshot.target.path = PathBuf::from("/dev/sda");
    snapshot.partition_usage = Some(PartitionUsageFacts::Device {
        number: 1,
        mount: Probe::Known(PartitionMount::NotMounted),
        swap_active: Probe::Known(false),
        occupancy: Probe::Known(Occupancy::Idle),
    });
    snapshot.kernel_partition = Some(Ok(Some((2048 * 512, target_bytes))));
    attach_completion_prior(&mut snapshot, original_digest, &intent);
    let record_bytes = snapshot.record.bytes.clone().expect("记录字节已附上");
    platform
        .files
        .lock()
        .unwrap()
        .insert(record_path(), record_bytes);

    let decision = diskedit::app::decide::command::resize::decide(
        &snapshot,
        &resize_request(None, Some(4095)),
    );
    let Decision::Execute { plan, .. } = decision else {
        panic!("带完成帧的重跑必须进入执行：{decision:?}");
    };
    let confirmed = confirm(
        plan,
        true,
        &Observation::known(IDENTITY, Source::new("test")),
    )
    .expect("续跑计划可确认");
    let outcome = diskedit::app::execute::run(&platform, Path::new("/dev/sda"), &confirmed);

    assert_eq!(outcome.state(), ExecutionState::Committed, "{outcome:?}");
    assert_eq!(exit::exit_of(&outcome), exit::SUCCESS, "{outcome:?}");
    assert!(
        !platform.files.lock().unwrap().contains_key(&record_path()),
        "完成帧核对提交后记录文件必须清理"
    );
    assert!(
        !platform
            .calls()
            .contains(&Program::from_kind(ProgramKind::Resize2fs)),
        "完成帧已在记录里时绝不得重跑 resize2fs 写工具：{:?}",
        platform.calls()
    );
    assert!(
        platform.target_writes().is_empty(),
        "完成帧只读核对不得改写目标内容字节：{:?}",
        platform.target_writes()
    );
}

#[test]
fn resize_table_preimage_pending_points_to_replay_instead_of_conflict() {
    let target_bytes = 2048 * 512;
    let original_digest = [0xD; 32];
    let step = fs_remaining_step(1, 2048 * 512, target_bytes);
    let intent = bound_fs_intent_for_original(&step, original_digest);

    for no_fs in [false, true] {
        let mut snapshot = offline_ext_snapshot(2048, 2048);
        snapshot.content_size = Some(Ok(ContentSize::Filesystem {
            bytes: target_bytes,
            unit: 4096,
        }));
        snapshot.prior = PriorState::Present(PriorRecord {
            target: IDENTITY,
            plan_digest: original_digest,
            pending: true,
            intent: Some(intent.clone()),
            table_preimage: true,
            create_intent: false,
            relocation_chunk: None,
        });
        snapshot.record.file = Some(record_path());
        snapshot.record.bytes = Some(completion_record_bytes(original_digest, &intent));
        let mut resize = resize_command(None, Some(4095));
        resize.no_fs = no_fs;

        let decision =
            diskedit::app::decide::command::resize::decide(&snapshot, &request_for(resize));

        let Decision::Refuse(refusal) = decision else {
            panic!("未结表原像不得进入内容执行或 no-op（no_fs={no_fs}）：{decision:?}");
        };
        assert_eq!(
            exit::exit_of_refusal(&refusal),
            exit::REFUSED,
            "指引 replay 的拒绝退出码契约为 3（实际 refusal={refusal:?}）"
        );
        let text = refusal.describe();
        assert!(
            text.contains("diskedit replay") && !text.contains("different plan"),
            "no_fs={no_fs}: 未结表原像必须指引 `diskedit replay` 而不是谎称异计划：{text}"
        );
    }
}

#[test]
fn resize_pending_without_completion_frame_gives_recovery_guidance_not_conflict() {
    let target_bytes = 2048 * 512;
    let original_digest = [0xD; 32];

    for (no_fs, content) in [
        (
            false,
            ContentSize::Filesystem {
                bytes: target_bytes,
                unit: 4096,
            },
        ),
        (true, ContentSize::Unverifiable),
    ] {
        let mut snapshot = offline_ext_snapshot(2048, 2048);
        snapshot.content_size = Some(Ok(content));
        let intent = b"unrelated-unbound-intent".to_vec();
        snapshot.prior = pending_content_record(IDENTITY, original_digest, &intent);
        snapshot.record.file = Some(record_path());
        snapshot.record.bytes = Some(completion_record_bytes_without_frame(
            &intent,
            original_digest,
        ));
        let mut resize = resize_command(None, Some(4095));
        resize.no_fs = no_fs;

        let decision =
            diskedit::app::decide::command::resize::decide(&snapshot, &request_for(resize));

        let Decision::Refuse(refusal) = decision else {
            panic!(
                "无完成帧的 pending 记录不得进入执行或 Unchanged（no_fs={no_fs}）：{decision:?}"
            );
        };
        assert_eq!(
            exit::exit_of_refusal(&refusal),
            exit::REFUSED,
            "{refusal:?}"
        );
        assert!(
            matches!(refusal, Refusal::RecoveryRefused { .. }),
            "无完成帧的 pending {no_fs} 不得谎称 RecordConflict 异计划，应给 RecoveryRefused：{refusal:?}"
        );
        let text = refusal.describe();
        assert!(
            !text.contains("different plan") && text.contains("records show"),
            "拒绝文案须指引 `diskedit records show` 且不出现 different plan：{text}"
        );
    }
}

fn completion_record_bytes_without_frame(intent: &[u8], plan_digest: [u8; 32]) -> Vec<u8> {
    use diskedit_core::record::{self, Frame, FrameKind, RecordBody, length_generation};

    record::encode(
        &RecordBody {
            target: IDENTITY,
            length_generation: length_generation(DISK_BYTES),
            plan_digest,
        },
        &[Frame {
            seq: 0,
            kind: FrameKind::Intent,
            completed: false,
            irreversible: true,
            intent: intent.to_vec(),
            regions: Vec::new(),
        }],
    )
    .expect("pending 意图记录可编码")
}

#[test]
fn resize_unbound_flags_on_remaining_stage_refuse_flag() {
    let target_bytes = 2048 * 512;
    let original_digest = [0xD; 32];
    let step = fs_remaining_step(1, 2048 * 512, target_bytes);
    let intent = bound_fs_intent_for_original(&step, original_digest);

    for (allow_move, chunk, flag) in [
        (true, None, "--allow-move"),
        (false, Some(64 * 512), "--chunk"),
    ] {
        let mut snapshot = gpt_remaining_snapshot(2048, 2048);
        snapshot.content_size = Some(Ok(ContentSize::Filesystem {
            bytes: 1024 * 512,
            unit: 4096,
        }));
        snapshot.prior = pending_content_record(IDENTITY, original_digest, &intent);
        snapshot.record.file = Some(record_path());
        snapshot.record.bytes = Some(completion_record_bytes_without_frame(
            &intent,
            original_digest,
        ));
        let mut resize = resize_command(None, Some(4095));
        resize.allow_move = allow_move;
        resize.chunk = chunk;

        let decision =
            diskedit::app::decide::command::resize::decide(&snapshot, &request_for(resize));

        let Decision::Refuse(refusal) = decision else {
            panic!("非绑定原 argv 续跑不得静默丢弃 {flag}：{decision:?}");
        };
        assert_eq!(
            exit::exit_of_refusal(&refusal),
            exit::REFUSED,
            "{refusal:?}"
        );
        let text = refusal.describe();
        assert!(
            text.contains(flag),
            "拒绝文案必须点名未消费旗标 {flag}：{text}"
        );
    }
}

fn resize_raw_request_digest_for_test(
    resize: &ResizeRequest,
    partition: u32,
    sector_size: u64,
) -> [u8; 32] {
    use diskedit_core::record::seal;

    seal::digest(b"diskedit/resize-request/v1", |encoder| {
        encoder.u32(partition);
        encoder.u64(sector_size);
        match &resize.partition {
            None => encoder.u8(0),
            Some(PartitionSelector::Number(number)) => {
                encoder.u8(1);
                encoder.u32(*number);
            }
            Some(PartitionSelector::Last) => encoder.u8(2),
        }
        match &resize.size {
            None => encoder.u8(0),
            Some(SizeSpec::Grow) => encoder.u8(1),
            Some(SizeSpec::Absolute(bytes)) => {
                encoder.u8(2);
                encoder.u64(*bytes);
            }
            Some(SizeSpec::Delta { grow, bytes }) => {
                encoder.u8(3);
                encoder.u8(u8::from(*grow));
                encoder.u64(*bytes);
            }
            Some(SizeSpec::Percent { grow, num, denom }) => {
                encoder.u8(4);
                encoder.u8(u8::from(*grow));
                encoder.u64(*num);
                encoder.u64(*denom);
            }
        }
        match resize.end {
            Some(end) => {
                encoder.u8(1);
                encoder.u64(end);
            }
            None => encoder.u8(0),
        }
        encoder.u8(u8::from(resize.grow_to_end));
        match resize.align {
            Some(align) => {
                encoder.u8(1);
                encoder.u64(align);
            }
            None => encoder.u8(0),
        }
        encoder.u8(u8::from(resize.allow_move));
        match resize.chunk {
            Some(chunk) => {
                encoder.u8(1);
                encoder.u64(chunk);
            }
            None => encoder.u8(0),
        }
        encoder.u8(u8::from(resize.grow_lv));
        match &resize.lv {
            Some(lv) => {
                encoder.u8(1);
                encoder.field(lv.as_bytes());
            }
            None => encoder.u8(0),
        }
        encoder.u8(u8::from(resize.no_fs));
        encoder.u8(u8::from(resize.fs_only));
    })
}

#[test]
fn bound_allow_move_argv_still_resumes_remaining_stage() {
    use diskedit_core::record::{self, Frame, FrameKind, RecordBody, length_generation};

    let target_bytes = 2048 * 512;
    let old_bytes = 1024 * 512;
    let original_digest = [0xD; 32];
    let step = fs_remaining_step(1, 2048 * 512, target_bytes);
    let stage_intent = bound_fs_intent_for_original(&step, original_digest);

    let mut resize = resize_command(
        Some(SizeSpec::Delta {
            grow: true,
            bytes: old_bytes,
        }),
        None,
    );
    resize.allow_move = true;
    let request = resize_raw_request_digest_for_test(&resize, 1, 512);

    let mut binding = b"resize-stage-binding-v1:".to_vec();
    binding.extend_from_slice(&request);
    binding.extend_from_slice(&original_digest);
    binding.extend_from_slice(&1u32.to_be_bytes());
    binding.extend_from_slice(&512u64.to_be_bytes());
    binding.extend_from_slice(&2048u64.to_be_bytes());
    binding.extend_from_slice(&3071u64.to_be_bytes());
    binding.extend_from_slice(&old_bytes.to_be_bytes());
    binding.extend_from_slice(&4095u64.to_be_bytes());
    binding.extend_from_slice(&target_bytes.to_be_bytes());
    binding.push(1u8);

    let record_bytes = record::encode(
        &RecordBody {
            target: IDENTITY,
            length_generation: length_generation(DISK_BYTES),
            plan_digest: original_digest,
        },
        &[
            Frame {
                seq: 0,
                kind: FrameKind::Intent,
                completed: false,
                irreversible: false,
                intent: binding,
                regions: Vec::new(),
            },
            Frame {
                seq: 1,
                kind: FrameKind::Intent,
                completed: false,
                irreversible: true,
                intent: stage_intent.clone(),
                regions: Vec::new(),
            },
        ],
    )
    .expect("带阶段绑定的记录可编码");

    let mut snapshot = gpt_remaining_snapshot(2048, 2048);
    snapshot.content_size = Some(Ok(ContentSize::Filesystem {
        bytes: 1024 * 512,
        unit: 4096,
    }));
    snapshot.prior = pending_content_record(IDENTITY, original_digest, &stage_intent);
    snapshot.record.file = Some(record_path());
    snapshot.record.bytes = Some(record_bytes);

    let decision = diskedit::app::decide::command::resize::decide(&snapshot, &request_for(resize));

    assert!(
        matches!(decision, Decision::Execute { .. }),
        "命中原 --allow-move 绑定 argv 的合法同参续跑不得被当成未消费旗标拒绝：{decision:?}"
    );
}

#[test]
fn resize_nonbound_flags_refuse_even_with_mismatched_binding_record() {
    use diskedit_core::record::{self, Frame, FrameKind, RecordBody, length_generation};

    let target_bytes = 2048 * 512;
    let old_bytes = 1024 * 512;
    let original_digest = [0xD; 32];
    let step = fs_remaining_step(1, 2048 * 512, target_bytes);
    let stage_intent = bound_fs_intent_for_original(&step, original_digest);

    for mismatch_operation in [false, true] {
        let mut original_resize = resize_command(
            Some(SizeSpec::Delta {
                grow: true,
                bytes: old_bytes,
            }),
            None,
        );
        original_resize.allow_move = true;

        let mut current_resize = resize_command(None, Some(4095));
        current_resize.allow_move = true;
        if mismatch_operation {
            // current request equals binding.request, but binding.operation differs from plan_digest
        }

        let recorded_request = if mismatch_operation {
            resize_raw_request_digest_for_test(&current_resize, 1, 512)
        } else {
            resize_raw_request_digest_for_test(&original_resize, 1, 512)
        };
        let recorded_operation = if mismatch_operation {
            [0xEE; 32]
        } else {
            original_digest
        };

        let mut binding = b"resize-stage-binding-v1:".to_vec();
        binding.extend_from_slice(&recorded_request);
        binding.extend_from_slice(&recorded_operation);
        binding.extend_from_slice(&1u32.to_be_bytes());
        binding.extend_from_slice(&512u64.to_be_bytes());
        binding.extend_from_slice(&2048u64.to_be_bytes());
        binding.extend_from_slice(&3071u64.to_be_bytes());
        binding.extend_from_slice(&old_bytes.to_be_bytes());
        binding.extend_from_slice(&4095u64.to_be_bytes());
        binding.extend_from_slice(&target_bytes.to_be_bytes());
        binding.push(1u8);

        let record_bytes = record::encode(
            &RecordBody {
                target: IDENTITY,
                length_generation: length_generation(DISK_BYTES),
                plan_digest: original_digest,
            },
            &[
                Frame {
                    seq: 0,
                    kind: FrameKind::Intent,
                    completed: false,
                    irreversible: false,
                    intent: binding,
                    regions: Vec::new(),
                },
                Frame {
                    seq: 1,
                    kind: FrameKind::Intent,
                    completed: false,
                    irreversible: true,
                    intent: stage_intent.clone(),
                    regions: Vec::new(),
                },
            ],
        )
        .expect("含阶段绑定帧的记录可编码");

        let mut snapshot = gpt_remaining_snapshot(2048, 2048);
        snapshot.content_size = Some(Ok(ContentSize::Filesystem {
            bytes: old_bytes,
            unit: 4096,
        }));
        snapshot.prior = pending_content_record(IDENTITY, original_digest, &stage_intent);
        snapshot.record.file = Some(record_path());
        snapshot.record.bytes = Some(record_bytes);

        let decision =
            diskedit::app::decide::command::resize::decide(&snapshot, &request_for(current_resize));

        let Decision::Refuse(refusal) = decision else {
            panic!(
                "含绑定帧但绑定关系不匹配（operation_mismatch={mismatch_operation}）时不得静默丢弃 --allow-move：{decision:?}"
            );
        };
        assert_eq!(exit::exit_of_refusal(&refusal), exit::REFUSED);
        if !mismatch_operation {
            assert!(refusal.describe().contains("--allow-move"), "{refusal:?}");
        }
    }
}

fn gpt_remaining_snapshot(start: u64, sectors: u64) -> ResizeSnapshot {
    use diskedit_core::table::Guid;
    use diskedit_core::table::create::gpt_content;
    use diskedit_core::table::edit::{GptTable, new_entry};
    use diskedit_core::table::gpt::entries::PartitionEntry;
    use diskedit_core::table::gpt::header::GptHeader;

    struct Handle(Vec<u8>);
    impl TargetHandle for Handle {
        fn path(&self) -> &Path {
            Path::new("memory")
        }
        fn len(&self) -> u64 {
            self.0.len() as u64
        }
        fn kind(&self) -> TargetKind {
            TargetKind::File
        }
        fn raw_fd(&self) -> Option<i32> {
            None
        }
        fn sector_size(&self) -> Option<u64> {
            Some(512)
        }
        fn read_at(&self, offset: u64, buf: &mut [u8]) -> PlatformResult<usize> {
            let start = offset as usize;
            if start >= self.0.len() {
                return Ok(0);
            }
            let len = buf.len().min(self.0.len() - start);
            buf[..len].copy_from_slice(&self.0[start..start + len]);
            Ok(len)
        }
        fn write_at(&mut self, _offset: u64, _buf: &[u8]) -> PlatformResult<usize> {
            Err(PlatformError::not_supported("read-only"))
        }
        fn barrier(&mut self) -> PlatformResult<()> {
            Ok(())
        }
        fn refresh_partitions(&mut self) -> PlatformResult<()> {
            Ok(())
        }
    }

    let content = gpt_content(DISK_BYTES, 512, Guid([7; 16])).expect("GPT 内容可生成");
    let mut bytes = vec![0u8; DISK_BYTES as usize];
    for segment in &content.segments {
        let a = segment.region.start() as usize;
        let b = segment.region.end() as usize;
        bytes[a..b].copy_from_slice(&segment.bytes);
    }
    let header = GptHeader::parse(&bytes[512..1024]).expect("主头可解析");
    let mut all = vec![PartitionEntry::EMPTY; header.number_of_partition_entries as usize];
    all[0] = new_entry(
        start,
        start + sectors - 1,
        Guid([0x83; 16]),
        Guid([1; 16]),
        "",
    );
    let table = GptTable {
        header,
        entries: all.clone(),
        sector_size: 512,
        total_bytes: DISK_BYTES,
    };
    for segment in table.segments(&all).expect("GPT 段可生成") {
        let a = segment.region.start() as usize;
        let b = segment.region.end() as usize;
        bytes[a..b].copy_from_slice(&segment.bytes);
    }
    let handle = Handle(bytes);
    let geometry = diskedit::app::observe::GeometryContext::fixed(
        512,
        diskedit::app::observe::SectorSource::ExplicitRequest,
    )
    .expect("几何合法");
    let observed =
        diskedit::app::observe::table::observe(&handle, &geometry).expect("GPT 观察成功");
    let gpt = observed.gpt.expect("GPT 单次事实");
    let mut selected = observed
        .view
        .partitions()
        .iter()
        .find(|p| p.number == 1)
        .cloned()
        .expect("分区 1 存在");
    selected.content = ContentKind::Filesystem(FsKind::Ext);
    ResizeSnapshot {
        target: TargetFacts {
            display: "memory".to_owned(),
            path: PathBuf::from("memory"),
            bytes: DISK_BYTES,
            kind: TargetKind::File,
            geometry: observed.geometry,
            identity: Some(IDENTITY),
            is_partition_node: Some(false),
        },
        occupancy: Occupancy::Idle,
        record: absent_record(),
        prior: PriorState::Absent,
        view: observed.view,
        facts: Some(TableFacts::Gpt {
            header: gpt.header,
            entries: gpt.entries,
            sector_size: 512,
            total_bytes: DISK_BYTES,
            readiness: gpt.readiness,
        }),
        whole_content: None,
        stamp: gpt.stamp,
        pre_write_stamp: TableSnapshot::from_digest(gpt.stamp, Vec::new()),
        is_partition_node: false,
        selector: Some(PartitionSelector::Number(1)),
        selected: Some(selected),
        tools: vec![
            (Program::from_kind(ProgramKind::E2fsck), true),
            (Program::from_kind(ProgramKind::Resize2fs), true),
            (Program::from_kind(ProgramKind::Dumpe2fs), true),
        ],
        lvm: None,
        online: None,
        kernel_partition: None,
        content_size: None,
        partition_usage: None,
        table_partitions: Probe::Known(Vec::new()),
        relocation_usage: Vec::new(),
        min_bytes: None,
        carrier: diskedit::app::observe::CarrierStatus::Absent,
    }
}
