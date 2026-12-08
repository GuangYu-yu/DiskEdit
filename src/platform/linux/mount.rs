//! mount 角色：挂载与 swap 事实、内核分区视图与临时块设备视图。
//!
//! 本模块只处理"内核怎么看这块存储"；挂载文本的解析口径在 [`super::procfs`]，
//! 块设备能力探测在 [`super::blkdev`]。

use std::fs::OpenOptions;
use std::io;
use std::os::unix::fs::{FileTypeExt, MetadataExt, OpenOptionsExt};
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::process::Command;

use diskedit_core::fingerprint::Fingerprint;
use diskedit_core::fs::LOSETUP_STEP;

use super::LinuxPlatform;
use super::blkdev::{block_identity, block_view_writable};
use super::procfs::{other_mountinfo, own_mountinfo, unescape_mount};
use super::target::file_fingerprint;
use super::tools;
use crate::platform::{
    LoopBinding, MountControl, MountFacts, PartitionMount, PlatformError, PlatformResult, TargetIo,
    TargetKind, unix,
};

impl MountControl for LinuxPlatform {
    fn filesystem_ready(&self, path: &Path) -> bool {
        match self.path_kind(path) {
            TargetKind::File => true,
            TargetKind::BlockDevice => block_view_writable(path),
            TargetKind::Other => false,
        }
    }

    fn mount_facts(&self, path: &Path) -> PlatformResult<MountFacts> {
        mount_facts(path)
    }

    fn partition_mount(&self, disk: &Path, partition: u32) -> PlatformResult<PartitionMount> {
        partition_mount(disk, partition)
    }

    fn swap_active(&self, disk: &Path, partition: u32) -> PlatformResult<bool> {
        swap_active(disk, partition)
    }

    fn resize_partition_live(
        &self,
        disk: &Path,
        partition: u32,
        start_bytes: u64,
        len_bytes: u64,
        expected: Fingerprint,
    ) -> PlatformResult<()> {
        resize_partition_live(disk, partition, start_bytes, len_bytes, expected)
    }

    fn bind_loop(&self, path: &Path, offset: u64, len: u64) -> PlatformResult<LoopBinding> {
        let executable = tools::locate(LOSETUP_STEP.program).ok_or_else(|| {
            PlatformError::not_applicable(tools::locate_failure(LOSETUP_STEP.program))
        })?;
        let mut command = Command::new(executable);
        command
            .arg("--find")
            .arg("--show")
            .arg("--offset")
            .arg(offset.to_string())
            .arg("--sizelimit")
            .arg(len.to_string())
            .arg(path);
        unix::process::lock_environment(&mut command);
        let output = command
            .output()
            .map_err(|error| PlatformError::io(path, error))?;
        if !output.status.success() {
            return Err(PlatformError::not_applicable(format!(
                "cannot bind a block-device view for {}: {}",
                path.display(),
                String::from_utf8_lossy(&output.stderr).trim()
            )));
        }
        let reported = String::from_utf8_lossy(&output.stdout).trim().to_owned();
        if reported.is_empty() {
            return Err(PlatformError::parse("losetup reported no device"));
        }
        let device = unix::process::validate_loop_device(&reported)
            .ok_or_else(|| PlatformError::parse("losetup reported an unexpected device path"))?;
        Ok(LoopBinding::new(device))
    }

    fn partition_device(&self, disk: &Path, number: u32) -> PlatformResult<PathBuf> {
        let name = disk
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or_else(|| PlatformError::parse("block device path has no name"))?;
        let candidate = if name.ends_with(|ch: char| ch.is_ascii_digit()) {
            disk.with_file_name(format!("{name}p{number}"))
        } else {
            disk.with_file_name(format!("{name}{number}"))
        };
        if candidate.exists() {
            Ok(candidate)
        } else {
            Err(PlatformError::not_applicable(format!(
                "partition {number} of {} has no device node",
                disk.display()
            )))
        }
    }
}

impl Drop for LoopBinding {
    fn drop(&mut self) {
        let mut command = match tools::locate(LOSETUP_STEP.program) {
            Some(path) => Command::new(path),
            None => Command::new(tools::executable(LOSETUP_STEP.program)),
        };
        unix::process::lock_environment(&mut command);
        drop(command.arg("--detach").arg(&self.device).output());
    }
}

