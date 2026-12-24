//! 搬移执行器在内存宿主上的盘面断言：NTFS `HiddenSectors` 与自重叠搬移顺序。
//!
//! 宿主只实现端口必需项；记录位置读写落在一张内存表里，目标字节由一块共享
//! 缓冲区表示，因此可以直接核对最终盘面。

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use diskedit::app::decide::plan::step::TableSegment;
use diskedit::app::decide::{ConfirmedPlan, Plan, Step, StepKind, confirm};
use diskedit::app::execute::relocate;
use diskedit::app::execute::{ExecutionState, FailureKind};
use diskedit::app::observe::TableFormat;
use diskedit::platform::{
    LoopBinding, Occupancy, Platform, PlatformError, PlatformResult, RecordEntry, StateLock,
    TargetHandle, TargetKind, ToolRun,
};
use diskedit_core::evidence::{Observation, Source};
use diskedit_core::fingerprint::Fingerprint;
use diskedit_core::record::{
    Disposition, Frame, FrameKind, ManualReason, RecordBody, RecoveryExpectation, decode, encode,
    length_generation, recover,
};
use diskedit_core::region::Region;
use diskedit_core::table::TableSnapshot;
use diskedit_core::table::relocate::layout;

mod support;

const SECTOR: u64 = 512;
const TOTAL: u64 = 64 * SECTOR;
/// 表写入步占用的扇区，避开测试里所有数据区间。
const TABLE_LBA: u64 = 48;
const IDENTITY: Fingerprint = Fingerprint::strong([0x42; 32]);

struct Lock;

impl StateLock for Lock {}

struct Target {
    bytes: Arc<Mutex<Vec<u8>>>,
}

impl TargetHandle for Target {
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
    files: Mutex<BTreeMap<PathBuf, Vec<u8>>>,
    /// 每次记录写入的字节，按写入顺序保存。
    record_writes: Mutex<Vec<Vec<u8>>>,
}

impl Memory {
    fn new(bytes: Vec<u8>) -> Self {
        Self {
            bytes: Arc::new(Mutex::new(bytes)),
            files: Mutex::new(BTreeMap::new()),
            record_writes: Mutex::new(Vec::new()),
        }
    }

    fn bytes(&self) -> Vec<u8> {
        self.bytes.lock().unwrap().clone()
    }

    fn record_writes(&self) -> Vec<Vec<u8>> {
        self.record_writes.lock().unwrap().clone()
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
        self.record_writes.lock().unwrap().push(bytes.to_vec());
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
        Ok(Box::new(Target {
            bytes: Arc::clone(&self.bytes),
        }))
    }

