//! target 角色：打开目标、报告形态与身份、比较设备。
//!
//! 句柄的读写细节留在本模块；块设备的身份与扇区事实来自 [`super::blkdev`]，
//! 本模块不解析 sysfs。

use std::fs::{File, OpenOptions};
use std::io;
use std::os::unix::fs::{FileExt, FileTypeExt, MetadataExt, OpenOptionsExt};
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};

use diskedit_core::fingerprint::Fingerprint;
use sha2::{Digest, Sha256};

use super::LinuxPlatform;
use super::blkdev::{block_identity, block_sector_size, kernel_partition_number, rdev_sysfs_node};
use crate::platform::{
    DeviceMatch, PlatformError, PlatformResult, TargetHandle, TargetIo, TargetKind, execution, unix,
};

impl TargetIo for LinuxPlatform {
    fn open_target(&self, path: &Path) -> PlatformResult<Box<dyn TargetHandle>> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            // O_NOFOLLOW 只阻止末段链接替换；占用结论由写前闸与锁内复核重探，
            // 打开后的句柄身份由 TargetHandle::identity（fstat）与计划身份比对。
            // 不使用 O_EXCL：已存在的块设备与镜像正是合法目标，它也不是占用锁；
            // 不对块设备额外 flock，以免与合法挂载及其他持有者冲突。
            .custom_flags(libc::O_NOFOLLOW)
            .open(path)
            .map_err(|error| PlatformError::io(path, error))?;
        LinuxHandle::open(path.to_path_buf(), file)
    }

    fn open_target_read_only(&self, path: &Path) -> PlatformResult<Box<dyn TargetHandle>> {
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW)
            .open(path)
            .map_err(|error| PlatformError::io(path, error))?;
        LinuxHandle::open(path.to_path_buf(), file)
    }

    fn open_target_direct(&self, path: &Path) -> PlatformResult<Box<dyn TargetHandle>> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_DIRECT)
            .open(path)
            .map_err(|error| PlatformError::direct_io(path, error))?;
        LinuxHandle::open(path.to_path_buf(), file)
    }

    fn path_kind(&self, path: &Path) -> TargetKind {
        match std::fs::metadata(path) {
            Ok(metadata) if metadata.file_type().is_block_device() => TargetKind::BlockDevice,
            Ok(metadata) if metadata.is_file() => TargetKind::File,
            _ => TargetKind::Other,
        }
    }

    fn partition_node_probe(&self, path: &Path) -> PlatformResult<bool> {
        partition_node_at(Path::new(super::blkdev::SYSFS), path)
    }

    fn partition_node_probe_handle(&self, handle: &dyn TargetHandle) -> PlatformResult<bool> {
        let Some(fd) = handle.raw_fd() else {
            return Err(PlatformError::not_supported(
                "the opened target has no descriptor for partition topology probing",
            ));
        };
        // SAFETY: fd 由打开的句柄持有，fstat 只在本次调用期间借用它，不关闭。
        let mut metadata: libc::stat = unsafe { std::mem::zeroed() };
        if unsafe { libc::fstat(fd, &mut metadata) } != 0 {
            return Err(PlatformError::io(handle.path(), io::Error::last_os_error()));
        }
        if metadata.st_mode & libc::S_IFMT != libc::S_IFBLK {
            return Ok(false);
        }
        partition_node_rdev_at(Path::new(super::blkdev::SYSFS), metadata.st_rdev)
    }

    fn identity(&self, path: &Path) -> PlatformResult<Fingerprint> {
        let metadata = std::fs::metadata(path).map_err(|error| PlatformError::io(path, error))?;
        if !metadata.file_type().is_block_device() {
            return Ok(file_fingerprint(&metadata));
        }
        // 只有块设备需要打开句柄查询内核 loop 状态；O_NONBLOCK 防止路径在
        // metadata 与 open 之间被替换成 FIFO 时阻塞，形态校验仍由调用方给出。
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC)
            .open(path)
            .map_err(|error| PlatformError::io(path, error))?;
        let opened = file
            .metadata()
            .map_err(|error| PlatformError::io(path, error))?;
        if !opened.file_type().is_block_device() {
            return Ok(file_fingerprint(&opened));
        }
        Ok(block_identity(&file, &opened))
    }

    fn compare_devices(&self, target: &Path, reported: &Path) -> DeviceMatch {
        let left = match std::fs::metadata(target) {
            Ok(metadata) => metadata,
            Err(error) => {
                return DeviceMatch::Unknown(format!("cannot stat {}: {error}", target.display()));
            }
        };
        let right = match std::fs::metadata(reported) {
            Ok(metadata) => metadata,
            Err(error) => {
                return DeviceMatch::Unknown(format!(
                    "cannot stat {}: {error}",
                    reported.display()
                ));
            }
        };
        let same = if left.file_type().is_block_device() && right.file_type().is_block_device() {
            left.rdev() == right.rdev()
        } else {
            left.dev() == right.dev() && left.ino() == right.ino()
        };
        if same {
            DeviceMatch::Same
        } else {
            DeviceMatch::Different
        }
    }
}

