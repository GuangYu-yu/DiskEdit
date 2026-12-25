//! sysfs 里的块设备事实：拓扑、硬件身份、扇区大小与 holders 链。
//!
//! 本模块只回答"这块设备是什么"，不判定占用、不打开目标、不调整内核视图。
//! 需要这些事实的角色（身份、占用、挂载）统一调用这里，共享同一份 sysfs 解析。

use std::fs::{File, OpenOptions};
use std::io;
use std::os::unix::fs::MetadataExt;
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};

use diskedit_core::fingerprint::Fingerprint;
use sha2::{Digest, Sha256};

use super::procfs::{ProcPartition, read_partitions};

/// sysfs 根；单元测试把它换成临时目录。
pub(super) const SYSFS: &str = "/sys";
/// 已注册块设备与非零长度分区的内核成员表；单元测试注入临时文件。
pub(super) const PROC_PARTITIONS: &str = "/proc/partitions";
/// holders 链的最大深度：dm/md/多路径叠加不会更深。
const HOLDERS_DEPTH: usize = 8;

/// 读一个存放无符号整数的 sysfs 文件；读不出或解析失败时为 `None`。
pub(super) fn sysfs_u64(path: &Path) -> Option<u64> {
    std::fs::read_to_string(path).ok()?.trim().parse().ok()
}

/// 读一个文本 sysfs 文件；空内容按缺失处理。
pub(super) fn sysfs_text(path: &Path) -> Option<String> {
    let text = std::fs::read_to_string(path).ok()?;
    let trimmed = text.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

/// 块设备在 sysfs 里的拓扑：整盘节点，以及分区起点与长度（整盘为 `None`）。
pub(super) struct Topology {
    pub(super) disk: PathBuf,
    pub(super) partition: Option<(u64, u64)>,
}

/// 已由打开描述符 rdev 定位的分区事实。
pub(super) struct VerifiedPartition {
    pub(super) directory: PathBuf,
    pub(super) number: u32,
    pub(super) start_bytes: u64,
    pub(super) len_bytes: u64,
}

/// Linux 的新版设备号编码：主设备号占第 8..20 位，次设备号由低位与高位组成。
fn device_numbers(rdev: u64) -> (u32, u32) {
    let major = ((rdev >> 8) & 0x0000_0fff) | ((rdev >> 32) & 0xffff_f000);
    let minor = (rdev & 0xff) | ((rdev >> 12) & 0xffff_ff00);
    (major as u32, minor as u32)
}

/// 按已打开设备的 `st_rdev` 定位 sysfs 节点。
///
/// `/sys/dev/block` 不可用时，在 `/sys/class/block` 中读取各节点的 `dev` 作为回退；
/// 两种方式都只认设备号，不用调用方提供的 `/dev` 路径名猜节点。
pub(super) fn rdev_sysfs_node(sysfs: &Path, rdev: u64) -> io::Result<PathBuf> {
    let (major, minor) = device_numbers(rdev);
    let device_name = format!("{major}:{minor}");
    let by_dev = sysfs.join("dev/block").join(&device_name);
    if let Ok(directory) = std::fs::canonicalize(by_dev) {
        return Ok(directory);
    }

    let class = sysfs.join("class/block");
    for entry in std::fs::read_dir(class)? {
        let entry = entry?;
        let directory = entry.path();
        if sysfs_text(&directory.join("dev")).as_deref() == Some(device_name.as_str()) {
            return std::fs::canonicalize(directory);
        }
    }
    Err(io::Error::new(
        io::ErrorKind::NotFound,
        format!("no sysfs node has device number {device_name}"),
    ))
}

/// 读取已定位块设备的内核分区号；整盘没有 `partition` 属性，返回 `Ok(None)`。
///
/// 调用方已按 rdev 确认目录就是目标设备，因此属性 `NotFound` 才能直接说明它是
/// 整盘。枚举直接子目录必须改用 [`kernel_partition_entries`]，结合 `/proc/partitions`
/// 的注册成员证据区分普通目录、活跃分区与已摘除分区的清理残影。其它读取错误、
/// 空文本与非法编号都是无法确认。
pub(super) fn kernel_partition_number(directory: &Path) -> io::Result<Option<u32>> {
    match read_kernel_partition_number(directory) {
        Ok(number) => Ok(Some(number)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

/// 整盘直接子项中已确认的内核分区。
#[derive(Debug, PartialEq, Eq)]
pub(super) struct KernelPartitionEntry {
    pub(super) number: u32,
    pub(super) directory: PathBuf,
}

#[derive(Debug)]
struct EnumeratedChild {
    directory: PathBuf,
    observed: std::fs::Metadata,
}

/// 内核分区名相对整盘 proc 名的关系。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PartitionName {
    Unrelated,
    Invalid,
    Number(u32),
}

/// 解析内核已经给出的分区名后缀，不生成 `/dev` 路径或分区号码。
fn partition_name(disk_name: &str, record_name: &str) -> PartitionName {
    let Some(remainder) = record_name.strip_prefix(disk_name) else {
        return PartitionName::Unrelated;
    };
    if remainder.is_empty() {
        return PartitionName::Unrelated;
    }
    let digits = if disk_name.as_bytes().last().is_some_and(u8::is_ascii_digit) {
        let Some(remainder) = remainder.strip_prefix('p') else {
            return PartitionName::Unrelated;
        };
        remainder
    } else {
        if !remainder.as_bytes().first().is_some_and(u8::is_ascii_digit) {
            return PartitionName::Unrelated;
        }
        remainder
    };
    if digits.is_empty() {
        return PartitionName::Invalid;
    }
    if !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        // 可能是另一块盘的完整名字，例如 sda1 的 sda1p1；不能把它当成本盘
        // 的畸形号码，更不能要求本盘存在这个子项。
        return PartitionName::Unrelated;
    }
    match digits.parse::<u32>() {
        Ok(0) | Err(_) => PartitionName::Invalid,
        Ok(number) => PartitionName::Number(number),
    }
}

fn invalid_name(path: &Path, why: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        format!("{}: {why}", path.display()),
    )
}

/// 返回指定 dev 的唯一 proc 记录名；没有匹配时为 `None`，重复匹配则无法确认身份。
fn disk_proc_name_for_dev(
    dev: (u32, u32),
    records: &[ProcPartition],
) -> io::Result<Option<String>> {
    let mut matches = records
        .iter()
        .filter(|record| (record.major, record.minor) == dev);
    let Some(record) = matches.next() else {
        return Ok(None);
    };
    if matches.next().is_some() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "multiple /proc/partitions records claim disk device {}:{}",
                dev.0, dev.1
            ),
        ));
    }
    Ok(Some(record.name.clone()))
}

/// 初次枚举的整盘 proc 名优先由自身 dev 核对；proc 暂无匹配时回退到 sysfs 名，
/// 并转换 cciss 的 `cciss!c0d0` 与 `cciss/c0d0` 拼写差异。
fn disk_proc_name(
    disk_directory: &Path,
    disk_dev: Option<(u32, u32)>,
    records: &[ProcPartition],
) -> io::Result<String> {
    if let Some(dev) = disk_dev
        && let Some(name) = disk_proc_name_for_dev(dev, records)?
    {
        return Ok(name);
    }
    disk_directory
        .file_name()
        .and_then(|name| name.to_str())
        .map(|name| name.replace('!', "/"))
        .ok_or_else(|| invalid_name(disk_directory, "whole-disk directory has no UTF-8 name"))
}

/// 失败项复查时不能再用目录名兜底：初读已经取得整盘 dev，就必须重新读取 sysfs dev，
/// 并在 proc 中找到同一 dev 的唯一整盘记录。否则调用方无法证明两次看到的是同一整盘。
fn rechecked_disk_proc_name(
    disk_directory: &Path,
    expected_dev: Option<(u32, u32)>,
    records: &[ProcPartition],
) -> io::Result<String> {
    let Some(dev) = expected_dev else {
        return disk_proc_name(disk_directory, None, records);
    };
    if read_candidate_dev_number(disk_directory)? != Some(dev) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "target disk device {}:{} changed during enumeration",
                dev.0, dev.1
            ),
        ));
    }
    disk_proc_name_for_dev(dev, records)?.ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "the original whole-disk proc record {}:{} disappeared during enumeration",
                dev.0, dev.1
            ),
        )
    })
}

/// 筛选属于本盘的 proc 行；近似名字属于其他盘，本盘后缀非法则失败关闭。
fn disk_proc_records(disk_name: &str, records: &[ProcPartition]) -> io::Result<Vec<ProcPartition>> {
    let mut result = Vec::new();
    for record in records {
        match partition_name(disk_name, &record.name) {
            PartitionName::Unrelated => {}
            PartitionName::Invalid => {
                return Err(invalid_name(
                    Path::new(&record.name),
                    "invalid partition suffix for the target disk",
                ));
            }
            PartitionName::Number(_) => result.push(record.clone()),
        }
    }
    Ok(result)
}

/// 比较保留重复记录的 proc 成员多重集，不依赖读取顺序。
fn same_registered_membership(left: &[ProcPartition], right: &[ProcPartition]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    let mut unmatched = right.to_vec();
    for record in left {
        let Some(index) = unmatched.iter().position(|current| current == record) else {
            return false;
        };
        unmatched.swap_remove(index);
    }
    unmatched.is_empty()
}