    fn open_target_read_only(&self, _path: &Path) -> PlatformResult<Box<dyn TargetHandle>> {
        Ok(Box::new(Target {
            bytes: Arc::clone(&self.bytes),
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

    fn partition_device(&self, _disk: &Path, _number: u32) -> PlatformResult<PathBuf> {
        Err(PlatformError::not_supported("no partitions"))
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

fn stamp_of(bytes: &[u8]) -> TableSnapshot {
    let region = Region::sized(0, TOTAL).expect("完整测试目标");
    support::write_context::snapshot(bytes, &[region])
}

/// 一份搬移计划：数据步在前，表写入步在后。
fn move_plan(
    stamp: TableSnapshot,
    source_lba: u64,
    sectors: u64,
    shift: i64,
    ntfs_hidden: bool,
) -> ConfirmedPlan {
    let dest_lba = u64::try_from(source_lba as i128 + shift as i128).expect("目标 LBA");
    let source = Region::sized(source_lba * SECTOR, sectors * SECTOR).expect("源区间");
    let destination = Region::sized(dest_lba * SECTOR, sectors * SECTOR).expect("目标区间");
    let data = Step::new(
        StepKind::MovePartition {
            partition: 1,
            source_lba,
            offset_sectors: shift,
            chunk: 4 * SECTOR,
            ntfs_hidden,
        },
        vec![source, destination],
    );

    let table_region = Region::sized(TABLE_LBA * SECTOR, SECTOR).expect("表区间");
    let table = Step::new(
        StepKind::WriteTable {
            format: TableFormat::Mbr,
            intent: diskedit::app::decide::TableWriteIntent::Edit,
            segment_size: SECTOR,
            stamp: stamp.digest(),
            segments: vec![TableSegment {
                region: table_region,
                bytes: vec![0xa5; SECTOR as usize],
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

/// 一组合成扇区：每个扇区内容不同，便于对照搬移结果。
fn filled_sectors(sectors: u64) -> Vec<u8> {
    let mut bytes = Vec::with_capacity((sectors * SECTOR) as usize);
    for index in 0..sectors {
        let fill = u8::try_from(index).expect("扇区号可表示") + 0x10;
        bytes.extend(std::iter::repeat_n(fill, SECTOR as usize));
    }
    bytes
}

/// 一段 NTFS 引导扇区：OEM 标识、卷总扇区数、新起点字段与引导标记齐备。
fn ntfs_boot_sector(hidden: u32, total_sectors: u64, fill: u8) -> Vec<u8> {
    let mut sector = vec![fill; SECTOR as usize];
    sector[..3].copy_from_slice(&[0xeb, 0x52, 0x90]);
    sector[3..11].copy_from_slice(b"NTFS    ");
    sector[0x1c..0x20].copy_from_slice(&hidden.to_le_bytes());
    sector[0x28..0x30].copy_from_slice(&total_sectors.to_le_bytes());
    sector[510..512].copy_from_slice(&[0x55, 0xaa]);
    sector
}

/// 把 NTFS 引导扇区放到区间首末扇区；其余扇区保留填充字节。
fn install_ntfs_boot(source: &mut [u8], sectors: u64, hidden: u32) {
    let first = ntfs_boot_sector(hidden, sectors, source[0]);
    source[..SECTOR as usize].copy_from_slice(&first);
    let last_at = ((sectors - 1) * SECTOR) as usize;
    let last = ntfs_boot_sector(hidden, sectors, source[last_at]);
    source[last_at..last_at + SECTOR as usize].copy_from_slice(&last);
}

/// 一份复制计划：数据步把源区间复制到不重叠的目标区间，然后写表。
fn copy_plan(stamp: TableSnapshot, source_lba: u64, start_lba: u64, sectors: u64) -> ConfirmedPlan {
    let destination = Region::sized(start_lba * SECTOR, sectors * SECTOR).expect("目标区间");
    let data = Step::new(
        StepKind::CopyPartition {
            source: 1,
            source_lba,
            start_lba,
            sectors,
            chunk: 4 * SECTOR,
            ntfs_hidden: true,
        },
        vec![destination],
    );
    let table_region = Region::sized(TABLE_LBA * SECTOR, SECTOR).expect("表区间");
    let table = Step::new(
        StepKind::WriteTable {
            format: TableFormat::Mbr,
            intent: diskedit::app::decide::TableWriteIntent::Edit,
            segment_size: SECTOR,
            stamp: stamp.digest(),
            segments: vec![TableSegment {
                region: table_region,
                bytes: vec![0xa5; SECTOR as usize],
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

#[test]
fn an_ntfs_copy_rewrites_hidden_sectors_in_the_target_only() {
    let source_lba = 8;
    let dest_lba = 24;
    let sectors = 16;
    let mut bytes = filled_sectors(TOTAL / SECTOR);
    let source_at = (source_lba * SECTOR) as usize;
    let source_len = (sectors * SECTOR) as usize;
    install_ntfs_boot(
        &mut bytes[source_at..source_at + source_len],
        sectors,
        u32::try_from(source_lba).expect("源起点可表示"),
    );
    let source_before = bytes[source_at..source_at + source_len].to_vec();

    let stamp = stamp_of(&bytes);
    let memory = Memory::new(bytes);
    let plan = copy_plan(stamp, source_lba, dest_lba, sectors);
    let outcome = relocate::run(&memory, Path::new("memory"), &plan);
    assert!(outcome.succeeded(), "复制应完成：{:?}", outcome.reason());

    let disk = memory.bytes();
    let dest_at = (dest_lba * SECTOR) as usize;
    let dest = &disk[dest_at..dest_at + source_len];
    let mut expected = source_before.clone();
    expected[0x1c..0x20].copy_from_slice(&(dest_lba as u32).to_le_bytes());
    let last_at = ((sectors - 1) * SECTOR) as usize + 0x1c;
    expected[last_at..last_at + 4].copy_from_slice(&(dest_lba as u32).to_le_bytes());
    assert_eq!(
        dest,
        expected.as_slice(),
        "复制目标的主备引导扇区都要改成目标起点"
    );
    assert_eq!(
        &disk[source_at..source_at + source_len],
        source_before.as_slice(),
        "源分区内容必须保持不变"
    );
    assert_eq!(
        &disk[(TABLE_LBA * SECTOR) as usize..((TABLE_LBA + 1) * SECTOR) as usize],
        &[0xa5; SECTOR as usize],
        "表写入步必须落盘"
    );
}

#[test]
fn an_ntfs_move_rewrites_hidden_sectors_in_both_boot_sectors() {
    let source_lba = 8;
    let sectors = 16;
    let mut bytes = filled_sectors(TOTAL / SECTOR);
    let source_at = (source_lba * SECTOR) as usize;
    let source_len = (sectors * SECTOR) as usize;
    install_ntfs_boot(
        &mut bytes[source_at..source_at + source_len],
        sectors,
        u32::try_from(source_lba).expect("源起点可表示"),
    );
    let before = bytes[source_at..source_at + source_len].to_vec();
    assert_eq!(
        &before[0x1c..0x20],
        &8u32.to_le_bytes(),
        "合成引导扇区应记录旧起点"
    );

    let stamp = stamp_of(&bytes);
    let memory = Memory::new(bytes);
    // 左移 8 扇区：源与目标自重叠，按核心布局从头搬。
    let plan = move_plan(stamp, source_lba, sectors, -(source_lba as i64), true);
    let outcome = relocate::run(&memory, Path::new("memory"), &plan);
    assert!(outcome.succeeded(), "搬移应完成：{:?}", outcome.reason());

    let mut expected = before;
    expected[0x1c..0x20].copy_from_slice(&0u32.to_le_bytes());
    let last_at = ((sectors - 1) * SECTOR) as usize + 0x1c;
    expected[last_at..last_at + 4].copy_from_slice(&0u32.to_le_bytes());

    let disk = memory.bytes();
    let dest = &disk[..source_len];
    assert_eq!(
        dest,
        expected.as_slice(),
        "搬移结果必须等于源内容，仅新起点字段被改写"
    );
    assert_eq!(
        &disk[(TABLE_LBA * SECTOR) as usize..((TABLE_LBA + 1) * SECTOR) as usize],
        &[0xa5; SECTOR as usize],
        "表写入步必须落盘"
    );
}

#[test]
fn a_self_overlapping_move_keeps_order_and_content_for_both_signs() {
    let sectors = 16;
    let chunk_lba = 4;
    for shift in [8i64, -8] {
        let source_lba = if shift > 0 { 0 } else { 8 };
        let dest_lba = u64::try_from(source_lba as i128 + shift as i128).expect("目标 LBA");
        let bytes = filled_sectors(TOTAL / SECTOR);
        let source_at = (source_lba * SECTOR) as usize;
        let source_len = (sectors * SECTOR) as usize;
        let before = bytes[source_at..source_at + source_len].to_vec();

        // 顺序由核心布局按位移符号给出：正位移尾块在前，负位移头块在前。
        let spans = layout(sectors, SECTOR, shift, chunk_lba * SECTOR)
            .expect("布局")
            .spans(source_lba);
        if shift > 0 {
            assert_eq!(spans[0].first_lba, source_lba + sectors - chunk_lba);
            assert_eq!(spans.last().expect("有块").first_lba, source_lba);
        } else {
            assert_eq!(spans[0].first_lba, source_lba);
            assert_eq!(
                spans.last().expect("有块").first_lba,
                source_lba + sectors - chunk_lba
            );
        }

        let stamp = stamp_of(&bytes);
        let memory = Memory::new(bytes);
        let plan = move_plan(stamp, source_lba, sectors, shift, false);
        let outcome = relocate::run(&memory, Path::new("memory"), &plan);
        assert!(
            outcome.succeeded(),
            "位移 {shift} 的搬移应完成：{:?}",
            outcome.reason()
        );
        let disk = memory.bytes();
        let dest_at = (dest_lba * SECTOR) as usize;
        assert_eq!(
            &disk[dest_at..dest_at + source_len],
            before.as_slice(),
            "位移 {shift} 的自重叠搬移必须保持内容"
        );
    }
}

#[test]
fn an_ntfs_move_without_ntfs_boot_sectors_keeps_the_intent_record_and_reports_partial() {
    let source_lba = 8;
    let sectors = 16;
    let bytes = filled_sectors(TOTAL / SECTOR);
    let before = bytes.clone();
    let stamp = stamp_of(&bytes);
    let memory = Memory::new(bytes);
    let plan = move_plan(stamp, source_lba, sectors, -(source_lba as i64), true);
    let outcome = relocate::run(&memory, Path::new("memory"), &plan);
    assert_eq!(outcome.state(), ExecutionState::NeedsRecovery);
    assert_eq!(outcome.failure(), Some(FailureKind::NeedsRecovery));
    assert_eq!(memory.bytes(), before, "签名不符时目标字节不得改变");
    assert!(
        !memory.record_writes().is_empty(),
        "意图帧已落盘，失败结果必须与记录状态一致"
    );
}

/// 走一次完成的自重叠搬移，返回这次运行写下的第一份记录字节。
fn first_written_record() -> Vec<u8> {
    let source_lba = 8;
    let sectors = 16;
    let bytes = filled_sectors(TOTAL / SECTOR);
    let stamp = stamp_of(&bytes);
    let memory = Memory::new(bytes);
    let plan = move_plan(stamp, source_lba, sectors, -(source_lba as i64), false);
    let outcome = relocate::run(&memory, Path::new("memory"), &plan);
    assert!(outcome.succeeded(), "搬移应完成：{:?}", outcome.reason());
    memory
        .record_writes()
        .into_iter()
        .next()
        .expect("搬移开始前必须先落一条记录")
}

#[test]
fn relocation_progress_writes_complete_decodable_records() {
    let source_lba = 8;
    let sectors = 16;
    let bytes = filled_sectors(TOTAL / SECTOR);
    let stamp = stamp_of(&bytes);
    let memory = Memory::new(bytes);
    let plan = move_plan(stamp, source_lba, sectors, -(source_lba as i64), false);
    let outcome = relocate::run(&memory, Path::new("memory"), &plan);
    assert!(outcome.succeeded(), "搬移应完成：{:?}", outcome.reason());
    let writes = memory.record_writes();
    assert!(writes.len() > 1, "意图、进度、原像与提交都应产生记录写入");
    for bytes in writes {
        let decoded = decode(&bytes).expect("每次写入都必须是完整可解码记录");
        let header = diskedit_core::record::RecordHeader::parse(&bytes).expect("记录头应可解析");
        assert_eq!(
            header.payload_len as usize,
            bytes.len() - diskedit_core::record::HEADER_LEN
        );
        assert!(!decoded.frames.is_empty());
    }
}

#[test]
fn a_written_record_carries_the_length_generation_of_the_target() {
    let record = first_written_record();
    let decoded = decode(&record).expect("记录应可解码");
    assert_ne!(decoded.body.length_generation, 0, "写入端不得留下零代次");
    assert_eq!(
        decoded.body.length_generation,
        length_generation(TOTAL),
        "记录里的长度代次必须等于按目标总字节数算出的值"
    );
}

#[test]
fn a_record_whose_target_length_changed_is_refused() {
    let record = first_written_record();
    assert!(
        !matches!(
            recover(&record, RecoveryExpectation::new(IDENTITY, TOTAL)),
            Disposition::Manual { .. }
        ),
        "长度未变时记录应按帧前缀给出结论"
    );
    let plan = recover(&record, RecoveryExpectation::new(IDENTITY, TOTAL + SECTOR));
    let Disposition::Manual { why } = plan else {
        panic!("长度改动后必须拒绝，实际：{plan:?}");
    };
    assert_eq!(why, ManualReason::GenerationMismatch);
}

#[test]
fn a_record_for_another_target_with_the_same_geometry_is_refused_by_identity() {
    let record = first_written_record();
    let other = Fingerprint::strong([0x99; 32]);
    let plan = recover(&record, RecoveryExpectation::new(other, TOTAL));
    let Disposition::Manual { why } = plan else {
        panic!("别的载体即使几何相同也必须拒绝，实际：{plan:?}");
    };
    assert_eq!(why, ManualReason::DifferentTarget);
}

#[test]
fn a_record_without_a_length_generation_is_not_replayed() {
    let body = RecordBody {
        target: IDENTITY,
        length_generation: 0,
        plan_digest: [0x11; 32],
    };
    let frames = [Frame {
        seq: 0,
        kind: FrameKind::Progress,
        completed: true,
        irreversible: false,
        intent: Vec::new(),
        regions: Vec::new(),
    }];
    let record = encode(&body, &frames).expect("记录应可编码");
    let plan = recover(&record, RecoveryExpectation::new(IDENTITY, TOTAL));
    assert!(
        !matches!(plan, Disposition::Resume { .. }),
        "代次为零的记录不得回放"
    );
    let Disposition::Manual { why } = plan else {
        panic!("代次为零的记录必须拒绝，实际：{plan:?}");
    };
    assert_eq!(why, ManualReason::GenerationMismatch);
}