/// 按路径 `stat` 得到的 rdev 判定分区节点，不依赖 `/dev` 文件名或 canonicalize。
fn partition_node_at(sysfs: &Path, path: &Path) -> PlatformResult<bool> {
    let metadata = std::fs::metadata(path).map_err(|error| PlatformError::io(path, error))?;
    partition_node_metadata_at(sysfs, &metadata)
}

/// 用已取得的元数据判定；非块设备是明确的 `false`，块设备拓扑无法确认则为 `Err`。
fn partition_node_metadata_at(sysfs: &Path, metadata: &std::fs::Metadata) -> PlatformResult<bool> {
    if !metadata.file_type().is_block_device() {
        return Ok(false);
    }
    partition_node_rdev_at(sysfs, metadata.rdev())
}

/// 块设备 rdev 已确定后的 sysfs 判定；测试直接注入设备号。
fn partition_node_rdev_at(sysfs: &Path, rdev: u64) -> PlatformResult<bool> {
    let directory =
        rdev_sysfs_node(sysfs, rdev).map_err(|error| PlatformError::io(sysfs, error))?;
    kernel_partition_number(&directory)
        .map(|number| number.is_some())
        .map_err(|error| PlatformError::io(&directory, error))
}

/// 普通文件的稳定身份：设备号、inode 与此刻长度。
///
/// 只接受已取得的元数据（`fstat` 或一次性 `stat`），身份材料不依赖路径。
pub(super) fn file_fingerprint(metadata: &std::fs::Metadata) -> Fingerprint {
    let mut hasher = Sha256::new();
    hasher.update(b"file\0");
    hasher.update(metadata.dev().to_le_bytes());
    hasher.update(metadata.ino().to_le_bytes());
    hasher.update(metadata.len().to_le_bytes());
    Fingerprint::strong(hasher.finalize().into())
}

/// 已打开的 Linux 目标。
#[derive(Debug)]
struct LinuxHandle {
    path: PathBuf,
    file: File,
    len: u64,
    kind: TargetKind,
    sector_size: Option<u64>,
}

impl LinuxHandle {
    fn open(path: PathBuf, file: File) -> PlatformResult<Box<dyn TargetHandle>> {
        let metadata = file
            .metadata()
            .map_err(|error| PlatformError::io(&path, error))?;
        let kind = if metadata.file_type().is_block_device() {
            TargetKind::BlockDevice
        } else if metadata.is_file() {
            TargetKind::File
        } else {
            TargetKind::Other
        };
        let len = if kind.is_block_device() {
            let end = unsafe { libc::lseek(file.as_raw_fd(), 0, libc::SEEK_END) };
            if end < 0 {
                return Err(PlatformError::io(&path, io::Error::last_os_error()));
            }
            end as u64
        } else {
            metadata.len()
        };
        let sector_size = if kind.is_block_device() {
            block_sector_size(&file)
        } else {
            None
        };
        Ok(Box::new(Self {
            path,
            file,
            len,
            kind,
            sector_size,
        }))
    }
}

impl TargetHandle for LinuxHandle {
    fn path(&self) -> &Path {
        &self.path
    }

    fn len(&self) -> u64 {
        // 返回"此刻长度"而不是打开时的缓存：普通文件可能被外部截断或增长，
        // 块设备的分区也可能被重新划分。查询失败时才退回打开时的值。
        match self.kind {
            TargetKind::BlockDevice => {
                let end = unsafe { libc::lseek(self.file.as_raw_fd(), 0, libc::SEEK_END) };
                if end < 0 { self.len } else { end as u64 }
            }
            TargetKind::File | TargetKind::Other => {
                self.file.metadata().map_or(self.len, |meta| meta.len())
            }
        }
    }

    fn kind(&self) -> TargetKind {
        self.kind
    }

    fn identity(&self) -> PlatformResult<Fingerprint> {
        // 身份取自句柄自身的元数据（fstat），不按路径再取一次。
        let metadata = self
            .file
            .metadata()
            .map_err(|error| PlatformError::io(&self.path, error))?;
        if metadata.file_type().is_block_device() {
            Ok(block_identity(&self.file, &metadata))
        } else {
            Ok(file_fingerprint(&metadata))
        }
    }

