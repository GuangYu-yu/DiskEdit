//! 生命周期用例：外部工具失败后的终态归档，以及分区表候选的回退。
//!
//! 两条用例都用内存宿主驱动真实执行器与观察层，不触碰真实设备。

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use diskedit::app::decide::{ConfirmedPlan, Plan, Step, StepKind, confirm};
use diskedit::app::execute::{ExecutionState, filesystem};
use diskedit::app::observe::table::{TableView, guid_text, observe};
use diskedit::app::report::exit;
use diskedit::platform::{
    LoopBinding, Occupancy, Platform, PlatformError, PlatformResult, RecordEntry, StateLock,
    TargetHandle, TargetKind, ToolOutcome, ToolRun,
};
use diskedit_core::evidence::{Observation, Source};
use diskedit_core::fingerprint::Fingerprint;
use diskedit_core::fs::{Program, ProgramKind};
use diskedit_core::record::{self, FrameKind};
use diskedit_core::region::Region;
use diskedit_core::table::Guid;
use diskedit_core::table::TableSnapshot;
use diskedit_core::table::create::gpt_content;

mod support;

const IDENTITY: Fingerprint = Fingerprint::strong([0x11; 32]);

const DISK_BYTES: u64 = 8192 * 512;

struct Lock;
impl StateLock for Lock {}

/// 镜像句柄：读写都落在内存镜像上。
struct ImageHandle {
    bytes: Arc<Mutex<Vec<u8>>>,
}

impl TargetHandle for ImageHandle {
    fn path(&self) -> &Path {
        Path::new("/dev/sda")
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
        let start = usize::try_from(offset).expect("偏移可表示");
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
        let start = usize::try_from(offset).expect("偏移可表示");
        let end = start + buf.len();
        if end > bytes.len() {
            return Err(PlatformError::parse("write past the memory image"));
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

/// 工具调用一律以 `exit_code` 结束的内存宿主。
struct Memory {
    image: Mutex<Vec<u8>>,
    files: Mutex<BTreeMap<PathBuf, Vec<u8>>>,
    calls: Mutex<Vec<Program>>,
    exit_code: i32,
}

impl Memory {
    fn new(image: Vec<u8>, exit_code: i32) -> Self {
        Self {
            image: Mutex::new(image),
            files: Mutex::new(BTreeMap::new()),
            calls: Mutex::new(Vec::new()),
            exit_code,
        }
    }

    fn calls(&self) -> Vec<Program> {
        self.calls.lock().unwrap().clone()
    }

    /// 宿主上留下的全部记录字节；本用例最多有一条。
    fn record_bytes(&self) -> Vec<Vec<u8>> {
        self.files.lock().unwrap().values().cloned().collect()
    }
}

impl diskedit::platform::RecordStore for Memory {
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

    fn write_record(&self, path: &Path, bytes: &[u8]) -> PlatformResult<()> {
        self.files
            .lock()
            .unwrap()
            .insert(path.to_path_buf(), bytes.to_vec());
        Ok(())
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
        program: Program,
        _args: &[String],
        _deadline: std::time::Duration,
    ) -> diskedit::platform::Launched<ToolRun> {
        self.calls.lock().unwrap().push(program);
        diskedit::platform::Launched::Started(ToolRun {
            outcome: if self.exit_code == 0 {
                ToolOutcome::Succeeded
            } else {
                ToolOutcome::Failed(self.exit_code)
            },
            stdout: String::new(),
            stderr: "injected tool failure".to_owned(),
        })
    }

    fn check_arguments(&self, _program: diskedit_core::fs::Program) -> &'static [&'static str] {
        &[]
    }

    fn tool_available(&self, _program: Program) -> bool {
        true
    }

    fn tool_name(&self, _program: Program) -> &'static str {
        "mkswap"
    }

    fn entropy(&self, len: usize) -> PlatformResult<Vec<u8>> {
        Ok(vec![0u8; len])
    }
}

impl diskedit::platform::TargetIo for Memory {
    fn open_target(&self, _path: &Path) -> PlatformResult<Box<dyn TargetHandle>> {
        Ok(Box::new(ImageHandle {
            bytes: Arc::new(Mutex::new(self.image.lock().unwrap().clone())),
        }))
    }

