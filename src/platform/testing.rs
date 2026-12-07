//! 单元测试共用的六角色宿主替身。
//!
//! 记录、目标、外部工具与占用都由同一组字段回答；各测试模块只按需配置或读取
//! 这些字段，不再各自实现一遍端口。替身不触碰真实文件系统与内核，只模拟宿主
//! 事实，未配置的能力显式失败，不假装成功。

use std::collections::{BTreeMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use diskedit_core::fingerprint::Fingerprint;
use diskedit_core::fs::Program;

use crate::platform::{
    DeviceMatch, LoopBinding, Occupancy, Platform, PlatformError, PlatformResult, RecordEntry,
    StateLock, TargetHandle, TargetIo, TargetKind, ToolRun,
};

/// 测试目标默认身份；各模块用同一常量比较计划绑定。
pub(crate) const IDENTITY: Fingerprint = Fingerprint::strong([0x42; 32]);
/// 内存目标的扇区大小。
pub(crate) const SECTOR: usize = 512;

/// 六角色宿主替身。
pub(crate) struct FakePlatform {
    /// 记录根；`Some("/state")` 是记录相关测试的默认值。
    pub state_root: Option<PathBuf>,
    /// 记录位置到字节的映射。
    pub files: Mutex<BTreeMap<PathBuf, Vec<u8>>>,
    /// 置位后下一次记录追加失败，随后自动复位。
    pub fail_next_append: AtomicBool,
    /// 置位后下一次记录删除失败，随后自动复位。
    pub fail_next_remove: AtomicBool,
    /// 记录位置累计写入的字节数（覆盖写与追加都计入）。
    pub state_bytes: AtomicUsize,
    /// 外部工具按顺序回答的结果。
    pub replies: Mutex<VecDeque<ToolRun>>,
    /// 外部工具调用记录。
    pub calls: Mutex<Vec<(Program, Vec<String>)>>,
    /// 外部工具是否可用。
    pub tools_available: bool,
    /// 占用结论；`None` 表示空闲。
    pub occupancy: Mutex<Option<Occupancy>>,
    /// 目标当前给出的身份；`None` 表示仍是默认身份。
    pub identity: Option<Fingerprint>,
    /// 目标字节；`None` 表示本替身不提供目标。
    pub target: Option<Arc<Mutex<Vec<u8>>>>,
    /// 第 N 次目标写入失败；0 表示不注入失败。
    pub fail_write_at: Arc<AtomicUsize>,
    /// 载体临时目录。
    pub temp: Option<PathBuf>,
    /// 被清理的目录记录。
    pub removed: Mutex<Vec<PathBuf>>,
    /// 目标形态。
    pub path_kind: TargetKind,
    /// `compare_devices` 的答复；默认证明不了相同。
    pub device_match: DeviceMatch,
}

impl Default for FakePlatform {
    fn default() -> Self {
        Self {
            state_root: Some(PathBuf::from("/state")),
            files: Mutex::new(BTreeMap::new()),
            fail_next_append: AtomicBool::new(false),
            fail_next_remove: AtomicBool::new(false),
            state_bytes: AtomicUsize::new(0),
            replies: Mutex::new(VecDeque::new()),
            calls: Mutex::new(Vec::new()),
            tools_available: true,
            occupancy: Mutex::new(None),
            identity: None,
            target: None,
            fail_write_at: Arc::new(AtomicUsize::new(0)),
            temp: None,
            removed: Mutex::new(Vec::new()),
            path_kind: TargetKind::Other,
            device_match: DeviceMatch::Unknown(
                "this host cannot compare device identities".to_owned(),
            ),
        }
    }
}

impl FakePlatform {
    /// 带一个内存目标的替身。
    pub(crate) fn with_target(bytes: Vec<u8>) -> Self {
        Self {
            target: Some(Arc::new(Mutex::new(bytes))),
            path_kind: TargetKind::File,
            ..Self::default()
        }
    }

    /// 只回答一次工具调用的替身。
    pub(crate) fn with(stdout: &str) -> Self {
        Self::with_replies(vec![ToolRun {
            outcome: crate::platform::ToolOutcome::Succeeded,
            stdout: stdout.to_owned(),
            stderr: String::new(),
        }])
    }

    /// 按顺序回答工具调用的替身。
    pub(crate) fn with_replies(replies: Vec<ToolRun>) -> Self {
        Self {
            replies: Mutex::new(VecDeque::from(replies)),
            ..Self::default()
        }
    }

    /// 记录临时目录并配置工具回答的替身。
    pub(crate) fn with_temp_dir(temp: PathBuf, replies: Vec<ToolRun>) -> Self {
        Self {
            temp: Some(temp),
            ..Self::with_replies(replies)
        }
    }

    /// 目标当前字节。
    pub(crate) fn target_bytes(&self) -> Vec<u8> {
        self.target
            .as_ref()
            .expect("替身未配置目标")
            .lock()
            .unwrap()
            .clone()
    }

    /// 外部工具调用记录。
    pub(crate) fn calls(&self) -> Vec<(Program, Vec<String>)> {
        self.calls.lock().unwrap().clone()
    }

    /// 被清理的目录。
    pub(crate) fn removed(&self) -> Vec<PathBuf> {
        self.removed.lock().unwrap().clone()
    }
}

struct Lock;

impl StateLock for Lock {}

impl crate::platform::RecordStore for FakePlatform {
    fn state_root(&self) -> Option<PathBuf> {
        self.state_root.clone()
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
        self.state_bytes.fetch_add(bytes.len(), Ordering::SeqCst);
        Ok(())
    }

    fn append_record(&self, path: &Path, bytes: &[u8]) -> PlatformResult<()> {
        if self.fail_next_append.swap(false, Ordering::SeqCst) {
            return Err(PlatformError::parse("injected record append failure"));
        }
        self.files
            .lock()
            .unwrap()
            .entry(path.to_path_buf())
            .or_default()
            .extend_from_slice(bytes);
        self.state_bytes.fetch_add(bytes.len(), Ordering::SeqCst);
        Ok(())
    }

    fn remove_record(&self, path: &Path) -> PlatformResult<()> {
        if self.fail_next_remove.swap(false, Ordering::SeqCst) {
            return Err(PlatformError::parse("injected record removal failure"));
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

impl crate::platform::ToolRunner for FakePlatform {
    fn check_arguments(&self, _program: Program) -> &'static [&'static str] {
        &[]
    }

    fn run(
        &self,
        program: Program,
        args: &[String],
        _deadline: std::time::Duration,
    ) -> PlatformResult<ToolRun> {
        self.calls.lock().unwrap().push((program, args.to_vec()));
        self.replies
            .lock()
            .unwrap()
            .pop_front()
            .ok_or_else(|| PlatformError::parse("unexpected probe"))
    }

    fn tool_available(&self, _program: Program) -> bool {
        self.tools_available
    }

    fn tool_name(&self, _program: Program) -> &'static str {
        if self.tools_available {
            "probe"
        } else {
            "unavailable"
        }
    }

    fn entropy(&self, len: usize) -> PlatformResult<Vec<u8>> {
        Ok(vec![0u8; len])
    }
}

impl TargetIo for FakePlatform {
    fn open_target(&self, _path: &Path) -> PlatformResult<Box<dyn TargetHandle>> {
        let Some(bytes) = &self.target else {
            return Err(PlatformError::not_supported("no target in this test"));
        };
        Ok(Box::new(FakeTarget {
            bytes: Arc::clone(bytes),
            fail_write_at: Arc::clone(&self.fail_write_at),
            writes: Arc::new(AtomicUsize::new(0)),
        }))
    }

    fn open_target_read_only(&self, path: &Path) -> PlatformResult<Box<dyn TargetHandle>> {
        self.open_target(path)
    }

    fn open_target_direct(&self, path: &Path) -> PlatformResult<Box<dyn TargetHandle>> {
        self.open_target(path)
    }

    fn path_kind(&self, _path: &Path) -> TargetKind {
        self.path_kind
    }

    fn is_partition_node(&self, _path: &Path) -> bool {
        false
    }

    fn identity(&self, _path: &Path) -> PlatformResult<Fingerprint> {
        Ok(self.identity.unwrap_or(IDENTITY))
    }

    fn compare_devices(&self, _target: &Path, _reported: &Path) -> DeviceMatch {
        self.device_match.clone()
    }
}

impl crate::platform::OccupancyProbe for FakePlatform {
    fn occupancy(&self, _path: &Path) -> PlatformResult<Occupancy> {
        Ok(self
            .occupancy
            .lock()
            .unwrap()
            .clone()
            .unwrap_or(Occupancy::Idle))
    }

    fn occupancy_for_lvm(&self, path: &Path) -> PlatformResult<Occupancy> {
        self.occupancy(path)
    }

    fn minimum_content_bytes(&self, _path: &Path) -> PlatformResult<Option<u64>> {
        Ok(None)
    }

    fn content_occupancy_at(&self, _path: &Path, _offset: u64) -> PlatformResult<Occupancy> {
        Ok(Occupancy::Idle)
    }
}

impl crate::platform::MountControl for FakePlatform {
    fn filesystem_ready(&self, _path: &Path) -> bool {
        false
    }

    fn mount_facts(&self, _path: &Path) -> PlatformResult<crate::platform::MountFacts> {
        Err(PlatformError::not_supported(
            "this host does not resolve mount points",
        ))
    }

    fn partition_mount(
        &self,
        _disk: &Path,
        _partition: u32,
    ) -> PlatformResult<crate::platform::PartitionMount> {
        Err(PlatformError::not_supported(
            "this host does not resolve partition mounts",
        ))
    }

    fn swap_active(&self, _disk: &Path, _partition: u32) -> PlatformResult<bool> {
        Err(PlatformError::not_supported(
            "this host does not report active swap",
        ))
    }

    fn resize_partition_live(
        &self,
        _disk: &Path,
        _partition: u32,
        _start_bytes: u64,
        _len_bytes: u64,
        _expected: Fingerprint,
    ) -> PlatformResult<()> {
        Err(PlatformError::not_supported(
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

impl crate::platform::CarrierHost for FakePlatform {
    fn carrier(&self) -> PlatformResult<Option<Box<dyn crate::platform::Carrier>>> {
        Ok(None)
    }

    fn create_directory_all(&self, _path: &Path) -> PlatformResult<()> {
        Ok(())
    }

    fn remove_directory(&self, path: &Path) -> PlatformResult<()> {
        self.removed.lock().unwrap().push(path.to_owned());
        Ok(())
    }

    fn remove_directory_tree(&self, path: &Path) -> PlatformResult<()> {
        self.removed.lock().unwrap().push(path.to_owned());
        Ok(())
    }

    fn temporary_directory(&self, _tag: &str) -> PlatformResult<PathBuf> {
        self.temp
            .clone()
            .ok_or_else(|| PlatformError::not_supported("no temp"))
    }

    fn restrict_directory(&self, _path: &Path) -> PlatformResult<()> {
        // 内存替身不落盘，没有目录位可收敛。
        Ok(())
    }
}

impl crate::platform::PlatformRole for FakePlatform {}

impl Platform for FakePlatform {}

/// 内存目标句柄：读写直接落在共享字节上。
struct FakeTarget {
    bytes: Arc<Mutex<Vec<u8>>>,
    fail_write_at: Arc<AtomicUsize>,
    writes: Arc<AtomicUsize>,
}

impl TargetHandle for FakeTarget {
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
        let call = self.writes.fetch_add(1, Ordering::SeqCst) + 1;
        if self.fail_write_at.load(Ordering::SeqCst) == call {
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
