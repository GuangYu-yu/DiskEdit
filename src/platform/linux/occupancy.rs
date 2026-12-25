//! occupancy 角色：判定目标是否被占用。
//!
//! 占用来源有三类：挂载与活动 swap、块设备上层 holders、多设备 btrfs 成员。
//! 读不出的事实一律报 `Unknown`，不折叠成"空闲"。

use std::ffi::CString;
use std::fs::File;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{FileExt, FileTypeExt, MetadataExt, OpenOptionsExt};
use std::os::unix::io::AsRawFd;
use std::path::Path;

use super::blkdev::{
    Holders, PROC_PARTITIONS, SYSFS, holders_at_node, holders_in, kernel_partition_entries,
    kernel_partition_number, rdev_sysfs_node,
};
use super::procfs::{
    MountEntry, NamespaceMounts, initial_pid_namespace_error, is_path_source, other_mountinfo,
    own_mountinfo, read_swap_sources, unescape_mount,
};
use super::{LinuxPlatform, hex};
use crate::platform::unix::occupancy::{
    MountInfoHit, SwapSourceStat, match_swap_entry, mountinfo_hit,
};
use crate::platform::{
    Occupancy, OccupancyProbe, OccupancyRequest, PlatformError, PlatformResult, TargetHandle,
};
use diskedit_core::policy::loop_backing::{
    AncestorAccess, LoopFallback, PathReplaceability, UnopenableLoopBacking,
    classify_unopenable_loop_backing, directory_entry_manipulable, merge_ancestor_manipulability,
};

impl OccupancyProbe for LinuxPlatform {
    fn occupancy(&self, path: &std::path::Path) -> PlatformResult<Occupancy> {
        let metadata = std::fs::metadata(path).map_err(|error| PlatformError::io(path, error))?;
        let object = TargetObject::from_metadata(&metadata);
        let source = OccupancySource::Path(path);
        if object.block_device {
            if let Some(why) = initial_pid_namespace_error() {
                return Ok(Occupancy::Unknown { why });
            }
            block_occupancy_from_source(
                std::path::Path::new(SYSFS),
                std::path::Path::new(PROC_SWAPS),
                source,
                object,
                own_mountinfo,
                other_mountinfo,
            )
        } else {
            image_occupancy_source(
                std::path::Path::new(SYSFS),
                std::path::Path::new(PROC_SWAPS),
                source,
                (object.device, object.inode),
                false,
                loop_backing_identity,
                |name| observe_sysfs_backing(std::path::Path::new(SYSFS), name),
            )
        }
    }

    fn occupancy_for_lvm(&self, path: &std::path::Path) -> PlatformResult<Occupancy> {
        let metadata = std::fs::metadata(path).map_err(|error| PlatformError::io(path, error))?;
        let object = TargetObject::from_metadata(&metadata);
        let source = OccupancySource::Path(path);
        if object.block_device {
            if let Some(why) = initial_pid_namespace_error() {
                return Ok(Occupancy::Unknown { why });
            }
            return block_occupancy_from_source(
                std::path::Path::new(SYSFS),
                std::path::Path::new(PROC_SWAPS),
                source,
                object,
                own_mountinfo,
                other_mountinfo,
            );
        }
        image_occupancy_source(
            std::path::Path::new(SYSFS),
            std::path::Path::new(PROC_SWAPS),
            source,
            (object.device, object.inode),
            true,
            loop_backing_identity,
            |name| observe_sysfs_backing(std::path::Path::new(SYSFS), name),
        )
    }

    fn occupancy_attached_to(
        &self,
        _path: &std::path::Path,
        handle: &dyn TargetHandle,
        request: OccupancyRequest,
    ) -> PlatformResult<Occupancy> {
        let object = TargetObject::from_handle(handle)?;
        let source = OccupancySource::Handle(handle);
        if let OccupancyRequest::Content { offset } = request {
            return btrfs_occupancy_from_source(source, offset, "no btrfs member at this offset");
        }
        let allow_dm = matches!(request, OccupancyRequest::Lvm);
        if object.block_device {
            if let Some(why) = initial_pid_namespace_error() {
                return Ok(Occupancy::Unknown { why });
            }
            block_occupancy_from_source(
                std::path::Path::new(SYSFS),
                std::path::Path::new(PROC_SWAPS),
                source,
                object,
                own_mountinfo,
                other_mountinfo,
            )
        } else {
            image_occupancy_source(
                std::path::Path::new(SYSFS),
                std::path::Path::new(PROC_SWAPS),
                source,
                (object.device, object.inode),
                allow_dm,
                loop_backing_identity,
                |name| observe_sysfs_backing(std::path::Path::new(SYSFS), name),
            )
        }
    }

    fn minimum_content_bytes(&self, path: &std::path::Path) -> PlatformResult<Option<u64>> {
        btrfs_minimum_content_bytes(path)
    }

    fn content_occupancy_at(
        &self,
        path: &std::path::Path,
        offset: u64,
    ) -> PlatformResult<Occupancy> {
        btrfs_occupancy(path, offset, "no btrfs member at this offset")
    }

    fn partition_occupancy(
        &self,
        disk: &std::path::Path,
        number: u32,
    ) -> PlatformResult<Occupancy> {
        // 只打开一次设备路径，rdev 与块类型取自同一 fd 的 fstat，btrfs 也从同一 fd 读。
        let file = File::open(disk).map_err(|error| PlatformError::io(disk, error))?;
        let metadata = file
            .metadata()
            .map_err(|error| PlatformError::io(disk, error))?;
        if !metadata.file_type().is_block_device() {
            return Err(PlatformError::not_applicable(format!(
                "{} is not a block device; its partition occupancy cannot be probed",
                disk.display()
            )));
        }
        if let Some(why) = initial_pid_namespace_error() {
            return Ok(Occupancy::Unknown { why });
        }
        let directory = rdev_sysfs_node(std::path::Path::new(SYSFS), metadata.rdev())
            .map_err(|error| PlatformError::io(disk, error))?;
        if kernel_partition_number(&directory)
            .map_err(|error| PlatformError::io(&directory, error))?
            .is_some()
        {
            return Err(PlatformError::parse(format!(
                "{} is a partition, not a whole disk",
                disk.display()
            )));
        }
        partition_occupancy_in(
            std::path::Path::new(PROC_PARTITIONS),
            disk,
            &file,
            &directory,
            number,
        )
    }
}

/// 按整盘 sysfs 目录定位第 N 个内核分区，读取其 holders 链并在无持有者时按
/// 同一已打开 fd 的磁盘偏移核对多设备 btrfs 成员关系。无法定位或读取都返回 `Unknown`。
fn partition_occupancy_in(
    proc_partitions: &Path,
    disk: &Path,
    disk_file: &File,
    disk_directory: &Path,
    number: u32,
) -> PlatformResult<Occupancy> {
    let entries = match kernel_partition_entries(proc_partitions, disk_directory) {
        Ok(entries) => entries,
        Err(error) => {
            return Ok(Occupancy::Unknown {
                why: format!(
                    "cannot enumerate the partitions of {} to verify partition #{number}: {error}",
                    disk_directory.display()
                ),
            });
        }
    };
    let matches: Vec<_> = entries
        .iter()
        .filter(|entry| entry.number == number)
        .collect();
    let Some(entry) = matches.first() else {
        return Ok(Occupancy::Unknown {
            why: format!(
                "the kernel lists no partition #{number} under {}",
                disk_directory.display()
            ),
        });
    };
    if matches.len() != 1 {
        return Ok(Occupancy::Unknown {
            why: format!(
                "the kernel lists more than one partition #{number} under {}",
                disk_directory.display()
            ),
        });
    }
    if entry.directory.parent() != Some(disk_directory) {
        return Ok(Occupancy::Unknown {
            why: format!(
                "partition #{number} at {} is not a direct child of {}",
                entry.directory.display(),
                disk_directory.display()
            ),
        });
    }
    match kernel_partition_number(&entry.directory) {
        Ok(Some(declared)) if declared == number => {}
        Ok(Some(declared)) => {
            return Ok(Occupancy::Unknown {
                why: format!(
                    "{} declares partition number {declared}, not {number}",
                    entry.directory.display()
                ),
            });
        }
        Ok(None) => {
            return Ok(Occupancy::Unknown {
                why: format!("{} has no partition attribute", entry.directory.display()),
            });
        }
        Err(error) => {
            return Ok(Occupancy::Unknown {
                why: format!(
                    "cannot read the partition number of {}: {error}",
                    entry.directory.display()
                ),
            });
        }
    }
    match holders_at_node(&entry.directory) {
        Ok(found) if !found.complete => Ok(Occupancy::Unknown {
            why: format!(
                "the holders chain of partition #{number} exceeds the supported depth; known holders: {}",
                found.names.join(", ")
            ),
        }),
        Ok(found) if !found.names.is_empty() => {
            let evidence = format!("held by {}", found.names.join(", "));
            if found.names.iter().all(|name| name.starts_with("dm-")) {
                Ok(Occupancy::UsedByDeviceMapper { evidence })
            } else {
                Ok(Occupancy::Used { evidence })
            }
        }
        Ok(_) => {
            let start_path = entry.directory.join("start");
            let start = match std::fs::read_to_string(&start_path)
                .ok()
                .and_then(|text| text.trim().parse::<u64>().ok())
            {
                Some(start) => start,
                None => {
                    return Ok(Occupancy::Unknown {
                        why: format!(
                            "partition #{number} has no readable sysfs start in {}",
                            start_path.display()
                        ),
                    });
                }
            };
            let offset = match start.checked_mul(512) {
                Some(offset) => offset,
                None => {
                    return Ok(Occupancy::Unknown {
                        why: format!("partition #{number} start {start} overflows bytes"),
                    });
                }
            };
            btrfs_occupancy_from_source(
                OccupancySource::File {
                    file: disk_file,
                    label: disk,
                },
                offset,
                "no holders",
            )
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Occupancy::Unknown {
            why: format!(
                "cannot locate the holders of partition #{number} at {}: {error}",
                entry.directory.display()
            ),
        }),
        Err(error) => Ok(Occupancy::Unknown {
            why: format!(
                "cannot read the holders of partition #{number} at {}: {error}",
                entry.directory.display()
            ),
        }),
    }
}

/// 占用判定所针对的目标对象事实：文件按 `(dev, ino)`，块设备按 `rdev`。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct TargetObject {
    block_device: bool,
    device: u64,
    inode: u64,
    rdev: u64,
}

impl TargetObject {
    fn from_metadata(metadata: &std::fs::Metadata) -> Self {
        let block_device = metadata.file_type().is_block_device();
        Self {
            block_device,
            device: metadata.dev(),
            inode: metadata.ino(),
            rdev: metadata.rdev(),
        }
    }

    /// 测试构造：已知普通文件的 `(dev, ino)`。
    fn file(identity: (u64, u64)) -> Self {
        Self {
            block_device: false,
            device: identity.0,
            inode: identity.1,
            rdev: 0,
        }
    }

    /// 测试构造：已知块设备的 `rdev`。
    #[cfg(test)]
    fn block(rdev: u64) -> Self {
        Self {
            block_device: true,
            device: 0,
            inode: 0,
            rdev,
        }
    }

    /// 已打开句柄的对象事实直接来自 `fstat`，不按可替换路径重新打开。
    fn from_handle(handle: &dyn TargetHandle) -> PlatformResult<Self> {
        let fd = handle.raw_fd().ok_or_else(|| {
            PlatformError::not_supported(
                "the opened target exposes no descriptor for occupancy rechecks",
            )
        })?;
        // SAFETY: fd 由存活的打开句柄持有，fstat 只写入本地 stat 结构，不关闭描述符。
        let mut stat: libc::stat = unsafe { std::mem::zeroed() };
        if unsafe { libc::fstat(fd, &mut stat) } != 0 {
            return Err(PlatformError::io(handle.path(), io::Error::last_os_error()));
        }
        Ok(Self {
            block_device: (stat.st_mode & libc::S_IFMT) == libc::S_IFBLK,
            device: stat.st_dev as u64,
            inode: stat.st_ino as u64,
            rdev: stat.st_rdev as u64,
        })
    }

