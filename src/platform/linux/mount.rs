//! mount 角色：挂载与 swap 事实、内核分区视图与临时块设备视图。
//!
//! 本模块只处理"内核怎么看这块存储"；挂载文本的解析口径在 [`super::procfs`]，
//! 块设备能力探测在 [`super::blkdev`]。

use std::ffi::OsString;
use std::fs::OpenOptions;
use std::io;
use std::os::unix::fs::{FileTypeExt, MetadataExt, OpenOptionsExt};
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::time::Duration;

use diskedit_core::fingerprint::Fingerprint;
use diskedit_core::fs::LOSETUP_STEP;

use super::LinuxPlatform;
use super::blkdev::{
    KernelPartitionEntry, block_identity, block_view_writable, kernel_partition_entries,
    kernel_partition_number, partition_below_disk, rdev_sysfs_node, read_candidate_dev_number,
    verified_partition_at_rdev,
};
use super::procfs::{
    initial_pid_namespace_error, other_mountinfo, own_mountinfo, read_mounts, read_swap_sources,
    unescape_mount,
};
use super::target::file_fingerprint;
use super::tools::{self, ProcessLauncher};
use crate::platform::unix::occupancy::{
    SwapSourceStat, match_swap_entry, mount_points_for_target, unique_mount_point,
};
use crate::platform::{
    IndeterminateReason, Launched, LoopBindOutcome, LoopBinding, MountControl, MountFacts,
    MountedFacts, PartitionMount, PlatformError, PlatformResult, TargetIo, TargetKind, ToolOutcome,
    unix,
};

/// `losetup --find --show` 建立绑定视图的期限；超时按未完成绑定拒绝并清理进程组。
const BIND_DEADLINE: Duration = Duration::from_secs(10);
/// 解绑（`losetup --detach`）的期限；显式释放核对退出码，析构兜底尽力忽略结果。
const DETACH_DEADLINE: Duration = Duration::from_secs(5);

impl MountControl for LinuxPlatform {
    fn filesystem_ready(&self, path: &Path) -> bool {
        match self.path_kind(path) {
            TargetKind::File => true,
            TargetKind::BlockDevice => block_view_writable(path),
            TargetKind::Other => false,
        }
    }

    fn mount_facts(&self, path: &Path) -> PlatformResult<MountFacts> {
        let regular_file =
            std::fs::metadata(path).is_ok_and(|metadata| metadata.file_type().is_file());
        if !regular_file {
            require_initial_pid_namespace(path)?;
        }
        mount_facts(path)
    }

    fn device_mount_point(&self, device: &Path) -> PlatformResult<Option<std::path::PathBuf>> {
        if std::fs::metadata(device).is_ok_and(|metadata| metadata.file_type().is_block_device()) {
            require_initial_pid_namespace(device)?;
        }
        device_mount_point(Path::new("/proc/self/mounts"), device)
    }

    fn verify_online_mount_device(
        &self,
        facts: &MountedFacts,
        disk_rdev: Option<u64>,
    ) -> PlatformResult<()> {
        verify_online_mount_device(facts, disk_rdev)
    }

    fn partition_mount(&self, disk: &Path, partition: u32) -> PlatformResult<PartitionMount> {
        require_initial_pid_namespace(disk)?;
        partition_mount(disk, partition)
    }