    fn open_target_read_only(&self, path: &Path) -> PlatformResult<Box<dyn TargetHandle>> {
        self.open_target(path)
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
        TargetKind::File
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
    ) -> diskedit::platform::PlatformResult<()> {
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
        Err(PlatformError::not_supported(
            "this test host cannot read kernel partition geometry",
        ))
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

    fn partition_device(&self, _disk: &Path, _number: u32) -> PlatformResult<PathBuf> {
        Err(PlatformError::not_supported("no partitions in this test"))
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
        Ok(PathBuf::from("/tmp"))
    }
}

impl diskedit::platform::PlatformRole for Memory {}

impl Platform for Memory {}

/// 整盘上的 swap 分区：`start_bytes` 起的分区按 `bytes` 重建。
fn swap_plan(start_bytes: u64, bytes: u64, stamp: TableSnapshot) -> ConfirmedPlan {
    let region = Region::sized(start_bytes, bytes).expect("swap 区间可构造");
    let step = Step::new(
        StepKind::RebuildSwap {
            partition: 0,
            start_bytes,
            bytes,
        },
        vec![region],
    );
    let plan = Plan::write(
        vec![step],
        IDENTITY.try_strong().expect("强身份"),
        support::write_context::for_stamp(stamp),
    )
    .expect("swap 计划可构造");
    let current = Observation::known(IDENTITY, Source::new("test"));
    confirm(plan, true, &current).expect("计划可确认")
}

fn image_stamp(bytes: &[u8]) -> TableSnapshot {
    let regions = support::write_context::end_windows(bytes.len() as u64);
    support::write_context::snapshot(bytes, &regions)
}

#[test]
fn a_failed_swap_rebuild_is_not_success_and_leaves_no_completed_marker() {
    // 旧 swap 首部：UUID 与卷标都要被带进重建命令。
    let mut image = vec![0u8; usize::try_from(DISK_BYTES).expect("镜像尺寸可表示")];
    image[1036..1052].copy_from_slice(&[0x22; 16]);
    image[1052..1056].copy_from_slice(b"SWAP");
    let plan = swap_plan(0, DISK_BYTES, image_stamp(&image));
    let platform = Memory::new(image, 1);

    let outcome = filesystem::run(&platform, Path::new("/dev/sda"), &plan);

    assert!(!outcome.succeeded(), "工具失败不得报成功：{outcome:?}");
    assert_eq!(outcome.state(), ExecutionState::NeedsRecovery);
    assert_eq!(exit::exit_of(&outcome), exit::PARTIAL);
    assert_eq!(
        platform.calls(),
        vec![Program::from_kind(ProgramKind::Mkswap)],
        "只跑一次重建"
    );

    // 记录必须还在，且没有任何帧被标成"已完成"：重建步骤没有收尾。
    let records = platform.record_bytes();
    assert_eq!(records.len(), 1, "失败后应留下待恢复记录");
    let decoded = record::decode(&records[0]).expect("记录应可解码");
    assert!(
        decoded.frames.iter().all(|frame| !frame.completed),
        "工具失败的重建不得留下已完成的不可逆标记：{:?}",
        decoded.frames
    );
    assert!(
        decoded
            .frames
            .last()
            .is_some_and(|frame| frame.kind != FrameKind::Committed),
        "失败的重建不得落提交帧：{:?}",
        decoded.frames
    );
}

/// 可注入读取失败的镜像句柄：`fail_offsets` 里的偏移返回 I/O 错误。
struct FailingReads {
    bytes: Vec<u8>,
    fail_offsets: Vec<u64>,
    sector: Option<u64>,
}

impl TargetHandle for FailingReads {
    fn path(&self) -> &Path {
        Path::new("image.img")
    }

    fn len(&self) -> u64 {
        self.bytes.len() as u64
    }