    /// `/proc` 中的路径来源是否与本对象指向同一段存储；任一来源读不出都是错误。
    fn matches_source(&self, source: &str) -> PlatformResult<bool> {
        let decoded = unescape_mount(source);
        let path = Path::new(&decoded);
        if !path.is_absolute() {
            return Ok(false);
        }
        let metadata = std::fs::metadata(path).map_err(|error| PlatformError::io(path, error))?;
        let left_block = metadata.file_type().is_block_device();
        if left_block != self.block_device {
            return Ok(false);
        }
        Ok(if left_block {
            metadata.rdev() == self.rdev
        } else {
            metadata.dev() == self.device && metadata.ino() == self.inode
        })
    }
}

/// 占用探测读取目标内容的来源：路径探测或已打开句柄。
#[derive(Clone, Copy)]
enum OccupancySource<'a> {
    Path(&'a Path),
    File { file: &'a File, label: &'a Path },
    Handle(&'a dyn TargetHandle),
}

impl OccupancySource<'_> {
    fn label(&self) -> &Path {
        match self {
            Self::Path(path) => path,
            Self::File { label, .. } => label,
            Self::Handle(handle) => handle.path(),
        }
    }
}

/// `struct loop_info64` 的完整 UAPI 布局；ioctl 会写入整个结构。
#[repr(C)]
pub(super) struct LoopInfo64 {
    pub(super) lo_device: u64,
    pub(super) lo_inode: u64,
    pub(super) lo_rdevice: u64,
    pub(super) lo_offset: u64,
    pub(super) lo_sizelimit: u64,
    lo_number: u32,
    lo_encrypt_type: u32,
    lo_encrypt_key_size: u32,
    lo_flags: u32,
    lo_file_name: [u8; 64],
    lo_crypt_name: [u8; 64],
    lo_encrypt_key: [u8; 32],
    lo_init: [u64; 2],
}

const LOOP_GET_STATUS64: libc::Ioctl = 0x4c05;

/// 读取已打开 loop 节点的完整活动映射；`ENXIO` 表示尚未绑定。
///
/// 非 `ENXIO` 的 ioctl 失败直接透传原 `io::Error`，保留 `raw_os_error()` 供调用方
/// 区分错误来源；节点路径上下文由调用方补上。
pub(super) fn loop_status64(file: &File, _node: &Path) -> io::Result<Result<LoopInfo64, ()>> {
    let mut info: LoopInfo64 = unsafe { std::mem::zeroed() };
    // SAFETY: info 是完整的 loop_info64 UAPI 结构，指针在 ioctl 期间有效，fd 来自已打开节点。
    let result = unsafe {
        libc::ioctl(
            file.as_raw_fd(),
            LOOP_GET_STATUS64,
            std::ptr::addr_of_mut!(info),
        )
    };
    if result == 0 {
        return Ok(Ok(info));
    }
    let error = io::Error::last_os_error();
    if error.raw_os_error() == Some(libc::ENXIO) {
        Ok(Err(()))
    } else {
        Err(error)
    }
}

/// 内核已确认的 loop 绑定状态：未绑定或已绑定文件的身份。
#[derive(Debug, PartialEq, Eq)]
enum LoopBacking {
    Unbound,
    Identity(u64, u64),
}

/// loop backing 查询失败的两类来源，决定能否回退到 sysfs。
///
/// 只有打开 `/dev/loopN` 节点失败允许参考 sysfs；节点已打开但状态 ioctl 失败时，
/// sysfs 的当前文本不能替代内核映射状态，禁止回退。
#[derive(Debug)]
enum LoopBackingError {
    NodeUnopenable(io::Error),
    Status(io::Error),
}

fn loop_backing_identity(name: &str) -> Result<LoopBacking, LoopBackingError> {
    let node = Path::new("/dev").join(name);
    let file = File::open(&node).map_err(LoopBackingError::NodeUnopenable)?;
    match loop_status64(&file, &node) {
        Ok(Ok(info)) => Ok(LoopBacking::Identity(info.lo_device, info.lo_inode)),
        Ok(Err(())) => Ok(LoopBacking::Unbound),
        Err(error) => Err(LoopBackingError::Status(error)),
    }
}

/// 读取节点不可打开 loop 的 sysfs `backing_file` 并封装为纯策略观测输入。
///
/// 适配层只收集观测事实、不构造回退结论：四个变体都在这里由生产路径构造，
/// 统一交给 `classify_unopenable_loop_backing` 单点判定。
fn observe_sysfs_backing(sysfs: &std::path::Path, name: &str) -> UnopenableLoopBacking {
    let Ok(backing) = std::fs::read_to_string(
        sysfs
            .join("block")
            .join(name)
            .join("loop")
            .join("backing_file"),
    ) else {
        return UnopenableLoopBacking::AttributeUnreadable;
    };
    let trimmed = backing.trim_end_matches('\n');
    if trimmed.is_empty() {
        return UnopenableLoopBacking::Unbound;
    }
    observe_backing_path_identity(std::path::Path::new(trimmed))
}

/// 对非空 `backing_file` 路径采集不受末段符号链接误导的文件身份与目录链可操纵性。
///
/// 末段必须以 `O_NOFOLLOW | O_NONBLOCK` 打开（内核绑定的是已打开文件句柄而非符号链接本身，非阻塞防 FIFO 挂起），
/// 身份取自句柄 `fstat`；祖先链检查后再核对路径 `lstat` 与句柄身份仍一致。
fn observe_backing_path_identity(p: &std::path::Path) -> UnopenableLoopBacking {
    if !p.is_absolute() {
        return UnopenableLoopBacking::IdentityUnresolved;
    }
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK);
    let Ok(file) = opts.open(p) else {
        return UnopenableLoopBacking::IdentityUnresolved;
    };
    let Ok(fd_meta) = file.metadata() else {
        return UnopenableLoopBacking::IdentityUnresolved;
    };
    if !fd_meta.file_type().is_file() && fd_meta.mode() & libc::S_IFMT != libc::S_IFBLK {
        return UnopenableLoopBacking::IdentityUnresolved;
    }
    let (dev, ino) = (fd_meta.dev(), fd_meta.ino());
    let replaceable = path_chain_manipulability(p);
    let Ok(lstat_now) = std::fs::symlink_metadata(p) else {
        return UnopenableLoopBacking::IdentityUnresolved;
    };
    if lstat_now.file_type().is_symlink() || lstat_now.dev() != dev || lstat_now.ino() != ino {
        return UnopenableLoopBacking::IdentityUnresolved;
    }
    UnopenableLoopBacking::IdentityResolved {
        dev,
        ino,
        replaceable,
    }
}

/// 逐级检查 `backing_path` 的祖先目录是否可被当前用户操纵。
///
/// 只有当前 euid 非 root、所有祖先目录属主均非当前 euid 且经内核 `access(W_OK)`
/// 判不可写时才返回 `NonReplaceable`；当前 euid 为 root、任一祖先可写或属主为当前
/// euid 时返回 `Replaceable`，权限查询异常返回 `Unknown`，不凭 mode 位猜测可替换性。
fn path_chain_manipulability(p: &std::path::Path) -> PathReplaceability {
    let euid = unsafe { libc::geteuid() } as u32;
    let mut chain = PathReplaceability::NonReplaceable;
    for dir in p.ancestors().skip(1) {
        if dir.as_os_str().is_empty() {
            continue;
        }
        let Ok(meta) = std::fs::metadata(dir) else {
            return PathReplaceability::Unknown;
        };
        if !meta.is_dir() {
            return PathReplaceability::Unknown;
        }
        let Ok(c_dir) = CString::new(dir.as_os_str().as_bytes()) else {
            return PathReplaceability::Unknown;
        };
        let access = if unsafe { libc::access(c_dir.as_ptr(), libc::W_OK) } == 0 {
            AncestorAccess::Writable
        } else {
            match io::Error::last_os_error().raw_os_error() {
                Some(libc::EACCES) | Some(libc::EROFS) | Some(libc::EPERM) => {
                    AncestorAccess::NotWritable
                }
                _ => AncestorAccess::Error,
            }
        };
        chain = merge_ancestor_manipulability(
            chain,
            directory_entry_manipulable(euid, meta.uid(), access),
        );
        if chain != PathReplaceability::NonReplaceable {
            return chain;
        }
    }
    chain
}

#[cfg(test)]
fn image_occupancy_with(
    sysfs: &std::path::Path,
    swaps_path: &std::path::Path,
    path: &std::path::Path,
    target_identity: (u64, u64),
    allow_dm: bool,
    read_loop_identity: impl Fn(&str) -> Result<LoopBacking, LoopBackingError>,
) -> PlatformResult<Occupancy> {
    image_occupancy_source(
        sysfs,
        swaps_path,
        OccupancySource::Path(path),
        target_identity,
        allow_dm,
        read_loop_identity,
        |name| observe_sysfs_backing(sysfs, name),
    )
}

/// 镜像的占用判定：活动 swap、任何 loop 绑定、任何多设备 btrfs 成员都算占用。
///
/// `allow_dm` 时只为 DM 栈持有的 loop 不计入。
/// `/proc/swaps` 只列出本进程可见命名空间；其他命名空间里不可见的文件 swap
/// 不在此来源的覆盖范围内，不能据此声称所有命名空间都已排除。
///
/// loop 状态 ioctl 返回 `ENXIO`（未绑定）直接跳过，非 `ENXIO` 失败立即返回 `Unknown`，
/// 不查 sysfs 也不跳过。只有 loop 节点打不开时才采集 sysfs `backing_file` 观测并交给
/// `classify_unopenable_loop_backing` 判定（见该函数契约）。
fn image_occupancy_source(
    sysfs: &std::path::Path,
    swaps_path: &std::path::Path,
    source: OccupancySource<'_>,
    target_identity: (u64, u64),
    allow_dm: bool,
    read_loop_identity: impl Fn(&str) -> Result<LoopBacking, LoopBackingError>,
    observe_backing: impl Fn(&str) -> UnopenableLoopBacking,
) -> PlatformResult<Occupancy> {
    let path = source.label();
    let target = TargetObject::file(target_identity);
    let swaps = match read_swap_sources(swaps_path) {
        Ok(sources) => sources,
        Err(error) => {
            return Ok(Occupancy::Unknown {
                why: format!(
                    "cannot read the swap table {} for image occupancy: {error}",
                    swaps_path.display()
                ),
            });
        }
    };
    for entry in &swaps {
        let source = entry.source.as_str();
        if !is_path_source(source) {
            continue;
        }
        match target.matches_source(source) {
            Ok(true) => {
                return Ok(Occupancy::Used {
                    evidence: "the image file itself is an active swap area".to_owned(),
                });
            }
            Ok(false) => {}
            Err(error) => {
                return Ok(Occupancy::Unknown {
                    why: format!(
                        "cannot compare the /proc/swaps source {} with {}: {error}",
                        unescape_mount(source),
                        path.display()
                    ),
                });
            }
        }
    }
    let block = match std::fs::read_dir(sysfs.join("block")) {
        Ok(entries) => entries,
        Err(error) => {
            return Ok(Occupancy::Unknown {
                why: format!("cannot enumerate block devices: {error}"),
            });
        }
    };
    for entry in block {
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) => {
                return Ok(Occupancy::Unknown {
                    why: format!("cannot enumerate block devices: {error}"),
                });
            }
        };
        let name = entry.file_name().to_string_lossy().into_owned();
        match entry.path().join("loop").try_exists() {
            Ok(true) => {}
            Ok(false) => continue,
            Err(error) => {
                return Ok(Occupancy::Unknown {
                    why: format!("cannot inspect the loop attributes of {name}: {error}"),
                });
            }
        }
        match read_loop_identity(&name) {
            Ok(LoopBacking::Unbound) => continue,
            Ok(LoopBacking::Identity(dev, ino)) => {
                if !same_file_identity(target_identity, (dev, ino)) {
                    // 已打开 loop 节点的内核映射身份是活动绑定的直接事实；只有不相等才能
                    // 证明该 loop 与目标不是同一个文件。
                    continue;
                }
            }
            Err(LoopBackingError::Status(error)) => {
                return Ok(Occupancy::Unknown {
                    why: format!(
                        "cannot read loop status of {name} (LOOP_GET_STATUS64 failed: {error}); \
                         the loop mapping cannot be proven unrelated to {}",
                        path.display()
                    ),
                });
            }
            Err(LoopBackingError::NodeUnopenable(error)) => {
                let obs = observe_backing(&name);
                match classify_unopenable_loop_backing(&obs, target_identity) {
                    LoopFallback::Unbound => continue,
                    LoopFallback::Identity(dev, ino) => {
                        if !same_file_identity(target_identity, (dev, ino)) {
                            continue;
                        }
                    }
                    LoopFallback::Unknown(reason) => {
                        return Ok(Occupancy::Unknown {
                            why: format!(
                                "loop {name} cannot be opened ({error}) and occupancy of {} \
                                 cannot be ruled out: {}",
                                path.display(),
                                reason.phrase()
                            ),
                        });
                    }
                }
            }
        }
        for swap in &swaps {
            let source_path = unescape_mount(&swap.source);
            let decoded_source = std::path::Path::new(&source_path);
            let loop_source = decoded_source == std::path::Path::new(&name)
                || decoded_source == std::path::Path::new(&format!("/dev/{name}"));
            if loop_source {
                return Ok(Occupancy::Used {
                    evidence: format!("the image or its loop device {name} is active swap"),
                });
            }
            if is_path_source(&swap.source) {
                match target.matches_source(&swap.source) {
                    Ok(true) => {
                        return Ok(Occupancy::Used {
                            evidence: format!("the image or its loop device {name} is active swap"),
                        });
                    }
                    Ok(false) => {}
                    Err(error) => {
                        return Ok(Occupancy::Unknown {
                            why: format!(
                                "cannot compare the swap source {source_path} with {}: {error}",
                                path.display()
                            ),
                        });
                    }
                }
            }
        }
        if !allow_dm {
            return Ok(Occupancy::Used {
                evidence: format!("bound to a block device through {name}"),
            });
        }
        let found = match holders_in(&sysfs.join("block"), &name) {
            Ok(found) => found,
            Err(error) => {
                return Ok(Occupancy::Unknown {
                    why: format!("cannot read the holders of loop {name}: {error}"),
                });
            }
        };
        let mut found = found;
        found.names.sort();
        match dm_holders_allow_idle(&found) {
            Ok(true) => continue,
            Ok(false) => {}
            Err(why) => {
                return Ok(Occupancy::Unknown {
                    why: format!("the holders chain of loop {name} is incomplete: {why}"),
                });
            }
        }
        return Ok(Occupancy::Used {
            evidence: if found.names.is_empty() {
                format!("bound to a block device through {name}")
            } else {
                format!(
                    "bound through {name} and held by {}",
                    found.names.join(", ")
                )
            },
        });
    }
    btrfs_occupancy_from_source(source, 0, "the image holds no loop binding")
}