    fn swap_active(&self, disk: &Path, partition: u32) -> PlatformResult<bool> {
        require_initial_pid_namespace(disk)?;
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

    fn kernel_partition(&self, disk: &Path, partition: u32) -> PlatformResult<Option<(u64, u64)>> {
        kernel_partition(disk, partition)
    }

    fn kernel_partitions(&self, disk: &Path) -> PlatformResult<Vec<u32>> {
        kernel_partitions_at(
            Path::new(super::blkdev::SYSFS),
            Path::new(super::blkdev::PROC_PARTITIONS),
            disk,
        )
    }

    fn bind_loop(&self, path: &Path, offset: u64, len: u64) -> Launched<LoopBindOutcome> {
        let Some(executable) = tools::locate(LOSETUP_STEP.program) else {
            return Launched::Unstarted(PlatformError::not_applicable(tools::locate_failure(
                LOSETUP_STEP.program,
            )));
        };
        let args: Vec<OsString> = vec![
            "--find".into(),
            "--show".into(),
            "--offset".into(),
            offset.to_string().into(),
            "--sizelimit".into(),
            len.to_string().into(),
            path.as_os_str().to_owned(),
        ];
        match ProcessLauncher::run(&executable, &args, BIND_DEADLINE) {
            Launched::Unstarted(error) => Launched::Unstarted(error),
            Launched::Started(run) => Launched::Started(classify_loop_bind_run(
                path,
                &run.outcome,
                &run.stdout,
                &run.stderr,
            )),
        }
    }

    fn release_loop(&self, mut binding: LoopBinding) -> PlatformResult<()> {
        binding.disarm();
        detach_loop_device(binding.device())
    }

    fn verify_loop_binding(
        &self,
        binding: &LoopBinding,
        target: &Path,
        expected_target: Fingerprint,
        offset: u64,
        len: u64,
    ) -> PlatformResult<()> {
        verify_loop_binding(binding, target, expected_target, offset, len)
    }

    fn open_verified_partition(
        &self,
        disk: &Path,
        expected_disk_rdev: Option<u64>,
        partition: u32,
        start: u64,
        len: u64,
    ) -> PlatformResult<PathBuf> {
        open_verified_partition(disk, expected_disk_rdev, partition, start, len)
    }

    fn partition_device(&self, disk: &Path, number: u32) -> PlatformResult<PathBuf> {
        let candidate = partition_node_path(disk, number)?;
        let metadata = std::fs::symlink_metadata(&candidate)
            .map_err(|error| PlatformError::io(&candidate, error))?;
        if !metadata.file_type().is_block_device() {
            return Err(PlatformError::parse(format!(
                "{} is not a block-device partition node",
                candidate.display()
            )));
        }
        let (major, minor) = partition_dev_no_with_node(disk, number, Some(metadata.rdev()))?;
        let node = (
            u64::from(libc::major(metadata.rdev())),
            u64::from(libc::minor(metadata.rdev())),
        );
        if node != (major, minor) {
            return Err(PlatformError::parse(format!(
                "{} reports device {}:{} but the kernel topology places partition #{number} at {major}:{minor}",
                candidate.display(),
                node.0,
                node.1
            )));
        }
        Ok(candidate)
    }
}

/// 把一次已启动的 `losetup --find --show` 结局映射为绑定结论；纯映射，不执行清理。
///
/// 只有明确退出非零才算 `Failed`；超时、信号或等待失败属于 `Indeterminate`，
/// 即使内核映射已建立也不冒充"绑定未发生"。退出码为零但路径不可核验时同样不能
/// 证明绑定落在哪台设备上，归为 `Indeterminate` 并说明原因。
fn classify_loop_bind_run(
    path: &Path,
    outcome: &ToolOutcome,
    stdout: &str,
    stderr: &str,
) -> LoopBindOutcome {
    match outcome {
        ToolOutcome::Indeterminate(reason) => {
            LoopBindOutcome::Indeterminate(reason.clone(), stderr.trim().to_owned())
        }
        ToolOutcome::Failed(code) => {
            LoopBindOutcome::Failed(PlatformError::not_applicable(format!(
                "losetup exited with code {code} while binding {}: {}",
                path.display(),
                stderr.trim()
            )))
        }
        ToolOutcome::Succeeded => {
            let reported = stdout.trim();
            if reported.is_empty() {
                return LoopBindOutcome::Indeterminate(
                    IndeterminateReason::WaitFailed(
                        "losetup exited successfully without reporting a loop device".to_owned(),
                    ),
                    stderr.trim().to_owned(),
                );
            }
            match unix::process::validate_loop_device(reported) {
                Some(device) => LoopBindOutcome::Bound(LoopBinding::bound(device)),
                None => LoopBindOutcome::Indeterminate(
                    IndeterminateReason::WaitFailed(
                        "losetup reported an unexpected loop device path".to_owned(),
                    ),
                    stderr.trim().to_owned(),
                ),
            }
        }
    }
}

/// 校验 loop 的活动映射与已打开节点，而不是只看 losetup 报告的路径。
fn verify_loop_binding(
    binding: &LoopBinding,
    target: &Path,
    expected_target: Fingerprint,
    offset: u64,
    len: u64,
) -> PlatformResult<()> {
    let node = binding.device();
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(node)
        .map_err(|error| PlatformError::io(node, error))?;
    let node_metadata = file
        .metadata()
        .map_err(|error| PlatformError::io(node, error))?;
    if !node_metadata.file_type().is_block_device() {
        return Err(PlatformError::parse(format!(
            "{} is not the loop block device that was bound",
            node.display()
        )));
    }
    let status = super::occupancy::loop_status64(&file, node)
        .map_err(|error| PlatformError::io(node, error))?
        .map_err(|()| {
            PlatformError::parse(format!(
                "{} is no longer bound to a backing file",
                node.display()
            ))
        })?;
    let backing_file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(target)
        .map_err(|error| PlatformError::io(target, error))?;
    let backing = backing_file
        .metadata()
        .map_err(|error| PlatformError::io(target, error))?;
    if !backing.is_file()
        || !loop_backing_matches(
            status.lo_device,
            status.lo_inode,
            backing.dev(),
            backing.ino(),
        )
        || !expected_target.accepts(Some(file_fingerprint(&backing)))
    {
        return Err(PlatformError::parse(format!(
            "{} is not bound to the authorized target file object {}",
            node.display(),
            target.display()
        )));
    }
    verify_loop_range(node, status.lo_offset, status.lo_sizelimit, offset, len)?;
    // 注意：`lo_rdevice` 属于 backing 来源，不是 loop 节点的 `st_rdev`，不能
    // 在这里拿它和节点设备号比较。节点自身已由上面的打开句柄 fstat 证明。
    // 以节点 fd 的 rdev 再定位 sysfs，确认它确实是 loop 整盘而非同名分区。
    let directory = rdev_sysfs_node(Path::new(super::blkdev::SYSFS), node_metadata.rdev())
        .map_err(|error| PlatformError::io(node, error))?;
    if kernel_partition_number(&directory)
        .map_err(|error| PlatformError::io(&directory, error))?
        .is_some()
    {
        return Err(PlatformError::parse(format!(
            "{} resolves to a partition, not the bound loop device",
            node.display()
        )));
    }
    Ok(())
}

/// 活动映射的 backing 必须与目标文件 fstat 的 `(st_dev, st_ino)` 完全一致。
fn loop_backing_matches(
    mapped_dev: u64,
    mapped_inode: u64,
    target_dev: u64,
    target_inode: u64,
) -> bool {
    mapped_dev == target_dev && mapped_inode == target_inode
}

/// loop 的 offset/sizelimit 必须精确等于授权区间；`sizelimit=0` 不表示通配。
fn verify_loop_range(
    node: &Path,
    observed_offset: u64,
    observed_len: u64,
    offset: u64,
    len: u64,
) -> PlatformResult<()> {
    if observed_offset == offset && observed_len == len {
        return Ok(());
    }
    Err(PlatformError::parse(loop_range_mismatch_message(
        node,
        observed_offset,
        observed_len,
        offset,
        len,
    )))
}

/// loop 区间不符说明：附从拥有该映射的层分离并重新挂载的补救指引。
fn loop_range_mismatch_message(
    node: &Path,
    observed_offset: u64,
    observed_len: u64,
    offset: u64,
    len: u64,
) -> String {
    format!(
        "{} maps offset {observed_offset} size {observed_len}, not the authorized offset {offset} size {len}; \
         if another layer owns this loop mapping, detach it from that layer with losetup -d {} and let \
         that layer re-attach it before retrying",
        node.display(),
        node.display()
    )
}

/// 打开实际分区节点，以 fd rdev 和 sysfs 几何证明它属于授权 disk/partition。
fn open_verified_partition(
    disk: &Path,
    expected_disk_rdev: Option<u64>,
    partition: u32,
    start: u64,
    len: u64,
) -> PlatformResult<PathBuf> {
    let disk_file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(disk)
        .map_err(|error| PlatformError::io(disk, error))?;
    let disk_metadata = disk_file
        .metadata()
        .map_err(|error| PlatformError::io(disk, error))?;
    if !disk_metadata.file_type().is_block_device()
        || expected_disk_rdev.is_some_and(|rdev| rdev != disk_metadata.rdev())
    {
        return Err(PlatformError::parse(format!(
            "{} is not the same authorized whole-disk device that passed the write gate",
            disk.display()
        )));
    }
    if expected_disk_rdev.is_none() {
        return Err(PlatformError::not_supported(
            "the opened whole-disk handle provides no rdev; refusing to bind a content partition",
        ));
    }
    let disk_directory = rdev_sysfs_node(Path::new(super::blkdev::SYSFS), disk_metadata.rdev())
        .map_err(|error| PlatformError::io(disk, error))?;
    if kernel_partition_number(&disk_directory)
        .map_err(|error| PlatformError::io(&disk_directory, error))?
        .is_some()
    {
        return Err(PlatformError::parse(format!(
            "{} is a partition, not the authorized whole disk",
            disk.display()
        )));
    }

    let candidate = partition_node_path(disk, partition)?;
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&candidate)
        .map_err(|error| PlatformError::io(&candidate, error))?;
    let metadata = file
        .metadata()
        .map_err(|error| PlatformError::io(&candidate, error))?;
    if !metadata.file_type().is_block_device() {
        return Err(PlatformError::parse(format!(
            "{} is not a block-device partition node",
            candidate.display()
        )));
    }
    let facts = verified_partition_at_rdev(Path::new(super::blkdev::SYSFS), metadata.rdev())
        .map_err(|error| PlatformError::io(&candidate, error))?;
    if facts.number != partition
        || !partition_below_disk(&disk_directory, &facts)
        || facts.start_bytes != start
        || facts.len_bytes != len
    {
        return Err(PlatformError::parse(format!(
            "{} resolves to partition #{} at {}+{}, not authorized #{} at {}+{} on {}",
            candidate.display(),
            facts.number,
            facts.start_bytes,
            facts.len_bytes,
            partition,
            start,
            len,
            disk.display()
        )));
    }
    Ok(candidate)
}

/// 经受信目录定位解绑工具并执行一次解绑；绝不回退到裸程序名搜索 PATH。
///
/// 退出码为零即算解绑已被内核接受（autoclear 下延迟释放），不立刻回读 loop 状态；
/// 显式释放返回该结果，析构兜底调用同一函数并忽略返回值。
pub(crate) fn detach_loop_device(device: &Path) -> PlatformResult<()> {
    let executable = tools::locate(LOSETUP_STEP.program).ok_or_else(|| {
        PlatformError::not_applicable(format!(
            "cannot detach loop device {}: {}",
            device.display(),
            tools::locate_failure(LOSETUP_STEP.program)
        ))
    })?;
    let args = [OsString::from("--detach"), device.as_os_str().to_owned()];
    let launched = ProcessLauncher::run(&executable, &args, DETACH_DEADLINE);
    crate::platform::detach_outcome(launched, device)
}

