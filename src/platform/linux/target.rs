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
use super::blkdev::{block_identity, block_sector_size};
use crate::platform::{
    DeviceMatch, PlatformError, PlatformResult, TargetHandle, TargetIo, TargetKind, execution, unix,
};

impl TargetIo for LinuxPlatform {
    fn open_target(&self, path: &Path) -> PlatformResult<Box<dyn TargetHandle>> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            // 不跟随末段符号链接：打开的就是用户看到的那个对象，路径在打开后被
            // 替换也不会悄悄落到另一个目标上。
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

    fn is_partition_node(&self, path: &Path) -> bool {
        let Ok(metadata) = std::fs::metadata(path) else {
            return false;
        };
        if !metadata.file_type().is_block_device() {
            return false;
        }
        let Ok(resolved) = std::fs::canonicalize(path) else {
            return false;
        };
        let Some(name) = resolved.file_name().and_then(|name| name.to_str()) else {
            return false;
        };
        Path::new("/sys/class/block")
            .join(name)
            .join("partition")
            .exists()
    }

    fn identity(&self, path: &Path) -> PlatformResult<Fingerprint> {
        let metadata = std::fs::metadata(path).map_err(|error| PlatformError::io(path, error))?;
        if metadata.file_type().is_block_device() {
            return block_identity(path, &metadata);
        }
        Ok(file_fingerprint(&metadata))
    }

    fn compare_devices(&self, target: &Path, reported: &Path) -> DeviceMatch {
        if target == reported {
            return DeviceMatch::Same;
        }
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
            block_identity(&self.path, &metadata)
        } else {
            Ok(file_fingerprint(&metadata))
        }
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
        FileExt::read_at(&self.file, buf, offset)
            .map_err(|error| PlatformError::io(&self.path, error))
    }

    fn write_at(&mut self, offset: u64, buf: &[u8]) -> PlatformResult<usize> {
        // 普通文件的长度会随外部截断而变：每次写入前取此刻长度；块设备用打开时记下的
        // 长度。两个分支共用同一条区间判据，越界即拒，不静默稀疏扩展目标。
        let target_len = match self.kind {
            TargetKind::BlockDevice => Some(self.len),
            TargetKind::File => Some(
                self.file
                    .metadata()
                    .map_err(|error| PlatformError::io(&self.path, error))?
                    .len(),
            ),
            TargetKind::Other => None,
        };
        if let Some(target_len) = target_len {
            execution::write_range_end(offset, buf.len(), target_len)
                .map_err(|error| PlatformError::io(&self.path, error))?;
        }
        FileExt::write_at(&self.file, buf, offset)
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
    fn a_block_device_write_past_the_open_length_is_refused() {
        let directory = temporary_root("x03");
        let path = directory.join("stub.img");
        std::fs::write(&path, vec![0u8; 4096]).expect("临时文件可写");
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
        let error = handle
            .write_at(4094, &[0xde, 0xad, 0xbe])
            .expect_err("越过块设备打开长度的写必须被拒绝");
        assert!(error.to_string().contains("extends past"), "{error}");
        // 区间内写入成立，且能被读回。
        handle.write_at(0, &[0x01]).expect("区间内写入成立");
        let mut buffer = [0u8; 1];
        assert_eq!(handle.read_at(0, &mut buffer).expect("可读回"), 1);
        assert_eq!(buffer, [0x01]);
        std::fs::remove_dir_all(&directory).expect("清理临时根");
    }
}
