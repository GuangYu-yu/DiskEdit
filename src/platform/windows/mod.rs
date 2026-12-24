//! Windows 后端子树：镜像文件的句柄、身份、占用与记录目录。
//!
//! 本宿主没有可写的块设备视图，也不提供本项目依赖的外部文件系统工具，因此
//! 端口只回答镜像事实；写命令由分派层的平台能力门按 [`crate::platform::WRITING_HOSTS`]
//! 拒绝，不会走到这里。系统调用与 Win32 结构体只出现在本子树内，上层看到的是
//! 中立的端口形状。

use std::fs::{File, OpenOptions};
use std::io;
use std::os::windows::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

use diskedit_core::fingerprint::Fingerprint;
use diskedit_core::fs::Program;
use sha2::{Digest, Sha256};

use crate::platform::{
    DeviceMatch, Launched, LoopBinding, Occupancy, Platform, PlatformError, PlatformResult,
    PlatformRole, RecordEntry, StateLock, TargetHandle, TargetKind, ToolRun, ToolRunner,
};

mod identity;
mod random;
mod record;

/// Windows 宿主端口。
#[derive(Debug, Default)]
pub struct WindowsPlatform;

impl crate::platform::RecordStore for WindowsPlatform {
    fn state_root(&self) -> Option<PathBuf> {
        let xdg = std::env::var_os("XDG_STATE_HOME");
        let local = std::env::var_os("LOCALAPPDATA");
        crate::platform::state_root::resolve_state_root(
            xdg.as_deref(),
            local.as_deref(),
            Path::new("diskedit"),
        )
    }

    fn is_directory(&self, path: &Path) -> bool {
        path.is_dir()
    }

    fn list_record_entries(
        &self,
        root: &Path,
        name: &str,
    ) -> PlatformResult<crate::platform::RecordListing> {
        record::list(root, name)
    }

    fn read_record(&self, path: &Path) -> PlatformResult<RecordEntry> {
        record::read(path)
    }

    fn write_record(&self, path: &Path, bytes: &[u8]) -> PlatformResult<()> {
        record::write(path, bytes)
    }

    fn create_record(&self, path: &Path, bytes: &[u8]) -> PlatformResult<()> {
        record::create(path, bytes)
    }

    fn remove_record(&self, path: &Path) -> PlatformResult<()> {
        record::remove(path)
    }

    fn rename_record(&self, from: &Path, to: &Path) -> PlatformResult<()> {
        record::rename(from, to)
    }

    fn lock_state(&self, path: &Path) -> PlatformResult<Box<dyn StateLock>> {
        let file = record::lock(path)?;
        file.try_lock().map_err(|error| {
            let kind = match error {
                std::fs::TryLockError::WouldBlock => io::ErrorKind::WouldBlock,
                std::fs::TryLockError::Error(_) => io::ErrorKind::Other,
            };
            PlatformError::io(
                path,
                io::Error::new(kind, format!("another run holds the lock: {error}")),
            )
        })?;
        Ok(Box::new(ExclusiveLock { _file: file }))
    }
}

impl crate::platform::ToolRunner for WindowsPlatform {
    fn run(
        &self,
        _program: Program,
        _args: &[String],
        _deadline: std::time::Duration,
    ) -> Launched<ToolRun> {
        Launched::Unstarted(PlatformError::not_supported(
            "this host does not run external filesystem tools",
        ))
    }

    fn check_arguments(&self, _program: diskedit_core::fs::Program) -> &'static [&'static str] {
        &[]
    }

    fn tool_available(&self, _program: Program) -> bool {
        false
    }

    fn tool_name(&self, _program: Program) -> &'static str {
        "unavailable"
    }

    fn entropy(&self, len: usize) -> PlatformResult<Vec<u8>> {
        random::bytes(len)
    }
}