/// 把一个路径反查成挂载事实：挂载点必须唯一，挂载源必须是分区，且能映射到单块整盘。
fn mount_facts(path: &Path) -> PlatformResult<MountFacts> {
    let mounts = std::fs::read_to_string("/proc/self/mounts")
        .map_err(|error| PlatformError::io(Path::new("/proc/self/mounts"), error))?;
    let wanted = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let mut sources: Vec<String> = mounts
        .lines()
        .filter_map(|line| {
            let mut fields = line.split_whitespace();
            let source = fields.next()?;
            let target = fields.next()?;
            (Path::new(&unescape_mount(target)) == wanted.as_path()).then(|| unescape_mount(source))
        })
        .collect();
    match sources.len() {
        0 => return Ok(MountFacts::NotMounted),
        1 => {}
        _ => return Ok(MountFacts::Ambiguous),
    }
    let source = PathBuf::from(sources.remove(0));
    let device = std::fs::canonicalize(&source).unwrap_or(source);
    let metadata = match std::fs::metadata(&device) {
        Ok(metadata) => metadata,
        Err(error) => {
            return Ok(MountFacts::Unmapped {
                why: PlatformError::io(&device, error).to_string(),
            });
        }
    };
    if !metadata.file_type().is_block_device() {
        return Ok(MountFacts::NotPartition { device });
    }
    let Some(name) = device.file_name().and_then(|name| name.to_str()) else {
        return Ok(MountFacts::Unmapped {
            why: "the mounted block device has no name".to_owned(),
        });
    };
    let node = Path::new("/sys/class/block").join(name);
    let number = match std::fs::read_to_string(node.join("partition")) {
        Ok(text) => match text.trim().parse::<u32>() {
            Ok(number) => number,
            Err(_) => {
                return Ok(MountFacts::Unmapped {
                    why: format!("{name} declares an unreadable partition number"),
                });
            }
        },
        Err(_) => return Ok(MountFacts::NotPartition { device }),
    };
    let Some(disk_name) = std::fs::read_link(&node)
        .ok()
        .and_then(|target| {
            target
                .parent()
                .and_then(|parent| parent.file_name())
                .map(|n| n.to_owned())
        })
        .and_then(|name| name.to_str().map(str::to_owned))
    else {
        return Ok(MountFacts::Unmapped {
            why: format!("cannot resolve the whole disk that {name} belongs to"),
        });
    };
    Ok(MountFacts::Mounted {
        mount_point: wanted,
        device,
        disk: Path::new("/dev").join(disk_name),
        partition: number,
    })
}

/// 目标分区的设备号（major, minor）；设备节点不存在时按"不适用"返回。
fn partition_dev_no(disk: &Path, partition: u32) -> PlatformResult<(u64, u64)> {
    let node = LinuxPlatform.partition_device(disk, partition)?;
    let metadata = std::fs::metadata(&node).map_err(|error| PlatformError::io(&node, error))?;
    let rdev = metadata.rdev();
    Ok((u64::from(libc::major(rdev)), u64::from(libc::minor(rdev))))
}

/// 分区在全部可读挂载命名空间里的使用情况。
fn partition_mount(disk: &Path, partition: u32) -> PlatformResult<PartitionMount> {
    let target = partition_dev_no(disk, partition)?;
    let own: Vec<PathBuf> = own_mountinfo()?
        .into_iter()
        .filter(|(dev, _)| *dev == target)
        .map(|(_, mount_point)| mount_point)
        .collect();
    match own.len() {
        1 => {
            return Ok(PartitionMount::Here {
                mount_point: own.into_iter().next().expect("长度为一"),
            });
        }
        n if n > 1 => return Ok(PartitionMount::Ambiguous),
        _ => {}
    }
    for (pid, entries) in other_mountinfo()? {
        if let Some((_, mount_point)) = entries.into_iter().find(|(dev, _)| *dev == target) {
            return Ok(PartitionMount::Elsewhere { mount_point, pid });
        }
    }
    Ok(PartitionMount::NotMounted)
}