/// 块设备挂载与 swap 探测依赖可见的进程与挂载命名空间全集；非初始 PID namespace
/// 无法枚举宿主任意挂载，按端口错误失败关闭，调用方转成 `Unknown` 而不是未挂载。
fn require_initial_pid_namespace(path: &Path) -> PlatformResult<()> {
    match initial_pid_namespace_error() {
        Some(why) => Err(PlatformError::io(path, io::Error::other(why))),
        None => Ok(()),
    }
}

/// 把一个路径反查成挂载事实：挂载点必须唯一，挂载源必须是分区，且能映射到单块整盘。
fn mount_facts(path: &Path) -> PlatformResult<MountFacts> {
    let mounts = read_mounts(Path::new("/proc/self/mounts"))
        .map_err(|error| PlatformError::io(Path::new("/proc/self/mounts"), error))?;
    let wanted = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let mut sources: Vec<String> = mounts
        .into_iter()
        .filter(|(_, target)| target == &wanted)
        .map(|(source, _)| unescape_mount(&source))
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
    Ok(MountFacts::Mounted(MountedFacts::new(
        wanted,
        device,
        Path::new("/dev").join(disk_name),
        number,
    )))
}

/// 从挂载记录反查设备唯一的挂载点。
///
/// 块设备目标按 mountinfo 的 `(major, minor)` 与目标 `rdev` 匹配并复用 mountinfo
/// 解析器的挂载点转义还原，不 `stat` 无关来源路径（容器内不可见的 `/dev/*` 来源
/// 不影响本设备）。非块目标沿用来源路径严格身份比较：无关来源读不到仍报错。
/// 同一设备出现在多个不同挂载点按歧义失败，不任取一个。
fn device_mount_point(
    mounts_path: &Path,
    device: &Path,
) -> PlatformResult<Option<std::path::PathBuf>> {
    let metadata = std::fs::metadata(device).map_err(|error| PlatformError::io(device, error))?;
    if metadata.file_type().is_block_device() {
        let target = (
            u64::from(libc::major(metadata.rdev())),
            u64::from(libc::minor(metadata.rdev())),
        );
        let entries = own_mountinfo()?;
        return unique_mount_point(device, mount_points_for_target(target, entries));
    }
    let wanted = std::fs::canonicalize(device).ok();
    let mounts = read_mounts(mounts_path).map_err(|error| PlatformError::io(mounts_path, error))?;
    let mut points: Vec<std::path::PathBuf> = Vec::new();
    for (raw_source, mount_point) in mounts {
        let source_text = unescape_mount(&raw_source);
        let source = Path::new(&source_text);
        if !source.is_absolute() {
            continue;
        }
        let canonical_match = wanted.as_ref().is_some_and(|wanted| {
            std::fs::canonicalize(source).is_ok_and(|other| other == *wanted)
        });
        let same = if canonical_match {
            true
        } else {
            let source_metadata =
                std::fs::metadata(source).map_err(|error| PlatformError::io(source, error))?;
            metadata.dev() == source_metadata.dev() && metadata.ino() == source_metadata.ino()
        };
        if same && !points.contains(&mount_point) {
            points.push(mount_point);
        }
    }
    unique_mount_point(device, points)
}

/// 在线挂载的最小设备绑定：mountinfo 的设备号必须等于来源节点当前的 `st_rdev`，
/// 来源 rdev 还必须是计划分区，且其父目录是已打开整盘的 sysfs 节点。
fn verify_online_mount_device(facts: &MountedFacts, disk_rdev: Option<u64>) -> PlatformResult<()> {
    let mount_point = facts.mount_point();
    let device = facts.device();
    let disk_path = facts.disk();
    let partition = facts.partition();
    let mount_dev = mountinfo_device(mount_point)?;
    let source_metadata = std::fs::metadata(device).map_err(|error| {
        PlatformError::io(
            device,
            error_with_context(
                error,
                format!(
                    "cannot stat the online filesystem source {}",
                    device.display()
                ),
            ),
        )
    })?;
    if !source_metadata.file_type().is_block_device() {
        return Err(PlatformError::parse(format!(
            "online filesystem source {} is not a block device",
            device.display()
        )));
    }
    let source_rdev = source_metadata.rdev();
    ensure_mount_source_dev(mount_dev, source_rdev).map_err(|why| {
        PlatformError::parse(format!(
            "mountinfo source mismatch at {} for {}: {why}",
            mount_point.display(),
            device.display()
        ))
    })?;
    let disk_rdev = disk_rdev.ok_or_else(|| {
        PlatformError::parse(format!(
            "the opened whole disk {} provides no rdev; cannot bind the online mount",
            disk_path.display()
        ))
    })?;
    verify_sysfs_partition_parent(
        Path::new(super::blkdev::SYSFS),
        source_rdev,
        disk_rdev,
        partition,
    )
}

fn error_with_context(error: io::Error, context: String) -> io::Error {
    io::Error::new(error.kind(), format!("{context}: {error}"))
}

fn ensure_mount_source_dev(mount_dev: (u64, u64), source_rdev: u64) -> Result<(), String> {
    let source_dev = (
        u64::from(libc::major(source_rdev)),
        u64::from(libc::minor(source_rdev)),
    );
    if source_dev == mount_dev {
        return Ok(());
    }
    Err(format!(
        "mountinfo reports {}:{} but the source node is {}:{}; refusing a replaced source node",
        mount_dev.0, mount_dev.1, source_dev.0, source_dev.1
    ))
}

/// 本命名空间中同一点必须恰有一条 mountinfo 记录；重复或缺失都不能任选一条继续。
fn mountinfo_device(wanted: &Path) -> PlatformResult<(u64, u64)> {
    unique_mount_device(own_mountinfo()?, wanted)
}

fn unique_mount_device(
    entries: Vec<super::procfs::MountEntry>,
    wanted: &Path,
) -> PlatformResult<(u64, u64)> {
    let mut matches = entries
        .into_iter()
        .filter(|(_, mount_point)| mount_point == wanted)
        .map(|(device, _)| device);
    let Some(device) = matches.next() else {
        return Err(PlatformError::parse(format!(
            "mountinfo no longer has a unique record at {}",
            wanted.display()
        )));
    };
    if matches.next().is_some() {
        return Err(PlatformError::parse(format!(
            "mountinfo has multiple records at {}",
            wanted.display()
        )));
    }
    Ok(device)
}

/// 来源 rdev 必须对应计划分区，且其父目录必须是已打开整盘 rdev 对应的目录。
fn verify_sysfs_partition_parent(
    sysfs: &Path,
    source_rdev: u64,
    disk_rdev: u64,
    partition: u32,
) -> PlatformResult<()> {
    let source = rdev_sysfs_node(sysfs, source_rdev).map_err(|error| {
        PlatformError::io(
            Path::new(sysfs),
            error_with_context(error, "cannot resolve the online mount source".to_owned()),
        )
    })?;
    let number = kernel_partition_number(&source).map_err(|error| {
        PlatformError::io(
            &source,
            error_with_context(error, "cannot read the online source partition".to_owned()),
        )
    })?;
    let Some(number) = number else {
        return Err(PlatformError::parse(format!(
            "{} is a whole disk, not mounted partition #{partition}",
            source.display()
        )));
    };
    if number != partition {
        return Err(PlatformError::parse(format!(
            "mountinfo source resolves to partition #{number}, not planned #{partition}"
        )));
    }
    let parent = source.parent().ok_or_else(|| {
        PlatformError::parse(format!(
            "{} has no parent whole-disk directory",
            source.display()
        ))
    })?;
    let disk = rdev_sysfs_node(sysfs, disk_rdev).map_err(|error| {
        PlatformError::io(
            Path::new(sysfs),
            error_with_context(error, "cannot resolve the opened whole disk".to_owned()),
        )
    })?;
    if parent != disk {
        return Err(PlatformError::parse(format!(
            "mountinfo source {source:?} does not belong to the opened whole disk {disk:?}"
        )));
    }
    if kernel_partition_number(&disk)
        .map_err(|error| PlatformError::io(&disk, error))?
        .is_some()
    {
        return Err(PlatformError::parse(format!(
            "{} is a partition, not a whole disk",
            disk.display()
        )));
    }
    Ok(())
}