impl crate::platform::TargetIo for WindowsPlatform {
    fn open_target(&self, path: &Path) -> PlatformResult<Box<dyn TargetHandle>> {
        let file = open_target_file(path, true)?;
        WindowsHandle::open(path.to_path_buf(), file)
    }

    fn open_target_read_only(&self, path: &Path) -> PlatformResult<Box<dyn TargetHandle>> {
        let file = open_target_file(path, false)?;
        WindowsHandle::open(path.to_path_buf(), file)
    }

    fn open_target_direct(
        &self,
        _path: &std::path::Path,
    ) -> crate::platform::PlatformResult<Box<dyn crate::platform::TargetHandle>> {
        Err(crate::platform::PlatformError::not_supported(
            "this platform has no direct-I/O target backend",
        ))
    }

    fn path_kind(&self, path: &Path) -> TargetKind {
        match std::fs::metadata(path) {
            Ok(metadata) if metadata.is_file() => TargetKind::File,
            _ => TargetKind::Other,
        }
    }

    fn partition_node_probe(&self, _path: &Path) -> PlatformResult<bool> {
        // Windows 后端目前只接受普通文件；不存在按 `/dev/sda1` 路径打开的分区视图。
        Ok(false)
    }

    fn identity(&self, path: &Path) -> PlatformResult<Fingerprint> {
        let metadata = std::fs::metadata(path).map_err(|error| PlatformError::io(path, error))?;
        if !metadata.is_file() {
            // 不是普通文件：目录、设备与管道都不该有记录身份。这里返回"不可比较"，
            // 由上层按形态拒绝；不退回按路径派生身份，那会把不同的对象认成同一个。
            return Ok(Fingerprint::unusable([0u8; 32]));
        }
        let file = File::open(path).map_err(|error| PlatformError::io(path, error))?;
        let (volume_serial, file_index) =
            identity::file_id(&file).map_err(|error| PlatformError::io(path, error))?;
        Ok(file_fingerprint(
            u64::from(volume_serial),
            file_index,
            metadata.len(),
        ))
    }

    fn compare_devices(&self, _target: &Path, _reported: &Path) -> DeviceMatch {
        DeviceMatch::Unknown("this host cannot compare device identities".to_owned())
    }
}

/// 打开目标文件；末段是符号链接、目录联接或其他重解析点时拒绝，不跟随链接。
fn open_target_file(path: &Path, writable: bool) -> PlatformResult<File> {
    record::reject_reparse_point(path, "target operations do not follow it")?;
    let file = OpenOptions::new()
        .read(true)
        .write(writable)
        .custom_flags(record::OPEN_REPARSE_POINT_ITSELF)
        .open(path)
        .map_err(|error| PlatformError::io(path, error))?;
    let metadata = file
        .metadata()
        .map_err(|error| PlatformError::io(path, error))?;
    if record::is_reparse_point(&metadata) {
        return Err(record::reparse_point_error(
            path,
            "target operations do not follow it",
        ));
    }
    Ok(file)
}

impl crate::platform::OccupancyProbe for WindowsPlatform {
    fn occupancy(&self, _path: &Path) -> PlatformResult<Occupancy> {
        // 本宿主没有 loop 设备，也没有可枚举的持有者视图：镜像被别的进程打开时
        // 无从判定。返回未知而不是空闲，写路径据此拒绝而不是当作可以写。
        Ok(Occupancy::Unknown {
            why: "this host cannot enumerate the holders of an image file".to_owned(),
        })
    }

    fn occupancy_attached_to(
        &self,
        _path: &Path,
        _handle: &dyn crate::platform::TargetHandle,
        _request: crate::platform::OccupancyRequest,
    ) -> PlatformResult<Occupancy> {
        Ok(Occupancy::Unknown {
            why: "this host cannot enumerate the holders of an image file".to_owned(),
        })
    }