fn partition_membership_changed(disk_name: &str, current: &[ProcPartition]) -> io::Error {
    let names = current
        .iter()
        .map(|record| record.name.as_str())
        .collect::<Vec<_>>()
        .join(", ");
    io::Error::new(
        io::ErrorKind::InvalidData,
        format!(
            "registered partition membership for disk {disk_name} changed during enumeration; \
             current records: [{names}]"
        ),
    )
}

/// proc 分区名与 sysfs 直接子项只可能在整盘前缀的拼写上不同，后缀保持不变。
fn registered_sysfs_directory(
    disk_directory: &Path,
    disk_name: &str,
    record: &ProcPartition,
) -> io::Result<PathBuf> {
    let suffix = record.name.strip_prefix(disk_name).ok_or_else(|| {
        invalid_name(
            Path::new(&record.name),
            "record does not belong to target disk",
        )
    })?;
    let sysfs_disk_name = disk_directory
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| invalid_name(disk_directory, "whole-disk directory has no UTF-8 name"))?;
    let child_name = format!("{sysfs_disk_name}{suffix}");
    if child_name.contains('/') || child_name == sysfs_disk_name {
        return Err(invalid_name(
            Path::new(&record.name),
            "record does not name a direct sysfs child",
        ));
    }
    Ok(disk_directory.join(child_name))
}

fn read_registered_partition(
    disk_directory: &Path,
    disk_name: &str,
    record: &ProcPartition,
) -> io::Result<KernelPartitionEntry> {
    let directory = registered_sysfs_directory(disk_directory, disk_name, record)?;
    let number = read_kernel_partition_number(&directory).map_err(|error| {
        io::Error::new(
            error.kind(),
            format!(
                "registered kernel partition {} ({}:{}) has no readable partition attribute at {}: {error}",
                record.name, record.major, record.minor,
                directory.display()
            ),
        )
    })?;
    if let Some(dev) = read_candidate_dev_number(&directory)?
        && dev != (record.major, record.minor)
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "sysfs candidate {} reports {}:{}, but /proc/partitions names {} as {}:{}",
                directory.display(),
                dev.0,
                dev.1,
                record.name,
                record.major,
                record.minor
            ),
        ));
    }
    if partition_name(disk_name, &record.name) != PartitionName::Number(number) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "{} declares partition number {number}, inconsistent with kernel record {}",
                directory.display(),
                record.name
            ),
        ));
    }
    Ok(KernelPartitionEntry { number, directory })
}

/// 枚举整盘直接分区，`kernel_partitions` 与单分区几何查询共用这一结果。
///
/// 读完直接子项后，`/proc/partitions` 中的本盘记录是已注册非零长度分区主清单，
/// 逐条直接定位并核对 sysfs 子项，因此 `read_dir` 漏项不会造成静默遗漏。仅在
/// 校验失败时复查一次 proc：只有该失败记录已同名同设备消失才允许省略；成员新增、
/// 其他记录消失或设备号变化都使本次枚举失败。随后扫描初次枚举的直接子项并只读取
/// `partition` 属性，补充 proc 跳过的零长度项和添加中候选。普通目录没有该属性，
/// 不需要猜测其 `dev`。
pub(super) fn kernel_partition_entries(
    proc_partitions: &Path,
    disk_directory: &Path,
) -> io::Result<Vec<KernelPartitionEntry>> {
    kernel_partition_entries_with(disk_directory, || read_partitions(proc_partitions))
}

fn kernel_partition_entries_with<F>(
    disk_directory: &Path,
    mut read_proc: F,
) -> io::Result<Vec<KernelPartitionEntry>>
where
    F: FnMut() -> io::Result<Vec<ProcPartition>>,
{
    let children = enumerate_child_directories(disk_directory)?;
    let disk_dev = read_candidate_dev_number(disk_directory)?;
    let proc_records = read_proc()?;
    let disk_name = disk_proc_name(disk_directory, disk_dev, &proc_records)?;
    let registered = disk_proc_records(&disk_name, &proc_records)?;

    let mut entries = Vec::with_capacity(registered.len() + children.len());
    let mut expected = registered.clone();
    let mut current_registered = None;
    for record in &registered {
        match read_registered_partition(disk_directory, &disk_name, record) {
            Ok(entry) => entries.push(entry),
            Err(error) => {
                if current_registered.is_none() {
                    // 只复读一次，后续失败共用同一快照，避免持续并发触发无限重试。
                    let current_records = read_proc()?;
                    let current_name =
                        rechecked_disk_proc_name(disk_directory, disk_dev, &current_records)
                            .map_err(|_| {
                                partition_membership_changed(&disk_name, &current_records)
                            })?;
                    if current_name != disk_name {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            format!(
                                "the target disk identity changed during enumeration: {disk_name} vs {current_name}"
                            ),
                        ));
                    }
                    let current = disk_proc_records(&current_name, &current_records)
                        .map_err(|_| partition_membership_changed(&disk_name, &current_records))?;
                    current_registered = Some(current);
                }
                let current = current_registered.as_ref().expect("刚完成 proc 复读");

                if same_registered_membership(&expected, current) {
                    return Err(error);
                }

                // 唯一允许的差异是刚才失败的那一条记录已消失。从待确认多重集
                // 扣掉它后，其余记录必须与复读快照完全一致；新增、其他项消失
                // 和同名设备号变化都不能被这次摘除豁免掩盖。
                let mut without_failed = expected.clone();
                let Some(index) = without_failed
                    .iter()
                    .position(|candidate| candidate == record)
                else {
                    return Err(partition_membership_changed(&disk_name, current));
                };
                without_failed.swap_remove(index);
                if !same_registered_membership(&without_failed, current) {
                    return Err(partition_membership_changed(&disk_name, current));
                }
                expected = without_failed;
            }
        }
    }

    // 补充路径只看实际 `partition` 属性，不把 holders/device/queue 当设备候选。
    for child in children {
        if entries
            .iter()
            .any(|entry| entry.directory == child.directory)
        {
            continue;
        }
        match read_kernel_partition_number(&child.directory) {
            Ok(number) => {
                ensure_same_enumerated_directory(&child.directory, &child.observed)?;
                entries.push(KernelPartitionEntry {
                    number,
                    directory: child.directory,
                });
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
    Ok(entries)
}

/// 只收集目录项及其元数据；单个目录在后续分类时消失不能在此刻被静默忽略。
fn enumerate_child_directories(directory: &Path) -> io::Result<Vec<EnumeratedChild>> {
    let entries = std::fs::read_dir(directory)?;
    let mut children = Vec::new();
    for entry in entries {
        let entry = entry?;
        let child = entry.path();
        let file_type = entry.file_type()?;
        if !file_type.is_dir() && !file_type.is_symlink() {
            continue;
        }
        let metadata = std::fs::metadata(&child)?;
        if !metadata.is_dir() {
            continue;
        }
        children.push(EnumeratedChild {
            directory: child,
            observed: metadata,
        });
    }
    Ok(children)
}

enum DirectoryState {
    Same,
    Disappeared,
    Replaced,
}

/// 读取直接候选的 `dev`；只有该属性本身缺失才返回 `None`。
pub(super) fn read_candidate_dev_number(directory: &Path) -> io::Result<Option<(u32, u32)>> {
    let path = directory.join("dev");
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let invalid = |why: &str| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{} has an invalid device number: {why}", path.display()),
        )
    };
    let (major, minor) = text
        .trim()
        .split_once(':')
        .ok_or_else(|| invalid("expected major:minor"))?;
    let major = major
        .parse::<u32>()
        .map_err(|_| invalid("invalid major number"))?;
    let minor = minor
        .parse::<u32>()
        .map_err(|_| invalid("invalid minor number"))?;
    Ok(Some((major, minor)))
}

/// 核对候选目录是否仍是 `read_dir` 后记录的同一个 inode。
fn observed_directory_state(
    directory: &Path,
    observed: &std::fs::Metadata,
) -> io::Result<DirectoryState> {
    match std::fs::metadata(directory) {
        Ok(metadata)
            if metadata.is_dir()
                && (metadata.dev(), metadata.ino()) == (observed.dev(), observed.ino()) =>
        {
            Ok(DirectoryState::Same)
        }
        Ok(metadata) if !metadata.is_dir() => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "enumerated sysfs candidate {} is no longer a directory",
                directory.display()
            ),
        )),
        Ok(_) => Ok(DirectoryState::Replaced),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(DirectoryState::Disappeared),
        Err(error) => Err(error),
    }
}

fn directory_replaced(directory: &Path) -> io::Error {
    io::Error::new(
        io::ErrorKind::NotFound,
        format!(
            "enumerated sysfs candidate {} was replaced after it was reported",
            directory.display()
        ),
    )
}

fn directory_disappeared(directory: &Path) -> io::Error {
    io::Error::new(
        io::ErrorKind::NotFound,
        format!(
            "enumerated sysfs candidate {} disappeared after it was reported",
            directory.display()
        ),
    )
}