/// 整盘设备节点对应的分区节点路径；名称规则同时覆盖 `sda1` 与 `nvme0n1p1`。
fn partition_node_path(disk: &Path, number: u32) -> PlatformResult<PathBuf> {
    let name = disk
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| PlatformError::parse("block device path has no name"))?;
    Ok(if name.ends_with(|ch: char| ch.is_ascii_digit()) {
        disk.with_file_name(format!("{name}p{number}"))
    } else {
        disk.with_file_name(format!("{name}{number}"))
    })
}

/// 内核 sysfs 中当前分区的起点与长度（字节）；完整扫描后没有该号码才返回 `None`。
fn kernel_partition(disk: &Path, partition: u32) -> PlatformResult<Option<(u64, u64)>> {
    let sysfs = Path::new(super::blkdev::SYSFS);
    let proc_partitions = Path::new(super::blkdev::PROC_PARTITIONS);
    let directory = kernel_disk_directory(sysfs, disk)?;
    kernel_partition_in(proc_partitions, &directory, partition)
}

/// 在已定位整盘目录中读取一个分区的几何；测试可直接注入临时 sysfs/proc 根。
fn kernel_partition_in(
    proc_partitions: &Path,
    directory: &Path,
    partition: u32,
) -> PlatformResult<Option<(u64, u64)>> {
    let children = kernel_partition_directories(proc_partitions, directory)?;
    let Some(child) = children.into_iter().find(|child| child.number == partition) else {
        return Ok(None);
    };
    let read = |field: &str| {
        let path = child.directory.join(field);
        std::fs::read_to_string(&path)
            .map_err(|error| PlatformError::io(&path, error))?
            .trim()
            .parse::<u64>()
            .map_err(|error| PlatformError::parse(format!("{}: {error}", path.display())))
    };
    let start = read("start")?;
    let sectors = read("size")?;
    Ok(Some((
        start
            .checked_mul(512)
            .ok_or_else(|| PlatformError::parse("the kernel partition start overflows bytes"))?,
        sectors
            .checked_mul(512)
            .ok_or_else(|| PlatformError::parse("the kernel partition length overflows bytes"))?,
    )))
}

/// 按整盘 rdev 定位 sysfs 目录，拒绝把分区节点当整盘枚举。
fn kernel_disk_directory(sysfs: &Path, disk: &Path) -> PlatformResult<PathBuf> {
    let metadata = std::fs::metadata(disk).map_err(|error| PlatformError::io(disk, error))?;
    if !metadata.file_type().is_block_device() {
        return Err(PlatformError::not_applicable(format!(
            "{} is not a block device; it has no kernel child partitions",
            disk.display()
        )));
    }
    let directory =
        rdev_sysfs_node(sysfs, metadata.rdev()).map_err(|error| PlatformError::io(sysfs, error))?;
    if kernel_partition_number(&directory)
        .map_err(|error| PlatformError::io(&directory, error))?
        .is_some()
    {
        return Err(PlatformError::parse(format!(
            "{} is a partition, not a whole disk",
            disk.display()
        )));
    }
    Ok(directory)
}

/// 枚举整盘 sysfs 目录下的直接内核分区号。
fn kernel_partitions_at(
    sysfs: &Path,
    proc_partitions: &Path,
    disk: &Path,
) -> PlatformResult<Vec<u32>> {
    let directory = kernel_disk_directory(sysfs, disk)?;
    kernel_partitions_in(proc_partitions, &directory)
}

/// 读取已定位整盘目录的直接子分区；测试可用临时 proc/sysfs 根注入完整拓扑。
fn kernel_partitions_in(proc_partitions: &Path, directory: &Path) -> PlatformResult<Vec<u32>> {
    let mut numbers: Vec<u32> = kernel_partition_directories(proc_partitions, directory)?
        .into_iter()
        .map(|child| child.number)
        .collect();
    numbers.sort_unstable();
    // 不去重：同一 sysfs 中若出现重复号码，上层必须把它视为拓扑异常，而不是
    // 在这里静默合并成一个“完整分区集合”。
    Ok(numbers)
}

/// 完整扫描直接子目录并返回分区号与 sysfs 路径。
fn kernel_partition_directories(
    proc_partitions: &Path,
    directory: &Path,
) -> PlatformResult<Vec<KernelPartitionEntry>> {
    kernel_partition_entries(proc_partitions, directory)
        .map_err(|error| PlatformError::io(directory, error))
}

/// 目标分区的设备号（major, minor）。
///
/// 设备号来自整盘 sysfs 目录下由内核登记的分区子项：必须与声称的分区号一致且
/// 确实位于该整盘目录之下。`/dev/<disk><n>` 节点存在时还必须是块设备并回报同一
/// 设备号；节点缺失时只用已核对的 sysfs 分区身份。节点与内核拓扑不一致、无法
/// 定位整盘或枚举不完整都按探测失败返回，不信任单个 `st_rdev` 数值。
fn partition_dev_no(disk: &Path, partition: u32) -> PlatformResult<(u64, u64)> {
    partition_dev_no_with_node(
        disk,
        partition,
        partition_node_for(disk, partition)?.node_rdev,
    )
}

/// 分区节点事实；节点缺失是 `None`，存在但不是块设备是错误。
struct PartitionNode {
    node_rdev: Option<u64>,
}

fn partition_node_for(disk: &Path, partition: u32) -> PlatformResult<PartitionNode> {
    let candidate = partition_node_path(disk, partition)?;
    match std::fs::symlink_metadata(&candidate) {
        Ok(metadata) if metadata.file_type().is_block_device() => Ok(PartitionNode {
            node_rdev: Some(metadata.rdev()),
        }),
        Ok(_) => Err(PlatformError::parse(format!(
            "{} is not a block-device partition node",
            candidate.display()
        ))),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            Ok(PartitionNode { node_rdev: None })
        }
        Err(error) => Err(PlatformError::io(&candidate, error)),
    }
}

fn partition_dev_no_with_node(
    disk: &Path,
    partition: u32,
    node_rdev: Option<u64>,
) -> PlatformResult<(u64, u64)> {
    let metadata = std::fs::metadata(disk).map_err(|error| PlatformError::io(disk, error))?;
    if !metadata.file_type().is_block_device() {
        return Err(PlatformError::parse(format!(
            "{} is not a block device; its partition topology cannot be verified",
            disk.display()
        )));
    }
    let disk_directory = rdev_sysfs_node(Path::new(super::blkdev::SYSFS), metadata.rdev())
        .map_err(|error| PlatformError::io(disk, error))?;
    if kernel_partition_number(&disk_directory)
        .map_err(|error| PlatformError::io(&disk_directory, error))?
        .is_some()
    {
        return Err(PlatformError::parse(format!(
            "{} is a partition, not a whole disk",
            disk.display()
        )));
    }
    partition_dev_no_in(
        Path::new(super::blkdev::SYSFS),
        Path::new(super::blkdev::PROC_PARTITIONS),
        &disk_directory,
        partition,
        node_rdev,
    )
}

