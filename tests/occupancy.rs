//! 写表前的占用重探：计划期空闲、执行前被挂载/占用时必须拒绝。
//!
//! 执行器在写表前按计划记录的口径重新探测占用；这里用内存宿主覆盖三种情形：
//! 目标被挂载、所选分区成为活动 swap、以及占用未变时正常落表。

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use diskedit::app::decide::plan::step::TableSegment;
use diskedit::app::decide::{
    GeometryExpectation, OccupancyScope, OccupancySnapshot, Plan, Step, StepKind, WriteContext,
    confirm,
};
use diskedit::app::execute::relocate;
use diskedit::app::execute::table;
use diskedit::app::execute::{ExecutionState, FailureKind};
use diskedit::app::observe::{
    Command, PartitionUsageFacts, Probe, Request, TableFormat, TargetSpec, capture_new,
};
use diskedit::platform::{
    LoopBinding, Occupancy, PartitionMount, Platform, PlatformError, PlatformResult, RecordEntry,
    StateLock, TargetHandle, TargetKind, ToolRun,
};
use diskedit_core::evidence::{Observation, Source};
use diskedit_core::fingerprint::Fingerprint;
use diskedit_core::region::Region;
use diskedit_core::table::TableSnapshot;

mod support;

const SECTOR: u64 = 512;
const TOTAL: u64 = 16 * SECTOR;
const IDENTITY: Fingerprint = Fingerprint::strong([0x42; 32]);

struct Lock;
impl StateLock for Lock {}

struct MemoryTarget {
    bytes: Arc<Mutex<Vec<u8>>>,
    kind: TargetKind,
}