fn ensure_same_enumerated_directory(
    directory: &Path,
    observed: &std::fs::Metadata,
) -> io::Result<()> {
    match observed_directory_state(directory, observed)? {
        DirectoryState::Same => Ok(()),
        DirectoryState::Replaced => Err(directory_replaced(directory)),
        DirectoryState::Disappeared => Err(directory_disappeared(directory)),
    }
}

fn read_kernel_partition_number(directory: &Path) -> io::Result<u32> {
    let path = directory.join("partition");
    let text = std::fs::read_to_string(&path)?;
    let number = text.trim().parse::<u32>().map_err(|error| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "{} has an invalid partition number: {error}",
                path.display()
            ),
        )
    })?;
    if number == 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{} declares partition number zero", path.display()),
        ));
    }
    Ok(number)
}

/// 从已定位的设备节点解析所在整盘与分区位置。
fn topology_at_node(directory: &Path) -> Option<Topology> {
    let is_partition = kernel_partition_number(directory).ok()?.is_some();
    let disk = if is_partition {
        directory.parent()?.to_path_buf()
    } else {
        directory.to_path_buf()
    };
    let partition = if is_partition {
        Some((
            sysfs_u64(&directory.join("start"))?,
            sysfs_u64(&directory.join("size"))?,
        ))
    } else {
        None
    };
    Some(Topology { disk, partition })
}

/// 从设备号解析拓扑；无法确定节点或分区材料时不猜测。
fn block_topology(sysfs: &Path, rdev: u64) -> io::Result<Topology> {
    let directory = rdev_sysfs_node(sysfs, rdev)?;
    topology_at_node(&directory).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{} has incomplete block topology", directory.display()),
        )
    })
}

/// 按已打开分区描述符的 rdev 读取其分区号与字节几何。
///
/// 起点和长度的 sysfs 单位是 512 字节扇区，而不是当前设备的逻辑块大小；这与
/// 内核分区接口及既有 [`crate::platform::MountControl::kernel_partition`] 一致。
pub(super) fn verified_partition_at_rdev(sysfs: &Path, rdev: u64) -> io::Result<VerifiedPartition> {
    let directory = rdev_sysfs_node(sysfs, rdev)?;
    let number = kernel_partition_number(&directory)?.ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{} is a whole disk, not a partition", directory.display()),
        )
    })?;
    let start = sysfs_u64(&directory.join("start")).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{} has no readable partition start", directory.display()),
        )
    })?;
    let sectors = sysfs_u64(&directory.join("size")).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{} has no readable partition size", directory.display()),
        )
    })?;
    let start_bytes = start.checked_mul(512).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "partition start overflows bytes",
        )
    })?;
    let len_bytes = sectors.checked_mul(512).ok_or_else(|| {
        io::Error::new(io::ErrorKind::InvalidData, "partition size overflows bytes")
    })?;
    Ok(VerifiedPartition {
        directory,
        number,
        start_bytes,
        len_bytes,
    })
}

/// 整盘 sysfs 目录是否确实是 `partition` 的父目录；不依赖 `/dev` 名称。
pub(super) fn partition_below_disk(disk: &Path, partition: &VerifiedPartition) -> bool {
    partition.directory.parent() == Some(disk)
}

/// `struct loop_info64` 的完整 UAPI 布局；ioctl 会写入整个结构。
#[repr(C)]
struct LoopInfo64 {
    lo_device: u64,
    lo_inode: u64,
    lo_rdevice: u64,
    lo_offset: u64,
    lo_sizelimit: u64,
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

/// 已打开 loop 节点一次 `LOOP_GET_STATUS64` 快照里的绑定身份字段。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct LoopStatus {
    pub(super) device: u64,
    pub(super) inode: u64,
    pub(super) offset: u64,
    pub(super) sizelimit: u64,
}

/// 读取已打开 loop 节点的活动映射；`ENXIO` 表示尚未绑定。
///
/// 非 `ENXIO` 的 ioctl 失败直接透传原 `io::Error`，保留 `raw_os_error()` 供调用方
/// 区分错误来源。内核 `lo_ioctl` 处理 `LOOP_GET_STATUS64` 不需要 `CAP_SYS_ADMIN`，
/// 唯一前提是能打开 `/dev/loopN` 并取得句柄。
pub(super) fn loop_status(file: &File) -> io::Result<Option<LoopStatus>> {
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
        return Ok(Some(LoopStatus {
            device: info.lo_device,
            inode: info.lo_inode,
            offset: info.lo_offset,
            sizelimit: info.lo_sizelimit,
        }));
    }
    let error = io::Error::last_os_error();
    if error.raw_os_error() == Some(libc::ENXIO) {
        Ok(None)
    } else {
        Err(error)
    }
}

/// 块设备的字节容量；块设备节点的 `st_size` 恒为 0，必须由 ioctl 取真实值。
fn block_size_bytes(file: &File) -> Option<u64> {
    const BLKGETSIZE64: libc::Ioctl = 0x8008_1272_u32 as libc::Ioctl;
    let mut value: u64 = 0;
    // SAFETY: BLKGETSIZE64 把字节容量写入 u64；fd 由打开的句柄保证有效。
    let result = unsafe { libc::ioctl(file.as_raw_fd(), BLKGETSIZE64, &mut value) };
    (result == 0 && value > 0).then_some(value)
}

/// 块设备的稳定身份：硬件标识、loop 承载文件，或明确不可用。
pub(super) fn block_identity(file: &File, metadata: &std::fs::Metadata) -> Fingerprint {
    block_identity_at(
        Path::new(SYSFS),
        metadata.rdev(),
        block_size_bytes(file),
        || loop_status(file),
    )
}

fn block_identity_at(
    sysfs: &Path,
    rdev: u64,
    device_bytes: Option<u64>,
    read_status: impl FnOnce() -> io::Result<Option<LoopStatus>>,
) -> Fingerprint {
    let Ok(topology) = block_topology(sysfs, rdev) else {
        return Fingerprint::unusable([0u8; 32]);
    };
    // 块设备节点的 st_size 恒为 0；真实容量只来自 BLKGETSIZE64，读不到就失败关闭，
    // 不把缺失容量当成 0 参与身份。
    let Some(device_bytes) = device_bytes else {
        return Fingerprint::unusable([0u8; 32]);
    };
    // 分区身份必须带上所在整盘与分区自身的位置：同一块盘的不同分区是不同的目标。
    if let Some(fingerprint) = hardware_identity(&topology, device_bytes) {
        return fingerprint;
    }
    // loop 设备没有 WWN/EUI/序列号，但它的内核映射快照是稳定事实：承载文件身份 +
    // 映射偏移/限长 + 设备容量 + 分区起点与长度足以跨次识别同一目标。
    let status = read_status().ok().flatten();
    if let Some(fingerprint) = loop_identity(&topology, Some(device_bytes), status) {
        return fingerprint;
    }
    Fingerprint::unusable([0u8; 32])
}

/// 设备自身给出的稳定身份：WWN、序列号、dm/uuid、md/uuid 与真实设备容量。
fn hardware_identity(topology: &Topology, device_bytes: u64) -> Option<Fingerprint> {
    let base = &topology.disk;
    let mut hasher = Sha256::new();
    if let Some(wwid) = sysfs_text(&base.join("device/wwid")) {
        hasher.update(b"wwid\0");
        hasher.update(wwid.as_bytes());
    } else if let Some(serial) = stable_serial(&base.join("device/serial")) {
        hasher.update(b"serial\0");
        hasher.update(serial.as_bytes());
    } else if let Some(uuid) = sysfs_text(&base.join("dm/uuid")) {
        hasher.update(b"dm\0");
        hasher.update(uuid.as_bytes());
    } else {
        let uuid = sysfs_text(&base.join("md/uuid"))?;
        hasher.update(b"md\0");
        hasher.update(uuid.as_bytes());
    }
    hasher.update(
        topology
            .partition
            .map_or(0, |(start, _)| start)
            .to_le_bytes(),
    );
    hasher.update(topology.partition.map_or(0, |(_, size)| size).to_le_bytes());
    hasher.update(device_bytes.to_le_bytes());
    Some(Fingerprint::strong(hasher.finalize().into()))
}

/// 序列号必须两次读取一致才算可重复；读一次就采信会把不稳定的值当身份。
fn stable_serial(path: &Path) -> Option<String> {
    let first = sysfs_text(path)?;
    let second = sysfs_text(path)?;
    (first == second).then_some(first)
}

/// loop 设备：内核映射快照 + 设备容量 + 分区位置。
///
/// 映射快照或设备容量缺失时返回 `None`，不按 0 猜；承载文件身份取自
/// `LOOP_GET_STATUS64` 同一快照的 `(lo_device, lo_inode)`，不读路径文本。
fn loop_identity(
    topology: &Topology,
    device_bytes: Option<u64>,
    status: Option<LoopStatus>,
) -> Option<Fingerprint> {
    let status = status?;
    let device_bytes = device_bytes?;
    let mut hasher = Sha256::new();
    hasher.update(b"loop-ioctl\0");
    hasher.update(status.device.to_le_bytes());
    hasher.update(status.inode.to_le_bytes());
    hasher.update(status.offset.to_le_bytes());
    hasher.update(status.sizelimit.to_le_bytes());
    hasher.update(device_bytes.to_le_bytes());
    let (start, size) = topology.partition.unwrap_or((0, 0));
    hasher.update(start.to_le_bytes());
    hasher.update(size.to_le_bytes());
    Some(Fingerprint::strong(hasher.finalize().into()))
}