/// loop 与目标是否指向同一个已打开文件；路径别名和改名不参与比较。
fn same_file_identity(target: (u64, u64), backing: (u64, u64)) -> bool {
    target == backing
}

/// 只有完整枚举且首层全部为 dm 的 holders 链可按 LVM 例外放行。
fn dm_holders_allow_idle(found: &Holders) -> Result<bool, &'static str> {
    if !found.complete {
        return Err("depth limit reached");
    }
    Ok(!found.names.is_empty() && found.names.iter().all(|name| name.starts_with("dm-")))
}

/// 多设备 btrfs 成员：未挂载、没有 loop 绑定也要判为占用。
///
/// `base` 是内容在文件里的起点；整盘与分区设备节点为 0，镜像里的分区用分区起始。
fn btrfs_occupancy(
    path: &std::path::Path,
    base: u64,
    idle_context: &str,
) -> PlatformResult<Occupancy> {
    btrfs_occupancy_from_source(OccupancySource::Path(path), base, idle_context)
}

fn btrfs_occupancy_from_source(
    source: OccupancySource<'_>,
    base: u64,
    idle_context: &str,
) -> PlatformResult<Occupancy> {
    match btrfs_membership(source, base) {
        BtrfsMembers::Multi(facts) => Ok(Occupancy::MultiDeviceBtrfsMember {
            evidence: format!(
                "member {} (device {}) of a {}-device btrfs filesystem {}",
                hex(&facts.member.uuid),
                facts.member.devid,
                facts.devices,
                hex(&facts.fsid)
            ),
        }),
        BtrfsMembers::Single | BtrfsMembers::NotBtrfs => Ok(Occupancy::Idle),
        BtrfsMembers::Unreadable(why) => Ok(Occupancy::Unknown {
            why: format!("{idle_context}, and its btrfs superblock is unreadable: {why}"),
        }),
    }
}

/// 本宿主记录活动 swap 的 `/proc` 文件。
const PROC_SWAPS: &str = "/proc/swaps";

/// 按设备号核对整盘在 own/other mountinfo 中的直接挂载。
///
/// 匹配核在 `unix::occupancy::mountinfo_hit` 只比 `major:minor`，这里把命中的位置
/// 翻译成挂载占用事实。读取/枚举失败上抛由调用方转成 `Unknown`；进程正常退出的
/// 竞态由 `other_mountinfo` 豁免。
fn mountinfo_occupancy(
    rdev: u64,
    read_own: impl FnOnce() -> PlatformResult<Vec<MountEntry>>,
    read_other: impl FnOnce() -> PlatformResult<Vec<NamespaceMounts>>,
) -> PlatformResult<Option<Occupancy>> {
    let target = (u64::from(libc::major(rdev)), u64::from(libc::minor(rdev)));
    Ok(match mountinfo_hit(target, read_own, read_other)? {
        Some(MountInfoHit::Here(mount_point)) => Some(Occupancy::Mounted {
            evidence: format!("mounted from {}", mount_point.display()),
        }),
        Some(MountInfoHit::Elsewhere { mount_point, pid }) => {
            let pid = match pid {
                Some(pid) => format!(" (pid {pid})"),
                None => " (pid unavailable)".to_owned(),
            };
            Some(Occupancy::Mounted {
                evidence: format!(
                    "mounted at {} in another mount namespace{pid}",
                    mount_point.display()
                ),
            })
        }
        None => None,
    })
}

/// 从交换表与命名空间 mountinfo 扫描判定块设备占用。
///
/// 块挂载事实只由 mountinfo 的 `major:minor` 与目标 `rdev` 比较（own 与 other 命名空间
/// 都查），不读取 `/proc/self/mounts` 也不 `stat` 来源路径——无关来源节点被删除或路径
/// 不同都不能干扰本设备判断。挂载扫描、交换表或命名空间事实读不出来都返回
/// [`Occupancy::Unknown`]，不能跳过继续把已占用设备判成空闲。
#[cfg(test)]
fn block_occupancy_from(
    sysfs: &std::path::Path,
    swaps_path: &std::path::Path,
    path: &std::path::Path,
    rdev: u64,
    read_own_mountinfo: impl FnOnce() -> PlatformResult<Vec<MountEntry>>,
    read_other_mountinfo: impl FnOnce() -> PlatformResult<Vec<NamespaceMounts>>,
) -> PlatformResult<Occupancy> {
    block_occupancy_from_source(
        sysfs,
        swaps_path,
        OccupancySource::Path(path),
        TargetObject::block(rdev),
        read_own_mountinfo,
        read_other_mountinfo,
    )
}

fn block_occupancy_from_source(
    sysfs: &std::path::Path,
    swaps_path: &std::path::Path,
    source: OccupancySource<'_>,
    target: TargetObject,
    read_own_mountinfo: impl FnOnce() -> PlatformResult<Vec<MountEntry>>,
    read_other_mountinfo: impl FnOnce() -> PlatformResult<Vec<NamespaceMounts>>,
) -> PlatformResult<Occupancy> {
    let path = source.label();
    let target_dev = (
        u64::from(libc::major(target.rdev)),
        u64::from(libc::minor(target.rdev)),
    );
    match mountinfo_occupancy(target.rdev, read_own_mountinfo, read_other_mountinfo) {
        Ok(Some(occupancy)) => return Ok(occupancy),
        Ok(None) => {}
        Err(error) => {
            return Ok(Occupancy::Unknown {
                why: format!(
                    "cannot inspect own and other mount namespaces for {} by device number: \
                     {error}",
                    path.display()
                ),
            });
        }
    }
    let swaps = match read_swap_sources(swaps_path) {
        Ok(sources) => sources,
        Err(error) => {
            return Ok(Occupancy::Unknown {
                why: format!(
                    "cannot read the swap table {}: {error}",
                    swaps_path.display()
                ),
            });
        }
    };
    for entry in &swaps {
        let decoded = unescape_mount(&entry.source);
        let source_path = Path::new(&decoded);
        let stat = std::fs::metadata(source_path)
            .map(|metadata| SwapSourceStat {
                is_block: metadata.file_type().is_block_device(),
                major: u64::from(libc::major(metadata.rdev())),
                minor: u64::from(libc::minor(metadata.rdev())),
            })
            .map_err(|error| {
                io::Error::new(error.kind(), format!("cannot stat {decoded}: {error}"))
            });
        match match_swap_entry(entry, stat, target_dev) {
            Ok(true) => {
                return Ok(Occupancy::Used {
                    evidence: "active swap area".to_owned(),
                });
            }
            Ok(false) => {}
            Err(error) => {
                return Ok(Occupancy::Unknown {
                    why: format!(
                        "cannot compare the swap source {decoded} with {}: {error}",
                        path.display()
                    ),
                });
            }
        }
    }
    let directory = match rdev_sysfs_node(sysfs, target.rdev) {
        Ok(directory) => directory,
        Err(error) => {
            return Ok(Occupancy::Unknown {
                why: format!(
                    "cannot locate the sysfs node for {} by device number: {error}",
                    path.display()
                ),
            });
        }
    };
    let name = directory
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| PlatformError::parse("the resolved sysfs device has no name"))?;
    match holders_at_node(&directory) {
        Ok(found) if !found.complete => Ok(Occupancy::Unknown {
            why: format!(
                "the holders chain of {name} exceeds the supported depth of 8; known holders: {}",
                found.names.join(", ")
            ),
        }),
        Ok(found) if !found.names.is_empty() => {
            let evidence = format!("held by {}", found.names.join(", "));
            if found.names.iter().all(|name| name.starts_with("dm-")) {
                Ok(Occupancy::UsedByDeviceMapper { evidence })
            } else {
                Ok(Occupancy::Used { evidence })
            }
        }
        Ok(_) => {
            // 未挂载、无 holders 的多设备 btrfs 成员仍是别人的数据：superblock 记录着
            // 全网设备数，成员数大于 1 时不能当空闲分区盘处理。
            btrfs_occupancy_from_source(source, 0, "no holders")
        }
        // 没有 sysfs 节点：无从判定。
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Occupancy::Unknown {
            why: format!("cannot locate the holders of {name}: {error}"),
        }),
        // 来源存在却读不出：读失败是未知，不是"没有占用"。
        Err(error) => Ok(Occupancy::Unknown {
            why: format!("cannot read the holders of {name}: {error}"),
        }),
    }
}

/// btrfs superblock 的魔数。
const BTRFS_MAGIC: &[u8; 8] = b"_BHRfS_M";
/// superblock 中魔数的位置。
const BTRFS_MAGIC_AT: std::ops::Range<usize> = 64..72;
/// btrfs superblock 的三份副本偏移（64K、64M、256G）。
const BTRFS_SUPERBLOCK_OFFSETS: [u64; 3] = [0x1_0000, 0x400_0000, 0x40_0000_0000];
/// UUID 的字节数。
const BTRFS_UUID_SIZE: usize = 16;
/// superblock 中文件系统 UUID 的位置；所有成员共享同一个值。
const BTRFS_FSID: std::ops::Range<usize> = 0x20..0x30;
/// superblock 中 `num_devices` 的位置。
const BTRFS_NUM_DEVICES: std::ops::Range<usize> = 0x88..0x90;
/// superblock 中 `sectorsize` 的位置。
const BTRFS_SECTORSIZE: std::ops::Range<usize> = 0x90..0x94;
/// superblock 中本设备 `DEV_ITEM` 的位置。
const BTRFS_DEV_ITEM: std::ops::Range<usize> = 0xC9..0x12B;
/// `DEV_ITEM` 中 `devid` 的位置。
const BTRFS_DEV_ITEM_DEVID: std::ops::Range<usize> = 0xC9..0xD1;
/// `DEV_ITEM` 中本设备已分配字节数的位置。
const BTRFS_DEV_ITEM_BYTES_USED: std::ops::Range<usize> = 0xD9..0xE1;
/// `DEV_ITEM` 中本设备 UUID 的位置。
const BTRFS_DEV_ITEM_UUID: std::ops::Range<usize> = 0x10B..0x11B;

/// superblock 中 `DEV_ITEM` 记录的设备标识：设备号与本设备 UUID。
#[derive(Debug, PartialEq, Eq)]
struct BtrfsMember {
    /// 本设备在文件系统内的设备号。
    devid: u64,
    /// btrfs 为本设备生成的 UUID。
    uuid: [u8; BTRFS_UUID_SIZE],
}