    fn minimum_content_bytes(
        &self,
        _path: &std::path::Path,
    ) -> crate::platform::PlatformResult<Option<u64>> {
        Err(PlatformError::not_supported(
            "this host cannot probe image content metadata",
        ))
    }

    fn content_occupancy_at(&self, _path: &Path, _offset: u64) -> PlatformResult<Occupancy> {
        Err(PlatformError::not_supported(
            "this host cannot inspect content metadata inside an image",
        ))
    }

    fn partition_occupancy(&self, _disk: &Path, _number: u32) -> PlatformResult<Occupancy> {
        Err(PlatformError::not_supported(
            "this host cannot enumerate partition holders",
        ))
    }
}

impl crate::platform::MountControl for WindowsPlatform {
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

    fn device_mount_point(
        &self,
        _device: &std::path::Path,
    ) -> crate::platform::PlatformResult<Option<std::path::PathBuf>> {
        Err(crate::platform::PlatformError::not_supported(
            "this host does not resolve a device's mount point",
        ))
    }

    fn verify_online_mount_device(
        &self,
        _facts: &crate::platform::MountedFacts,
        _disk_rdev: Option<u64>,
    ) -> crate::platform::PlatformResult<()> {
        Err(PlatformError::not_supported(
            "this host cannot verify an online mount device",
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

    fn kernel_partition(
        &self,
        _disk: &Path,
        _partition: u32,
    ) -> PlatformResult<Option<(u64, u64)>> {
        Err(PlatformError::not_supported(
            "Windows has no kernel partition-geometry backend in this build",
        ))
    }

    fn kernel_partitions(&self, _disk: &Path) -> PlatformResult<Vec<u32>> {
        Err(PlatformError::not_supported(
            "Windows has no kernel partition-enumeration backend in this build",
        ))
    }

    fn bind_loop(
        &self,
        _path: &Path,
        _offset: u64,
        _len: u64,
    ) -> Launched<crate::platform::LoopBindOutcome> {
        Launched::Unstarted(PlatformError::not_supported(
            "this host has no loop devices",
        ))
    }

    fn release_loop(&self, _binding: LoopBinding) -> crate::platform::PlatformResult<()> {
        Err(PlatformError::not_supported(
            "Windows has no loop devices to detach",
        ))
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
            "Windows cannot verify loop backing identity and range in this build",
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
            "Windows cannot verify a partition node's identity and geometry in this build",
        ))
    }

    fn partition_device(&self, _disk: &Path, _number: u32) -> PlatformResult<PathBuf> {
        Err(PlatformError::not_supported(
            "this host has no partition device nodes",
        ))
    }
}

impl crate::platform::HostEnvironment for WindowsPlatform {
    fn carrier(
        &self,
    ) -> crate::platform::PlatformResult<Option<Box<dyn crate::platform::Carrier>>> {
        Ok(None)
    }

    fn create_directory_all(&self, path: &Path) -> PlatformResult<()> {
        std::fs::create_dir_all(path).map_err(|error| PlatformError::io(path, error))
    }

    fn remove_directory(&self, path: &Path) -> PlatformResult<()> {
        match std::fs::remove_dir(path) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(PlatformError::io(path, error)),
        }
    }

    fn remove_directory_tree(&self, path: &Path) -> PlatformResult<()> {
        remove_tree(path)
    }

    fn temporary_directory(&self, tag: &str) -> PlatformResult<PathBuf> {
        let suffix = self.entropy(8)?;
        let mut name = String::from("diskedit.");
        name.push_str(tag);
        name.push('.');
        for byte in suffix {
            name.push_str(&format!("{byte:02x}"));
        }
        let path = std::env::temp_dir().join(name);
        // 本平台没有属主/组/其他位语义，`create_dir_all` 给出的默认 ACL 即终态。
        std::fs::create_dir_all(&path).map_err(|error| PlatformError::io(&path, error))?;
        Ok(path)
    }
}

impl PlatformRole for WindowsPlatform {}