/// 在给定整盘 sysfs 目录中按内核分区拓扑解析并核对分区设备号。
fn partition_dev_no_in(
    sysfs: &Path,
    proc_partitions: &Path,
    disk_directory: &Path,
    partition: u32,
    node_rdev: Option<u64>,
) -> PlatformResult<(u64, u64)> {
    let entries = kernel_partition_entries(proc_partitions, disk_directory)
        .map_err(|error| PlatformError::io(disk_directory, error))?;
    let matches: Vec<&KernelPartitionEntry> = entries
        .iter()
        .filter(|entry| entry.number == partition)
        .collect();
    let Some(entry) = matches.first() else {
        return Err(PlatformError::parse(format!(
            "the kernel lists no partition #{partition} under {}",
            disk_directory.display()
        )));
    };
    if matches.len() != 1 {
        return Err(PlatformError::parse(format!(
            "the kernel lists more than one partition #{partition} under {}",
            disk_directory.display()
        )));
    }
    if entry.directory.parent() != Some(disk_directory) {
        return Err(PlatformError::parse(format!(
            "partition #{partition} at {} is not a direct child of {}",
            entry.directory.display(),
            disk_directory.display()
        )));
    }
    if kernel_partition_number(&entry.directory)
        .map_err(|error| PlatformError::io(&entry.directory, error))?
        != Some(partition)
    {
        return Err(PlatformError::parse(format!(
            "{} does not declare partition number {partition}",
            entry.directory.display()
        )));
    }
    let dev = read_candidate_dev_number(&entry.directory)
        .map_err(|error| PlatformError::io(&entry.directory, error))?
        .ok_or_else(|| {
            PlatformError::parse(format!(
                "{} has no readable device number",
                entry.directory.display()
            ))
        })?;
    let expected = (u64::from(dev.0), u64::from(dev.1));
    let mapped = rdev_sysfs_node(sysfs, libc::makedev(dev.0, dev.1) as u64)
        .map_err(|error| PlatformError::io(sysfs, error))?;
    let entry_directory = std::fs::canonicalize(&entry.directory)
        .map_err(|error| PlatformError::io(&entry.directory, error))?;
    if mapped != entry_directory {
        return Err(PlatformError::parse(format!(
            "device {}:{} resolves to {}, not the claimed partition directory {}",
            dev.0,
            dev.1,
            mapped.display(),
            entry_directory.display()
        )));
    }
    if let Some(rdev) = node_rdev {
        let node = (u64::from(libc::major(rdev)), u64::from(libc::minor(rdev)));
        if node != expected {
            return Err(PlatformError::parse(format!(
                "the partition #{partition} node reports {0}:{1}, but sysfs places it at {2}:{3}",
                node.0, node.1, expected.0, expected.1
            )));
        }
    }
    Ok(expected)
}

/// 分区在全部可读挂载命名空间里的使用情况。
fn partition_mount(disk: &Path, partition: u32) -> PlatformResult<PartitionMount> {
    let target = partition_dev_no(disk, partition)?;
    let own = own_mountinfo()?;
    let other = other_mountinfo()?;
    classify_partition_mount(target, own, other)
}

/// 合并全部命名空间的同一设备挂载事实；`other` 已完整读取，任何 Err 都在调用方
/// 先向上传播，不能被本命名空间的 `Here` 掩盖。
fn classify_partition_mount(
    target: (u64, u64),
    own: Vec<super::procfs::MountEntry>,
    other: Vec<super::procfs::NamespaceMounts>,
) -> PlatformResult<PartitionMount> {
    let own: Vec<PathBuf> = own
        .into_iter()
        .filter(|(dev, _)| *dev == target)
        .map(|(_, mount_point)| mount_point)
        .collect();
    if own.len() > 1 {
        return Ok(PartitionMount::Ambiguous);
    }
    // 其他命名空间里与本命名空间完全同设备、同挂载点路径的条目，是本 ns 挂载经
    // 传播进入其他命名空间（如私有 mount namespace 的 udev worker）的副本，不是
    // 第二个使用者，跳过。own 为空时没有本 ns 挂载可对照，同设备条目一律按别处
    // 挂载拒绝；路径不同的同设备条目仍是真实的外部占用。外部使用者恰好在相同
    // 路径挂载同一设备时会被豁免，由外部串行化契约兜底。
    for (pid, entries) in other {
        for (dev, mount_point) in entries {
            if dev != target {
                continue;
            }
            if own
                .first()
                .is_some_and(|own_point| *own_point == mount_point)
            {
                continue;
            }
            return Ok(PartitionMount::Elsewhere { mount_point, pid });
        }
    }
    match own.len() {
        1 => Ok(PartitionMount::Here {
            mount_point: own.into_iter().next().expect("长度为一"),
        }),
        _ => Ok(PartitionMount::NotMounted),
    }
}