/// 块设备的逻辑扇区字节数；内核不报告时为空。
pub(super) fn block_sector_size(file: &File) -> Option<u64> {
    let mut value: libc::c_uint = 0;
    // SAFETY: BLKSSZGET 把逻辑扇区字节数写入 c_uint；fd 由打开的句柄保证有效。
    let result = unsafe { libc::ioctl(file.as_raw_fd(), libc::BLKSSZGET, &mut value) };
    if result == 0 && value > 0 {
        Some(u64::from(value))
    } else {
        None
    }
}

/// 用真实的 `BLKRRPART` 探测块层能力，而不是看 `euid` 或 `CapEff`：重读分区表
/// 是幂等操作，成功或返回 `EBUSY`（设备忙但能力存在）算可写，`EPERM`/`EACCES`
/// 与其余错误按不可写处理。
pub(super) fn block_view_writable(path: &Path) -> bool {
    let Ok(file) = OpenOptions::new().read(true).write(true).open(path) else {
        return false;
    };
    // BLKRRPART：让内核丢弃并重读分区表。
    const BLKRRPART: libc::Ioctl = 0x125f;
    // SAFETY: fd 来自刚打开的设备；BLKRRPART 不读取用户缓冲。
    if unsafe { libc::ioctl(file.as_raw_fd(), BLKRRPART) } == 0 {
        return true;
    }
    io::Error::last_os_error().raw_os_error() == Some(libc::EBUSY)
}

/// 已遍历的 holders；`complete=false` 表示到达深度上限，列表不能用于证明无占用。
#[derive(Debug)]
pub(super) struct Holders {
    pub(super) names: Vec<String>,
    pub(super) complete: bool,
}

/// 按 class 名称收集 holders；生产占用探测使用 rdev 定位后的
/// [`holders_at_node`]，这个入口供临时 sysfs 单元测试使用。
#[cfg(test)]
pub(super) fn holders(sysfs: &Path, name: &str) -> io::Result<Holders> {
    let block_root = sysfs.join("class/block");
    let base = block_root.join(name);
    if !base.exists() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("{} has no sysfs node", base.display()),
        ));
    }
    holders_in(&block_root, name)
}

/// 从已由 rdev 确认的设备目录递归收集 holders。
pub(super) fn holders_at_node(directory: &Path) -> io::Result<Holders> {
    holders_from(directory.to_path_buf())
}

/// 在给定的 block 根下按设备名递归收集 holders。
pub(super) fn holders_in(block_root: &Path, name: &str) -> io::Result<Holders> {
    holders_from(block_root.join(name))
}