impl Platform for WindowsPlatform {
    // accepted-residual: D-4 — 显式保持“不支持”，不继承 Idle 默认体。
}

/// 句柄关闭即释放整文件锁。
struct ExclusiveLock {
    _file: File,
}

impl StateLock for ExclusiveLock {}

/// 普通文件的稳定身份：卷序列号、文件索引与此刻长度。
///
/// 卷序列号参与材料，因为文件索引只在卷内唯一；跨卷的两个同名文件不能算同一目标。
fn file_fingerprint(volume_serial: u64, file_index: u64, len: u64) -> Fingerprint {
    let mut hasher = Sha256::new();
    hasher.update(b"file\0");
    hasher.update(volume_serial.to_le_bytes());
    hasher.update(file_index.to_le_bytes());
    hasher.update(len.to_le_bytes());
    Fingerprint::strong(hasher.finalize().into())
}

/// 递归删除目录树：只删除普通文件与真实目录，遇到符号链接、目录联接或其他
/// 重解析点即返回错误，不进入链接目标；根不存在视为成功。
fn remove_tree(path: &Path) -> PlatformResult<()> {
    let metadata = match std::fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(PlatformError::io(path, error)),
    };
    if record::is_reparse_point(&metadata) {
        return Err(record::reparse_point_error(
            path,
            "directory-tree removal does not follow it",
        ));
    }
    if !metadata.is_dir() {
        return Err(PlatformError::io(
            path,
            io::Error::new(io::ErrorKind::NotADirectory, "not a directory"),
        ));
    }
    let entries = std::fs::read_dir(path).map_err(|error| PlatformError::io(path, error))?;
    for entry in entries {
        let entry = entry.map_err(|error| PlatformError::io(path, error))?;
        let child = entry.path();
        let metadata = match std::fs::symlink_metadata(&child) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(PlatformError::io(&child, error)),
        };
        if record::is_reparse_point(&metadata) {
            return Err(record::reparse_point_error(
                &child,
                "directory-tree removal does not follow it",
            ));
        }
        if metadata.is_dir() {
            remove_tree(&child)?;
        } else {
            match std::fs::remove_file(&child) {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(PlatformError::io(&child, error)),
            }
        }
    }
    match std::fs::remove_dir(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(PlatformError::io(path, error)),
    }
}

/// 已打开的 Windows 目标：一个按偏移读写的普通文件。
struct WindowsHandle {
    path: PathBuf,
    file: File,
    len: u64,
    kind: TargetKind,
}

impl WindowsHandle {
    fn open(path: PathBuf, file: File) -> PlatformResult<Box<dyn TargetHandle>> {
        let metadata = file
            .metadata()
            .map_err(|error| PlatformError::io(&path, error))?;
        let kind = if metadata.is_file() {
            TargetKind::File
        } else {
            TargetKind::Other
        };
        let len = metadata.len();
        Ok(Box::new(Self {
            path,
            file,
            len,
            kind,
        }))
    }
}

impl TargetHandle for WindowsHandle {
    fn path(&self) -> &Path {
        &self.path
    }

    fn len(&self) -> u64 {
        // 返回"此刻长度"而不是打开时的缓存：镜像可能被外部截断或增长。
        self.file.metadata().map_or(self.len, |meta| meta.len())
    }

    fn kind(&self) -> TargetKind {
        self.kind
    }

    fn identity(&self) -> PlatformResult<Fingerprint> {
        // 文件标识取自已打开的句柄，不按路径重新打开。
        let metadata = self
            .file
            .metadata()
            .map_err(|error| PlatformError::io(&self.path, error))?;
        if !metadata.is_file() {
            return Ok(Fingerprint::unusable([0u8; 32]));
        }
        let (volume_serial, file_index) =
            identity::file_id(&self.file).map_err(|error| PlatformError::io(&self.path, error))?;
        Ok(file_fingerprint(
            u64::from(volume_serial),
            file_index,
            metadata.len(),
        ))
    }