/// 一份 superblock 能给出的事实：成员身份与收缩下限用到的尺寸字段。
#[derive(Debug, PartialEq, Eq)]
struct BtrfsFacts {
    /// 文件系统声明的成员总数。
    devices: u64,
    /// 本设备的标识。
    member: BtrfsMember,
    /// 文件系统 UUID，所有成员共享。
    fsid: [u8; BTRFS_UUID_SIZE],
    /// 扇区大小；收缩下限按它取整。
    sectorsize: u32,
    /// 本设备已分配的字节数；btrfs 收缩不能低于它。
    device_bytes_used: u64,
}

/// 目标在 btrfs 里的成员身份：不是 btrfs、单设备、多设备成员、或读不出来。
#[derive(Debug, PartialEq, Eq)]
enum BtrfsMembers {
    NotBtrfs,
    Single,
    /// 多设备文件系统；`member` 是本次读到的这台设备的标识。
    Multi(BtrfsFacts),
    Unreadable(String),
}

/// 读第一份带魔数的 superblock 副本，连同它在目标里的绝对偏移。
///
/// `base` 是内容在文件里的起点：整盘与分区设备节点为 0，镜像里的分区是分区起始
/// 字节。任一副本读取失败且其余副本都没有 btrfs 魔数时，无法证明目标不是 btrfs：
/// 返回错误按未知处理，不折成 `Ok(None)`。短设备上落在文件末尾之外的副本由读取
/// 返回零字节，不属于读错误。`Ok(None)` 只在三份副本都成功读取且均无魔数时返回。
fn read_btrfs_superblock_at(
    path: &std::path::Path,
    base: u64,
) -> Result<Option<(Vec<u8>, u64)>, String> {
    read_btrfs_superblock(OccupancySource::Path(path), base)
}

fn read_btrfs_superblock(
    source: OccupancySource<'_>,
    base: u64,
) -> Result<Option<(Vec<u8>, u64)>, String> {
    match source {
        OccupancySource::Path(path) => {
            let file = File::open(path)
                .map_err(|error| format!("cannot open {}: {error}", path.display()))?;
            read_btrfs_superblock_with(path, base, |offset, buffer| {
                FileExt::read_at(&file, buffer, offset).map_err(|error| error.to_string())
            })
        }
        OccupancySource::File { file, label } => {
            read_btrfs_superblock_with(label, base, |offset, buffer| {
                FileExt::read_at(file, buffer, offset).map_err(|error| error.to_string())
            })
        }
        OccupancySource::Handle(handle) => {
            read_btrfs_superblock_with(handle.path(), base, |offset, buffer| {
                handle
                    .read_at(offset, buffer)
                    .map_err(|error| error.to_string())
            })
        }
    }
}

fn read_btrfs_superblock_with(
    label: &Path,
    base: u64,
    mut read_at: impl FnMut(u64, &mut [u8]) -> Result<usize, String>,
) -> Result<Option<(Vec<u8>, u64)>, String> {
    let mut buffer = vec![0u8; 4096];
    let mut read_error = None;
    for offset in BTRFS_SUPERBLOCK_OFFSETS {
        let absolute = base.checked_add(offset).ok_or_else(|| {
            format!(
                "the btrfs superblock offset of {} overflows at {base}+{offset}",
                label.display()
            )
        })?;
        let read = match read_at(absolute, &mut buffer) {
            Ok(read) => read,
            Err(error) => {
                read_error.get_or_insert_with(|| {
                    format!(
                        "cannot read the btrfs superblock of {} at {absolute}: {error}",
                        label.display()
                    )
                });
                continue;
            }
        };
        if read < BTRFS_MAGIC_AT.end || &buffer[BTRFS_MAGIC_AT] != BTRFS_MAGIC {
            continue;
        }
        buffer.truncate(read);
        return Ok(Some((buffer, absolute)));
    }
    match read_error {
        Some(why) => Err(why),
        None => Ok(None),
    }
}

/// 读超级块判断成员身份；读失败或字段不全都是未知，不是"不是 btrfs"。
///
/// `base` 是内容在目标里的起点，含义同 [`read_btrfs_superblock_at`]。
fn btrfs_membership(source: OccupancySource<'_>, base: u64) -> BtrfsMembers {
    match read_btrfs_superblock(source, base) {
        Err(why) => BtrfsMembers::Unreadable(why),
        Ok(None) => BtrfsMembers::NotBtrfs,
        // 魔数已确认是 btrfs：字段不完整时按未知处理，不推断设备数量。
        Ok(Some((superblock, offset))) => match btrfs_facts(&superblock) {
            Some(facts) if facts.devices > 1 => BtrfsMembers::Multi(facts),
            Some(_) => BtrfsMembers::Single,
            None => BtrfsMembers::Unreadable(format!(
                "the btrfs superblock of {} at {offset} is too short to hold a device item",
                source.label().display()
            )),
        },
    }
}

#[cfg(test)]
fn btrfs_membership_at(path: &std::path::Path, base: u64) -> BtrfsMembers {
    btrfs_membership(OccupancySource::Path(path), base)
}

/// 单设备 btrfs 的收缩下限：本设备已分配字节数向上取整到扇区。
///
/// 多设备成员不能单独收缩，本设备的已分配字节数不是整机的下限，返回 `None`。
/// 收缩只是把越过新末端的 chunk 搬迁到里面，chunk 本身不会因此消失，所以所有
/// 已分配的 chunk 都必须落在新尺寸之内：已分配字节数就是工具与内核判定的阈值。
/// 内核另有一条 256 MiB 的硬下限没有在这里模拟，低于它的请求仍由工具拒绝。
fn btrfs_minimum_content_bytes(path: &std::path::Path) -> PlatformResult<Option<u64>> {
    let superblock = match read_btrfs_superblock_at(path, 0) {
        Ok(Some((superblock, _))) => superblock,
        Ok(None) => return Ok(None),
        Err(why) => return Err(PlatformError::parse(why)),
    };
    let Some(facts) = btrfs_facts(&superblock) else {
        return Ok(None);
    };
    if facts.devices != 1 || !facts.sectorsize.is_power_of_two() || facts.device_bytes_used == 0 {
        return Ok(None);
    }
    let sector = u64::from(facts.sectorsize);
    Ok(facts
        .device_bytes_used
        .checked_add(sector - 1)
        .map(|end| end / sector * sector))
}