/// 分区是否是活动 swap 区域；读不出、来源类型与内核声明矛盾或 `stat` 失败按环境故障
/// 上抛为端口错误（上层转 `Probe::Unknown` 拒绝），绝不折叠成 `Ok(false)`。
fn swap_active(disk: &Path, partition: u32) -> PlatformResult<bool> {
    let target = partition_dev_no(disk, partition)?;
    let entries = read_swap_sources(Path::new("/proc/swaps"))
        .map_err(|error| PlatformError::io(Path::new("/proc/swaps"), error))?;
    for entry in &entries {
        let source = unescape_mount(&entry.source);
        let path = Path::new(&source);
        let stat = std::fs::metadata(path)
            .map(|metadata| SwapSourceStat {
                is_block: metadata.file_type().is_block_device(),
                major: u64::from(libc::major(metadata.rdev())),
                minor: u64::from(libc::minor(metadata.rdev())),
            })
            .map_err(|error| {
                io::Error::new(
                    error.kind(),
                    format!("cannot resolve the /proc/swaps entry {source}: {error}"),
                )
            });
        match match_swap_entry(entry, stat, target) {
            Ok(true) => return Ok(true),
            Ok(false) => {}
            Err(error) => return Err(PlatformError::io(path, error)),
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
        block_identity(&metadata)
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::platform::linux::testutil::temporary_root;

    #[test]
    fn device_mount_point_is_unique_and_ambiguous_mounts_fail() {
        let root = temporary_root("device-mount-point");
        let mounts = root.join("mounts");
        std::fs::write(
            &mounts,
            "/dev/null /mnt/data ext4 rw 0 0\n/dev/null /mnt/other ext4 rw 0 0\n",
        )
        .expect("写挂载表");
        let error = device_mount_point(&mounts, Path::new("/dev/null"))
            .expect_err("同一设备多个挂载点必须按歧义失败");
        assert!(
            error.to_string().contains("more than one mount point"),
            "{error}"
        );

        std::fs::write(&mounts, "/dev/null /mnt/data ext4 rw 0 0\n").expect("写挂载表");
        assert_eq!(
            device_mount_point(&mounts, Path::new("/dev/null")).expect("可反查"),
            Some(PathBuf::from("/mnt/data"))
        );

        std::fs::write(&mounts, "proc /proc proc rw 0 0\n").expect("写挂载表");
        assert_eq!(
            device_mount_point(&mounts, Path::new("/dev/null")).expect("未挂载为 None"),
            None
        );
    }

    #[test]
    fn block_device_mount_point_matches_mountinfo_rdev_without_stating_unrelated_sources() {
        // 非块分支对无关不可 stat 来源仍严格报错（保持原行为）；
        // 块分支纯核 mount_points_for_target + unique_mount_point 只看 major:minor。
        let root = temporary_root("block-mount-point-sources");
        let mounts = root.join("mounts");
        std::fs::write(
            &mounts,
            concat!(
                "/dev/nonexistent-unrelated-device /mnt/other ext4 rw 0 0\n",
                "/dev/nonexistent-second-source /mnt/second ext4 rw 0 0\n",
            ),
        )
        .expect("写挂载表");
        assert!(
            read_mounts(&mounts).is_ok(),
            "挂载表本身必须是格式合法的 6 列记录，不靠格式错误提前失败"
        );
        let error = device_mount_point(&mounts, Path::new("/dev/null"))
            .expect_err("非块分支无关来源不可 stat 必须继续报错，不放宽");
        assert!(
            error.kind() == Some(std::io::ErrorKind::NotFound)
                && error.to_string().contains("nonexistent-unrelated-device"),
            "非块分支必须因无关来源 stat 失败而非 mounts 格式错误报错: {error}"
        );

        let entries = crate::platform::unix::occupancy::parse_mountinfo(
            concat!(
                "36 35 253:0 / /mnt/missing-vda rw - ext4 /dev/vda rw\n",
                "36 36 8:1 / /mnt/target\\040part rw - ext4 /dev/sda1 rw\n",
            ),
            Path::new("mountinfo"),
        )
        .expect("mountinfo 可解析");
        let target = (
            u64::from(libc::major(libc::makedev(8, 1))),
            u64::from(libc::minor(libc::makedev(8, 1))),
        );
        assert_eq!(
            unique_mount_point(
                Path::new("/dev/sda1"),
                mount_points_for_target(target, entries),
            )
            .expect("唯一挂载点"),
            Some(PathBuf::from("/mnt/target part"))
        );

        let ambiguous_entries = crate::platform::unix::occupancy::parse_mountinfo(
            concat!(
                "36 36 8:1 / /mnt/target\\040part rw - ext4 /dev/sda1 rw\n",
                "37 36 8:1 / /mnt/target-second rw - ext4 /dev/sda1 rw\n",
            ),
            Path::new("mountinfo"),
        )
        .expect("mountinfo 可解析");
        let ambiguity = unique_mount_point(
            Path::new("/dev/sda1"),
            mount_points_for_target(target, ambiguous_entries),
        )
        .expect_err("块分支同一 major:minor 多个挂载点必须报歧义");
        assert!(
            ambiguity.to_string().contains("more than one mount point"),
            "{ambiguity}"
        );
    }

    #[test]
    fn another_namespace_mount_is_not_hidden_by_a_here_mount() {
        let dev = (8, 1);
        let own = vec![(dev, PathBuf::from("/mnt/own"))];
        let other = vec![(Some(4242), vec![(dev, PathBuf::from("/mnt/other"))])];
        let observed = classify_partition_mount(dev, own, other).expect("事实可分类");
        assert_eq!(
            observed,
            PartitionMount::Elsewhere {
                mount_point: PathBuf::from("/mnt/other"),
                pid: Some(4242),
            }
        );

        let own = vec![(dev, PathBuf::from("/mnt/own"))];
        let observed = classify_partition_mount(dev, own, Vec::new()).expect("事实可分类");
        assert_eq!(
            observed,
            PartitionMount::Here {
                mount_point: PathBuf::from("/mnt/own"),
            }
        );
    }

    #[test]
    fn a_propagation_copy_of_the_own_mount_is_not_an_elsewhere_user() {
        let dev = (7, 1);
        // 与本 ns 挂载完全同设备、同路径的条目是传播副本，不构成别处挂载。
        let own = vec![(dev, PathBuf::from("/s05"))];
        let other = vec![(Some(234), vec![(dev, PathBuf::from("/s05"))])];
        assert_eq!(
            classify_partition_mount(dev, own, other).expect("事实可分类"),
            PartitionMount::Here {
                mount_point: PathBuf::from("/s05"),
            }
        );

        // 路径不同的同设备条目仍是真实的外部占用。
        let own = vec![(dev, PathBuf::from("/s05"))];
        let other = vec![(Some(234), vec![(dev, PathBuf::from("/other"))])];
        assert_eq!(
            classify_partition_mount(dev, own, other).expect("事实可分类"),
            PartitionMount::Elsewhere {
                mount_point: PathBuf::from("/other"),
                pid: Some(234),
            }
        );

        // own 为空时没有可对照的本 ns 挂载，同设备条目按别处挂载保守拒绝。
        let other = vec![(Some(234), vec![(dev, PathBuf::from("/s05"))])];
        assert_eq!(
            classify_partition_mount(dev, Vec::new(), other).expect("事实可分类"),
            PartitionMount::Elsewhere {
                mount_point: PathBuf::from("/s05"),
                pid: Some(234),
            }
        );

        // 本 ns 自身的多条同设备挂载仍是 Ambiguous，不被镜像豁免掩盖。
        let own = vec![(dev, PathBuf::from("/s05")), (dev, PathBuf::from("/s05b"))];
        let other = vec![(Some(234), vec![(dev, PathBuf::from("/s05"))])];
        assert_eq!(
            classify_partition_mount(dev, own, other).expect("事实可分类"),
            PartitionMount::Ambiguous
        );
    }

    #[test]
    fn namespace_identity_separates_elsewhere_pid_from_own_here() {
        let root = temporary_root("partition-mnt-ns");
        let proc_root = root.join("proc");
        let self_ns = proc_root.join("self/ns/mnt");
        std::fs::create_dir_all(self_ns.parent().expect("ns 父目录")).expect("self ns 可建");
        std::fs::write(&self_ns, b"same namespace").expect("self ns 可写");
        std::fs::write(
            proc_root.join("self/status"),
            "Uid:\t0\t0\t0\t0\nGid:\t0\t0\t0\t0\n",
        )
        .expect("self status 可写");
        std::fs::write(
            proc_root.join("mounts"),
            "proc /proc proc rw,hidepid=0 0 0\n",
        )
        .expect("proc mounts 可写");

        let same = proc_root.join("243");
        let same_ns = same.join("ns/mnt");
        std::fs::create_dir_all(same_ns.parent().expect("ns 父目录")).expect("pid ns 可建");
        std::fs::hard_link(&self_ns, same_ns).expect("硬链接表示同一 ns inode");
        std::fs::write(
            same.join("mountinfo"),
            "36 35 8:1 / /mnt/own rw - ext4 /dev/sda1 rw\n",
        )
        .expect("同 ns mountinfo 可写");

        let other = proc_root.join("4242");
        let other_ns = other.join("ns/mnt");
        std::fs::create_dir_all(other_ns.parent().expect("ns 父目录")).expect("pid ns 可建");
        std::fs::write(other_ns, b"other namespace").expect("不同 inode 表示另一 ns");
        std::fs::write(
            other.join("mountinfo"),
            "36 35 8:1 / /mnt/other rw - ext4 /dev/sda1 rw\n",
        )
        .expect("other mountinfo 可写");

        let own = || vec![((8, 1), PathBuf::from("/mnt/own"))];
        let scanned =
            super::super::procfs::other_mountinfo_at(&proc_root, 1).expect("跨 ns 扫描应成功");
        let observed = classify_partition_mount((8, 1), own(), scanned).expect("分类应成功");
        assert_eq!(
            observed,
            PartitionMount::Elsewhere {
                mount_point: PathBuf::from("/mnt/other"),
                pid: Some(4242),
            }
        );

        std::fs::remove_dir_all(&other).expect("移除另一 ns 进程");
        let scanned =
            super::super::procfs::other_mountinfo_at(&proc_root, 1).expect("同 ns 扫描应成功");
        assert!(scanned.is_empty(), "同 ns 的 pid 不应进入 other");
        let observed = classify_partition_mount((8, 1), own(), scanned).expect("分类应成功");
        assert_eq!(
            observed,
            PartitionMount::Here {
                mount_point: PathBuf::from("/mnt/own"),
            }
        );
        std::fs::remove_dir_all(&root).expect("清理临时根");
    }

    #[test]
    fn kernel_partition_enumeration_requires_readable_child_numbers() {
        let root = temporary_root("kernel-partitions");
        let disk = root.join("sda");
        std::fs::create_dir_all(&disk).expect("整盘目录可建立");
        std::fs::write(disk.join("dev"), b"8:0\n").expect("普通属性文件可写");
        for (name, number) in [("sda1", "1"), ("sda2", "2")] {
            let child = disk.join(name);
            std::fs::create_dir_all(child.join("holders")).expect("子分区目录可建立");
            std::fs::write(child.join("dev"), format!("8:{number}\n")).expect("dev 可写");
            std::fs::write(child.join("partition"), format!("{number}\n")).expect("分区号可写");
        }
        let device = disk.join("device");
        std::fs::create_dir_all(&device).expect("普通 device 子目录可建立");
        let proc = root.join("partitions");
        std::fs::write(
            &proc,
            "major minor  #blocks  name\n8 0 1000 sda\n8 1 1000 sda1\n8 2 1000 sda2\n",
        )
        .expect("proc 分区表可写");

        let numbers = kernel_partitions_in(&proc, &disk).expect("完整拓扑可读");
        assert_eq!(numbers, vec![1, 2]);

        std::fs::remove_file(disk.join("sda2/partition")).expect("模拟 device_del 先删属性");
        let error = kernel_partitions_in(&proc, &disk)
            .expect_err("proc 在册候选丢失 partition 必须使枚举失败");
        assert!(
            error.to_string().contains("registered kernel partition"),
            "{error}"
        );
        std::fs::write(disk.join("sda2/partition"), b"2\n").expect("恢复分区属性");

        std::fs::write(disk.join("sda2/partition"), b"broken\n").expect("破坏分区号");
        assert!(
            kernel_partitions_in(&proc, &disk).is_err(),
            "任一直接子项无法确认时不能声称枚举完整"
        );

        std::fs::remove_dir_all(&root).expect("清理临时根");
    }

    #[test]
    fn kernel_partition_geometry_uses_the_same_complete_enumeration() {
        let root = temporary_root("kernel-partition-geometry");
        let disk = root.join("sda");
        let child = disk.join("sda1");
        std::fs::create_dir_all(&child).expect("分区目录可建立");
        std::fs::write(child.join("dev"), b"8:1\n").expect("dev 可写");
        std::fs::write(child.join("partition"), b"1\n").expect("partition 可写");
        std::fs::write(child.join("start"), b"2048\n").expect("start 可写");
        std::fs::write(child.join("size"), b"4096\n").expect("size 可写");
        let proc = root.join("partitions");
        std::fs::write(
            &proc,
            "major minor #blocks name\n8 0 1000 sda\n8 1 1000 sda1\n",
        )
        .expect("proc 可写");

        assert_eq!(
            kernel_partition_in(&proc, &disk, 1).expect("几何可读"),
            Some((2048 * 512, 4096 * 512))
        );
        assert_eq!(
            kernel_partition_in(&proc, &disk, 2).expect("完整扫描后无 2 号"),
            None
        );

        std::fs::remove_file(child.join("partition")).expect("在册分区先丢属性");
        assert!(
            kernel_partition_in(&proc, &disk, 1).is_err(),
            "在册候选不可确认时不能返回 None"
        );
        assert!(
            kernel_partition_in(&proc, &disk, 2).is_err(),
            "查询不存在的号码也必须先保证全集完整"
        );

        std::fs::remove_file(child.join("dev")).expect("继续完成设备移除");
        std::fs::write(&proc, "major minor #blocks name\n8 0 1000 sda\n")
            .expect("proc 已摘除该分区");
        assert_eq!(
            kernel_partition_in(&proc, &disk, 1).expect("残影省略后无此号码"),
            None
        );

        std::fs::write(&proc, "malformed\n").expect("破坏整张 proc 表");
        assert!(
            kernel_partition_in(&proc, &disk, 1).is_err(),
            "proc 解析失败不能被当成无分区"
        );
        std::fs::remove_dir_all(&root).expect("清理临时根");
    }

    #[test]
    fn duplicate_kernel_partition_numbers_are_not_silently_merged() {
        let root = temporary_root("kernel-partition-duplicates");
        let disk = root.join("sda");
        for (index, name) in ["sda1", "sda-copy"].into_iter().enumerate() {
            let child = disk.join(name);
            std::fs::create_dir_all(&child).expect("子目录可建立");
            std::fs::write(child.join("dev"), format!("8:{}\n", index + 1))
                .expect("块设备候选 dev 可写");
            std::fs::write(child.join("partition"), b"1\n").expect("重复分区号可写");
        }
        let proc = root.join("partitions");
        std::fs::write(
            &proc,
            "major minor #blocks name\n8 0 1000 sda\n8 1 1000 sda1\n8 2 1000 sda-copy\n",
        )
        .expect("proc 分区表可写");
        let numbers = kernel_partitions_in(&proc, &disk).expect("目录与号码可读");
        assert_eq!(numbers, vec![1, 1], "重复必须保留给上层判 Unknown");
        std::fs::remove_dir_all(&root).expect("清理临时根");
    }

    fn rdev(major: u64, minor: u64) -> u64 {
        // Linux new_encode_dev 的逆向编码；测试只构造少量常见主/次设备号。
        ((major & 0x0000_0fff) << 8)
            | ((major & 0xffff_f000) << 32)
            | (minor & 0xff)
            | ((minor & 0xffff_ff00) << 12)
    }

    #[test]
    fn mountinfo_requires_exactly_one_record_for_the_wanted_mount_point() {
        let root = temporary_root("mountinfo");
        let info = root.join("mountinfo");
        let line = |mount_point: &str, dev: &str| {
            format!("36 35 {dev} / {mount_point} rw - ext4 /dev/sda1 rw\n")
        };
        std::fs::write(
            &info,
            format!("{}\n{}", line("/mnt/data", "8:1"), line("/other", "8:2")),
        )
        .expect("mountinfo");
        let entries = super::super::procfs::read_mountinfo(&info).expect("mountinfo 可解析");
        assert_eq!(
            unique_mount_device(entries, Path::new("/mnt/data")).expect("唯一记录"),
            (8, 1)
        );
        ensure_mount_source_dev((8, 1), rdev(8, 1)).expect("dev_t 与来源 rdev 一致");
        let mismatch = ensure_mount_source_dev((8, 1), rdev(8, 2))
            .expect_err("来源路径若已指向另一设备必须拒绝");
        assert!(mismatch.contains("replaced source node"), "{mismatch}");
        std::fs::write(
            &info,
            format!("{}\n{}", line("/mnt/data", "8:1"), line("/mnt/data", "8:1")),
        )
        .expect("重复挂载");
        let entries = super::super::procfs::read_mountinfo(&info).expect("mountinfo 可解析");
        assert!(unique_mount_device(entries.clone(), Path::new("/mnt/data")).is_err());
        assert!(unique_mount_device(entries, Path::new("/missing")).is_err());
        std::fs::remove_dir_all(root).expect("清理");
    }

    #[test]
    fn sysfs_binding_accepts_only_the_matching_partition_and_opened_disk_parent() {
        let root = temporary_root("sysfs");
        let class = root.join("class/block");
        let disk = class.join("sda");
        let part = disk.join("sda1");
        std::fs::create_dir_all(&part).expect("sysfs 拓扑");
        std::fs::write(disk.join("dev"), "8:0\n").expect("disk dev");
        std::fs::write(part.join("dev"), "8:1\n").expect("part dev");
        std::fs::write(part.join("partition"), "1\n").expect("partition");
        let by_dev = root.join("dev/block");
        std::fs::create_dir_all(&by_dev).expect("dev links");
        std::os::unix::fs::symlink(&disk, by_dev.join("8:0")).expect("disk dev link");
        std::os::unix::fs::symlink(&part, by_dev.join("8:1")).expect("part dev link");
        assert_eq!(
            (
                u64::from(libc::major(rdev(8, 1))),
                u64::from(libc::minor(rdev(8, 1)))
            ),
            (8, 1)
        );
        verify_sysfs_partition_parent(&root, rdev(8, 1), rdev(8, 0), 1).expect("同盘1号分区应通过");
        assert!(verify_sysfs_partition_parent(&root, rdev(8, 1), rdev(8, 0), 2).is_err());
        assert!(verify_sysfs_partition_parent(&root, rdev(8, 1), rdev(8, 2), 1).is_err());
        std::fs::remove_file(part.join("partition")).expect("删除分区属性");
        assert!(verify_sysfs_partition_parent(&root, rdev(8, 1), rdev(8, 0), 1).is_err());
        std::fs::remove_dir_all(root).expect("清理");
    }

    #[test]
    fn partition_dev_no_refuses_a_non_block_node() {
        let root = temporary_root("partition-dev-nonblock");
        let disk = root.join("sda");
        std::fs::write(&disk, b"regular file, not a block device").expect("普通文件可写");
        let node = root.join("sda1");
        std::fs::write(&node, b"regular file, not a partition").expect("普通节点可写");
        assert!(
            partition_dev_no(&disk, 1).is_err(),
            "普通文件节点不得按 st_rdev 当成已核实的块设备分区"
        );
        std::fs::remove_dir_all(&root).expect("清理临时根");
    }

    #[test]
    fn partition_dev_no_verifies_block_node_parent_and_partition_number() {
        let root = temporary_root("partition-topology");
        let sysfs = root.join("sysfs");
        let sda = sysfs.join("devices/sda");
        let sda1 = sda.join("sda1");
        std::fs::create_dir_all(&sda1).expect("分区目录可建立");
        std::fs::write(sda.join("dev"), b"8:0\n").expect("整盘 dev 可写");
        std::fs::write(sda1.join("dev"), b"8:1\n").expect("分区 dev 可写");
        std::fs::write(sda1.join("partition"), b"1\n").expect("分区号可写");
        std::fs::create_dir_all(sysfs.join("dev/block")).expect("dev/block 可建立");
        std::os::unix::fs::symlink("../../devices/sda", sysfs.join("dev/block/8:0"))
            .expect("整盘链接可建立");
        std::os::unix::fs::symlink("../../devices/sda/sda1", sysfs.join("dev/block/8:1"))
            .expect("分区链接可建立");
        let proc = root.join("partitions");
        std::fs::write(
            &proc,
            "major minor #blocks name\n8 0 1000 sda\n8 1 1000 sda1\n",
        )
        .expect("proc 分区表可写");

        assert_eq!(
            partition_dev_no_in(&sysfs, &proc, &sda, 1, Some(rdev(8, 1))).expect("拓扑与节点一致"),
            (8, 1)
        );
        assert_eq!(
            partition_dev_no_in(&sysfs, &proc, &sda, 1, None).expect("节点缺失时使用 sysfs 身份"),
            (8, 1)
        );
        assert!(
            partition_dev_no_in(&sysfs, &proc, &sda, 1, Some(rdev(8, 2))).is_err(),
            "节点 rdev 与 sysfs 分区设备号不一致必须拒绝"
        );
        assert!(
            partition_dev_no_in(&sysfs, &proc, &sda, 2, Some(rdev(8, 1))).is_err(),
            "请求的分区号不在该整盘拓扑中必须拒绝"
        );

        // 另一块盘上声明了同设备号的分区：设备号解析到的目录不是声称整盘下的那个
        // 子项，必须拒绝，不能只看目录里写着同一个数字就放行。
        let sdb = sysfs.join("devices/sdb");
        let sdb1 = sdb.join("sdb1");
        std::fs::create_dir_all(&sdb1).expect("另一整盘分区目录可建立");
        std::fs::write(sdb.join("dev"), b"9:0\n").expect("另一整盘 dev 可写");
        std::fs::write(sdb1.join("dev"), b"8:1\n").expect("同号设备 dev 可写");
        std::fs::write(sdb1.join("partition"), b"1\n").expect("分区号可写");
        assert!(
            partition_dev_no_in(&sysfs, &proc, &sdb, 1, Some(rdev(8, 1))).is_err(),
            "声称父盘下的分区设备号实际指向另一块盘时必须拒绝"
        );
        std::fs::remove_dir_all(&root).expect("清理临时根");
    }

    #[test]
    fn loop_backing_identity_requires_both_device_and_inode() {
        assert!(loop_backing_matches(8, 123, 8, 123));
        assert!(!loop_backing_matches(8, 123, 8, 124));
        assert!(!loop_backing_matches(8, 123, 9, 123));
    }

    #[test]
    fn loop_range_check_rejects_backing_offset_and_size_mismatch() {
        let node = Path::new("/dev/loop0");
        assert!(verify_loop_range(node, 4096, 8192, 4096, 8192).is_ok());
        // 绑定明确传了 sizelimit，就不能把 0 当作“沿用整文件”而接受。
        assert!(verify_loop_range(node, 4096, 0, 4096, 8192).is_err());
        assert!(verify_loop_range(node, 0, 8192, 4096, 8192).is_err());
        assert!(verify_loop_range(node, 4096, 4096, 4096, 8192).is_err());
    }

    #[test]
    fn loop_range_mismatch_message_points_to_detach_and_reattach() {
        let error = verify_loop_range(Path::new("/dev/loop0"), 0, 0, 4096, 8192)
            .expect_err("区间不符必须报错");
        let text = error.to_string();
        assert!(text.contains("losetup -d /dev/loop0"), "{text}");
        assert!(text.contains("re-attach"), "{text}");
        assert!(
            text.contains("authorized offset 4096 size 8192"),
            "必须保留原区间事实：{text}"
        );
    }

    #[test]
    fn losetup_indeterminate_never_folds_into_unstarted_or_plain_failure() {
        let path = Path::new("/tmp/image.img");
        for reason in [
            IndeterminateReason::TimedOut,
            IndeterminateReason::Signaled,
            IndeterminateReason::WaitFailed("wait failed".to_owned()),
            IndeterminateReason::OutputCaptureFailed("pipe".to_owned()),
        ] {
            let mapped = classify_loop_bind_run(
                path,
                &ToolOutcome::Indeterminate(reason.clone()),
                "",
                "detail",
            );
            assert!(
                matches!(mapped, LoopBindOutcome::Indeterminate(ref got, _) if *got == reason),
                "{reason} 必须保持 Indeterminate"
            );
        }
        let failed = classify_loop_bind_run(path, &ToolOutcome::Failed(1), "", "busy");
        let LoopBindOutcome::Failed(error) = failed else {
            panic!("非零退出必须是 Failed");
        };
        assert!(matches!(error, PlatformError::NotApplicable(_)));
        assert!(error.to_string().contains("busy"));

        let missing_node = classify_loop_bind_run(path, &ToolOutcome::Succeeded, "\n", "");
        assert!(matches!(missing_node, LoopBindOutcome::Indeterminate(_, _)));
        let unexpected_node =
            classify_loop_bind_run(path, &ToolOutcome::Succeeded, "/dev/sda1\n", "");
        assert!(matches!(
            unexpected_node,
            LoopBindOutcome::Indeterminate(_, _)
        ));
    }
}