    fn kind(&self) -> TargetKind {
        TargetKind::File
    }

    fn sector_size(&self) -> Option<u64> {
        self.sector
    }

    fn raw_fd(&self) -> Option<i32> {
        // 内存测试句柄不持有宿主描述符，不能被载体按继承方式转交。
        None
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> PlatformResult<usize> {
        if self.fail_offsets.contains(&offset) {
            return Err(PlatformError::io(
                self.path(),
                std::io::Error::from(std::io::ErrorKind::UnexpectedEof),
            ));
        }
        let start = usize::try_from(offset).expect("偏移可表示");
        if start >= self.bytes.len() {
            return Ok(0);
        }
        let end = (start + buf.len()).min(self.bytes.len());
        let len = end - start;
        buf[..len].copy_from_slice(&self.bytes[start..end]);
        Ok(len)
    }

    fn write_at(&mut self, _offset: u64, _buf: &[u8]) -> PlatformResult<usize> {
        Err(PlatformError::not_supported("read-only image"))
    }

    fn barrier(&mut self) -> PlatformResult<()> {
        Ok(())
    }

    fn refresh_partitions(&mut self) -> PlatformResult<()> {
        Ok(())
    }
}

/// 4096 字节逻辑块的整盘 GPT 镜像。
fn gpt_image(total_bytes: u64, sector_size: u64, disk_guid: Guid) -> Vec<u8> {
    let content = gpt_content(total_bytes, sector_size, disk_guid).expect("GPT 内容可生成");
    let mut bytes = vec![0u8; usize::try_from(total_bytes).expect("镜像尺寸可表示")];
    for segment in &content.segments {
        let start = usize::try_from(segment.region.start()).expect("起点可表示");
        let end = usize::try_from(segment.region.end()).expect("终点可表示");
        bytes[start..end].copy_from_slice(&segment.bytes);
    }
    bytes
}

#[test]
fn a_failed_gpt_candidate_falls_through_to_the_next_sector_size() {
    const TOTAL: u64 = 1 << 20;
    const SECTOR: u64 = 4096;
    let disk_guid = Guid([0x5A; 16]);
    let bytes = gpt_image(TOTAL, SECTOR, disk_guid);

    // 512 字节候选读 LBA 1（偏移 512）失败；4096 字节候选读偏移 4096，内容有效。
    let handle = FailingReads {
        bytes: bytes.clone(),
        fail_offsets: vec![512],
        sector: None,
    };
    let geometry = diskedit::app::observe::GeometryContext::resolve_override(&handle, None)
        .expect("测试几何应可解析");
    let view = observe(&handle, &geometry)
        .expect("第二个候选应读出 GPT")
        .view;
    let TableView::Gpt(view) = view else {
        panic!("应识别为 GPT：{view:?}");
    };
    assert_eq!(view.sector_size, SECTOR);
    assert_eq!(view.disk_guid, guid_text(disk_guid));
    assert!(view.partitions.is_empty(), "空 GPT 没有分区");

    // 全部候选读取 GPT 都失败：错误要逐个列出候选与原因。
    let handle = FailingReads {
        bytes,
        fail_offsets: vec![512, 4096, 2048, 1024],
        sector: None,
    };
    let geometry = diskedit::app::observe::GeometryContext::resolve_override(&handle, None)
        .expect("测试几何应可解析");
    let error = observe(&handle, &geometry).expect_err("全部候选失败必须报错");
    let error = match error {
        diskedit::app::observe::table::ObserveError::Platform(error) => error,
        other => panic!("读取失败的汇总应归入宿主 I/O 错误：{other:?}"),
    };
    assert!(
        matches!(error, PlatformError::Io { .. }),
        "读取失败的汇总应归入 I/O 错误：{error:?}"
    );
    let text = error.to_string();
    for candidate in ["512-byte sectors", "4096-byte sectors", "2048-byte sectors"] {
        assert!(
            text.contains(candidate),
            "错误里缺少候选 {candidate}：{text}"
        );
    }
}