    fn sector_size(&self) -> Option<u64> {
        // 该镜像后端没有内核扇区事实；固定块大小由观察层几何上下文决定。
        None
    }

    fn raw_fd(&self) -> Option<i32> {
        // Windows 句柄不向载体暴露 POSIX 描述符，不能按继承方式转交；本宿主也没有
        // 载体后端，调用方取不到描述符时按不支持拒绝。
        None
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> PlatformResult<usize> {
        use std::os::windows::fs::FileExt;
        FileExt::seek_read(&self.file, buf, offset)
            .map_err(|error| PlatformError::io(&self.path, error))
    }

    fn write_at(&mut self, offset: u64, buf: &[u8]) -> PlatformResult<usize> {
        use std::os::windows::fs::FileExt;
        // 与 Unix 侧同一条上界：写入前取此刻长度，越界写拒绝，而不是让文件静默变长。
        let current = self
            .file
            .metadata()
            .map_err(|error| PlatformError::io(&self.path, error))?
            .len();
        let end = offset.checked_add(buf.len() as u64).ok_or_else(|| {
            PlatformError::io(
                &self.path,
                io::Error::new(io::ErrorKind::InvalidInput, "write range overflows u64"),
            )
        })?;
        if end > current {
            return Err(PlatformError::io(
                &self.path,
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("write [{offset}, {end}) extends past the target length {current}"),
                ),
            ));
        }
        FileExt::seek_write(&self.file, buf, offset)
            .map_err(|error| PlatformError::io(&self.path, error))
    }

    fn barrier(&mut self) -> PlatformResult<()> {
        self.file
            .sync_all()
            .map_err(|error| PlatformError::io(&self.path, error))
    }