/// 沿 sysfs 中的实际 holder 目录递归，不通过设备名重新解析目标。
fn holders_from(base: PathBuf) -> io::Result<Holders> {
    let mut found = Vec::new();
    let mut complete = true;
    let mut frontier = vec![(base, 0usize)];
    while let Some((current, level)) = frontier.pop() {
        if level >= HOLDERS_DEPTH {
            complete = false;
            continue;
        }
        let directory = current.join("holders");
        let entries = match std::fs::read_dir(&directory) {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        for entry in entries {
            let entry = entry?;
            let holder = entry.file_name().to_string_lossy().into_owned();
            if !found.contains(&holder) {
                found.push(holder);
                frontier.push((entry.path(), level + 1));
            }
        }
    }
    Ok(Holders {
        names: found,
        complete,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::platform::linux::testutil::temporary_root;

    const PROC_HEADER: &str = "major minor  #blocks  name\n\n";

    fn write_proc_partitions(path: &Path, records: &[&str]) {
        let mut text = PROC_HEADER.to_owned();
        for record in records {
            text.push_str(record);
            text.push('\n');
        }
        std::fs::write(path, text).expect("临时 /proc/partitions 可写");
    }

    fn make_partition(disk: &Path, name: &str, dev: &str, number: Option<u32>) -> PathBuf {
        let directory = disk.join(name);
        std::fs::create_dir_all(directory.join("holders")).expect("分区目录可建立");
        std::fs::write(directory.join("dev"), format!("{dev}\n")).expect("dev 可写");
        if let Some(number) = number {
            std::fs::write(directory.join("partition"), format!("{number}\n"))
                .expect("partition 可写");
        }
        directory
    }

    fn entry_numbers(entries: &[KernelPartitionEntry]) -> Vec<u32> {
        let mut numbers: Vec<u32> = entries.iter().map(|entry| entry.number).collect();
        numbers.sort_unstable();
        numbers
    }

    fn proc_record(major: u32, minor: u32, name: &str) -> ProcPartition {
        ProcPartition {
            major,
            minor,
            name: name.to_owned(),
        }
    }

    fn make_dev(major: u32, minor: u32) -> u64 {
        (u64::from(major & 0x0fff) << 8)
            | (u64::from(major & 0xffff_f000) << 32)
            | u64::from(minor & 0xff)
            | (u64::from(minor & 0xffff_ff00) << 12)
    }

    #[test]
    fn linux_device_numbers_cover_high_major_and_minor_bits() {
        for (major, minor) in [
            (0, 0),
            (8, 0),
            (259, 7),
            (0x1234, 0x5678),
            (0x1234_5678, 0x9abc_def0),
            (u32::MAX, u32::MAX),
        ] {
            let rdev = make_dev(major, minor);
            assert_eq!(device_numbers(rdev), (major, minor), "rdev={rdev:#x}");
        }
        assert_eq!(make_dev(8, 0), 0x800);
        assert_eq!(make_dev(259, 7), 0x10307);
    }

    #[test]
    fn proc_membership_separates_active_candidates_from_removal_remnants() {
        let root = temporary_root("enumerated-partition-proc");
        let disk = root.join("sysfs/devices/pci/sda");
        std::fs::create_dir_all(&disk).expect("整盘目录可建立");
        let proc = root.join("proc/partitions");
        std::fs::create_dir_all(proc.parent().expect("proc 根")).expect("proc 根可建立");

        let ordinary = disk.join("holders");
        std::fs::create_dir_all(&ordinary).expect("普通 holders 目录可建立");
        let active = make_partition(&disk, "sda1", "8:1", Some(1));
        let surviving = make_partition(&disk, "sda2", "8:2", Some(2));
        let zero_length = make_partition(&disk, "sda3", "8:3", Some(3));

        write_proc_partitions(
            &proc,
            &[
                "8 0 1000000 sda",
                "8 1 1000000 sda1",
                "8 2 1000000 sda2",
                "8 3 0 sda3",
            ],
        );
        let entries = kernel_partition_entries(&proc, &disk).expect("在册分区与普通目录可分类");
        assert_eq!(entry_numbers(&entries), vec![1, 2, 3]);

        std::fs::remove_file(zero_length.join("dev")).expect("dev 暂时缺失");
        let entries = kernel_partition_entries(&proc, &disk)
            .expect("partition 与 proc 已确认的候选不因 dev 缺失被否决");
        assert_eq!(entry_numbers(&entries), vec![1, 2, 3]);
        std::fs::write(zero_length.join("dev"), b"8:3\n").expect("恢复 dev");

        std::fs::remove_file(active.join("partition")).expect("删除 sda1 的 partition");
        let error = kernel_partition_entries(&proc, &disk)
            .expect_err("proc 在册但 partition 缺失时必须使全集 Unknown");
        assert_eq!(error.kind(), io::ErrorKind::NotFound, "{error}");
        assert!(error.to_string().contains("sda1"), "{error}");

        std::fs::remove_file(active.join("dev")).expect("dev 也消失，但 proc 仍在册");
        assert!(
            kernel_partition_entries(&proc, &disk).is_err(),
            "不能仅因 dev 缺失就把 proc 在册的活跃候选当普通目录"
        );

        // 最小残影反例：proc 已摘除，dev 与 partition 都消失，目录/inode 仍在。
        write_proc_partitions(
            &proc,
            &["8 0 1000000 sda", "8 2 1000000 sda2", "8 3 0 sda3"],
        );
        let entries = kernel_partition_entries(&proc, &disk)
            .expect("proc 已无成员的无 dev/partition 残影应省略");
        assert_eq!(entry_numbers(&entries), vec![2, 3]);
        assert!(active.is_dir(), "残影目录与 inode 仍存在");

        // proc 已摘除但 dev 尚未删除，也不能继续把它当活跃分区。
        std::fs::write(active.join("dev"), b"8:1\n").expect("恢复尚未清理的 dev");
        let entries = kernel_partition_entries(&proc, &disk)
            .expect("proc 已移除且 partition 缺失时即使 dev 仍在也应省略");
        assert_eq!(entry_numbers(&entries), vec![2, 3]);

        // 零长度项被 /proc 跳过，但已有 partition 属性仍证明它是候选。
        write_proc_partitions(&proc, &["8 0 1000000 sda", "8 2 1000000 sda2"]);
        let entries = kernel_partition_entries(&proc, &disk)
            .expect("零长度但 partition 属性存在的候选不能被 proc 过滤");
        assert_eq!(entry_numbers(&entries), vec![2, 3]);

        // 已定位整盘的契约不变：它有 rdev 身份，partition NotFound 就是整盘。
        assert_eq!(kernel_partition_number(&disk).expect("整盘"), None);
        assert!(surviving.exists());
        assert!(zero_length.exists());
        std::fs::remove_dir_all(&root).expect("清理临时根");
    }

    #[test]
    fn registered_candidate_with_unreadable_or_invalid_partition_fails_closed() {
        let root = temporary_root("enumerated-partition-bad-attribute");
        let disk = root.join("sda");
        let proc = root.join("partitions");
        let child = make_partition(&disk, "sda1", "8:1", None);
        write_proc_partitions(&proc, &["8 0 1000 sda", "8 1 1000 sda1"]);

        std::fs::create_dir(child.join("partition")).expect("目录占位使读取失败");
        assert!(
            kernel_partition_entries(&proc, &disk).is_err(),
            "在册分区的 partition 非 NotFound 读取错误必须上抛"
        );
        std::fs::remove_dir(child.join("partition")).expect("移除目录占位");

        for contents in ["broken\n", "0\n", "\n"] {
            std::fs::write(child.join("partition"), contents).expect("写入非法属性");
            assert!(
                kernel_partition_entries(&proc, &disk).is_err(),
                "非法 partition 内容必须失败：{contents:?}"
            );
        }
        std::fs::remove_dir_all(&root).expect("清理临时根");
    }

    #[test]
    fn missing_or_malformed_proc_partitions_is_not_an_empty_member_set() {
        let root = temporary_root("enumerated-partition-proc-errors");
        let disk = root.join("sda");
        make_partition(&disk, "sda1", "8:1", Some(1));
        let proc = root.join("partitions");

        let missing = kernel_partition_entries(&proc, &disk)
            .expect_err("proc 缺失不能被解析为空集或用来豁免候选");
        assert_eq!(missing.kind(), io::ErrorKind::NotFound, "{missing}");

        for (index, contents) in [
            "",
            "major minor #blocks name\nnot-a-record\n",
            "8 0 1000 sda\n8 1 1000 sda1 extra\n",
            "major minor #blocks name\n8:x 1000 sda1\n",
        ]
        .into_iter()
        .enumerate()
        {
            std::fs::write(&proc, contents).expect("写入畸形 proc");
            let error = kernel_partition_entries(&proc, &disk)
                .expect_err("缺失表头或畸形记录必须使整张表不可用");
            assert_eq!(
                error.kind(),
                io::ErrorKind::InvalidData,
                "case {index}: {error}"
            );
        }
        std::fs::remove_dir_all(&root).expect("清理临时根");
    }

    #[test]
    fn unrelated_proc_rows_and_other_disks_do_not_change_target_classification() {
        let root = temporary_root("enumerated-partition-other-disks");
        let disk = root.join("sda");
        let proc = root.join("partitions");
        let remnant = make_partition(&disk, "sda1", "8:1", None);
        std::fs::remove_file(remnant.join("dev")).expect("本盘残影 dev 已消失");
        let ordinary = disk.join("device");
        std::fs::create_dir_all(&ordinary).expect("普通 device 目录可建立");
        let other_disk = root.join("sdb");
        let other_child = other_disk.join("sdb1");
        std::fs::create_dir_all(&other_child).expect("另一磁盘目录可建立");
        std::fs::write(other_child.join("dev"), b"8:17\n").expect("另一分区 dev 可写");
        std::fs::write(other_child.join("partition"), b"1\n").expect("另一分区号可写");
        std::fs::remove_dir_all(&other_disk).expect("其他磁盘 sysfs 消失");

        write_proc_partitions(
            &proc,
            &[
                "8 0 1000 sda",
                "8 16 1000 sdb",
                "8 17 1000 sdb1",
                "259 7 1000 nvme0n1p7",
                "8 1 1000 sdb1",
            ],
        );
        let entries = kernel_partition_entries(&proc, &disk)
            .expect("其他磁盘的记录不能把本盘残影变成在册分区");
        assert!(entries.is_empty(), "{entries:?}");

        std::fs::write(remnant.join("partition"), b"1\n").expect("先恢复可读 partition");
        std::fs::write(remnant.join("dev"), b"8:99\n").expect("与 proc 记录冲突的 dev");
        write_proc_partitions(&proc, &["8 0 1000 sda", "8 1 1000 sda1"]);
        assert!(
            kernel_partition_entries(&proc, &disk).is_err(),
            "同名 proc 记录与可读 dev 不一致时不能任选一种身份"
        );
        std::fs::remove_dir_all(&root).expect("清理临时根");
    }

    #[test]
    fn duplicate_numbers_and_attribute_only_candidates_are_preserved() {
        let root = temporary_root("enumerated-partition-duplicates");
        let disk = root.join("nvme0n1");
        let proc = root.join("partitions");
        make_partition(&disk, "nvme0n1p1", "259:1", Some(1));
        make_partition(&disk, "nvme0n1p1-copy", "259:2", Some(1));
        let adding = disk.join("nvme0n1p9");
        std::fs::create_dir_all(&adding).expect("添加中目录可建立");
        std::fs::write(adding.join("partition"), b"9\n").expect("partition 先可见");

        // proc 不含 p9，模拟 part_tbl 成员记录尚不可见；已有属性仍须保留。
        write_proc_partitions(&proc, &["259 0 1000 nvme0n1", "259 1 1000 nvme0n1p1"]);
        let entries = kernel_partition_entries(&proc, &disk).expect("候选与重复号码应保留");
        assert_eq!(entry_numbers(&entries), vec![1, 1, 9]);
        std::fs::remove_dir_all(&root).expect("清理临时根");
    }

    #[test]
    fn invalid_or_unreadable_dev_fails_for_a_registered_partition() {
        let root = temporary_root("enumerated-partition-dev-errors");
        let disk = root.join("sda");
        let proc = root.join("partitions");
        write_proc_partitions(&proc, &["8 0 1000 sda", "8 1 1000 sda1"]);
        let child = disk.join("sda1");
        std::fs::create_dir_all(&child).expect("候选可建立");
        std::fs::write(child.join("partition"), b"1\n").expect("partition 可写");
        for contents in ["not-a-device\n", "8:1:2\n"] {
            std::fs::write(child.join("dev"), contents).expect("非法 dev 可写");
            assert!(
                kernel_partition_entries(&proc, &disk).is_err(),
                "在册候选的非法 dev 必须失败：{contents:?}"
            );
        }
        std::fs::remove_file(child.join("dev")).expect("移除 dev 文件");
        std::fs::create_dir(child.join("dev")).expect("目录占位使 dev 不可读");
        assert!(kernel_partition_entries(&proc, &disk).is_err());
        std::fs::remove_dir_all(&root).expect("清理临时根");
    }

    #[test]
    fn registered_record_without_a_direct_sysfs_child_is_an_error() {
        let root = temporary_root("enumerated-partition-missing-child");
        let disk = root.join("sda");
        std::fs::create_dir_all(disk.join("holders")).expect("普通 holders 可建立");
        std::fs::write(disk.join("dev"), b"8:0\n").expect("整盘 dev 可写");
        let proc = root.join("partitions");
        write_proc_partitions(&proc, &["8 0 1000 sda", "8 1 1000 sda1"]);
        let error = kernel_partition_entries(&proc, &disk)
            .expect_err("proc 持续在册但 read_dir/直接路径都没有子项必须失败");
        assert_eq!(error.kind(), io::ErrorKind::NotFound, "{error}");
        assert!(error.to_string().contains("sda1"), "{error}");
        std::fs::remove_dir_all(&root).expect("清理临时根");
    }

    #[test]
    fn a_registered_record_that_disappears_on_recheck_may_be_omitted() {
        let root = temporary_root("enumerated-partition-recheck");
        let disk = root.join("sda");
        std::fs::create_dir_all(&disk).expect("整盘目录可建立");
        std::fs::write(disk.join("dev"), b"8:0\n").expect("整盘 dev 可写");
        let first = vec![
            ProcPartition {
                major: 8,
                minor: 0,
                name: "sda".to_owned(),
            },
            ProcPartition {
                major: 8,
                minor: 1,
                name: "sda1".to_owned(),
            },
        ];
        let second = vec![first[0].clone()];
        let mut reads = 0;
        let entries = kernel_partition_entries_with(&disk, || {
            reads += 1;
            Ok(if reads == 1 {
                first.clone()
            } else {
                second.clone()
            })
        })
        .expect("初读在册、复查已摘除的并发删除应允许");
        assert!(entries.is_empty(), "{entries:?}");
        assert_eq!(reads, 2);
        std::fs::remove_dir_all(&root).expect("清理临时根");
    }

    #[test]
    fn proc_recheck_rejects_the_old_whole_disk_record_disappearing() {
        let root = temporary_root("enumerated-partition-recheck-disk-disappeared");
        let disk = root.join("sda");
        std::fs::create_dir_all(&disk).expect("整盘目录可建立");
        std::fs::write(disk.join("dev"), b"8:0\n").expect("整盘 dev 可写");
        let first = vec![proc_record(8, 0, "sda"), proc_record(8, 1, "sda1")];
        // 精确两帧：旧整盘 (8:0,sda) 消失，复读只剩另一块盘 (8:2,sdb)。
        // 不能因 sysfs 目录仍叫 sda 就回退名字，并把这次换盘当成仅 sda1 消失。
        let second = vec![proc_record(8, 2, "sdb")];
        let mut reads = 0;

        let error = kernel_partition_entries_with(&disk, || {
            reads += 1;
            Ok(if reads == 1 {
                first.clone()
            } else {
                second.clone()
            })
        })
        .expect_err("旧整盘 proc 行消失后不得继续做分区集合差集");

        assert_eq!(error.kind(), io::ErrorKind::InvalidData, "{error}");
        let message = error.to_string();
        assert!(
            message.contains("changed during enumeration")
                || message.contains("disk identity changed"),
            "错误必须归类为枚举期间身份或成员变化：{message}"
        );
        assert_eq!(reads, 2, "失败项只触发一次 proc 复读");
        std::fs::remove_dir_all(&root).expect("清理临时根");
    }

    #[test]
    fn proc_recheck_rejects_a_changed_whole_disk_sysfs_dev() {
        let root = temporary_root("enumerated-partition-recheck-disk-dev-changed");
        let disk = root.join("sda");
        std::fs::create_dir_all(&disk).expect("整盘目录可建立");
        std::fs::write(disk.join("dev"), b"8:0\n").expect("初读整盘 dev 可写");
        let records = vec![proc_record(8, 0, "sda"), proc_record(8, 1, "sda1")];
        let mut reads = 0;

        let error = kernel_partition_entries_with(&disk, || {
            reads += 1;
            if reads == 1 {
                // disk_dev 在首次 read_proc 前已取得；让其后的复读看到另一个整盘 dev。
                std::fs::write(disk.join("dev"), b"8:2\n").expect("改写复读时的整盘 dev");
            }
            Ok(records.clone())
        })
        .expect_err("proc 名字未变也不能掩盖 sysfs 整盘设备号改变");

        assert_eq!(error.kind(), io::ErrorKind::InvalidData, "{error}");
        assert!(
            error.to_string().contains("changed during enumeration"),
            "{error}"
        );
        assert_eq!(reads, 2);
        std::fs::remove_dir_all(&root).expect("清理临时根");
    }

    #[test]
    fn later_failures_reuse_the_single_proc_recheck_snapshot() {
        let root = temporary_root("enumerated-partition-recheck-bounded");
        let disk = root.join("sda");
        std::fs::create_dir_all(&disk).expect("整盘目录可建立");
        std::fs::write(disk.join("dev"), b"8:0\n").expect("整盘 dev 可写");
        let first = vec![
            proc_record(8, 0, "sda"),
            proc_record(8, 1, "sda1"),
            proc_record(8, 2, "sda2"),
        ];
        let second = vec![proc_record(8, 0, "sda"), proc_record(8, 2, "sda2")];
        let mut reads = 0;

        let error = kernel_partition_entries_with(&disk, || {
            reads += 1;
            Ok(if reads == 1 {
                first.clone()
            } else {
                second.clone()
            })
        })
        .expect_err("sda1 消失只能豁免它自己，持续在册的 sda2 仍必须失败");

        assert!(error.to_string().contains("sda2"), "{error}");
        assert_eq!(reads, 2, "后续失败不得再次读取 proc");
        std::fs::remove_dir_all(&root).expect("清理临时根");
    }

    #[test]
    fn proc_recheck_rejects_a_partition_added_after_child_enumeration() {
        let root = temporary_root("enumerated-partition-recheck-added");
        let disk = root.join("sda");
        std::fs::create_dir_all(&disk).expect("整盘目录可建立");
        std::fs::write(disk.join("dev"), b"8:0\n").expect("整盘 dev 可写");
        let first = vec![proc_record(8, 0, "sda"), proc_record(8, 1, "sda1")];
        let second = vec![proc_record(8, 0, "sda"), proc_record(8, 2, "sda2")];
        let mut reads = 0;

        let error = kernel_partition_entries_with(&disk, || {
            reads += 1;
            if reads == 1 {
                // read_dir 已结束；新增的 sda2 不在初次 children 中。
                make_partition(&disk, "sda2", "8:2", Some(2));
                Ok(first.clone())
            } else {
                Ok(second.clone())
            }
        })
        .expect_err("复读发现初次枚举未见的新在册分区时不能返回不完整空集");

        assert_eq!(error.kind(), io::ErrorKind::InvalidData, "{error}");
        assert!(
            error.to_string().contains("membership"),
            "错误必须说明成员变化：{error}"
        );
        assert!(
            error.to_string().contains("changed during enumeration"),
            "{error}"
        );
        assert!(error.to_string().contains("sda2"), "{error}");
        assert_eq!(reads, 2);
        std::fs::remove_dir_all(&root).expect("清理临时根");
    }

    #[test]
    fn proc_recheck_does_not_excuse_an_identity_change_beyond_the_failed_record() {
        let root = temporary_root("enumerated-partition-recheck-identity");
        let disk = root.join("sda");
        std::fs::create_dir_all(&disk).expect("整盘目录可建立");
        std::fs::write(disk.join("dev"), b"8:0\n").expect("整盘 dev 可写");
        make_partition(&disk, "sda2", "8:2", Some(2));
        let first = vec![
            proc_record(8, 0, "sda"),
            proc_record(8, 1, "sda1"),
            proc_record(8, 2, "sda2"),
        ];
        let second = vec![proc_record(8, 0, "sda"), proc_record(8, 9, "sda2")];
        let mut reads = 0;

        let error = kernel_partition_entries_with(&disk, || {
            reads += 1;
            Ok(if reads == 1 {
                first.clone()
            } else {
                second.clone()
            })
        })
        .expect_err("旧失败项消失不能掩盖 sda2 的设备号变化");

        assert!(
            error.to_string().contains("changed during enumeration"),
            "{error}"
        );
        assert!(error.to_string().contains("sda2"), "{error}");
        assert_eq!(reads, 2);
        std::fs::remove_dir_all(&root).expect("清理临时根");
    }

    #[test]
    fn proc_recheck_rejects_another_record_disappearing_with_the_failed_one() {
        let root = temporary_root("enumerated-partition-recheck-other-removed");
        let disk = root.join("sda");
        std::fs::create_dir_all(&disk).expect("整盘目录可建立");
        std::fs::write(disk.join("dev"), b"8:0\n").expect("整盘 dev 可写");
        make_partition(&disk, "sda2", "8:2", Some(2));
        let first = vec![
            proc_record(8, 0, "sda"),
            proc_record(8, 1, "sda1"),
            proc_record(8, 2, "sda2"),
        ];
        let second = vec![proc_record(8, 0, "sda")];
        let mut reads = 0;

        let error = kernel_partition_entries_with(&disk, || {
            reads += 1;
            Ok(if reads == 1 {
                first.clone()
            } else {
                second.clone()
            })
        })
        .expect_err("不能借 sda1 消失同时漏掉仍待确认的 sda2");

        assert_eq!(error.kind(), io::ErrorKind::InvalidData, "{error}");
        assert!(
            error.to_string().contains("changed during enumeration"),
            "{error}"
        );
        assert_eq!(reads, 2);
        std::fs::remove_dir_all(&root).expect("清理临时根");
    }

    #[test]
    fn unchanged_proc_membership_needs_only_the_initial_read() {
        let root = temporary_root("enumerated-partition-unchanged");
        let disk = root.join("sda");
        std::fs::create_dir_all(&disk).expect("整盘目录可建立");
        std::fs::write(disk.join("dev"), b"8:0\n").expect("整盘 dev 可写");
        make_partition(&disk, "sda1", "8:1", Some(1));
        let records = vec![proc_record(8, 0, "sda"), proc_record(8, 1, "sda1")];
        let mut reads = 0;

        let entries = kernel_partition_entries_with(&disk, || {
            reads += 1;
            Ok(records.clone())
        })
        .expect("无变化的在册分区应正常枚举");

        assert_eq!(entry_numbers(&entries), vec![1]);
        assert_eq!(reads, 1, "全部校验成功时不应额外读取 proc");
        std::fs::remove_dir_all(&root).expect("清理临时根");
    }

    #[test]
    fn sda2_present_in_the_initial_proc_snapshot_is_processed_normally() {
        let root = temporary_root("enumerated-partition-initial-sda2");
        let disk = root.join("sda");
        std::fs::create_dir_all(&disk).expect("整盘目录可建立");
        std::fs::write(disk.join("dev"), b"8:0\n").expect("整盘 dev 可写");
        make_partition(&disk, "sda1", "8:1", Some(1));
        make_partition(&disk, "sda2", "8:2", Some(2));
        let records = vec![
            proc_record(8, 0, "sda"),
            proc_record(8, 1, "sda1"),
            proc_record(8, 2, "sda2"),
        ];
        let mut reads = 0;

        let entries = kernel_partition_entries_with(&disk, || {
            reads += 1;
            Ok(records.clone())
        })
        .expect("初次快照已含 sda2 时应直接处理");

        assert_eq!(entry_numbers(&entries), vec![1, 2]);
        assert_eq!(reads, 1);
        std::fs::remove_dir_all(&root).expect("清理临时根");
    }

    #[test]
    fn exact_kernel_name_predicate_isolates_similar_disk_names() {
        assert_eq!(partition_name("sda", "sda1"), PartitionName::Number(1));
        assert_eq!(partition_name("sda", "sda1p1"), PartitionName::Unrelated);
        assert_eq!(partition_name("sda", "sdaa1"), PartitionName::Unrelated);
        assert_eq!(partition_name("sda", "sdb1"), PartitionName::Unrelated);
        assert_eq!(
            partition_name("nvme0n1", "nvme0n1p1"),
            PartitionName::Number(1)
        );
        assert_eq!(
            partition_name("nvme0n1", "nvme0n10"),
            PartitionName::Unrelated
        );
        assert_eq!(
            partition_name("nvme0n1", "nvme0n1p0"),
            PartitionName::Invalid
        );
        assert_eq!(
            partition_name("nvme0n1", "nvme0n1p4294967296"),
            PartitionName::Invalid
        );

        let root = temporary_root("enumerated-partition-similar-names");
        let disk = root.join("sda");
        std::fs::create_dir_all(&disk).expect("本盘目录可建立");
        std::fs::write(disk.join("dev"), b"8:0\n").expect("整盘 dev 可写");
        let proc = root.join("partitions");
        write_proc_partitions(
            &proc,
            &["8 0 1000 sda", "8 1 1000 sdaa1", "259 7 1000 nvme0n10p1"],
        );
        assert!(
            kernel_partition_entries(&proc, &disk)
                .expect("近似但属于其他盘的记录不应要求本盘子项")
                .is_empty()
        );
        std::fs::remove_dir_all(&root).expect("清理临时根");
    }

    #[test]
    fn a_normal_disk_with_only_non_partition_directories_has_no_entries() {
        let root = temporary_root("enumerated-normal-disk");
        let disk = root.join("sda");
        for name in ["holders", "device", "queue"] {
            std::fs::create_dir_all(disk.join(name)).expect("普通 sysfs 子目录可建立");
        }
        std::fs::write(disk.join("dev"), b"8:0\n").expect("整盘 dev 可写");
        let proc = root.join("partitions");
        write_proc_partitions(&proc, &["8 0 1000 sda"]);
        assert!(
            kernel_partition_entries(&proc, &disk)
                .expect("无分区整盘应得到已知空集")
                .is_empty()
        );
        std::fs::remove_dir_all(&root).expect("清理临时根");
    }

    #[test]
    fn cciss_proc_prefix_maps_to_the_sysfs_bang_directory_without_changing_suffix() {
        let root = temporary_root("enumerated-cciss");
        let disk = root.join("cciss!c0d0");
        let child = disk.join("cciss!c0d0p1");
        std::fs::create_dir_all(&child).expect("cciss 分区目录可建立");
        std::fs::write(disk.join("dev"), b"104:0\n").expect("整盘 dev 可写");
        std::fs::write(child.join("dev"), b"104:1\n").expect("分区 dev 可写");
        std::fs::write(child.join("partition"), b"1\n").expect("partition 可写");
        let proc = root.join("partitions");
        write_proc_partitions(&proc, &["104 0 1000 cciss/c0d0", "104 1 1000 cciss/c0d0p1"]);
        let entries = kernel_partition_entries(&proc, &disk).expect("cciss 前缀差异可核对");
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].number, 1);
        assert_eq!(entries[0].directory, child);
        std::fs::remove_dir_all(&root).expect("清理临时根");
    }

    #[test]
    fn observed_directory_disappearance_and_replacement_remain_errors() {
        let root = temporary_root("enumerated-partition-race");
        let vanished = root.join("sda1");
        std::fs::create_dir_all(&vanished).expect("曾被枚举的目录可建立");
        let observed = std::fs::metadata(&vanished).expect("枚举时元数据");
        std::fs::remove_dir_all(&vanished).expect("模拟目录消失");
        let error = ensure_same_enumerated_directory(&vanished, &observed)
            .expect_err("曾出现的目录消失不能被当成残影跳过");
        assert_eq!(error.kind(), io::ErrorKind::NotFound, "{error}");
        assert!(error.to_string().contains("disappeared"), "{error}");

        let replaced = root.join("sda2");
        std::fs::create_dir_all(&replaced).expect("原目录可建立");
        let observed = std::fs::metadata(&replaced).expect("原 inode");
        std::fs::remove_dir_all(&replaced).expect("删除原目录");
        // 文件系统可能把刚释放的 inode 立即分给下一个目录，重建出的同名目录因此
        // 可能拿到原 inode，替换场景构造不出来。复用时先创建一批临时目录占住被
        // 释放的 inode，再重建同名目录，使新目录拿到别的 inode；扰动耗尽仍复用
        // 则报错终止。
        const REPLACEMENT_ATTEMPTS: usize = 8;
        const PERTURBATION_DIRECTORIES: usize = 64;
        let mut rebuilt = false;
        for attempt in 0..REPLACEMENT_ATTEMPTS {
            if attempt > 0 {
                for index in 0..PERTURBATION_DIRECTORIES {
                    let probe = root.join(format!("rebuild-probe-{attempt}-{index}"));
                    std::fs::create_dir_all(&probe).expect("扰动目录可建立");
                }
            }
            std::fs::create_dir_all(&replaced).expect("同名目录重建");
            let metadata = std::fs::metadata(&replaced).expect("重建后的元数据");
            if (metadata.dev(), metadata.ino()) == (observed.dev(), observed.ino()) {
                std::fs::remove_dir_all(&replaced).expect("复用原 inode 后可再次删除");
            } else {
                rebuilt = true;
                break;
            }
        }
        assert!(
            rebuilt,
            "重建目录在 {REPLACEMENT_ATTEMPTS} 轮扰动后仍复用原 inode，\
             本机文件系统构造不出同名替换场景"
        );
        let error = ensure_same_enumerated_directory(&replaced, &observed)
            .expect_err("同名替换不能冒充原来的候选");
        assert_eq!(error.kind(), io::ErrorKind::NotFound, "{error}");
        assert!(error.to_string().contains("replaced"), "{error}");
        std::fs::remove_dir_all(&root).expect("清理临时根");
    }

    #[test]
    fn block_topology_uses_rdev_not_a_device_name() {
        let root = temporary_root("rdev-sysfs");
        let sysfs = root.join("sysfs");
        let node = sysfs.join("dev/block/259:7");
        std::fs::create_dir_all(node.join("device")).expect("设备目录可建立");
        std::fs::write(node.join("dev"), "259:7\n").expect("dev 可写");
        std::fs::write(node.join("device/wwid"), "wwid-zero\n").expect("wwid 可写");

        let topology = block_topology(&sysfs, make_dev(259, 7)).expect("按 rdev 可定位");
        assert_eq!(topology.disk, node);
        assert_eq!(topology.partition, None);
        let identity = block_identity_at(&sysfs, make_dev(259, 7), Some(4096), || Ok(None));
        assert_eq!(
            identity.strength(),
            diskedit_core::fingerprint::Strength::Strong
        );
        let larger = block_identity_at(&sysfs, make_dev(259, 7), Some(8192), || Ok(None));
        assert_eq!(
            larger.strength(),
            diskedit_core::fingerprint::Strength::Strong
        );
        assert!(!identity.matches(larger), "硬件身份必须包含真实设备容量");
        let missing_capacity = block_identity_at(&sysfs, make_dev(259, 7), None, || Ok(None));
        assert_eq!(
            missing_capacity.strength(),
            diskedit_core::fingerprint::Strength::Unusable,
            "容量读不到时必须失败关闭，不能按 0 拼身份"
        );

        // class 回退同样读取 dev 属性；目录名与调用方可能使用的名字无关。
        let fallback = root.join("fallback-sysfs");
        let class_node = fallback.join("class/block/other-name");
        std::fs::create_dir_all(class_node.join("device")).expect("class 设备可建立");
        std::fs::write(class_node.join("dev"), "8:19\n").expect("dev 可写");
        std::fs::write(class_node.join("device/wwid"), "wwid-fallback\n").expect("wwid 可写");
        let fallback_topology = block_topology(&fallback, make_dev(8, 19)).expect("class 回退");
        assert_eq!(fallback_topology.disk, class_node);

        let disk = root.join("devices/sda");
        let partition = disk.join("sda1");
        std::fs::create_dir_all(&partition).expect("分区目录可建立");
        std::fs::write(partition.join("partition"), b"1\n").expect("partition 属性可写");
        std::fs::write(partition.join("start"), b"2048\n").expect("start 可写");
        std::fs::write(partition.join("size"), b"4096\n").expect("size 可写");
        let partition_topology = topology_at_node(&partition).expect("分区拓扑可解析");
        assert_eq!(partition_topology.disk, disk);
        assert_eq!(partition_topology.partition, Some((2048, 4096)));

        // 同名节点存在但设备号不符时，不能用它拼出身份。
        let wrong = root.join("wrong-sysfs");
        let misleading = wrong.join("class/block/sdz");
        std::fs::create_dir_all(misleading.join("device")).expect("误导节点可建立");
        std::fs::write(misleading.join("dev"), "8:0\n").expect("别人的 dev 可写");
        std::fs::write(misleading.join("device/wwid"), "not-this-target\n").expect("wwid 可写");
        let missing = block_identity_at(&wrong, make_dev(8, 1), Some(4096), || Ok(None));
        assert_eq!(
            missing.strength(),
            diskedit_core::fingerprint::Strength::Unusable
        );

        std::fs::remove_dir_all(&root).expect("清理临时根");
    }

    fn link_holder(sysfs: &Path, device: &str, holder: &str) {
        let block = sysfs.join("class/block");
        let holders = block.join(device).join("holders");
        std::fs::create_dir_all(&holders).expect("holders 目录可建立");
        std::fs::create_dir_all(block.join(holder)).expect("holder 设备目录可建立");
        std::os::unix::fs::symlink(format!("../../{holder}"), holders.join(holder))
            .expect("holder 符号链接可建立");
    }

    #[test]
    fn verified_partition_uses_opened_rdev_number_and_sysfs_bytes() {
        let root = temporary_root("verified-partition-rdev");
        let sysfs = root.join("sysfs");
        let disk = sysfs.join("dev/block/8:0");
        let child = disk.join("sda1");
        std::fs::create_dir_all(&child).expect("分区 sysfs 可建立");
        std::fs::write(child.join("partition"), b"1\n").expect("分区号可写");
        std::fs::write(child.join("start"), b"2048\n").expect("start 可写");
        std::fs::write(child.join("size"), b"4096\n").expect("size 可写");
        let rdev = make_dev(8, 1);
        // /sys/dev/block/8:1 的规范目标就是上面的 child；用目录直接构造等价链接。
        std::fs::create_dir_all(sysfs.join("dev/block")).expect("dev 目录可建立");
        std::os::unix::fs::symlink(&child, sysfs.join("dev/block/8:1")).expect("rdev 链接可建立");

        let facts = verified_partition_at_rdev(&sysfs, rdev).expect("rdev 事实可读");
        assert_eq!(facts.number, 1);
        assert_eq!(facts.start_bytes, 2048 * 512);
        assert_eq!(facts.len_bytes, 4096 * 512);
        assert!(partition_below_disk(&disk, &facts));

        std::fs::write(child.join("size"), b"1024\n").expect("改成旧长度");
        let changed = verified_partition_at_rdev(&sysfs, rdev).expect("仍可解析");
        assert_ne!(
            changed.len_bytes,
            4096 * 512,
            "调用方必须按授权长度比较并拒绝"
        );
        std::fs::remove_dir_all(&root).expect("清理临时根");
    }

    #[test]
    fn holders_are_followed_through_every_layer() {
        let sysfs = temporary_root("holder-chain");
        // sda1 被 md0 占用，md0 又叠在 dm-0 之上：只查一层会漏掉 dm-0。
        link_holder(&sysfs, "sda1", "md0");
        link_holder(&sysfs, "md0", "dm-0");
        let found = holders(&sysfs, "sda1").expect("可读 holders");
        assert!(found.complete, "{found:?}");
        assert!(found.names.contains(&"md0".to_owned()), "{found:?}");
        assert!(found.names.contains(&"dm-0".to_owned()), "{found:?}");

        // 空闲设备没有上层。
        std::fs::create_dir_all(sysfs.join("class/block/sdb")).expect("设备节点");
        let idle = holders(&sysfs, "sdb").expect("可读 holders");
        assert!(idle.complete && idle.names.is_empty());

        // holders 展开止于深度上限，已有各层保留，结果明确标记为不完整。
        for depth in 0..HOLDERS_DEPTH + 2 {
            link_holder(&sysfs, &format!("h{depth}"), &format!("h{}", depth + 1));
        }
        link_holder(&sysfs, "sdc", "h0");
        let deep = holders(&sysfs, "sdc").expect("可读 holders");
        assert_eq!(deep.names.len(), HOLDERS_DEPTH);
        assert!(!deep.complete, "截断的 holders 链必须标记为不完整");

        std::fs::remove_dir_all(&sysfs).expect("清理临时根");
    }

    #[test]
    fn loop_identity_comes_from_the_kernel_status_snapshot_and_is_not_guessed() {
        let topology = Topology {
            disk: PathBuf::from("/sys/devices/virtual/block/loop0"),
            partition: None,
        };
        let base = LoopStatus {
            device: 0x0801,
            inode: 42,
            offset: 4096,
            sizelimit: 1_048_576,
        };
        let fingerprint = loop_identity(&topology, Some(1_048_576), Some(base))
            .expect("内核状态快照应给出强身份");
        assert_eq!(
            fingerprint.strength(),
            diskedit_core::fingerprint::Strength::Strong
        );
        for changed in [
            LoopStatus { inode: 43, ..base },
            LoopStatus {
                device: 0x0802,
                ..base
            },
            LoopStatus {
                offset: 8192,
                ..base
            },
            LoopStatus {
                sizelimit: 2_097_152,
                ..base
            },
        ] {
            let other = loop_identity(&topology, Some(1_048_576), Some(changed))
                .expect("字段变化仍应给出身份");
            assert!(
                !fingerprint.matches(other),
                "承载文件身份与映射范围任一字段变化都必须得到不同指纹: {changed:?}"
            );
        }
        let longer = loop_identity(&topology, Some(2_097_152), Some(base)).expect("设备容量变化");
        assert!(!fingerprint.matches(longer));
        let partitioned = Topology {
            disk: topology.disk.clone(),
            partition: Some((2048, 4096)),
        };
        let partition = loop_identity(&partitioned, Some(1_048_576), Some(base)).expect("分区快照");
        assert!(!fingerprint.matches(partition));
        assert!(
            loop_identity(&topology, Some(1_048_576), None).is_none(),
            "缺少内核状态时不得按 0 拼出身份"
        );
        assert!(
            loop_identity(&topology, None, Some(base)).is_none(),
            "缺少设备容量时不得按 0 拼出身份"
        );
    }

    #[test]
    fn loop_info64_matches_the_uapi_layout() {
        assert_eq!(std::mem::size_of::<LoopInfo64>(), 232);
        assert_eq!(std::mem::offset_of!(LoopInfo64, lo_device), 0);
        assert_eq!(std::mem::offset_of!(LoopInfo64, lo_inode), 8);
        assert_eq!(std::mem::offset_of!(LoopInfo64, lo_rdevice), 16);
        assert_eq!(std::mem::offset_of!(LoopInfo64, lo_offset), 24);
        assert_eq!(std::mem::offset_of!(LoopInfo64, lo_sizelimit), 32);
        assert_eq!(std::mem::offset_of!(LoopInfo64, lo_file_name), 56);
    }

    #[test]
    fn block_size_bytes_is_not_guessed_for_a_non_block_file() {
        let root = temporary_root("block-size-non-block");
        let path = root.join("ordinary-file");
        std::fs::write(&path, b"not a block device").expect("普通文件可写");
        let file = File::open(&path).expect("普通文件可打开");
        assert_eq!(block_size_bytes(&file), None);
        std::fs::remove_dir_all(&root).expect("清理临时根");
    }

    #[test]
    fn non_root_loop_status_queries_a_real_loop_node_when_ci_configures_it() {
        let required = std::env::var("DISKEDIT_REQUIRE_LOOP_RUNTIME").as_deref() == Ok("1");
        let Some(node) = std::env::var_os("DISKEDIT_LOOP_RUNTIME_NODE") else {
            assert!(
                !required,
                "DISKEDIT_REQUIRE_LOOP_RUNTIME=1 requires DISKEDIT_LOOP_RUNTIME_NODE"
            );
            eprintln!(
                "NoEnvironment: set DISKEDIT_LOOP_RUNTIME_NODE to a readable /dev/loop* node to exercise LOOP_GET_STATUS64 without root"
            );
            return;
        };
        use std::os::unix::fs::FileTypeExt;
        let path = PathBuf::from(node);
        let file = File::open(&path)
            .unwrap_or_else(|error| panic!("cannot open {} as non-root: {error}", path.display()));
        let metadata = file
            .metadata()
            .unwrap_or_else(|error| panic!("cannot stat {}: {error}", path.display()));
        assert!(
            metadata.file_type().is_block_device(),
            "{} is not a loop block device",
            path.display()
        );
        loop_status(&file).unwrap_or_else(|error| {
            panic!(
                "LOOP_GET_STATUS64 on {} failed without root: {error}",
                path.display()
            )
        });
    }

    #[test]
    fn loop_status_preserves_the_raw_ioctl_errno() {
        let root = temporary_root("loop-status-errno");
        let path = root.join("ordinary-file");
        std::fs::write(&path, b"not a loop node").expect("普通文件可写");
        let file = File::open(&path).expect("普通文件可打开");
        let Err(error) = loop_status(&file) else {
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
    fn an_ioctl_error_other_than_busy_is_not_a_writable_block_view() {
        let root = temporary_root("block-view-writable");
        let file = root.join("ordinary.img");
        std::fs::write(&file, b"x").expect("普通文件可写");
        assert!(
            !block_view_writable(&file),
            "普通文件上的 ioctl 失败不得当作具备块层能力"
        );
        assert!(
            !block_view_writable(&root.join("missing.img")),
            "打不开的路径不可写"
        );
        std::fs::remove_dir_all(&root).expect("清理临时根");
    }
}