impl TargetHandle for MemoryTarget {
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
        Some(SECTOR)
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
        let len = buf.len().min(bytes.len() - start);
        buf[..len].copy_from_slice(&bytes[start..start + len]);
        Ok(len)
    }
    fn write_at(&mut self, offset: u64, buf: &[u8]) -> PlatformResult<usize> {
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

struct Memory {
    bytes: Arc<Mutex<Vec<u8>>>,
    kind: TargetKind,
    occupancy: Mutex<Occupancy>,
    content_occupancy: Mutex<Occupancy>,
    mount: Mutex<PartitionMount>,
    swap_active: AtomicBool,
    kernel_numbers: Mutex<Option<Vec<u32>>>,
    kernel_enumeration_error: AtomicBool,
    kernel_geometry: Mutex<Option<(u64, u64)>>,
    kernel_geometry_missing: AtomicBool,
    files: Mutex<BTreeMap<PathBuf, Vec<u8>>>,
}

impl Memory {
    fn new(bytes: Vec<u8>) -> Self {
        Self {
            bytes: Arc::new(Mutex::new(bytes)),
            kind: TargetKind::File,
            occupancy: Mutex::new(Occupancy::Idle),
            content_occupancy: Mutex::new(Occupancy::Idle),
            mount: Mutex::new(PartitionMount::NotMounted),
            swap_active: AtomicBool::new(false),
            kernel_numbers: Mutex::new(None),
            kernel_enumeration_error: AtomicBool::new(false),
            kernel_geometry: Mutex::new(None),
            kernel_geometry_missing: AtomicBool::new(false),
            files: Mutex::new(BTreeMap::new()),
        }
    }

    fn set_occupancy(&self, occupancy: Occupancy) {
        *self.occupancy.lock().unwrap() = occupancy;
    }

    fn set_content_occupancy(&self, occupancy: Occupancy) {
        *self.content_occupancy.lock().unwrap() = occupancy;
    }

    fn set_swap_active(&self, active: bool) {
        self.swap_active.store(active, Ordering::SeqCst);
    }

    fn as_block_device(&mut self) {
        self.kind = TargetKind::BlockDevice;
    }

    fn bytes(&self) -> Vec<u8> {
        self.bytes.lock().unwrap().clone()
    }
}

impl diskedit::platform::RecordStore for Memory {
    fn state_root(&self) -> Option<PathBuf> {
        Some(PathBuf::from("/state"))
    }

    fn is_directory(&self, _path: &Path) -> bool {
        false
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

impl diskedit::platform::ToolRunner for Memory {
    fn run(
        &self,
        _program: diskedit_core::fs::Program,
        _args: &[String],
        _deadline: std::time::Duration,
    ) -> diskedit::platform::Launched<ToolRun> {
        diskedit::platform::Launched::Unstarted(PlatformError::not_supported("no tools"))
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
        Ok(Box::new(MemoryTarget {
            bytes: Arc::clone(&self.bytes),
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

    fn supports_writes(&self) -> bool {
        true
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

impl diskedit::platform::OccupancyProbe for Memory {
    fn occupancy(&self, _path: &Path) -> PlatformResult<Occupancy> {
        Ok(self.occupancy.lock().unwrap().clone())
    }

    fn occupancy_attached_to(
        &self,
        _path: &Path,
        _handle: &dyn diskedit::platform::TargetHandle,
        request: diskedit::platform::OccupancyRequest,
    ) -> PlatformResult<Occupancy> {
        Ok(match request {
            diskedit::platform::OccupancyRequest::Content { .. } => {
                self.content_occupancy.lock().unwrap().clone()
            }
            diskedit::platform::OccupancyRequest::Target
            | diskedit::platform::OccupancyRequest::Lvm => self.occupancy.lock().unwrap().clone(),
        })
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
        Ok(self.content_occupancy.lock().unwrap().clone())
    }
}

impl diskedit::platform::MountControl for Memory {
    fn filesystem_ready(&self, _path: &std::path::Path) -> bool {
        false
    }

    fn mount_facts(
        &self,
        _path: &std::path::Path,
    ) -> diskedit::platform::PlatformResult<diskedit::platform::MountFacts> {
        Err(diskedit::platform::PlatformError::not_supported(
            "this host does not resolve mount points",
        ))
    }

    fn device_mount_point(
        &self,
        _device: &std::path::Path,
    ) -> diskedit::platform::PlatformResult<Option<std::path::PathBuf>> {
        Err(diskedit::platform::PlatformError::not_supported(
            "this host does not resolve a device's mount point",
        ))
    }

    fn verify_online_mount_device(
        &self,
        _facts: &diskedit::platform::MountedFacts,
        _disk_rdev: Option<u64>,
    ) -> PlatformResult<()> {
        Ok(())
    }

    fn partition_mount(&self, _disk: &Path, _partition: u32) -> PlatformResult<PartitionMount> {
        Ok(self.mount.lock().unwrap().clone())
    }

    fn swap_active(&self, _disk: &Path, _partition: u32) -> PlatformResult<bool> {
        Ok(self.swap_active.load(Ordering::SeqCst))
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
        if self.kernel_geometry_missing.load(Ordering::SeqCst) {
            return Ok(None);
        }
        self.kernel_geometry
            .lock()
            .unwrap()
            .ok_or_else(|| PlatformError::not_supported("kernel geometry not injected"))
            .map(Some)
    }

    fn kernel_partitions(&self, _disk: &Path) -> PlatformResult<Vec<u32>> {
        if self.kernel_enumeration_error.load(Ordering::SeqCst) {
            return Err(PlatformError::io(
                Path::new("partition"),
                std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    "partition attribute disappeared while the candidate directory remained",
                ),
            ));
        }
        self.kernel_numbers
            .lock()
            .unwrap()
            .clone()
            .ok_or_else(|| PlatformError::not_supported("kernel partition set not injected"))
    }

    fn bind_loop(
        &self,
        _path: &Path,
        _offset: u64,
        _len: u64,
    ) -> diskedit::platform::Launched<diskedit::platform::LoopBindOutcome> {
        diskedit::platform::Launched::Unstarted(PlatformError::not_supported("no loop"))
    }

    fn release_loop(&self, _binding: diskedit::platform::LoopBinding) -> PlatformResult<()> {
        Err(PlatformError::not_supported("no loop"))
    }

    fn verify_loop_binding(
        &self,
        _binding: &LoopBinding,
        _target: &Path,
        _expected_target: diskedit_core::fingerprint::Fingerprint,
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

    fn partition_device(&self, _disk: &Path, number: u32) -> PlatformResult<PathBuf> {
        Ok(PathBuf::from(format!("/dev/partition{number}")))
    }
}

impl diskedit::platform::HostEnvironment for Memory {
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
}

impl diskedit::platform::PlatformRole for Memory {}

impl Platform for Memory {}

fn initial_bytes() -> Vec<u8> {
    (0..TOTAL).map(|i| (i % 251) as u8 ^ 0x5a).collect()
}

fn stamp_of(bytes: &[u8]) -> TableSnapshot {
    let regions = vec![Region::sized(0, SECTOR).expect("表区")];
    let parts = [&bytes[..SECTOR as usize]];
    TableSnapshot::from_parts(regions, &parts)
}

/// 一扇区的表写计划，携带给定的占用现场。
fn table_plan(bytes: &[u8], occupancy: OccupancySnapshot) -> diskedit::app::decide::ConfirmedPlan {
    let region = Region::sized(0, SECTOR).expect("表区间");
    let step = Step::new(
        StepKind::WriteTable {
            intent: diskedit::app::decide::TableWriteIntent::Edit,
            format: TableFormat::Mbr,
            segment_size: SECTOR,
            stamp: stamp_of(bytes).digest(),
            segments: vec![TableSegment {
                region,
                bytes: vec![0x33; SECTOR as usize],
            }],
        },
        vec![region],
    );
    let plan = Plan::write(
        vec![step],
        IDENTITY.try_strong().expect("强身份"),
        WriteContext::new(
            stamp_of(bytes),
            occupancy,
            GeometryExpectation::NotApplicable(512),
        ),
    )
    .expect("写计划需要强身份");
    let current = Observation::known(IDENTITY, Source::new("test"));
    confirm(plan, true, &current).expect("确认应成立")
}

fn target_occupancy() -> OccupancySnapshot {
    OccupancySnapshot {
        scope: OccupancyScope::Target,
        occupancy: Occupancy::Idle,
        partition: None,
        extra_partitions: Vec::new(),
    }
}

fn partition_occupancy(number: u32) -> OccupancySnapshot {
    OccupancySnapshot {
        scope: OccupancyScope::Target,
        occupancy: Occupancy::Idle,
        partition: Some(PartitionUsageFacts::Device {
            number,
            mount: Probe::Known(PartitionMount::NotMounted),
            swap_active: Probe::Known(false),
            occupancy: Probe::Known(Occupancy::Idle),
        }),
        extra_partitions: Vec::new(),
    }
}

/// 镜像分区的占用现场：只有内容事实，按记录的内容起点复探。
fn partition_content_occupancy(number: u32, occupancy: Occupancy) -> OccupancySnapshot {
    OccupancySnapshot {
        scope: OccupancyScope::Target,
        occupancy: Occupancy::Idle,
        partition: Some(PartitionUsageFacts::ImageContent {
            number,
            offset: 0x20_0000,
            occupancy: Probe::Known(occupancy),
        }),
        extra_partitions: Vec::new(),
    }
}

/// 一份搬移计划：数据步在前，表写入步在后，携带给定的占用现场。
fn move_plan(bytes: &[u8], occupancy: OccupancySnapshot) -> diskedit::app::decide::ConfirmedPlan {
    let source_lba = 4;
    let sectors = 4;
    let shift = -4i64;
    let dest_lba = u64::try_from(i128::from(source_lba) + i128::from(shift)).expect("目标 LBA");
    let source = Region::sized(source_lba * SECTOR, sectors * SECTOR).expect("源区间");
    let destination = Region::sized(dest_lba * SECTOR, sectors * SECTOR).expect("目标区间");
    let data = Step::new(
        StepKind::MovePartition {
            partition: 1,
            source_lba,
            offset_sectors: shift,
            chunk: 2 * SECTOR,
            ntfs_hidden: false,
        },
        vec![source, destination],
    );
    let table_region = Region::sized(12 * SECTOR, SECTOR).expect("表区间");
    let table = Step::new(
        StepKind::WriteTable {
            intent: diskedit::app::decide::TableWriteIntent::Edit,
            format: TableFormat::Mbr,
            segment_size: SECTOR,
            stamp: stamp_of(bytes).digest(),
            segments: vec![TableSegment {
                region: table_region,
                bytes: vec![0x44; SECTOR as usize],
            }],
        },
        vec![table_region],
    );
    let plan = Plan::write(
        vec![data, table],
        IDENTITY.try_strong().expect("强身份"),
        WriteContext::new(
            stamp_of(bytes),
            occupancy,
            GeometryExpectation::NotApplicable(512),
        ),
    )
    .expect("写计划需要强身份");
    let current = Observation::known(IDENTITY, Source::new("test"));
    confirm(plan, true, &current).expect("确认应成立")
}

/// 带剩余文件系统阶段的搬移计划：表提交后必须把记录交给内容阶段。
fn relocation_with_content_plan(bytes: &[u8]) -> diskedit::app::decide::ConfirmedPlan {
    let source_lba = 4;
    let sectors = 4;
    let shift = -4i64;
    let dest_lba = u64::try_from(i128::from(source_lba) + i128::from(shift)).expect("目标 LBA");
    let source = Region::sized(source_lba * SECTOR, sectors * SECTOR).expect("源区间");
    let destination = Region::sized(dest_lba * SECTOR, sectors * SECTOR).expect("目标区间");
    let data = Step::new(
        StepKind::MovePartition {
            partition: 1,
            source_lba,
            offset_sectors: shift,
            chunk: 2 * SECTOR,
            ntfs_hidden: false,
        },
        vec![source, destination],
    );
    let table_region = Region::sized(12 * SECTOR, SECTOR).expect("表区间");
    let table = Step::new(
        StepKind::WriteTable {
            intent: diskedit::app::decide::TableWriteIntent::Edit,
            format: TableFormat::Mbr,
            segment_size: SECTOR,
            stamp: stamp_of(bytes).digest(),
            segments: vec![TableSegment {
                region: table_region,
                bytes: vec![0x44; SECTOR as usize],
            }],
        },
        vec![table_region],
    );
    let content_region = Region::sized(dest_lba * SECTOR, sectors * SECTOR).expect("内容区间");
    let content = Step::new(
        StepKind::GrowFilesystem {
            partition: 1,
            filesystem: diskedit_core::fs::FsKind::Ext,
            bytes: sectors * SECTOR,
        },
        vec![content_region],
    );
    let plan = Plan::write(
        vec![data, table, content],
        IDENTITY.try_strong().expect("强身份"),
        WriteContext::new(
            stamp_of(bytes),
            target_occupancy(),
            GeometryExpectation::NotApplicable(512),
        ),
    )
    .expect("带内容的搬移计划应成立");
    let current = Observation::known(IDENTITY, Source::new("test"));
    confirm(plan, true, &current).expect("确认应成立")
}

#[test]
fn a_relocation_that_commits_the_table_keeps_the_record_for_the_content_stage() {
    let bytes = initial_bytes();
    let memory = Memory::new(bytes.clone());
    let plan = relocation_with_content_plan(&bytes);

    let outcome = relocate::run(&memory, Path::new("memory"), &plan);

    assert_eq!(
        outcome.state(),
        ExecutionState::Committed,
        "表提交成功即完成表阶段：{:?}",
        outcome.reason()
    );
    let path = PathBuf::from("/state")
        .join("images")
        .join(diskedit::app::observe::records::hex16(IDENTITY))
        .join(diskedit::app::observe::records::RECORD_FILE);
    let record = memory
        .files
        .lock()
        .unwrap()
        .get(&path)
        .cloned()
        .expect("表提交后有剩余内容阶段时必须保留交接记录");
    let decoded = diskedit_core::record::decode(&record).expect("交接记录可解码");
    assert!(
        decoded.frames.iter().any(
            |frame| frame.kind == diskedit_core::record::FrameKind::Intent
                && !frame.irreversible
                && !frame.intent.is_empty()
        ),
        "内容工具未启动前交接记录必须携带非不可逆内容占位意图：{decoded:?}"
    );
    assert!(
        !decoded.frames.iter().any(
            |frame| frame.kind == diskedit_core::record::FrameKind::Intent && frame.irreversible
        ),
        "交接占位阶段不得落不可逆内容意图：{decoded:?}"
    );
    assert!(
        decoded
            .frames
            .iter()
            .all(|frame| !frame.is_restorable_preimage()),
        "已提交表的原像不得留在交接记录中：{decoded:?}"
    );
}

/// 带剩余文件系统阶段的搬移计划：表提交后必须把记录交给内容阶段。
#[test]
fn a_target_mounted_after_planning_is_refused_before_the_table_is_written() {
    let bytes = initial_bytes();
    let memory = Memory::new(bytes.clone());
    let plan = table_plan(&bytes, target_occupancy());
    memory.set_occupancy(Occupancy::Used {
        evidence: "mounted from /dev/loop0".to_owned(),
    });

    let outcome = table::run(&memory, Path::new("memory"), &plan);

    assert_eq!(outcome.state(), ExecutionState::Unwritten);
    assert_eq!(outcome.failure(), Some(FailureKind::Refused));
    let reason = outcome.reason().expect("拒绝要带成因");
    assert!(reason.contains("usage changed after planning"), "{reason}");
    assert_eq!(memory.bytes(), bytes, "拒绝时不得写目标字节");
}

#[test]
fn an_unknown_target_usage_after_planning_is_refused_before_the_table_is_written() {
    let bytes = initial_bytes();
    let memory = Memory::new(bytes.clone());
    let plan = table_plan(&bytes, target_occupancy());
    memory.set_occupancy(Occupancy::Unknown {
        why: "the target usage is unreadable".to_owned(),
    });

    let outcome = diskedit::app::execute::table::run(&memory, Path::new("memory"), &plan);
    assert_eq!(outcome.state(), ExecutionState::Unwritten);
    assert_eq!(outcome.failure(), Some(FailureKind::Refused));
    let reason = outcome.reason().expect("拒绝要带成因");
    assert!(reason.contains("usage is unknown"), "{reason}");
    assert_eq!(memory.bytes(), bytes, "拒绝时不得写目标字节");
}

#[test]
fn a_partition_that_becomes_active_swap_after_planning_is_refused() {
    let bytes = initial_bytes();
    let memory = Memory::new(bytes.clone());
    let plan = table_plan(&bytes, partition_occupancy(1));
    memory.set_swap_active(true);

    let outcome = table::run(&memory, Path::new("memory"), &plan);

    assert_eq!(outcome.state(), ExecutionState::Unwritten);
    assert_eq!(outcome.failure(), Some(FailureKind::Refused));
    let reason = outcome.reason().expect("拒绝要带成因");
    assert!(reason.contains("swap usage changed"), "{reason}");
    assert_eq!(memory.bytes(), bytes, "拒绝时不得写目标字节");
}

#[test]
fn unchanged_usage_lets_the_table_write_commit() {
    let bytes = initial_bytes();
    let memory = Memory::new(bytes.clone());
    let plan = table_plan(&bytes, partition_occupancy(1));

    let outcome = table::run(&memory, Path::new("memory"), &plan);

    assert_eq!(
        outcome.state(),
        ExecutionState::Committed,
        "{:?}",
        outcome.reason()
    );
    let written = memory.bytes();
    assert_eq!(&written[..SECTOR as usize], &[0x33; SECTOR as usize]);
}

#[test]
fn a_partition_content_that_changes_after_planning_is_refused() {
    let bytes = initial_bytes();
    let memory = Memory::new(bytes.clone());
    let plan = table_plan(&bytes, partition_content_occupancy(1, Occupancy::Idle));
    memory.set_content_occupancy(Occupancy::MultiDeviceBtrfsMember {
        evidence: "member of a 2-device btrfs filesystem".to_owned(),
    });

    let outcome = table::run(&memory, Path::new("memory"), &plan);

    assert_eq!(outcome.state(), ExecutionState::Unwritten);
    assert_eq!(outcome.failure(), Some(FailureKind::Refused));
    let reason = outcome.reason().expect("拒绝要带成因");
    assert!(reason.contains("content usage changed"), "{reason}");
    assert_eq!(memory.bytes(), bytes, "拒绝时不得写目标字节");
}

#[test]
fn unchanged_partition_content_lets_the_table_write_commit() {
    let bytes = initial_bytes();
    let memory = Memory::new(bytes.clone());
    let plan = table_plan(&bytes, partition_content_occupancy(1, Occupancy::Idle));

    let outcome = table::run(&memory, Path::new("memory"), &plan);

    assert_eq!(
        outcome.state(),
        ExecutionState::Committed,
        "{:?}",
        outcome.reason()
    );
    let written = memory.bytes();
    assert_eq!(&written[..SECTOR as usize], &[0x33; SECTOR as usize]);
}

#[test]
fn an_unknown_partition_content_refuses_before_the_table_write() {
    let bytes = initial_bytes();
    let memory = Memory::new(bytes.clone());
    let plan = table_plan(&bytes, partition_content_occupancy(1, Occupancy::Idle));
    memory.set_content_occupancy(Occupancy::Unknown {
        why: "the partition content usage is unreadable".to_owned(),
    });

    let outcome = table::run(&memory, Path::new("memory"), &plan);

    assert_eq!(outcome.state(), ExecutionState::Unwritten);
    assert_eq!(outcome.failure(), Some(FailureKind::Refused));
    let reason = outcome.reason().expect("拒绝要带成因");
    assert!(reason.contains("content usage is unknown"), "{reason}");
    assert_eq!(memory.bytes(), bytes);
}

#[test]
fn kernel_enumeration_failure_and_a_disappeared_unlisted_partition_are_unknown() {
    let mut bytes = vec![0u8; 1024 * 1024];
    bytes[510] = 0x55;
    bytes[511] = 0xAA;
    let mut memory = Memory::new(bytes);
    memory.as_block_device();
    let request = Request::new(
        TargetSpec::new("memory", None),
        Command::New {
            table: TableFormat::Mbr,
            overwrite: true,
        },
    )
    .with_confirmation(true);

    memory
        .kernel_enumeration_error
        .store(true, Ordering::SeqCst);
    let snapshot = capture_new(&memory, &request).expect("枚举错误应保存在分区 Probe 中");
    let Probe::Unknown { why } = &snapshot.partition_usage else {
        panic!("直接候选的 partition 属性消失必须使内核全集 Unknown");
    };
    assert!(why.contains("could not be enumerated completely"), "{why}");
    assert!(why.contains("partition attribute disappeared"), "{why}");

    memory
        .kernel_enumeration_error
        .store(false, Ordering::SeqCst);
    *memory.kernel_numbers.lock().unwrap() = Some(vec![7]);
    memory.kernel_geometry_missing.store(true, Ordering::SeqCst);
    let snapshot = capture_new(&memory, &request).expect("表外分区消失应保存在 Probe 中");
    let Probe::Unknown { why } = &snapshot.partition_usage else {
        panic!("表外已枚举分区在补采几何时消失必须 Unknown");
    };
    assert!(why.contains("kernel partition #7 disappeared"), "{why}");
    assert!(
        why.contains("partition set cannot be proven complete"),
        "{why}"
    );

    memory
        .kernel_geometry_missing
        .store(false, Ordering::SeqCst);
    *memory.kernel_geometry.lock().unwrap() = Some((2048 * SECTOR, 1024 * SECTOR));
    let snapshot = capture_new(&memory, &request).expect("表外分区可补采");
    let Probe::Known(facts) = &snapshot.partition_usage else {
        panic!(
            "几何与占用事实齐全时应为 Known：{:?}",
            snapshot.partition_usage
        );
    };
    assert_eq!(
        facts
            .iter()
            .map(PartitionUsageFacts::number)
            .collect::<Vec<_>>(),
        vec![7]
    );
}

mod hidden_gpt_entries {
    use super::*;
    use diskedit::app::decide::Decision;
    use diskedit::app::decide::command::{edit, new, resize};
    use diskedit::app::observe::table::TableView;
    use diskedit::app::observe::{
        AddRequest, Alignment, Command, PartitionSelector, Request, ResizeRequest, SizeSpec,
        StartSpec, TableFormat, TargetSpec, TypeSelector, capture_edit, capture_new,
        capture_resize,
    };
    use diskedit_core::table::Guid;
    use diskedit_core::table::create::gpt_content;

    const TOTAL_BYTES: u64 = 64 << 20;
    const HIDDEN_START: u64 = 8192;

    fn request(command: Command) -> Request {
        Request::new(TargetSpec::new("memory", None), command)
            .with_sector_size(Some(SECTOR))
            .with_confirmation(true)
    }

    fn add_request() -> Request {
        request(Command::Add(AddRequest {
            size: 512 * SECTOR,
            start: Some(StartSpec::Lba(HIDDEN_START)),
            align: Alignment::None,
            part_number: Some(2),
            name: None,
            type_guid: Some(TypeSelector::Guid(Guid([0x83; 16]))),
            dry_run: true,
        }))
    }

    fn resize_request() -> Request {
        request(Command::Resize(ResizeRequest {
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
        }))
    }

    fn new_request() -> Request {
        request(Command::New {
            table: TableFormat::Gpt,
            overwrite: true,
        })
    }

    /// 主副本有一个可见分区；备份头声明 `backup_count` 项，第 129 项可放隐藏分区。
    fn image(backup_count: u32, install_hidden: bool) -> Vec<u8> {
        let content = gpt_content(TOTAL_BYTES, SECTOR, Guid([7; 16])).expect("GPT 可生成");
        let layout = content.layout;
        let mut bytes = vec![0u8; TOTAL_BYTES as usize];
        for segment in content.segments {
            let start = segment.region.start() as usize;
            let end = segment.region.end() as usize;
            bytes[start..end].copy_from_slice(&segment.bytes);
        }

        let primary_array = layout.primary_array().start() as usize;
        let entry = primary_array + 32;
        bytes[primary_array..primary_array + 16].fill(0x11);
        bytes[primary_array + 16..primary_array + 32].fill(0x22);
        bytes[entry..entry + 8].copy_from_slice(&2048u64.to_le_bytes());
        bytes[entry + 8..entry + 16].copy_from_slice(&4095u64.to_le_bytes());
        let primary_crc = diskedit_core::table::crc32(
            &bytes[primary_array..primary_array + (128 * 128) as usize],
        );
        let primary_header = layout.primary_header().start() as usize;
        bytes[primary_header + 88..primary_header + 92].copy_from_slice(&primary_crc.to_le_bytes());
        repair_header_crc(&mut bytes, primary_header);

        let canonical_backup_array = layout.backup_array().start() as usize;
        let backup_array = if backup_count > 128 {
            // 129×128 字节占 32 个完整扇区加 128 字节。整体前移一扇区后，
            // 数组仍在 LastUsable 之后，并在盘末备份头之前完整结束。
            canonical_backup_array - SECTOR as usize
        } else {
            canonical_backup_array
        };
        let backup_bytes = backup_count as usize * 128;
        // 前 128 项始终复制主数组，保证 128 项对照是真正一致的副本；129 项
        // 场景的额外槽随后单独填充。
        let primary_entries = bytes[primary_array..primary_array + 128 * 128].to_vec();
        bytes[backup_array..backup_array + 128 * 128].copy_from_slice(&primary_entries);
        if install_hidden {
            assert_eq!(backup_count, 129);
            let hidden = backup_array + 128 * 128;
            bytes[hidden..hidden + 16].fill(0x33);
            bytes[hidden + 16..hidden + 32].fill(0x44);
            bytes[hidden + 32..hidden + 40].copy_from_slice(&HIDDEN_START.to_le_bytes());
            bytes[hidden + 40..hidden + 48].copy_from_slice(&10239u64.to_le_bytes());
        }
        let backup_crc =
            diskedit_core::table::crc32(&bytes[backup_array..backup_array + backup_bytes]);
        let backup_header_at = layout.backup_header().start() as usize;
        // 测试需要写出实现上限之外的真实 129 项头，不能走带写形状校验的 serializer。
        bytes[backup_header_at + 72..backup_header_at + 80]
            .copy_from_slice(&((backup_array as u64) / SECTOR).to_le_bytes());
        bytes[backup_header_at + 80..backup_header_at + 84]
            .copy_from_slice(&backup_count.to_le_bytes());
        bytes[backup_header_at + 88..backup_header_at + 92]
            .copy_from_slice(&backup_crc.to_le_bytes());
        repair_header_crc(&mut bytes, backup_header_at);
        bytes
    }

    fn repair_header_crc(bytes: &mut [u8], at: usize) {
        let size = u32::from_le_bytes(bytes[at + 12..at + 16].try_into().unwrap()) as usize;
        bytes[at + 16..at + 20].fill(0);
        let crc = diskedit_core::table::crc32(&bytes[at..at + size]);
        bytes[at + 16..at + 20].copy_from_slice(&crc.to_le_bytes());
    }

    fn assert_occupancy_unknown(decision: Decision, command: &str) {
        let Decision::Refuse(diskedit::app::decide::Refusal::OccupancyUnknown { why }) = decision
        else {
            panic!("{command}: 隐藏条目无法排除时必须拒绝，实际为 {decision:?}");
        };
        assert!(
            why.contains("partition usage is incomplete"),
            "{command}: {why}"
        );
    }

    #[test]
    fn whole_target_occupancy_unknown_does_not_block_read_only_layout() {
        let bytes = image(128, false);
        let platform = Memory::new(bytes);
        platform.set_occupancy(Occupancy::Unknown {
            why: "non-root process cannot prove other mount namespaces under hidepid=2".to_owned(),
        });
        let request = request(Command::Layout { json: true });
        let snapshot = diskedit::app::observe::capture(&platform, &request)
            .expect("layout 不探测占用，不应因占用 Unknown 采集失败");
        assert!(matches!(
            snapshot.table,
            diskedit::app::observe::table::TableView::Gpt(_)
        ));
        assert!(
            matches!(
                diskedit::app::decide::command::layout::decide(&snapshot, &request),
                Decision::Report { .. }
            ),
            "占用 Unknown 不得把只读 layout 变成拒绝"
        );
    }

    #[test]
    fn one_hundred_twenty_ninth_entry_makes_new_add_and_resize_unknown() {
        let bytes = image(129, true);
        let platform = Memory::new(bytes);

        let new_request = new_request();
        let snapshot = capture_new(&platform, &new_request).expect("观察应完成");
        let TableView::Gpt(view) = &snapshot.table else {
            panic!("应有主 GPT");
        };
        assert!(view.unadopted_entries);
        assert_occupancy_unknown(new::decide(&snapshot, &new_request), "new");

        let add_request = add_request();
        let snapshot = capture_edit(&platform, &add_request).expect("观察应完成");
        assert_occupancy_unknown(edit::add(&snapshot, &add_request), "add dry-run");

        let resize_request = resize_request();
        let snapshot = capture_resize(&platform, &resize_request).expect("观察应完成");
        assert_occupancy_unknown(resize::decide(&snapshot, &resize_request), "resize dry-run");
        assert_eq!(platform.bytes(), image(129, true), "dry-run/拒绝均不得写入");
    }

    fn image_with_zero_type_residual(residual_in_primary: bool) -> Vec<u8> {
        let mut bytes = image(128, false);
        let content = gpt_content(TOTAL_BYTES, SECTOR, Guid([7; 16])).expect("GPT 可生成");
        let layout = content.layout;
        if !residual_in_primary {
            let primary_array = layout.primary_array().start() as usize;
            let primary_header = layout.primary_header().start() as usize;
            bytes[primary_array..primary_array + 128].fill(0);
            let crc = diskedit_core::table::crc32(&bytes[primary_array..primary_array + 128 * 128]);
            bytes[primary_header + 88..primary_header + 92].copy_from_slice(&crc.to_le_bytes());
            repair_header_crc(&mut bytes, primary_header);
        }
        let (array, header) = if residual_in_primary {
            (
                layout.primary_array().start() as usize,
                layout.primary_header().start() as usize,
            )
        } else {
            (
                layout.backup_array().start() as usize,
                layout.backup_header().start() as usize,
            )
        };
        // 只清零类型 GUID；2048..4095 的起止 LBA 与唯一 GUID 均保留。
        bytes[array..array + 16].fill(0);
        let crc = diskedit_core::table::crc32(&bytes[array..array + 128 * 128]);
        bytes[header + 88..header + 92].copy_from_slice(&crc.to_le_bytes());
        repair_header_crc(&mut bytes, header);
        bytes
    }

    #[test]
    fn backup_only_zero_type_residual_lba_is_an_unadopted_range() {
        let bytes = image_with_zero_type_residual(false);
        let platform = Memory::new(bytes);
        let request = new_request();
        let snapshot = capture_new(&platform, &request).expect("观察应完成");
        let TableView::Gpt(view) = &snapshot.table else {
            panic!("应有主 GPT");
        };
        assert!(view.partitions.is_empty(), "主副本槽位已清空");
        assert!(view.unadopted_entries, "备份独有残留 LBA 不能按空槽忽略");
        assert!(
            view.issues
                .contains(&diskedit_core::table::gpt::HeaderIssue::CopiesDiverge)
        );
        assert_occupancy_unknown(new::decide(&snapshot, &request), "new");
    }

    #[test]
    fn adopted_zero_type_residual_covers_the_same_defined_backup_extent() {
        let bytes = image_with_zero_type_residual(true);
        let platform = Memory::new(bytes);
        let request = new_request();
        let snapshot = capture_new(&platform, &request).expect("观察应完成");
        let TableView::Gpt(view) = &snapshot.table else {
            panic!("应有主 GPT");
        };
        assert!(view.partitions.is_empty(), "零类型残留不显示为已定义分区");
        assert!(
            !view.unadopted_entries,
            "adopted 残留覆盖备份同区间已定义项时不是 Extra"
        );
        assert!(
            view.readiness.refusal_error().is_some(),
            "类型分歧不可信，readiness 拒绝表写"
        );
        assert!(
            view.issues
                .contains(&diskedit_core::table::gpt::HeaderIssue::CopiesDiverge),
            "CopiesDiverge 分类事实保留：{:?}",
            view.issues
        );
        assert!(
            matches!(new::decide(&snapshot, &request), Decision::Execute { .. }),
            "new --overwrite-data 按自身覆盖规则放行，不受副本分歧阻断"
        );
    }

    fn divergent_metadata_image(case: usize) -> Vec<u8> {
        let mut bytes = image(128, false);
        let content = gpt_content(TOTAL_BYTES, SECTOR, Guid([7; 16])).expect("GPT 可生成");
        let backup = content.layout.backup_array().start() as usize;
        // 只改备份槽 1 的元数据，保留其 type GUID、起止 LBA 与其余槽位。
        match case {
            0 => bytes[backup + 56..backup + 58].copy_from_slice(&0x004Eu16.to_le_bytes()), // "N"
            1 => bytes[backup + 48..backup + 56].copy_from_slice(&1u64.to_le_bytes()),
            2 => bytes[backup..backup + 16].copy_from_slice(&[0x44; 16]),
            3 => bytes[backup + 16..backup + 32].copy_from_slice(&[0x55; 16]),
            _ => unreachable!(),
        }
        let array_len = 128 * 128;
        let crc = diskedit_core::table::crc32(&bytes[backup..backup + array_len]);
        let header = content.layout.backup_header().start() as usize;
        bytes[header + 88..header + 92].copy_from_slice(&crc.to_le_bytes());
        repair_header_crc(&mut bytes, header);
        bytes
    }

    fn moved_same_index_image() -> Vec<u8> {
        let mut bytes = image(128, false);
        let content = gpt_content(TOTAL_BYTES, SECTOR, Guid([7; 16])).expect("GPT 可生成");
        let backup = content.layout.backup_array().start() as usize;
        // 主副本槽 1 是 2048..4095；备份同 index 移到当前视图未覆盖的区间。
        bytes[backup + 32..backup + 40].copy_from_slice(&HIDDEN_START.to_le_bytes());
        bytes[backup + 40..backup + 48].copy_from_slice(&10239u64.to_le_bytes());
        let crc = diskedit_core::table::crc32(&bytes[backup..backup + 128 * 128]);
        let header = content.layout.backup_header().start() as usize;
        bytes[header + 88..header + 92].copy_from_slice(&crc.to_le_bytes());
        repair_header_crc(&mut bytes, header);
        bytes
    }

    #[test]
    fn metadata_divergence_refuses_table_writes_but_allows_new_overwrite() {
        for case in 0..4 {
            let bytes = divergent_metadata_image(case);
            let platform = Memory::new(bytes.clone());
            let new_request = new_request();
            let snapshot = capture_new(&platform, &new_request).expect("观察应完成");
            let TableView::Gpt(view) = &snapshot.table else {
                panic!("应有主 GPT");
            };
            assert!(
                !view.unadopted_entries,
                "case {case}: 同 LBA 元数据差异不是隐藏区间"
            );
            assert!(
                view.readiness.refusal_error().is_some(),
                "case {case}: 副本分歧不得进入自动修复"
            );
            assert!(
                view.issues
                    .contains(&diskedit_core::table::gpt::HeaderIssue::CopiesDiverge),
                "case {case}: CopiesDiverge 分类事实保留：{:?}",
                view.issues
            );
            assert!(
                matches!(
                    new::decide(&snapshot, &new_request),
                    Decision::Execute { .. }
                ),
                "case {case}: new --overwrite-data 按自身规则保护隐藏区间后仍可覆盖"
            );

            for dry_run in [true, false] {
                let mut add_req = add_request();
                if let Command::Add(add) = add_req.command() {
                    let mut cloned = add.clone();
                    cloned.dry_run = dry_run;
                    add_req = request(Command::Add(cloned));
                }
                let snapshot = capture_edit(&platform, &add_req).expect("观察应完成");
                let decision = edit::add(&snapshot, &add_req);
                let Decision::Refuse(refusal @ diskedit::app::decide::Refusal::TableDamaged { .. }) =
                    decision
                else {
                    panic!("case {case} dry_run={dry_run}: add 表写必须拒绝：{decision:?}");
                };
                assert_eq!(
                    diskedit::app::report::exit::exit_of_refusal(&refusal),
                    diskedit::app::report::exit::REFUSED
                );
            }

            let delete_request = request(Command::Delete {
                partition: PartitionSelector::Number(1),
            });
            let snapshot = capture_edit(&platform, &delete_request).expect("观察应完成");
            let decision = edit::delete(&snapshot, &delete_request);
            assert!(
                matches!(
                    decision,
                    Decision::Refuse(diskedit::app::decide::Refusal::TableDamaged { .. })
                ),
                "case {case}: delete 表写在副本分歧下必须拒绝：{decision:?}"
            );

            for dry_run in [true, false] {
                let mut resize_req = resize_request();
                if let Command::Resize(resize) = resize_req.command() {
                    let mut cloned = resize.clone();
                    cloned.dry_run = dry_run;
                    resize_req = request(Command::Resize(cloned));
                }
                let snapshot = capture_resize(&platform, &resize_req).expect("观察应完成");
                let decision = resize::decide(&snapshot, &resize_req);
                assert!(
                    matches!(
                        decision,
                        Decision::Refuse(diskedit::app::decide::Refusal::TableDamaged { .. })
                    ),
                    "case {case} dry_run={dry_run}: resize 表写在副本分歧下必须拒绝：{decision:?}"
                );
            }

            assert_eq!(
                platform.bytes(),
                bytes,
                "case {case}: 所有拒绝与预览不得改动目标任何一个字节"
            );
        }
    }

    #[test]
    fn cli_add_dry_run_distinguishes_metadata_divergence_from_moved_lba() {
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("时钟晚于纪元")
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "diskedit-occupancy-cli-{}-{unique}",
            std::process::id()
        ));
        std::fs::create_dir_all(root.join("state")).expect("隔离 state 目录可建");
        let image_path = root.join("disk.img");
        let run = |bytes: &[u8]| {
            std::fs::write(&image_path, bytes).expect("临时镜像可写");
            let output = crate::support::process::diskedit("occupancy-cli")
                .args([
                    "add",
                    image_path.to_str().expect("临时路径为 UTF-8"),
                    "1M",
                    "--start",
                    "8192",
                    "--align",
                    "none",
                    "--part-number",
                    "2",
                    "--type-guid",
                    "0FC63DAF-8483-4772-8E79-3D69D8477DE4",
                    "--dry-run",
                ])
                .env("XDG_STATE_HOME", root.join("state"))
                .output()
                .expect("CLI 可运行");
            (
                output.status.code(),
                String::from_utf8_lossy(&output.stderr).into_owned(),
            )
        };

        let clean = image(128, false);
        let (code, stderr) = run(&clean);
        assert_eq!(
            code,
            Some(0),
            "主备一致的健康 GPT 上 add --dry-run 应正常预览：{stderr}"
        );
        assert_eq!(std::fs::read(&image_path).expect("镜像可读"), clean);

        let metadata = divergent_metadata_image(0);
        let (code, stderr) = run(&metadata);
        assert_eq!(
            code,
            Some(3),
            "仅 name 分歧的副本也不自动修复，dry-run 同样拒绝：{stderr}"
        );
        assert!(
            stderr.contains("does not automatically repair or adopt"),
            "元数据分歧拒绝理由应指向副本分歧不自动修复，而非隐藏区间：{stderr}"
        );
        assert!(
            !stderr.contains("partition usage is incomplete"),
            "{stderr}"
        );
        assert_eq!(std::fs::read(&image_path).expect("镜像可读"), metadata);

        let moved = moved_same_index_image();
        let (code, stderr) = run(&moved);
        assert_eq!(code, Some(3), "独有 LBA 移动仍必须拒绝");
        assert!(
            stderr.contains("partition usage is incomplete"),
            "拒绝应来自隐藏条目的占用 Unknown，而非其他参数：{stderr}"
        );
        assert_eq!(std::fs::read(&image_path).expect("镜像可读"), moved);
        std::fs::remove_dir_all(&root).expect("清理临时根");
    }

    #[test]
    fn damaged_primary_or_canonical_backup_header_refuses_add_delete_and_resize_without_writing() {
        let base = image(128, false);
        let content = gpt_content(TOTAL_BYTES, SECTOR, Guid([7; 16])).expect("GPT 可生成");
        let primary_header = content.layout.primary_header().start() as usize;
        let backup_header = content.layout.backup_header().start() as usize;

        let mut bad_primary = base.clone();
        bad_primary[primary_header + 16] ^= 0xFF;

        let mut bad_backup = base.clone();
        bad_backup[backup_header + 16] ^= 0xFF;

        for (name, bytes) in [("primary CRC", bad_primary), ("backup CRC", bad_backup)] {
            let platform = Memory::new(bytes.clone());
            let add_req = add_request();
            let snapshot = capture_edit(&platform, &add_req).expect("add 现场可采集");
            let TableView::Gpt(view) = &snapshot.view else {
                panic!("{name}: 仍从可读副本得到 GPT 视图");
            };
            assert!(
                view.readiness.refusal_error().is_some(),
                "{name}: 损坏副本不得进入自动修复"
            );
            assert!(
                matches!(
                    edit::add(&snapshot, &add_req),
                    Decision::Refuse(diskedit::app::decide::Refusal::TableDamaged { .. })
                ),
                "{name}: add dry-run 必须因表损坏/不修复拒绝"
            );

            let delete_req = request(Command::Delete {
                partition: PartitionSelector::Number(1),
            });
            let snapshot = capture_edit(&platform, &delete_req).expect("delete 现场可采集");
            assert!(
                matches!(
                    edit::delete(&snapshot, &delete_req),
                    Decision::Refuse(diskedit::app::decide::Refusal::TableDamaged { .. })
                ),
                "{name}: delete 必须拒绝"
            );

            let resize_req = resize_request();
            let snapshot = capture_resize(&platform, &resize_req).expect("resize 现场可采集");
            assert!(
                matches!(
                    resize::decide(&snapshot, &resize_req),
                    Decision::Refuse(diskedit::app::decide::Refusal::TableDamaged { .. })
                ),
                "{name}: resize 必须拒绝"
            );
            assert_eq!(platform.bytes(), bytes, "{name}: 目标字节必须逐字节不变");
        }
    }

    #[test]
    fn moved_same_index_lba_still_makes_new_add_delete_and_resize_unknown() {
        let bytes = moved_same_index_image();
        let platform = Memory::new(bytes);
        let new_request = new_request();
        let snapshot = capture_new(&platform, &new_request).expect("观察应完成");
        let TableView::Gpt(view) = &snapshot.table else {
            panic!("应有主 GPT");
        };
        assert!(view.unadopted_entries, "移动到独有 LBA 不能按同 index 忽略");
        assert_occupancy_unknown(new::decide(&snapshot, &new_request), "new");

        let add_request = add_request();
        let snapshot = capture_edit(&platform, &add_request).expect("观察应完成");
        assert_occupancy_unknown(edit::add(&snapshot, &add_request), "add");

        let delete_request = request(Command::Delete {
            partition: PartitionSelector::Number(1),
        });
        let snapshot = capture_edit(&platform, &delete_request).expect("观察应完成");
        assert_occupancy_unknown(edit::delete(&snapshot, &delete_request), "delete");

        let resize_request = resize_request();
        let snapshot = capture_resize(&platform, &resize_request).expect("观察应完成");
        assert_occupancy_unknown(resize::decide(&snapshot, &resize_request), "resize");
    }

    #[test]
    fn an_empty_128_entry_array_does_not_block_new_or_add() {
        let mut bytes = image(128, false);
        let content = gpt_content(TOTAL_BYTES, SECTOR, Guid([7; 16])).expect("GPT 可生成");
        for array in [
            content.layout.primary_array(),
            content.layout.backup_array(),
        ] {
            let start = array.start() as usize;
            bytes[start..start + 128 * 128].fill(0);
            let crc = diskedit_core::table::crc32(&bytes[start..start + 128 * 128]);
            let header = if start == content.layout.primary_array().start() as usize {
                content.layout.primary_header().start() as usize
            } else {
                content.layout.backup_header().start() as usize
            };
            bytes[header + 88..header + 92].copy_from_slice(&crc.to_le_bytes());
            repair_header_crc(&mut bytes, header);
        }
        let platform = Memory::new(bytes.clone());

        let new_request = new_request();
        let snapshot = capture_new(&platform, &new_request).expect("观察应完成");
        assert!(
            matches!(
                new::decide(&snapshot, &new_request),
                Decision::Execute { .. }
            ),
            "全空 128 项不应产生隐藏条目 Unknown"
        );

        let add_request = add_request();
        let snapshot = capture_edit(&platform, &add_request).expect("观察应完成");
        assert!(
            matches!(edit::add(&snapshot, &add_request), Decision::Report { .. }),
            "全空 128 项时 add dry-run 应成功"
        );
    }

    #[test]
    fn complete_128_entry_comparison_does_not_reject_new_add_or_resize() {
        let bytes = image(128, false);
        let platform = Memory::new(bytes.clone());

        let new_request = new_request();
        let snapshot = capture_new(&platform, &new_request).expect("观察应完成");
        let TableView::Gpt(view) = &snapshot.table else {
            panic!("应有主 GPT");
        };
        assert!(!view.unadopted_entries);
        assert!(
            matches!(
                new::decide(&snapshot, &new_request),
                Decision::Execute { .. }
            ),
            "128 项完整一致时不应误拒 new"
        );

        let add_request = add_request();
        let snapshot = capture_edit(&platform, &add_request).expect("观察应完成");
        assert!(
            matches!(edit::add(&snapshot, &add_request), Decision::Report { .. }),
            "无额外项时 add dry-run 应给出计划"
        );

        let resize_request = resize_request();
        let snapshot = capture_resize(&platform, &resize_request).expect("观察应完成");
        assert!(
            matches!(
                resize::decide(&snapshot, &resize_request),
                Decision::Report { .. } | Decision::Execute { .. }
            ),
            "无额外项时 resize dry-run 不应被 Unknown 拒绝"
        );
        assert_eq!(
            platform.bytes(),
            bytes,
            "所有请求都是 dry-run/new 判定，不得执行写入"
        );
    }

    fn block_device(bytes: Vec<u8>) -> Memory {
        let mut memory = Memory::new(bytes);
        memory.as_block_device();
        *memory.kernel_numbers.lock().unwrap() = Some(vec![1]);
        *memory.kernel_geometry.lock().unwrap() = Some((2048 * SECTOR, 2048 * SECTOR));
        memory
    }

    fn block_request(command: Command) -> Request {
        Request::new(TargetSpec::new("memory", None), command).with_confirmation(true)
    }

    fn assert_divergent_write_refused(case: &str, bytes: &[u8]) {
        let platform = block_device(bytes.to_vec());
        let snapshot_bytes = bytes.to_vec();

        let new_request = block_request(Command::New {
            table: TableFormat::Gpt,
            overwrite: true,
        });
        let snapshot = capture_new(&platform, &new_request).expect("观察应完成");
        assert!(
            matches!(new::decide(&snapshot, &new_request), Decision::Refuse(_)),
            "{case}: 块设备上的主备分歧必须在 new 写前拒绝"
        );

        let add_request = block_request(Command::Add(AddRequest {
            size: 512 * SECTOR,
            start: Some(StartSpec::Lba(HIDDEN_START)),
            align: Alignment::None,
            part_number: Some(2),
            name: None,
            type_guid: Some(TypeSelector::Guid(Guid([0x83; 16]))),
            dry_run: true,
        }));
        let snapshot = capture_edit(&platform, &add_request).expect("观察应完成");
        assert!(
            matches!(edit::add(&snapshot, &add_request), Decision::Refuse(_)),
            "{case}: 块设备上的主备分歧必须在 add 写前拒绝"
        );

        let delete_request = block_request(Command::Delete {
            partition: PartitionSelector::Number(1),
        });
        let snapshot = capture_edit(&platform, &delete_request).expect("观察应完成");
        assert!(
            matches!(
                edit::delete(&snapshot, &delete_request),
                Decision::Refuse(_)
            ),
            "{case}: 块设备上的主备分歧必须在 delete 写前拒绝"
        );

        let resize_request = block_request(Command::Resize(ResizeRequest {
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
        }));
        let snapshot = capture_resize(&platform, &resize_request).expect("观察应完成");
        assert!(
            matches!(
                resize::decide(&snapshot, &resize_request),
                Decision::Refuse(_)
            ),
            "{case}: 块设备上的主备分歧必须在 resize 写前拒绝"
        );
        assert_eq!(
            platform.bytes(),
            snapshot_bytes,
            "{case}: 拒绝不得改写目标字节"
        );
    }

    #[test]
    fn divergent_gpt_copies_block_table_writes_on_block_devices_too() {
        // 不同编号的备份独有分区（第 129 项）与同编号移动后的独有区间都必须拒绝。
        assert_divergent_write_refused("backup-only", &image(129, true));
        assert_divergent_write_refused("moved-same-index", &moved_same_index_image());
    }
}

#[test]
fn a_move_refuses_when_the_target_becomes_busy_after_planning() {
    let bytes = initial_bytes();
    let memory = Memory::new(bytes.clone());
    let plan = move_plan(&bytes, target_occupancy());
    memory.set_occupancy(Occupancy::Used {
        evidence: "mounted from /dev/loop0".to_owned(),
    });

    let outcome = relocate::run(&memory, Path::new("memory"), &plan);

    assert_eq!(
        outcome.state(),
        ExecutionState::NeedsRecovery,
        "prepare 已把本次意图记录落盘；未写目标字节也不能报未写：{:?}",
        outcome.reason()
    );
    assert_eq!(outcome.failure(), Some(FailureKind::NeedsRecovery));
    assert_eq!(
        diskedit::app::report::exit::exit_of(&outcome),
        diskedit::app::report::exit::PARTIAL
    );
    let reason = outcome.reason().expect("拒绝要带成因");
    assert!(reason.contains("usage changed after planning"), "{reason}");
    assert_eq!(memory.bytes(), bytes, "拒绝时不得写目标字节");
    assert!(
        !memory.files.lock().unwrap().is_empty(),
        "prepare 之后盘上的意图记录必须保留给续跑或恢复"
    );
}