    fn refresh_partitions(&mut self) -> PlatformResult<()> {
        // 普通文件没有内核分区视图。
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use crate::platform::{HostEnvironment, RecordStore, TargetIo};

    use super::*;
    use crate::platform::RecordEntry;

    /// 临时目录里的一个同名文件；用进程号与序号避开并发。
    fn temporary_file(tag: &str) -> PathBuf {
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let serial = NEXT.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "diskedit-windows-{tag}-{}-{serial}.img",
            std::process::id()
        ));
        drop(std::fs::remove_file(&path));
        std::fs::write(&path, vec![0u8; 4096]).expect("临时镜像可写");
        path
    }

    #[test]
    fn an_image_identity_is_stable_and_distinct_per_file() {
        let first = temporary_file("identity");
        let second = temporary_file("identity");
        let left = WindowsPlatform.identity(&first).expect("身份可读");
        let right = WindowsPlatform.identity(&second).expect("身份可读");
        assert!(
            left.matches(WindowsPlatform.identity(&first).expect("身份可读")),
            "同一文件两次取身份必须一致"
        );
        assert!(!left.matches(right), "两个文件不得共用身份");

        // 长度参与身份：同一路径重建为不同长度即另一个目标。
        std::fs::write(&first, vec![0u8; 8192]).expect("重建临时镜像");
        assert!(
            !left.matches(WindowsPlatform.identity(&first).expect("身份可读")),
            "长度变化必须改变身份"
        );
        drop(std::fs::remove_file(&first));
        drop(std::fs::remove_file(&second));
    }

    #[test]
    fn a_directory_has_no_file_identity() {
        let directory = std::env::temp_dir();
        let identity = WindowsPlatform
            .identity(&directory)
            .expect("目录元数据可读");
        assert_eq!(
            identity.strength(),
            diskedit_core::fingerprint::Strength::Unusable,
            "目录不该有文件身份"
        );
    }

    #[test]
    fn a_write_past_the_target_length_is_refused() {
        let path = temporary_file("bounded");
        let mut handle = WindowsPlatform.open_target(&path).expect("目标可打开");
        let error = handle
            .write_at(4090, &[0u8; 16])
            .expect_err("越界写必须被拒绝");
        assert!(error.to_string().contains("extends past"), "{error}");
        // 区间内写入成立，且能被读回。
        handle.write_at(0, b"hello").expect("区间内写入成立");
        let mut buffer = [0u8; 5];
        assert_eq!(handle.read_at(0, &mut buffer).expect("可读回"), 5);
        assert_eq!(&buffer, b"hello");
        drop(std::fs::remove_file(&path));
    }

    #[test]
    fn a_record_round_trips_and_a_directory_is_not_a_record() {
        let path = temporary_file("record");
        WindowsPlatform
            .write_record(&path, b"payload")
            .expect("记录可写");
        assert_eq!(
            WindowsPlatform.read_record(&path).expect("记录可读"),
            RecordEntry::Contents(b"payload".to_vec())
        );

        let renamed = path.with_extension("renamed");
        WindowsPlatform
            .rename_record(&path, &renamed)
            .expect("记录可改名");
        assert_eq!(
            WindowsPlatform.read_record(&path).expect("原位置可读"),
            RecordEntry::Absent,
            "改名后原位置应为空"
        );
        WindowsPlatform.remove_record(&renamed).expect("记录可删除");
        assert_eq!(
            WindowsPlatform.read_record(&renamed).expect("删除后可读"),
            RecordEntry::Absent
        );

        // 目录不是记录：给出明确结论，而不是"读不到"。
        let directory = std::env::temp_dir();
        assert_eq!(
            WindowsPlatform.read_record(&directory).expect("目录可探测"),
            RecordEntry::NotARecoveryFile
        );
    }

    #[test]
    fn an_oversized_record_file_is_refused() {
        let path = temporary_file("oversized");
        let limit = u64::from(diskedit_core::record::MAX_PAYLOAD_BYTES)
            + diskedit_core::record::HEADER_LEN as u64;
        let file = OpenOptions::new()
            .write(true)
            .open(&path)
            .expect("记录可打开");
        file.set_len(limit + 1).expect("记录可扩展到超限长度");
        drop(file);
        let error = match WindowsPlatform.read_record(&path) {
            Ok(_) => panic!("超限记录必须拒绝"),
            Err(error) => error,
        };
        assert_eq!(
            error.kind(),
            Some(std::io::ErrorKind::InvalidData),
            "{error}"
        );
        assert!(error.to_string().contains("limit"), "{error}");
        drop(std::fs::remove_file(&path));
    }

    #[test]
    fn a_directory_tree_is_removed_and_a_regular_file_is_refused() {
        let root = WindowsPlatform
            .temporary_directory("tree")
            .expect("临时目录可建立");
        let nested = root.join("nested");
        std::fs::create_dir_all(&nested).expect("子目录可建立");
        std::fs::write(nested.join("payload.bin"), b"payload").expect("子文件可写");
        std::fs::write(root.join("top.bin"), b"top").expect("根文件可写");
        WindowsPlatform
            .remove_directory_tree(&root)
            .expect("目录树可删除");
        assert!(!root.exists(), "删除后根不应存在");
        WindowsPlatform
            .remove_directory_tree(&root)
            .expect("不存在的目录树视为成功");

        let file = temporary_file("tree-file");
        let error = WindowsPlatform
            .remove_directory_tree(&file)
            .expect_err("普通文件不是目录树");
        assert!(error.to_string().contains("not a directory"), "{error}");
        assert!(file.is_file(), "拒绝时不得删除文件");
        drop(std::fs::remove_file(&file));
    }

    #[test]
    fn entropy_is_not_a_constant() {
        let first = WindowsPlatform.entropy(16).expect("随机源可用");
        let second = WindowsPlatform.entropy(16).expect("随机源可用");
        assert_eq!(first.len(), 16);
        assert_ne!(first, second, "两次取随机字节不应相同");
    }
}