/// 分区是否是活动 swap 区域；读不出的条目按环境故障上抛，不折叠成"没有"。
fn swap_active(disk: &Path, partition: u32) -> PlatformResult<bool> {
    let target = partition_dev_no(disk, partition)?;
    let text = std::fs::read_to_string("/proc/swaps")
        .map_err(|error| PlatformError::io(Path::new("/proc/swaps"), error))?;
    for line in text.lines().skip(1) {
        let Some(source) = line.split_whitespace().next() else {
            continue;
        };
        let metadata = std::fs::metadata(source).map_err(|error| {
            PlatformError::io(
                Path::new(source),
                io::Error::new(
                    error.kind(),
                    format!("cannot resolve the /proc/swaps entry {source}: {error}"),
                ),
            )
        })?;
        let rdev = metadata.rdev();
        if (u64::from(libc::major(rdev)), u64::from(libc::minor(rdev))) == target {
            return Ok(true);
        }
    }
    Ok(false)
}

/// `blkpg_ioctl_arg` 里的 `blkpg_partition`。
#[repr(C)]
struct BlkpgPartition {
    start: i64,
    length: i64,
    pno: i32,
    devname: [libc::c_char; 64],
    volname: [libc::c_char; 64],
}

/// `BLKPG` 的 ioctl 参数头。
#[repr(C)]
struct BlkpgIoctlArg {
    op: i32,
    flags: i32,
    datalen: i32,
    data: *mut libc::c_void,
}

/// 让内核按新起点与长度调整一个已存在的分区。
fn resize_partition_live(
    disk: &Path,
    partition: u32,
    start_bytes: u64,
    len_bytes: u64,
    expected: Fingerprint,
) -> PlatformResult<()> {
    const BLKPG: libc::Ioctl = 0x1269;
    const BLKPG_RESIZE_PARTITION: i32 = 3;
    let start = i64::try_from(start_bytes).map_err(|_| {
        PlatformError::not_applicable("the partition start exceeds the ioctl range")
    })?;
    let length = i64::try_from(len_bytes).map_err(|_| {
        PlatformError::not_applicable("the partition length exceeds the ioctl range")
    })?;
    let pno = i32::try_from(partition).map_err(|_| {
        PlatformError::not_applicable("the partition number exceeds the ioctl range")
    })?;
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(disk)
        .map_err(|error| PlatformError::io(disk, error))?;
    // 独立 fd 上重取身份（fstat），与计划身份比较：路径可能在写表之后已指向别的
    // 对象，不能让内核视图调整落到未核对的目标上。
    let metadata = file
        .metadata()
        .map_err(|error| PlatformError::io(disk, error))?;
    let fingerprint = if metadata.file_type().is_block_device() {
        block_identity(disk, &metadata)?
    } else {
        file_fingerprint(&metadata)
    };
    if !expected.accepts(Some(fingerprint)) {
        return Err(PlatformError::not_applicable(
            "the opened disk is not the target the plan was made for",
        ));
    }
    let mut part = BlkpgPartition {
        start,
        length,
        pno,
        devname: [0; 64],
        volname: [0; 64],
    };
    let mut arg = BlkpgIoctlArg {
        op: BLKPG_RESIZE_PARTITION,
        flags: 0,
        datalen: std::mem::size_of::<BlkpgPartition>() as i32,
        data: &mut part as *mut BlkpgPartition as *mut libc::c_void,
    };
    // SAFETY: fd 来自刚打开的整盘设备；arg 指向的 BlkpgPartition 在调用期间存活。
    let result = unsafe { libc::ioctl(file.as_raw_fd(), BLKPG, &mut arg) };
    if result == 0 {
        return Ok(());
    }
    let error = io::Error::last_os_error();
    match error.raw_os_error() {
        Some(libc::EPERM) | Some(libc::EACCES) => Err(PlatformError::not_supported(format!(
            "the kernel refuses a live partition resize without CAP_SYS_ADMIN: {error}"
        ))),
        _ => Err(PlatformError::io(disk, error)),
    }
}