/// 从 superblock 读成员总数、本设备标识与文件系统 UUID。
///
/// 不是 btrfs、字段不完整或成员数为零时为 `None`；调用方按未知处理。
fn btrfs_facts(superblock: &[u8]) -> Option<BtrfsFacts> {
    if superblock.len() < BTRFS_DEV_ITEM.end || &superblock[BTRFS_MAGIC_AT] != BTRFS_MAGIC {
        return None;
    }
    let devices = u64::from_le_bytes(superblock[BTRFS_NUM_DEVICES].try_into().ok()?);
    if devices == 0 {
        return None;
    }
    let devid = u64::from_le_bytes(superblock[BTRFS_DEV_ITEM_DEVID].try_into().ok()?);
    let uuid: [u8; BTRFS_UUID_SIZE] = superblock[BTRFS_DEV_ITEM_UUID].try_into().ok()?;
    let fsid: [u8; BTRFS_UUID_SIZE] = superblock[BTRFS_FSID].try_into().ok()?;
    let sectorsize = u32::from_le_bytes(superblock[BTRFS_SECTORSIZE].try_into().ok()?);
    let device_bytes_used =
        u64::from_le_bytes(superblock[BTRFS_DEV_ITEM_BYTES_USED].try_into().ok()?);
    Some(BtrfsFacts {
        devices,
        member: BtrfsMember { devid, uuid },
        fsid,
        sectorsize,
        device_bytes_used,
    })
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    use super::*;
    use crate::platform::linux::testutil::temporary_root;

    fn file_identity(path: &Path) -> (u64, u64) {
        let metadata = std::fs::metadata(path).expect("目标元数据可读");
        (metadata.dev(), metadata.ino())
    }

    fn image_occupancy_from(
        sysfs: &Path,
        swaps_path: &Path,
        path: &Path,
        target_identity: (u64, u64),
        allow_dm: bool,
    ) -> PlatformResult<Occupancy> {
        image_occupancy_with(sysfs, swaps_path, path, target_identity, allow_dm, |_| {
            Err(LoopBackingError::NodeUnopenable(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "cannot open the loop node",
            )))
        })
    }

    #[test]
    fn loop_info64_matches_the_uapi_layout() {
        assert_eq!(std::mem::size_of::<LoopInfo64>(), 232);
        assert_eq!(std::mem::offset_of!(LoopInfo64, lo_device), 0);
        assert_eq!(std::mem::offset_of!(LoopInfo64, lo_inode), 8);
        assert_eq!(std::mem::offset_of!(LoopInfo64, lo_file_name), 56);
    }

    #[test]
    fn loop_status64_preserves_the_raw_ioctl_errno() {
        let root = temporary_root("loop-status-errno");
        let path = root.join("ordinary-file");
        std::fs::write(&path, b"not a loop node").expect("普通文件可写");
        let file = File::open(&path).expect("普通文件可打开");
        let Err(error) = loop_status64(&file, &path) else {
            panic!("普通文件不支持 LOOP_GET_STATUS64，必须报 ioctl 错误");
        };
        assert_eq!(
            error.raw_os_error(),
            Some(libc::ENOTTY),
            "非 ENXIO 的 ioctl 失败必须保留内核原始 errno：{error}"
        );
        std::fs::remove_dir_all(&root).expect("清理临时根");
    }

    #[test]
    fn file_identity_comparison_ignores_paths_and_distinguishes_inodes() {
        let root = Path::new("/tmp").join(format!("diskedit-file-identity-{}", std::process::id()));
        drop(std::fs::remove_dir_all(&root));
        std::fs::create_dir_all(&root).expect("/tmp 测试目录可建立");
        let original = root.join("backing.img");
        std::fs::write(&original, b"identity").expect("backing 文件可写");
        let target = file_identity(&original);

        let hard_link = root.join("hard-link.img");
        std::fs::hard_link(&original, &hard_link).expect("同一临时文件系统支持硬链接");
        assert!(same_file_identity(target, file_identity(&hard_link)));

        let renamed = root.join("renamed.img");
        std::fs::rename(&original, &renamed).expect("backing 可改名");
        assert!(same_file_identity(target, file_identity(&renamed)));

        let other = root.join("other.img");
        std::fs::write(&other, b"other").expect("另一文件可写");
        assert!(!same_file_identity(target, file_identity(&other)));
        assert!(!same_file_identity(target, (target.0 ^ 1, target.1)));
        std::fs::remove_dir_all(&root).expect("清理临时根");
    }

    #[test]
    fn incomplete_or_non_dm_holders_are_not_allowed_as_dm_only() {
        let dm = Holders {
            names: vec!["dm-0".to_owned(), "dm-1".to_owned()],
            complete: true,
        };
        assert_eq!(dm_holders_allow_idle(&dm), Ok(true));

        let mut incomplete = Holders {
            complete: false,
            ..dm
        };
        assert!(dm_holders_allow_idle(&incomplete).is_err());

        incomplete.complete = true;
        incomplete.names.push("md0".to_owned());
        assert_eq!(dm_holders_allow_idle(&incomplete), Ok(false));

        incomplete.names.clear();
        assert_eq!(dm_holders_allow_idle(&incomplete), Ok(false));
    }

    #[test]
    fn a_multi_device_btrfs_member_is_occupied() {
        let uuid = [0x11u8; BTRFS_UUID_SIZE];
        let fsid = [0x22u8; BTRFS_UUID_SIZE];
        let mut superblock = vec![0u8; 4096];
        superblock[BTRFS_MAGIC_AT].copy_from_slice(BTRFS_MAGIC);
        superblock[BTRFS_FSID].copy_from_slice(&fsid);
        superblock[BTRFS_NUM_DEVICES].copy_from_slice(&2u64.to_le_bytes());
        superblock[BTRFS_DEV_ITEM_DEVID].copy_from_slice(&3u64.to_le_bytes());
        superblock[BTRFS_DEV_ITEM_UUID].copy_from_slice(&uuid);
        assert_eq!(
            btrfs_facts(&superblock),
            Some(BtrfsFacts {
                devices: 2,
                member: BtrfsMember { devid: 3, uuid },
                fsid,
                sectorsize: 0,
                device_bytes_used: 0,
            })
        );

        let root = temporary_root("multi-device-member");
        let image = root.join("member.img");
        let mut bytes = vec![0u8; 0x1_0000 + 4096];
        bytes[0x1_0000..0x1_0000 + 4096].copy_from_slice(&superblock);
        std::fs::write(&image, &bytes).expect("镜像可写");
        assert_eq!(
            btrfs_membership_at(&image, 0),
            BtrfsMembers::Multi(BtrfsFacts {
                devices: 2,
                member: BtrfsMember { devid: 3, uuid },
                fsid,
                sectorsize: 0,
                device_bytes_used: 0,
            }),
            "多设备成员即便未挂载也应判为已占用"
        );
        // 镜像形态也要走同一条判定：没有 loop 绑定不代表它是空闲的。
        let empty_sysfs = root.join("empty-sysfs");
        std::fs::create_dir_all(empty_sysfs.join("block")).expect("空 sysfs 可建立");
        let swaps = root.join("swaps");
        std::fs::write(&swaps, b"Filename Type Size Used Priority\n").expect("空交换表可写");
        let Occupancy::MultiDeviceBtrfsMember { evidence } =
            image_occupancy_from(&empty_sysfs, &swaps, &image, file_identity(&image), false)
                .expect("可判定")
        else {
            panic!("多设备成员应判为成员占用");
        };
        assert!(evidence.contains(&hex(&uuid)), "{evidence}");
        assert!(evidence.contains(&hex(&fsid)), "{evidence}");

        superblock[BTRFS_NUM_DEVICES].copy_from_slice(&1u64.to_le_bytes());
        assert_eq!(btrfs_facts(&superblock).map(|facts| facts.devices), Some(1));
        bytes[0x1_0000..0x1_0000 + 4096].copy_from_slice(&superblock);
        std::fs::write(&image, &bytes).expect("镜像可写");
        assert_eq!(
            btrfs_membership_at(&image, 0),
            BtrfsMembers::Single,
            "单设备不算多设备成员"
        );
        assert!(matches!(
            image_occupancy_from(&empty_sysfs, &swaps, &image, file_identity(&image), false)
                .expect("可判定"),
            Occupancy::Idle
        ));

        std::fs::remove_dir_all(&root).expect("清理临时根");
    }

    #[test]
    fn a_btrfs_member_inside_an_image_partition_is_classified_at_its_offset() {
        let uuid = [0x33u8; BTRFS_UUID_SIZE];
        let fsid = [0x44u8; BTRFS_UUID_SIZE];
        let mut superblock = vec![0u8; 4096];
        superblock[BTRFS_MAGIC_AT].copy_from_slice(BTRFS_MAGIC);
        superblock[BTRFS_FSID].copy_from_slice(&fsid);
        superblock[BTRFS_NUM_DEVICES].copy_from_slice(&2u64.to_le_bytes());
        superblock[BTRFS_DEV_ITEM_DEVID].copy_from_slice(&2u64.to_le_bytes());
        superblock[BTRFS_DEV_ITEM_UUID].copy_from_slice(&uuid);

        let root = temporary_root("partitioned-member");
        let image = root.join("partitioned.img");
        let partition_start = 0x20_0000u64;
        let mut bytes = vec![0u8; partition_start as usize + 0x1_0000 + 4096];
        let at = partition_start as usize + 0x1_0000;
        bytes[at..at + 4096].copy_from_slice(&superblock);
        std::fs::write(&image, &bytes).expect("镜像可写");

        let Occupancy::MultiDeviceBtrfsMember { evidence } =
            btrfs_occupancy(&image, partition_start, "no btrfs member at this offset")
                .expect("可判定")
        else {
            panic!("分区起点处的多设备成员应判为成员占用");
        };
        assert!(evidence.contains(&hex(&uuid)), "{evidence}");
        assert!(evidence.contains(&hex(&fsid)), "{evidence}");
        // 同一份字节只有在分区起点处才是成员身份：从镜像起点读不到魔数。
        assert!(matches!(
            btrfs_occupancy(&image, 0, "no btrfs member at this offset").expect("可判定"),
            Occupancy::Idle
        ));

        superblock[BTRFS_NUM_DEVICES].copy_from_slice(&1u64.to_le_bytes());
        bytes[at..at + 4096].copy_from_slice(&superblock);
        std::fs::write(&image, &bytes).expect("镜像可写");
        assert!(matches!(
            btrfs_occupancy(&image, partition_start, "no btrfs member at this offset")
                .expect("可判定"),
            Occupancy::Idle
        ));

        // 偏移无法表达时是未知，不是空闲。
        assert!(matches!(
            btrfs_occupancy(&image, u64::MAX, "no btrfs member at this offset").expect("可判定"),
            Occupancy::Unknown { .. }
        ));

        std::fs::remove_dir_all(&root).expect("清理临时根");
    }

    #[test]
    fn a_single_device_btrfs_superblock_reports_a_shrink_floor() {
        let root = temporary_root("single-device-floor");
        let image = root.join("single.img");
        let mut superblock = vec![0u8; 4096];
        superblock[BTRFS_MAGIC_AT].copy_from_slice(BTRFS_MAGIC);
        superblock[BTRFS_FSID].copy_from_slice(&[0x22u8; BTRFS_UUID_SIZE]);
        superblock[BTRFS_NUM_DEVICES].copy_from_slice(&1u64.to_le_bytes());
        superblock[BTRFS_DEV_ITEM_DEVID].copy_from_slice(&1u64.to_le_bytes());
        superblock[BTRFS_DEV_ITEM_UUID].copy_from_slice(&[0x11u8; BTRFS_UUID_SIZE]);
        superblock[BTRFS_SECTORSIZE].copy_from_slice(&4096u32.to_le_bytes());
        superblock[BTRFS_DEV_ITEM_BYTES_USED].copy_from_slice(&(3u64 * 4096 + 1).to_le_bytes());
        let mut bytes = vec![0u8; 0x1_0000 + 4096];
        bytes[0x1_0000..].copy_from_slice(&superblock);
        std::fs::write(&image, &bytes).expect("镜像可写");
        assert_eq!(
            btrfs_minimum_content_bytes(&image).expect("可读"),
            Some(4 * 4096),
            "下限是本设备已分配字节数向上取整到扇区"
        );

        // 多设备成员不能单独收缩：本设备的已用字节不是文件系统的下限。
        superblock[BTRFS_NUM_DEVICES].copy_from_slice(&2u64.to_le_bytes());
        bytes[0x1_0000..].copy_from_slice(&superblock);
        std::fs::write(&image, &bytes).expect("镜像可写");
        assert_eq!(btrfs_minimum_content_bytes(&image).expect("可读"), None);

        // 不是 btrfs：没有下限可探。
        let empty = root.join("empty.img");
        std::fs::write(&empty, vec![0u8; 0x1_0000 + 4096]).expect("镜像可写");
        assert_eq!(btrfs_minimum_content_bytes(&empty).expect("可读"), None);

        // 扇区大小不是 2 的幂、或已分配字节数无法取整时不报下限。
        superblock[BTRFS_SECTORSIZE].copy_from_slice(&1000u32.to_le_bytes());
        bytes[0x1_0000..].copy_from_slice(&superblock);
        std::fs::write(&image, &bytes).expect("镜像可写");
        assert_eq!(btrfs_minimum_content_bytes(&image).expect("可读"), None);
        superblock[BTRFS_SECTORSIZE].copy_from_slice(&4096u32.to_le_bytes());
        superblock[BTRFS_DEV_ITEM_BYTES_USED].copy_from_slice(&u64::MAX.to_le_bytes());
        bytes[0x1_0000..].copy_from_slice(&superblock);
        std::fs::write(&image, &bytes).expect("镜像可写");
        assert_eq!(btrfs_minimum_content_bytes(&image).expect("可读"), None);

        std::fs::remove_dir_all(&root).expect("清理临时根");
    }

    #[test]
    fn an_incomplete_btrfs_superblock_is_unknown_not_single() {
        let root = temporary_root("incomplete-superblock");
        let image = root.join("truncated.img");
        let mut bytes = vec![0u8; 0x1_0000 + 0x100];
        bytes[0x1_0000 + BTRFS_MAGIC_AT.start..0x1_0000 + BTRFS_MAGIC_AT.end]
            .copy_from_slice(BTRFS_MAGIC);
        std::fs::write(&image, &bytes).expect("镜像可写");
        assert!(
            matches!(btrfs_membership_at(&image, 0), BtrfsMembers::Unreadable(_)),
            "魔数之后字段不全必须报未知，不能折成单设备"
        );
        let sysfs = root.join("sysfs");
        std::fs::create_dir_all(sysfs.join("block")).expect("空 sysfs 可建立");
        let swaps = root.join("swaps");
        std::fs::write(&swaps, b"Filename Type Size Used Priority\n").expect("空交换表可写");
        assert!(
            matches!(
                image_occupancy_from(&sysfs, &swaps, &image, file_identity(&image), false)
                    .expect("可判定"),
                Occupancy::Unknown { .. }
            ),
            "字段不全不能当成空闲"
        );

        // 成员数为零不是有效的 btrfs 超级块：同样按未知处理。
        let mut superblock = vec![0u8; 4096];
        superblock[BTRFS_MAGIC_AT].copy_from_slice(BTRFS_MAGIC);
        bytes.resize(0x1_0000 + 4096, 0);
        bytes[0x1_0000..0x1_0000 + 4096].copy_from_slice(&superblock);
        std::fs::write(&image, &bytes).expect("镜像可写");
        assert!(matches!(
            btrfs_membership_at(&image, 0),
            BtrfsMembers::Unreadable(_)
        ));

        std::fs::remove_dir_all(&root).expect("清理临时根");
    }

    #[test]
    fn unreadable_btrfs_backup_copies_are_unknown_not_not_btrfs() {
        let path = Path::new("image.img");
        let outcome = read_btrfs_superblock_with(path, 0, |offset, buffer| match offset {
            0x1_0000 => {
                buffer.fill(0);
                Ok(4096)
            }
            _ => Err("injected backup read failure".to_owned()),
        });
        assert!(
            outcome.is_err(),
            "第一份副本无魔数且备份副本读失败时不能证明不是 btrfs：{outcome:?}"
        );
        let members = match outcome {
            Ok(None) => BtrfsMembers::NotBtrfs,
            Ok(Some((superblock, offset))) => match btrfs_facts(&superblock) {
                Some(facts) if facts.devices > 1 => BtrfsMembers::Multi(facts),
                Some(_) => BtrfsMembers::Single,
                None => BtrfsMembers::Unreadable(format!("too short at {offset}")),
            },
            Err(why) => BtrfsMembers::Unreadable(why),
        };
        assert!(
            matches!(members, BtrfsMembers::Unreadable(_)),
            "备份副本读失败必须是 Unknown：{members:?}"
        );
    }

    #[test]
    fn an_unreadable_occupancy_source_is_unknown_not_idle() {
        let root = temporary_root("unreadable-occupancy");
        let sysfs = root.join("sysfs");
        // loop 设备目录存在，但承载文件读不出来（这里用一个目录占住该路径）。
        std::fs::create_dir_all(sysfs.join("block/loop0/loop/backing_file"))
            .expect("不可读的承载文件节点可建立");
        let image = root.join("idle.img");
        std::fs::write(&image, vec![0u8; 4096]).expect("镜像可写");
        let swaps = root.join("swaps");
        std::fs::write(&swaps, b"Filename Type Size Used Priority\n").expect("空交换表可写");
        assert!(
            matches!(
                image_occupancy_from(&sysfs, &swaps, &image, file_identity(&image), false)
                    .expect("可判定"),
                Occupancy::Unknown { .. }
            ),
            "sysfs 读失败必须是未知，不能当成空闲"
        );

        let backing = sysfs.join("block/loop0/loop/backing_file");
        std::fs::remove_dir_all(&backing).expect("移除目录占位");
        std::fs::write(
            &backing,
            root.join("deleted-backing.img")
                .to_string_lossy()
                .as_bytes(),
        )
        .expect("写入不存在的 backing 路径");
        assert!(
            matches!(
                image_occupancy_from(&sysfs, &swaps, &image, file_identity(&image), false)
                    .expect("可判定"),
                Occupancy::Unknown { .. }
            ),
            "backing_file 非空且 loop 节点打不开时不能静默跳过"
        );

        // holders 来源存在却读不出来（同样用目录占位）：未知，不是空闲。
        let block_sysfs = root.join("block-sysfs");
        std::fs::create_dir_all(block_sysfs.join("class/block/sdz1")).expect("设备节点可建立");
        std::fs::write(block_sysfs.join("class/block/sdz1/dev"), b"0:0\n").expect("rdev 属性可写");
        std::fs::write(block_sysfs.join("class/block/sdz1/holders"), b"x")
            .expect("写成普通文件使 read_dir 失败");
        let no_swaps = root.join("swaps-empty");
        std::fs::write(&no_swaps, b"Filename Type Size Used Priority\n").expect("空交换表可写");
        let target = root.join("target-device");
        std::fs::write(&target, b"not a real block node").expect("仅用于路径 stat");
        assert!(
            matches!(
                block_occupancy_from(
                    &block_sysfs,
                    &no_swaps,
                    &target,
                    0,
                    || Ok(Vec::new()),
                    || Ok(Vec::new()),
                )
                .expect("可判定"),
                Occupancy::Unknown { .. }
            ),
            "holders 读失败必须是未知，不能当成没有占用"
        );

        // 目标自己的超级块读不出来：同样是未知，不是"不是 btrfs"。
        let directory = root.join("not-a-file");
        std::fs::create_dir_all(&directory).expect("目录可建立");
        assert!(
            matches!(
                btrfs_membership_at(&directory, 0),
                BtrfsMembers::Unreadable(_)
            ),
            "打不开的目标必须报未知"
        );

        std::fs::remove_dir_all(&root).expect("清理临时根");
    }

    #[test]
    fn an_unopenable_loop_with_a_replaceable_backing_path_is_unknown_not_idle() {
        let root = temporary_root("loop-non-empty-backing");
        let sysfs = root.join("sysfs");
        let loop_node = sysfs.join("block/loop4");
        std::fs::create_dir_all(loop_node.join("loop")).expect("loop sysfs 可建立");
        let image = root.join("image.img");
        std::fs::write(&image, vec![0u8; 4096]).expect("镜像可写");
        let replacement = root.join("replacement.img");
        std::fs::write(&replacement, vec![0x55u8; 4096]).expect("替换文件可写");
        std::fs::write(
            loop_node.join("loop/backing_file"),
            replacement.to_string_lossy().as_bytes(),
        )
        .expect("替换路径可写");
        let swaps = root.join("swaps");
        std::fs::write(&swaps, b"Filename Type Size Used Priority\n").expect("空交换表可写");
        let occupancy =
            image_occupancy_with(&sysfs, &swaps, &image, file_identity(&image), false, |_| {
                Err(LoopBackingError::NodeUnopenable(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "cannot open the loop node",
                )))
            })
            .expect("占用结论以 Unknown 返回");
        assert!(
            matches!(occupancy, Occupancy::Unknown { .. }),
            "可替换的 backing 路径存在目录项替换歧义，loop 节点打不开时必须判 Unknown：{occupancy:?}"
        );
        std::fs::remove_dir_all(&root).expect("清理临时根");
    }

    #[test]
    fn a_loop_with_the_target_file_identity_is_used() {
        let root = temporary_root("loop-identity-match");
        let sysfs = root.join("sysfs");
        let loop_node = sysfs.join("block/loop7");
        std::fs::create_dir_all(loop_node.join("loop")).expect("loop 目录可建立");
        let image = root.join("image.img");
        std::fs::write(&image, vec![0u8; 4096]).expect("镜像可写");
        std::fs::write(
            loop_node.join("loop/backing_file"),
            format!("{}\n", image.display()),
        )
        .expect("backing_file 可写");
        let swaps = root.join("swaps");
        std::fs::write(&swaps, b"Filename Type Size Used Priority\n").expect("空交换表可写");

        let identity = file_identity(&image);
        let occupancy = image_occupancy_with(&sysfs, &swaps, &image, identity, false, |_| {
            Ok(LoopBacking::Identity(identity.0, identity.1))
        })
        .expect("可判定");
        let Occupancy::Used { evidence } = occupancy else {
            panic!("匹配 dev/ino 的 loop 应判为占用");
        };
        assert!(evidence.contains("loop7"), "{evidence}");

        let other = root.join("other.img");
        std::fs::write(&other, vec![0u8; 4096]).expect("另一镜像可写");
        assert!(matches!(
            image_occupancy_with(&sysfs, &swaps, &other, file_identity(&other), false, |_| {
                Ok(LoopBacking::Identity(identity.0, identity.1))
            })
            .expect("可判定"),
            Occupancy::Idle
        ));
        std::fs::remove_dir_all(&root).expect("清理临时根");
    }

    #[test]
    fn loop_kernel_identity_matches_even_when_backing_path_is_stale() {
        let root = temporary_root("loop-kernel-identity");
        let sysfs = root.join("sysfs");
        let loop_node = sysfs.join("block/loop9");
        std::fs::create_dir_all(loop_node.join("loop")).expect("loop 目录可建立");
        std::fs::create_dir_all(sysfs.join("block/sda/device")).expect("普通磁盘可建立");
        let image = root.join("image.img");
        std::fs::write(&image, vec![0u8; 4096]).expect("镜像可写");
        std::fs::write(
            loop_node.join("loop/backing_file"),
            "/deleted/or/renamed/backing.img\n",
        )
        .expect("旧 backing 路径可写");
        let swaps = root.join("swaps");
        std::fs::write(&swaps, b"Filename Type Size Used Priority\n").expect("空交换表可写");
        let identity = file_identity(&image);

        let occupancy = image_occupancy_with(&sysfs, &swaps, &image, identity, false, |_| {
            Ok(LoopBacking::Identity(identity.0, identity.1))
        })
        .expect("可判定");
        assert!(matches!(occupancy, Occupancy::Used { .. }));

        assert!(matches!(
            image_occupancy_with(&sysfs, &swaps, &image, identity, false, |_| Ok(
                LoopBacking::Identity(identity.0 ^ 1, identity.1)
            ))
            .expect("可判定"),
            Occupancy::Idle
        ));

        assert!(matches!(
            image_occupancy_with(&sysfs, &swaps, &image, identity, false, |_| {
                Err(LoopBackingError::Status(io::Error::from_raw_os_error(
                    libc::EPERM,
                )))
            })
            .expect("可判定"),
            Occupancy::Unknown { .. }
        ));
        std::fs::remove_dir_all(&root).expect("清理临时根");
    }

    #[test]
    fn loop_status_errors_return_unknown_without_consulting_sysfs() {
        let root = temporary_root("loop-status-error-no-fallback");
        let sysfs = root.join("sysfs");
        let loop_dir = sysfs.join("block/loop0/loop");
        std::fs::create_dir_all(&loop_dir).expect("loop sysfs 可建立");
        let image = root.join("image.img");
        std::fs::write(&image, vec![0u8; 4096]).expect("镜像可写");
        let swaps = root.join("swaps");
        std::fs::write(&swaps, b"Filename Type Size Used Priority\n").expect("空交换表可写");
        let identity = file_identity(&image);
        let backing_path = loop_dir.join("backing_file");

        // backing_file 缺失：若错误进入 sysfs 回退，报错原因会带 backing_file。
        for errno in [libc::EPERM, libc::ENOTTY, libc::EIO] {
            let occupancy = image_occupancy_with(&sysfs, &swaps, &image, identity, false, |_| {
                Err(LoopBackingError::Status(io::Error::from_raw_os_error(
                    errno,
                )))
            })
            .expect("占用查询本身返回 Ok");
            let Occupancy::Unknown { why } = occupancy else {
                panic!("状态 ioctl errno={errno} 失败必须返回 Unknown，不能跳过或回退");
            };
            assert!(why.contains("loop0"), "{why}");
            assert!(
                !why.contains("backing_file"),
                "状态错误不得读取 sysfs backing_file：{why}"
            );
        }

        // sysfs 明确为空也不能把状态查询失败洗成空闲。
        std::fs::write(&backing_path, b"\n").expect("空 backing_file 可写");
        assert!(matches!(
            image_occupancy_with(&sysfs, &swaps, &image, identity, false, |_| {
                Err(LoopBackingError::Status(io::Error::from_raw_os_error(
                    libc::EPERM,
                )))
            })
            .expect("可判定"),
            Occupancy::Unknown { .. }
        ));
        std::fs::remove_dir_all(&root).expect("清理临时根");
    }

    #[test]
    fn only_node_unopenable_falls_back_to_sysfs_backing_observation() {
        fn assert_clean_unknown(occ: Occupancy) -> bool {
            if let Occupancy::Unknown { why } = occ {
                return !why.contains("  ");
            }
            false
        }

        let root = temporary_root("loop-node-unopenable-fallback");
        let sysfs = root.join("sysfs");
        let loop_dir = sysfs.join("block/loop3/loop");
        std::fs::create_dir_all(&loop_dir).expect("loop sysfs 可建立");
        let image = root.join("image.img");
        std::fs::write(&image, vec![0u8; 4096]).expect("镜像可写");
        let swaps = root.join("swaps");
        std::fs::write(&swaps, b"Filename Type Size Used Priority\n").expect("空交换表可写");
        let identity = file_identity(&image);
        let backing_path = loop_dir.join("backing_file");
        let probe_unopenable = |kind: io::ErrorKind| {
            image_occupancy_with(&sysfs, &swaps, &image, identity, false, |_| {
                Err(LoopBackingError::NodeUnopenable(io::Error::new(
                    kind,
                    "cannot open the loop node",
                )))
            })
            .expect("占用结论以 Occupancy 返回")
        };

        assert!(
            assert_clean_unknown(probe_unopenable(io::ErrorKind::PermissionDenied)),
            "backing_file 读不到时节点打不开必须判 Unknown 且原因无连续空格"
        );
        std::fs::write(&backing_path, b"\n").expect("空 backing_file 可写");
        for kind in [io::ErrorKind::NotFound, io::ErrorKind::PermissionDenied] {
            assert!(
                matches!(probe_unopenable(kind), Occupancy::Idle),
                "节点打不开且 sysfs backing_file 为空时按已证未绑定跳过：{kind:?}"
            );
        }

        std::fs::write(&backing_path, image.to_string_lossy().as_bytes())
            .expect("目标 backing 可写");
        assert!(
            matches!(
                probe_unopenable(io::ErrorKind::PermissionDenied),
                Occupancy::Used { .. }
            ),
            "节点打不开但 sysfs backing 解析身份等于目标时必须判 Used"
        );

        std::fs::write(
            &backing_path,
            root.join("missing.img").to_string_lossy().as_bytes(),
        )
        .expect("缺失 backing 路径可写");
        assert!(assert_clean_unknown(probe_unopenable(
            io::ErrorKind::PermissionDenied
        )));
        let other = root.join("other.img");
        std::fs::write(&other, vec![0u8; 4096]).expect("另一文件可写");
        std::fs::write(&backing_path, other.to_string_lossy().as_bytes()).expect("另一路径可写");
        assert!(
            assert_clean_unknown(probe_unopenable(io::ErrorKind::PermissionDenied)),
            "当前用户可操纵目录链内路径不同身份不能排除该 loop"
        );

        std::fs::remove_file(&backing_path).expect("删除 backing_file");
        assert!(matches!(
            image_occupancy_with(&sysfs, &swaps, &image, identity, false, |_| {
                Ok(LoopBacking::Unbound)
            })
            .expect("ENXIO 可判定"),
            Occupancy::Idle
        ));
        std::fs::write(&backing_path, other.to_string_lossy().as_bytes())
            .expect("非空 backing_file 可写");
        assert!(matches!(
            image_occupancy_with(&sysfs, &swaps, &image, identity, false, |_| {
                Ok(LoopBacking::Unbound)
            })
            .expect("ENXIO 可判定"),
            Occupancy::Idle
        ));
        std::fs::remove_dir_all(&root).expect("清理临时根");
    }

    #[test]
    fn an_unopenable_loop_backing_symlink_is_never_followed_to_another_inode() {
        let root = temporary_root("loop-backing-symlink-leaf");
        let sysfs = root.join("sysfs");
        let loop_dir = sysfs.join("block/loop8/loop");
        std::fs::create_dir_all(&loop_dir).expect("loop sysfs 可建立");
        let image = root.join("image.img");
        std::fs::write(&image, vec![0u8; 4096]).expect("目标镜像可写");
        let other = root.join("other.img");
        std::fs::write(&other, vec![0x55u8; 4096]).expect("另一文件可写");
        let link = root.join("backing-link.img");
        std::os::unix::fs::symlink(&other, &link).expect("建立指向另一文件的符号链接");
        std::fs::write(
            loop_dir.join("backing_file"),
            link.to_string_lossy().as_bytes(),
        )
        .expect("写入符号链接路径");
        let swaps = root.join("swaps");
        std::fs::write(&swaps, b"Filename Type Size Used Priority\n").expect("空交换表可写");

        // O_NOFOLLOW 拒绝打开末段符号链接：绝不能解析到被链接的 inode 再按不同身份排除 loop。
        assert!(matches!(
            observe_backing_path_identity(&link),
            UnopenableLoopBacking::IdentityUnresolved
        ));
        assert!(matches!(
            image_occupancy_with(&sysfs, &swaps, &image, file_identity(&image), false, |_| {
                Err(LoopBackingError::NodeUnopenable(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "cannot open the loop node",
                )))
            })
            .expect("可判定"),
            Occupancy::Unknown { .. }
        ));
        std::fs::remove_dir_all(&root).expect("清理临时根");
    }

    #[test]
    fn backing_path_identity_opens_regular_file_and_rechecks_path_identity() {
        let root = temporary_root("loop-backing-handle-identity");
        let file = root.join("backing.img");
        std::fs::write(&file, vec![0u8; 4096]).expect("backing 文件可写");
        let meta = std::fs::metadata(&file).expect("metadata 可读");
        assert_eq!(
            observe_backing_path_identity(&file),
            UnopenableLoopBacking::IdentityResolved {
                dev: meta.dev(),
                ino: meta.ino(),
                replaceable: PathReplaceability::Replaceable,
            }
        );
        assert_eq!(
            path_chain_manipulability(&file),
            PathReplaceability::Replaceable,
            "测试临时目录属于当前 euid，祖先目录链必须判为可操纵"
        );
        assert!(matches!(
            observe_backing_path_identity(std::path::Path::new("relative-backing.img")),
            UnopenableLoopBacking::IdentityUnresolved
        ));
        std::fs::remove_dir_all(&root).expect("清理临时根");
    }

    #[test]
    fn fifo_backing_path_opens_nonblocking_and_is_rejected() {
        let root = temporary_root("loop-backing-fifo");
        let fifo = root.join("backing.fifo");
        let c_path = CString::new(fifo.as_os_str().as_bytes()).expect("路径无 NUL");
        assert_eq!(
            unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) },
            0,
            "建立测试 FIFO"
        );

        let writer_fifo = fifo.clone();
        let writer = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(150));
            let cp = CString::new(writer_fifo.as_os_str().as_bytes()).expect("路径无 NUL");
            unsafe {
                let fd = libc::open(cp.as_ptr(), libc::O_WRONLY | libc::O_NONBLOCK);
                if fd >= 0 {
                    libc::close(fd);
                }
            }
        });
        let start = std::time::Instant::now();
        let obs = observe_backing_path_identity(&fifo);
        let elapsed = start.elapsed();
        writer.join().expect("写端线程退出");

        assert_eq!(
            obs,
            UnopenableLoopBacking::IdentityUnresolved,
            "FIFO 不是 loop 正常 backing 类型，必须映射为身份无法确认"
        );
        assert!(
            elapsed < std::time::Duration::from_millis(120),
            "带 O_NONBLOCK 打开 FIFO 不得阻塞等待写端，实际耗时 {elapsed:?}"
        );
        std::fs::remove_dir_all(&root).expect("清理临时根");
    }

    #[test]
    fn unopenable_loop_with_nonreplaceable_different_backing_is_skipped_to_idle() {
        use std::cell::Cell;

        let root = temporary_root("loop-nonreplaceable-skip");
        let sysfs = root.join("sysfs");
        std::fs::create_dir_all(sysfs.join("block/loop9/loop")).expect("loop sysfs 目录可建");
        let image = root.join("image.img");
        std::fs::write(&image, vec![0u8; 4096]).expect("目标镜像可写");
        let other = root.join("system-backing.img");
        std::fs::write(&other, vec![0x33u8; 4096]).expect("系统 backing 可写");
        let other_meta = std::fs::metadata(&other).expect("其它文件 metadata");
        let swaps = root.join("swaps");
        std::fs::write(&swaps, b"Filename Type Size Used Priority\n").expect("空交换表可写");

        let probe_with_replaceability = |replaceable| {
            let observe_calls = Cell::new(0usize);
            let occupancy = image_occupancy_source(
                &sysfs,
                &swaps,
                OccupancySource::Path(&image),
                file_identity(&image),
                false,
                |_| {
                    Err(LoopBackingError::NodeUnopenable(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        "cannot open loop node",
                    )))
                },
                |_| {
                    observe_calls.set(observe_calls.get() + 1);
                    UnopenableLoopBacking::IdentityResolved {
                        dev: other_meta.dev(),
                        ino: other_meta.ino(),
                        replaceable,
                    }
                },
            )
            .expect("占用探测返回 Ok");
            assert_eq!(
                observe_calls.get(),
                1,
                "测试必须真实枚举到 loop9 并调用一次回退观测，否则是空测"
            );
            occupancy
        };

        let idle_case = probe_with_replaceability(PathReplaceability::NonReplaceable);
        assert!(
            matches!(idle_case, Occupancy::Idle),
            "不可操纵的不同 backing 身份必须驱动跳过臂并把无关目标判为 Idle，实际 {idle_case:?}"
        );
        let unknown_case = probe_with_replaceability(PathReplaceability::Replaceable);
        assert!(
            matches!(unknown_case, Occupancy::Unknown { .. }),
            "同一 loop 现场仅改为路径可替换时必须判 Unknown，证明上一条 Idle 来自跳过臂而非空循环"
        );
        std::fs::remove_dir_all(&root).expect("清理临时根");
    }

    #[test]
    fn block_holders_follow_rdev_not_the_dev_path_name() {
        let root = temporary_root("block-rdev-holders");
        let sysfs = root.join("sysfs");
        let device = sysfs.join("devices/sda1");
        std::fs::create_dir_all(device.join("holders/md0")).expect("rdev 节点 holders 可建立");
        std::fs::create_dir_all(sysfs.join("dev/block")).expect("dev/block 可建立");
        std::fs::create_dir_all(sysfs.join("class/block")).expect("class/block 可建立");
        std::os::unix::fs::symlink("../../devices/sda1", sysfs.join("dev/block/8:17"))
            .expect("rdev 符号链接可建立");
        std::os::unix::fs::symlink("../../devices/sda1", sysfs.join("class/block/sda1"))
            .expect("class 符号链接可建立");
        let misleading = sysfs.join("class/block/sdz1");
        std::fs::create_dir_all(&misleading).expect("路径名节点可建立");
        let swaps = root.join("swaps");
        std::fs::write(&swaps, b"Filename Type Size Used Priority\n").expect("空 swap 表");
        let occupancy = block_occupancy_from(
            &sysfs,
            &swaps,
            Path::new("/dev/sdz1"),
            8 << 8 | 17,
            || Ok(Vec::new()),
            || Ok(Vec::new()),
        )
        .expect("可判定");
        assert!(
            matches!(occupancy, Occupancy::Used { .. }),
            "md holders 必须保留普通 Used，不能当成 DM；且必须从 rdev 节点读取"
        );
        std::fs::remove_dir_all(&root).expect("清理临时根");
    }

    #[test]
    fn only_a_complete_dm_only_holder_set_is_structured_dm_occupancy() {
        let root = temporary_root("block-dm-holder");
        let sysfs = root.join("sysfs");
        let device = sysfs.join("devices/sda1");
        std::fs::create_dir_all(device.join("holders/dm-0")).expect("dm holder 可建立");
        std::fs::create_dir_all(sysfs.join("dev/block")).expect("dev/block 可建立");
        std::os::unix::fs::symlink("../../devices/sda1", sysfs.join("dev/block/8:17"))
            .expect("rdev 符号链接可建立");
        let swaps = root.join("swaps");
        std::fs::write(&swaps, b"Filename Type Size Used Priority\n").expect("空 swap 表");
        let probe = || {
            block_occupancy_from(
                &sysfs,
                &swaps,
                Path::new("/dev/sda1"),
                8 << 8 | 17,
                || Ok(Vec::new()),
                || Ok(Vec::new()),
            )
            .expect("可判定")
        };
        assert!(
            matches!(probe(), Occupancy::UsedByDeviceMapper { .. }),
            "完整的 dm-only holders 应给出结构化类别"
        );

        std::fs::create_dir_all(device.join("holders/md0")).expect("混合 holder 可建立");
        assert!(
            matches!(probe(), Occupancy::Used { .. }),
            "dm 与 md 混合时不得声称 DM-only"
        );
        std::fs::remove_dir_all(&root).expect("清理临时根");
    }

    #[test]
    fn whole_disk_mountinfo_matches_device_numbers_across_namespaces() {
        let target = 8 << 8; // 8:0，libc major/minor 可直接还原。
        let own = || Ok(vec![((8, 1), PathBuf::from("/mnt/partition-only"))]);
        let other = || {
            Ok(vec![(
                Some(4242),
                vec![((8, 0), PathBuf::from("/mnt/old-mount"))],
            )])
        };
        let Some(Occupancy::Mounted { evidence }) =
            mountinfo_occupancy(target, own, other).expect("命名空间可读")
        else {
            panic!("other namespace 中同一整盘 dev 必须判为占用");
        };
        assert!(evidence.contains("/mnt/old-mount"), "{evidence}");
        assert!(evidence.contains("pid 4242"), "{evidence}");
        assert!(evidence.contains("another mount namespace"), "{evidence}");

        let Some(Occupancy::Mounted { evidence }) = mountinfo_occupancy(
            target,
            || Ok(vec![((8, 0), PathBuf::from("/mnt/here"))]),
            || Ok(Vec::new()),
        )
        .expect("own 可读") else {
            panic!("own namespace 中同一整盘 dev 必须判为占用");
        };
        assert!(evidence.contains("/mnt/here"), "{evidence}");

        assert!(
            mountinfo_occupancy(
                target,
                || Ok(Vec::new()),
                || Err(PlatformError::io(
                    Path::new("/proc/777/mountinfo"),
                    io::Error::from(io::ErrorKind::PermissionDenied),
                )),
            )
            .is_err(),
            "other namespace 枚举失败必须上抛，由整盘判定转 Unknown"
        );
        let unrelated = mountinfo_occupancy(target, own, || {
            Ok(vec![(
                Some(4242),
                vec![((8, 17), PathBuf::from("/mnt/unrelated"))],
            )])
        })
        .expect("命名空间可读");
        assert_eq!(unrelated, None, "不相关 dev 不得终止后续占用检查");
    }

    #[test]
    fn whole_disk_namespace_failure_is_unknown_and_unrelated_dev_continues_to_holders() {
        let root = temporary_root("block-namespace-rdev");
        let sysfs = root.join("sysfs");
        std::fs::create_dir_all(sysfs.join("block")).expect("空 sysfs 可建立");
        std::fs::create_dir_all(sysfs.join("devices/sda/holders/md0"))
            .expect("设备 holders 可建立");
        std::fs::create_dir_all(sysfs.join("dev/block")).expect("dev/block 可建立");
        std::os::unix::fs::symlink("../../devices/sda", sysfs.join("dev/block/8:0"))
            .expect("rdev 链接可建立");
        let target = root.join("whole-disk");
        std::fs::write(&target, b"target").expect("目标文件可写");
        let swaps = root.join("swaps");
        std::fs::write(
            &swaps,
            format!(
                "Filename Type Size Used Priority\n{} file 4096 0 -2\n",
                target.display()
            ),
        )
        .expect("swap 表可写");

        assert!(
            matches!(
                block_occupancy_from(
                    &sysfs,
                    &swaps,
                    &target,
                    8 << 8,
                    || Ok(Vec::new()),
                    || Err(PlatformError::io(
                        Path::new("/proc"),
                        io::Error::from(io::ErrorKind::PermissionDenied),
                    )),
                )
                .expect("占用结论以 Unknown 返回"),
                Occupancy::Unknown { .. }
            ),
            "other mountinfo 读取失败不能跳过并继续判空闲"
        );

        assert!(
            matches!(
                block_occupancy_from(
                    &sysfs,
                    &swaps,
                    &target,
                    8 << 8,
                    || Ok(Vec::new()),
                    || Ok(vec![(
                        Some(7),
                        vec![((8, 17), PathBuf::from("/mnt/unrelated"))]
                    )]),
                )
                .expect("占用结论可判定"),
                Occupancy::Used { .. }
            ),
            "不相关命名空间挂载应继续检查后续占用来源，并由相同设备号的 holder 命中"
        );
        std::fs::remove_dir_all(&root).expect("清理临时根");
    }

    #[test]
    fn image_swap_entries_and_unreadable_swap_table_are_not_idle() {
        let root = temporary_root("image-swap");
        let sysfs = root.join("sysfs");
        std::fs::create_dir_all(sysfs.join("block")).expect("空 sysfs 可建立");
        let image = root.join("swap.img");
        std::fs::write(&image, vec![0u8; 4096]).expect("镜像可写");
        let swaps = root.join("swaps");
        std::fs::write(
            &swaps,
            format!(
                "Filename Type Size Used Priority\n{} file 4096 0 -2\n",
                image.display()
            ),
        )
        .expect("镜像 swap 表可写");
        assert!(matches!(
            image_occupancy_from(&sysfs, &swaps, &image, file_identity(&image), false)
                .expect("可判定"),
            Occupancy::Used { .. }
        ));

        let missing = root.join("missing-swaps");
        assert!(matches!(
            image_occupancy_from(&sysfs, &missing, &image, file_identity(&image), false)
                .expect("可判定"),
            Occupancy::Unknown { .. }
        ));

        let missing_source = root.join("deleted-swap.img");
        std::fs::write(
            &swaps,
            format!(
                "Filename Type Size Used Priority\n{} file 4096 0 -2\n",
                missing_source.display()
            ),
        )
        .expect("失效来源 swap 表可写");
        assert!(
            matches!(
                image_occupancy_from(&sysfs, &swaps, &image, file_identity(&image), false)
                    .expect("可判定"),
                Occupancy::Unknown { .. }
            ),
            "swap 来源无法 stat 时不能按不同来源继续"
        );
        std::fs::remove_dir_all(&root).expect("清理临时根");
    }

    #[test]
    fn an_unreadable_proc_occupancy_source_is_unknown_not_idle() {
        let root = temporary_root("unreadable-procfs");
        let sysfs = root.join("sysfs");
        std::fs::create_dir_all(sysfs.join("block")).expect("空 sysfs 可建立");
        let missing_swaps = root.join("no-swaps");
        assert!(
            matches!(
                block_occupancy_from(
                    &sysfs,
                    &missing_swaps,
                    std::path::Path::new("/dev/sdz1"),
                    0,
                    || Err(PlatformError::io(
                        Path::new("/proc/self/mountinfo"),
                        io::Error::from(io::ErrorKind::PermissionDenied),
                    )),
                    || Ok(Vec::new()),
                )
                .expect("可判定"),
                Occupancy::Unknown { .. }
            ),
            "mountinfo 读不出时必须是未知，不能当成空闲"
        );

        // mountinfo 可读但没有命中，交换表读不出：同样是未知。
        assert!(
            matches!(
                block_occupancy_from(
                    &sysfs,
                    &missing_swaps,
                    std::path::Path::new("/dev/sdz1"),
                    0,
                    || Ok(Vec::new()),
                    || Ok(Vec::new()),
                )
                .expect("可判定"),
                Occupancy::Unknown { .. }
            ),
            "交换表读不出时必须是未知，不能当成没有占用"
        );

        std::fs::remove_dir_all(&root).expect("清理临时根");
    }

    #[test]
    fn block_occupancy_uses_mountinfo_rdev_and_partition_swap_type() {
        let root = temporary_root("block-mountinfo-only");
        let sysfs = root.join("sysfs");
        std::fs::create_dir_all(sysfs.join("devices/sda/holders")).expect("holders 目录可建");
        std::fs::create_dir_all(sysfs.join("dev/block")).expect("dev/block 可建");
        std::os::unix::fs::symlink("../../devices/sda", sysfs.join("dev/block/8:0"))
            .expect("8:0 rdev 链接可建");
        let target = root.join("disk-node");
        std::fs::write(&target, vec![0u8; 4096]).expect("目标内容文件可写");
        let swaps = root.join("swaps");
        std::fs::write(&swaps, b"Filename Type Size Used Priority\n").expect("空 swap 表可写");

        // mountinfo 来源是容器内不存在的 /dev/vda（253:0）：不影响目标 8:0 的判定。
        let own = || {
            Ok(vec![
                ((253, 0), PathBuf::from("/mnt/other-vda")),
                ((8, 0), PathBuf::from("/mnt/target-mount")),
            ])
        };
        let mounted = block_occupancy_from(&sysfs, &swaps, &target, 8 << 8, own, || Ok(Vec::new()))
            .expect("可判定");
        assert!(
            matches!(mounted, Occupancy::Mounted { ref evidence } if evidence.contains("/mnt/target-mount")),
            "mountinfo 中目标 8:0 命中必须判 Mounted：{mounted:?}"
        );

        // mountinfo 无目标设备号且 swap 为空：sysfs holders 为空，落到 Idle。
        assert!(matches!(
            block_occupancy_from(
                &sysfs,
                &swaps,
                &target,
                8 << 8,
                || Ok(Vec::new()),
                || Ok(Vec::new()),
            )
            .expect("可判定"),
            Occupancy::Idle
        ));

        // Type=partition 的来源路径上是普通文件：内核类型与源形态矛盾，判 Unknown。
        let fake_partition = root.join("regular-swap-source");
        std::fs::write(&fake_partition, b"not a block device").expect("普通文件可写");
        std::fs::write(
            &swaps,
            format!(
                "Filename Type Size Used Priority\n{} partition 4096 0 -2\n",
                fake_partition.display()
            ),
        )
        .expect("swap 表可写");
        assert!(matches!(
            block_occupancy_from(
                &sysfs,
                &swaps,
                &target,
                8 << 8,
                || Ok(Vec::new()),
                || Ok(Vec::new()),
            )
            .expect("矛盾结论以 Unknown 表达"),
            Occupancy::Unknown { .. }
        ));
        std::fs::remove_dir_all(&root).expect("清理临时根");
    }
    fn sysfs_partition_fixture(
        name: &str,
        holder: Option<&str>,
        holders_is_file: bool,
    ) -> (PathBuf, PathBuf, PathBuf, PathBuf) {
        let root = temporary_root(name);
        let proc = root.join("proc/partitions");
        std::fs::create_dir_all(proc.parent().expect("proc 根")).expect("proc 根可建");
        std::fs::write(
            &proc,
            "major minor  #blocks  name\n\n 8 0 10000 sda\n 8 1 4096 sda1\n",
        )
        .expect("proc 表可写");
        let disk_dir = root.join("sys/class/block/sda");
        let part_dir = disk_dir.join("sda1");
        std::fs::create_dir_all(&part_dir).expect("分区 sysfs 目录可建");
        std::fs::write(disk_dir.join("dev"), "8:0\n").expect("整盘 dev 可写");
        std::fs::write(part_dir.join("dev"), "8:1\n").expect("分区 dev 可写");
        std::fs::write(part_dir.join("partition"), "1\n").expect("分区号可写");
        std::fs::write(part_dir.join("start"), "2048\n").expect("分区起点可写");
        std::fs::write(part_dir.join("size"), "4096\n").expect("分区长度可写");
        if holders_is_file {
            std::fs::write(part_dir.join("holders"), "not a directory").expect("坏 holders 可写");
        } else {
            std::fs::create_dir_all(part_dir.join("holders")).expect("holders 目录可建");
            if let Some(holder) = holder {
                std::fs::create_dir_all(part_dir.join("holders").join(holder))
                    .expect("holder 目录可建");
            }
        }
        let disk = root.join("disk.img");
        std::fs::write(&disk, vec![0u8; 1 << 20]).expect("目标文件可写");
        (root, proc, disk_dir, disk)
    }

    #[test]
    fn partition_occupancy_reads_sysfs_holders_without_a_device_node() {
        let (root, proc, disk_dir, disk) =
            sysfs_partition_fixture("sysfs-part-dm", Some("dm-0"), false);
        let disk_file = File::open(&disk).expect("整盘可打开");
        assert!(matches!(
            partition_occupancy_in(&proc, &disk, &disk_file, &disk_dir, 1)
                .expect("有 holder 应给结论"),
            Occupancy::UsedByDeviceMapper { .. }
        ));
        drop(disk_file);
        std::fs::remove_dir_all(&root).expect("清理临时根");

        let (root, proc, disk_dir, disk) =
            sysfs_partition_fixture("sysfs-part-md", Some("md0"), false);
        let disk_file = File::open(&disk).expect("整盘可打开");
        let Occupancy::Used { evidence } =
            partition_occupancy_in(&proc, &disk, &disk_file, &disk_dir, 1)
                .expect("md holder 应拒绝")
        else {
            panic!("非 dm holder 必须报告 Used");
        };
        assert!(evidence.contains("md0"), "{evidence}");
        drop(disk_file);
        std::fs::remove_dir_all(&root).expect("清理临时根");

        let (root, proc, disk_dir, disk) =
            sysfs_partition_fixture("sysfs-part-unreadable", None, true);
        let disk_file = File::open(&disk).expect("整盘可打开");
        assert!(
            matches!(
                partition_occupancy_in(&proc, &disk, &disk_file, &disk_dir, 1)
                    .expect("读不出应给 Unknown"),
                Occupancy::Unknown { .. }
            ),
            "holders 读不出不得折叠成空闲"
        );
        drop(disk_file);
        std::fs::remove_dir_all(&root).expect("清理临时根");

        let (root, proc, disk_dir, disk) = sysfs_partition_fixture("sysfs-part-idle", None, false);
        let disk_file = File::open(&disk).expect("整盘可打开");
        assert!(matches!(
            partition_occupancy_in(&proc, &disk, &disk_file, &disk_dir, 1)
                .expect("无 holder 且非 btrfs"),
            Occupancy::Idle
        ));
        assert!(
            matches!(
                partition_occupancy_in(&proc, &disk, &disk_file, &disk_dir, 9)
                    .expect("无此分区应给 Unknown"),
                Occupancy::Unknown { .. }
            ),
            "内核拓扑没有该分区时不得假装空闲"
        );
        drop(disk_file);
        std::fs::remove_dir_all(&root).expect("清理临时根");
    }

    #[test]
    fn btrfs_probe_reads_the_opened_file_not_a_replaced_path() {
        let root = temporary_root("btrfs-open-fd-identity");
        let path = root.join("disk-node");
        let mut bytes = vec![0u8; 0x1_0000 + 4096];
        let mut superblock = vec![0u8; 4096];
        superblock[BTRFS_MAGIC_AT].copy_from_slice(BTRFS_MAGIC);
        superblock[BTRFS_FSID].copy_from_slice(&[0x77u8; BTRFS_UUID_SIZE]);
        superblock[BTRFS_NUM_DEVICES].copy_from_slice(&2u64.to_le_bytes());
        superblock[BTRFS_DEV_ITEM_DEVID].copy_from_slice(&7u64.to_le_bytes());
        superblock[BTRFS_DEV_ITEM_UUID].copy_from_slice(&[0x88u8; BTRFS_UUID_SIZE]);
        bytes[0x1_0000..0x1_0000 + 4096].copy_from_slice(&superblock);
        std::fs::write(&path, &bytes).expect("写入含多设备 btrfs 超块的文件 A");

        let opened_a = File::open(&path).expect("文件 A 可打开");
        let moved = root.join("moved-a.img");
        std::fs::rename(&path, &moved).expect("移走文件 A");
        std::fs::write(&path, vec![0u8; 0x1_0000 + 4096]).expect("原路径写入全零文件 B");

        let from_fd = btrfs_occupancy_from_source(
            OccupancySource::File {
                file: &opened_a,
                label: &path,
            },
            0,
            "fd probe",
        )
        .expect("fd 探测可判定");
        assert!(
            matches!(from_fd, Occupancy::MultiDeviceBtrfsMember { ref evidence } if evidence.contains("(device 7)")),
            "已打开 fd 必须读到原对象 A 的多设备超块：{from_fd:?}"
        );
        assert!(
            matches!(
                btrfs_occupancy(&path, 0, "path probe").expect("路径探测可判定"),
                Occupancy::Idle
            ),
            "原路径重开读到的是新文件 B（全零非 btrfs），证明路径与 fd 确实分离"
        );
        std::fs::remove_dir_all(&root).expect("清理临时根");
    }
}