    fn block_device_number(&self) -> Option<u64> {
        if self.kind != TargetKind::BlockDevice {
            return None;
        }
        self.file.metadata().ok().map(|metadata| metadata.rdev())
    }

    fn sector_size(&self) -> Option<u64> {
        self.sector_size
    }

    fn raw_fd(&self) -> Option<i32> {
        Some(self.file.as_raw_fd())
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> PlatformResult<usize> {
        // 块设备可能被外部进程经分区节点或 O_DIRECT 改写。整盘节点与分区节点是不同
        // 的 inode，各有页缓存，内核不保证二者一致；先丢掉这段范围的干净页，本次
        // 读取就落到设备后端。DONTNEED 不动脏页，本进程刚写的字节仍从缓存读回。
        // 内核保留范围首尾的部分页，因此必须扩到整页才会真的丢弃；空读取跳过——
        // fadvise 的 len=0 表示"到文件尾"，会丢掉整个设备的缓存。
        if self.kind.is_block_device() && !buf.is_empty() {
            let (start, end) = page_aligned_span(offset, buf.len(), unix::page_size())?;
            let length = end - start;
            let start = libc::off_t::try_from(start)
                .map_err(|_| PlatformError::parse("block device read offset exceeds off_t"))?;
            let length = libc::off_t::try_from(length)
                .map_err(|_| PlatformError::parse("block device read length exceeds off_t"))?;
            // SAFETY: fd 由打开的句柄保证有效；DONTNEED 只丢弃干净页，不写用户缓冲。
            let advised = unsafe {
                libc::posix_fadvise(
                    self.file.as_raw_fd(),
                    start,
                    length,
                    libc::POSIX_FADV_DONTNEED,
                )
            };
            if advised != 0 {
                return Err(PlatformError::io(
                    &self.path,
                    io::Error::from_raw_os_error(advised),
                ));
            }
        }
        read_at_retrying_eintr(&self.file, offset, buf)
            .map_err(|error| PlatformError::io(&self.path, error))
    }

    fn write_at(&mut self, offset: u64, buf: &[u8]) -> PlatformResult<usize> {
        // 写入前查询此刻容量：普通文件取实时元数据长度，块设备用 lseek(SEEK_END) 查询
        // 实时容量（整盘或分区容量可能已被外部调整）；查询失败立即上抛，不用打开时
        // 记下的值兜底。两个分支共用同一条区间判据，越界即拒，不静默稀疏扩展目标。
        let target_len = match self.kind {
            TargetKind::BlockDevice => {
                let end = retry_eintr(|| {
                    // SAFETY: fd 属于已打开句柄；lseek 只返回末尾偏移、不读写目标字节，
                    // 本模块读写均走 pread/pwrite，不依赖 fd 的当前偏移。
                    let end = unsafe { libc::lseek(self.file.as_raw_fd(), 0, libc::SEEK_END) };
                    if end < 0 {
                        Err(io::Error::last_os_error())
                    } else {
                        u64::try_from(end)
                            .map_err(|_| io::Error::other("block device length does not fit u64"))
                    }
                })
                .map_err(|error| PlatformError::io(&self.path, error))?;
                Some(end)
            }
            TargetKind::File => Some(
                self.file
                    .metadata()
                    .map_err(|error| PlatformError::io(&self.path, error))?
                    .len(),
            ),
            // 字符设备、管道或其他句柄没有统一可证明的容器长度；不能拿 fstat 的
            // 0 当长度，也不能凭空拒绝。唯一写通道对这种形态跳过 PastEnd，但仍
            // 校验地址溢出、重叠、对齐与声明区间；这里保留 write(2) 的错误传播。
            TargetKind::Other => None,
        };
        if let Some(target_len) = target_len {
            execution::write_range_end(offset, buf.len(), target_len)
                .map_err(|error| PlatformError::io(&self.path, error))?;
        }
        write_at_retrying_eintr(&self.file, offset, buf)
            .map_err(|error| PlatformError::io(&self.path, error))
    }

    fn barrier(&mut self) -> PlatformResult<()> {
        self.file
            .sync_all()
            .map_err(|error| PlatformError::io(&self.path, error))
    }

    fn refresh_partitions(&mut self) -> PlatformResult<()> {
        if !self.kind.is_block_device() {
            return Ok(());
        }
        // BLKRRPART：让内核丢弃并重读该设备的分区表。
        const BLKRRPART: libc::Ioctl = 0x125f;
        // udev 或另一个扫描进程会短暂持有设备，让这次 ioctl 返回 EBUSY；这是
        // 瞬时状态。上限 2s：足以覆盖一次分区扫描，又不把持久占用拖成假成功。
        const ATTEMPTS: u32 = 40;
        const INTERVAL: std::time::Duration = std::time::Duration::from_millis(50);
        let mut last = None;
        for attempt in 0..ATTEMPTS {
            if attempt > 0 {
                std::thread::sleep(INTERVAL);
            }
            // SAFETY: fd 由打开的设备句柄保证有效，ioctl 不读取用户缓冲。
            let result = unsafe { libc::ioctl(self.file.as_raw_fd(), BLKRRPART) };
            if result == 0 {
                return Ok(());
            }
            let error = io::Error::last_os_error();
            if error.raw_os_error() != Some(libc::EBUSY) {
                return Err(PlatformError::io(&self.path, error));
            }
            last = Some(error);
        }
        Err(PlatformError::io(&self.path, last.expect("至少尝试一次")))
    }
}

/// 只重试被信号打断、尚未传输字节的系统调用；`Ok(0)` 原样交给执行层，
/// 非 `Interrupted` 错误立即上抛，不能伪装成可重试。
fn retry_eintr<T>(mut operation: impl FnMut() -> io::Result<T>) -> io::Result<T> {
    loop {
        match operation() {
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            result => return result,
        }
    }
}

fn write_at_retrying_eintr(file: &File, offset: u64, buf: &[u8]) -> io::Result<usize> {
    retry_eintr(|| FileExt::write_at(file, buf, offset))
}

fn read_at_retrying_eintr(file: &File, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
    retry_eintr(|| FileExt::read_at(file, buf, offset))
}

/// 把 `[offset, offset+len)` 向外扩到整页。内核丢弃 DONTNEED 范围时会保留首尾的
/// 部分页，不扩到页边界等于什么都没丢。
fn page_aligned_span(offset: u64, len: usize, page: u64) -> PlatformResult<(u64, u64)> {
    let end = offset
        .checked_add(len as u64)
        .and_then(|end| end.checked_add(page - 1))
        .ok_or_else(|| PlatformError::parse("block device read range overflows"))?;
    Ok((offset / page * page, end / page * page))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::platform::linux::testutil::temporary_root;

    /// DONTNEED 会保留首尾部分页：分区起点上的 4 字节读必须扩到覆盖它的整页。
    #[test]
    fn a_block_read_is_discarded_by_whole_pages() {
        assert_eq!(
            page_aligned_span(4096 + 100, 4, 4096).expect("范围可扩"),
            (4096, 8192)
        );
        assert_eq!(
            page_aligned_span(4095, 2, 4096).expect("跨页范围可扩"),
            (0, 8192)
        );
        assert_eq!(
            page_aligned_span(0, 4096, 4096).expect("整页范围不变"),
            (0, 4096)
        );
        // 页大小不能写死 4 KiB：arm64 可能是 16 KiB 或 64 KiB。
        assert_eq!(
            page_aligned_span(16384 + 7, 4, 16384).expect("大页范围可扩"),
            (16384, 32768)
        );
    }

    #[test]
    fn a_block_read_range_overflow_is_refused() {
        assert!(page_aligned_span(u64::MAX - 2, 4, 4096).is_err());
    }

    #[test]
    fn eintr_is_retried_but_zero_progress_and_other_errors_are_not() {
        let mut calls = 0;
        let result = retry_eintr(|| {
            calls += 1;
            if calls == 1 {
                Err(io::Error::from(io::ErrorKind::Interrupted))
            } else {
                Ok(7usize)
            }
        })
        .expect("第二次调用成功");
        assert_eq!(result, 7);
        assert_eq!(calls, 2);

        let mut calls = 0;
        assert_eq!(
            retry_eintr(|| {
                calls += 1;
                Ok(0usize)
            })
            .expect("零进展不是错误"),
            0
        );
        assert_eq!(calls, 1, "Ok(0) 不得进入 EINTR 重试");

        let mut calls = 0;
        let error = retry_eintr(|| {
            calls += 1;
            Err::<usize, _>(io::Error::from(io::ErrorKind::PermissionDenied))
        })
        .expect_err("非中断错误必须保留");
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(calls, 1);
    }

    #[test]
    fn partition_node_probe_is_three_state_for_block_devices() {
        let root = temporary_root("partition-node-probe");
        let image = root.join("ordinary.img");
        std::fs::write(&image, b"x").expect("普通文件可写");
        assert!(
            !partition_node_at(&root.join("sysfs"), &image).expect("普通文件明确不是分区"),
            "普通文件无需 sysfs"
        );
        assert!(partition_node_at(&root.join("missing-sysfs"), &root.join("missing.img")).is_err());

        // 不创建真实块设备：直接注入 rdev，并在临时 sysfs 中放属性文件。
        let sysfs = root.join("sysfs");
        let whole = sysfs.join("dev/block/8:0");
        let partition = sysfs.join("dev/block/8:1");
        let bad = sysfs.join("dev/block/8:2");
        std::fs::create_dir_all(&whole).expect("整盘临时节点");
        std::fs::create_dir_all(&partition).expect("分区临时节点");
        std::fs::create_dir_all(&bad).expect("坏属性临时节点");
        std::fs::write(partition.join("partition"), b"1\n").expect("分区号可写");
        std::fs::write(bad.join("partition"), b"not-a-number\n").expect("坏分区号可写");
        assert!(!partition_node_rdev_at(&sysfs, 0x800).expect("无 partition 属性是整盘"));
        assert!(partition_node_rdev_at(&sysfs, 0x801).expect("partition 属性是分区"));
        assert!(partition_node_rdev_at(&sysfs, 0x802).is_err());
        assert!(partition_node_rdev_at(&sysfs, 0x803).is_err());
        std::fs::remove_dir_all(&root).expect("清理临时根");
    }

    #[test]
    fn platform_io_preserves_the_error_kind() {
        let error = PlatformError::io(
            Path::new("target"),
            io::Error::from(io::ErrorKind::NotFound),
        );
        assert_eq!(error.kind(), Some(io::ErrorKind::NotFound));
    }

    #[test]
    fn block_device_writes_check_the_capacity_at_write_time() {
        let directory = temporary_root("write-live-capacity");
        let path = directory.join("stub.img");
        std::fs::write(&path, vec![0x11u8; 4096]).expect("临时文件可写");
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .expect("可打开");
        let mut handle = LinuxHandle {
            path: path.clone(),
            file,
            len: 4096,
            kind: TargetKind::BlockDevice,
            sector_size: Some(512),
        };

        // 打开后收缩到 2048：越过实时容量的写即使首段落在打开长度内也整体拒绝、零字节落盘。
        handle.file.set_len(2048).expect("模拟容量收缩");
        let error = handle
            .write_at(1024, &[0xAA; 2048])
            .expect_err("收缩后越过实时长度的写必须被拒绝");
        assert!(error.to_string().contains("extends past"), "{error}");
        let shrunk = std::fs::read(&path).expect("读回收缩后的内容");
        assert_eq!(shrunk.len(), 2048);
        assert!(
            shrunk[1024..2048].iter().all(|&byte| byte == 0x11),
            "被拒绝的写不得改动任何字节"
        );

        // 扩容到 8192 后，越过打开时长度 self.len=4096 但在实时长度内的写必须成功。
        handle.file.set_len(8192).expect("模拟容量扩容");
        assert_eq!(
            handle
                .write_at(4096, &[0xBB; 1024])
                .expect("扩容后区间内写入成立"),
            1024
        );
        let grown = std::fs::read(&path).expect("读回扩容后的内容");
        assert_eq!(grown[4096..5120], [0xBB; 1024]);
        assert_eq!(
            handle.len, 4096,
            "句柄缓存字段保持不变，证明区间判定来自实时查询"
        );
        assert!(
            handle.write_at(u64::MAX - 1, &[0u8; 4]).is_err(),
            "区间加法溢出必须拒绝"
        );
        std::fs::remove_dir_all(&directory).expect("清理临时根");
    }

    #[test]
    fn a_vanished_path_is_not_reported_as_the_same_device() {
        let root = temporary_root("compare-devices");
        let missing = root.join("missing.img");
        assert!(
            matches!(
                LinuxPlatform.compare_devices(&missing, &missing),
                DeviceMatch::Unknown(_)
            ),
            "同一路径取不到元数据时不得判为同一设备"
        );
        let first = root.join("first.img");
        let second = root.join("second.img");
        std::fs::write(&first, b"a").expect("镜像可写");
        std::fs::write(&second, b"b").expect("镜像可写");
        assert_eq!(
            LinuxPlatform.compare_devices(&first, &first),
            DeviceMatch::Same
        );
        assert_eq!(
            LinuxPlatform.compare_devices(&first, &second),
            DeviceMatch::Different
        );
        std::fs::remove_dir_all(&root).expect("清理临时根");
    }
}
