//! occupancy 角色：判定目标是否被占用。
//!
//! 占用来源有三类：挂载与活动 swap、块设备上层 holders、多设备 btrfs 成员。
//! 读不出的事实一律报 `Unknown`，不折叠成"空闲"。

use std::fs::File;
use std::io;
use std::os::unix::fs::{FileExt, FileTypeExt, MetadataExt};
use std::os::unix::io::AsRawFd;
use std::path::Path;

use super::blkdev::{Holders, SYSFS, holders_at_node, holders_in, rdev_sysfs_node};
use super::procfs::{
    MountEntry, NamespaceMounts, is_path_source, mount_source_eq, other_mountinfo, own_mountinfo,
    read_mounts, read_swap_sources, unescape_mount,
};
use super::{LinuxPlatform, hex};
use crate::platform::{Occupancy, OccupancyProbe, PlatformError, PlatformResult};

impl OccupancyProbe for LinuxPlatform {
    fn occupancy(&self, path: &std::path::Path) -> PlatformResult<Occupancy> {
        let metadata = std::fs::metadata(path).map_err(|error| PlatformError::io(path, error))?;
        if metadata.file_type().is_block_device() {
            block_occupancy(path, &metadata)
        } else {
            image_occupancy(path, &metadata)
        }
    }

    fn occupancy_for_lvm(&self, path: &std::path::Path) -> PlatformResult<Occupancy> {
        let metadata = std::fs::metadata(path).map_err(|error| PlatformError::io(path, error))?;
        if metadata.file_type().is_block_device() {
            return block_occupancy(path, &metadata);
        }
        image_occupancy_allow_dm(path, &metadata)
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
}

fn image_occupancy(
    path: &std::path::Path,
    metadata: &std::fs::Metadata,
) -> PlatformResult<Occupancy> {
    image_occupancy_with(
        std::path::Path::new(SYSFS),
        std::path::Path::new(PROC_SWAPS),
        path,
        (metadata.dev(), metadata.ino()),
        false,
        loop_backing_identity,
    )
}

/// 与 [`image_occupancy`] 相同，但只为 DM 栈持有的 loop 不算占用。
///
/// 这是 LVM2 PV 收尾的占用判定：pvresize 只改 PV 元数据，持有该分区的 dm 栈不解析
/// 这部分字节。其余持有者（未挂载的 md、另一个 loop 等）与挂载仍按占用拒绝。
fn image_occupancy_allow_dm(
    path: &std::path::Path,
    metadata: &std::fs::Metadata,
) -> PlatformResult<Occupancy> {
    image_occupancy_with(
        std::path::Path::new(SYSFS),
        std::path::Path::new(PROC_SWAPS),
        path,
        (metadata.dev(), metadata.ino()),
        true,
        loop_backing_identity,
    )
}

/// 一个 loop 设备的承载文件；没有承载文件时为空。
///
/// 读不出来是环境故障，不能当作"这个 loop 没在用"：那会把占用结论折成空闲。
fn loop_backing_file(entry: &std::path::Path) -> std::io::Result<Option<std::path::PathBuf>> {
    let text = match std::fs::read_to_string(entry.join("loop/backing_file")) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let target = text.trim();
    if target.is_empty() {
        return Ok(None);
    }
    Ok(Some(std::path::PathBuf::from("/").join(target)))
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
pub(super) fn loop_status64(file: &File, node: &Path) -> io::Result<Result<LoopInfo64, ()>> {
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
        Err(io::Error::new(
            error.kind(),
            format!("{}: {error}", node.display()),
        ))
    }
}

#[derive(Debug, PartialEq, Eq)]
enum LoopBacking {
    Unbound,
    Identity(u64, u64),
    /// 节点不可打开时，仍可从 sysfs 给出的路径取得文件身份。
    FromBackingPath,
}

fn loop_backing_identity(name: &str) -> io::Result<LoopBacking> {
    let node = Path::new("/dev").join(name);
    let file = match File::open(&node) {
        Ok(file) => file,
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::PermissionDenied | io::ErrorKind::NotFound
            ) =>
        {
            return Ok(LoopBacking::FromBackingPath);
        }
        Err(error) => return Err(error),
    };
    match loop_status64(&file, &node)? {
        Ok(info) => Ok(LoopBacking::Identity(info.lo_device, info.lo_inode)),
        Err(()) => Ok(LoopBacking::Unbound),
    }
}

/// 镜像的占用判定：活动 swap、任何 loop 绑定、任何多设备 btrfs 成员都算占用。
///
/// `allow_dm` 时只为 DM 栈持有的 loop 不计入（见 [`image_occupancy_allow_dm`]）。
/// `/proc/swaps` 只列出本进程可见命名空间；其他命名空间里不可见的文件 swap
/// 不在此来源的覆盖范围内，不能据此声称所有命名空间都已排除。
fn image_occupancy_with(
    sysfs: &std::path::Path,
    swaps_path: &std::path::Path,
    path: &std::path::Path,
    target_identity: (u64, u64),
    allow_dm: bool,
    read_loop_identity: impl Fn(&str) -> io::Result<LoopBacking>,
) -> PlatformResult<Occupancy> {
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
    for source in &swaps {
        if !is_path_source(source) {
            continue;
        }
        match mount_source_eq(source, path) {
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
        let backing_identity = match read_loop_identity(&name) {
            Ok(identity) => identity,
            Err(error) => {
                return Ok(Occupancy::Unknown {
                    why: format!("cannot read the backing identity of loop {name}: {error}"),
                });
            }
        };
        let (backing_identity, backing) = match backing_identity {
            LoopBacking::Unbound => continue,
            LoopBacking::Identity(dev, ino) => ((dev, ino), None),
            LoopBacking::FromBackingPath => {
                let backing = match loop_backing_file(&entry.path()) {
                    Ok(Some(backing)) => backing,
                    Ok(None) => {
                        return Ok(Occupancy::Unknown {
                            why: format!(
                                "loop node {name} cannot be opened and its sysfs backing_file is \
                                 missing or empty, so its binding cannot be determined"
                            ),
                        });
                    }
                    Err(error) => {
                        return Ok(Occupancy::Unknown {
                            why: format!("cannot read the loop backing file of {name}: {error}"),
                        });
                    }
                };
                match std::fs::metadata(&backing) {
                    Ok(metadata) => ((metadata.dev(), metadata.ino()), Some(backing)),
                    Err(error) => {
                        return Ok(Occupancy::Unknown {
                            why: format!(
                                "cannot stat the backing file {} of {name}: {error}",
                                backing.display()
                            ),
                        });
                    }
                }
            }
        };
        if !same_file_identity(target_identity, backing_identity) {
            // 内核或 backing 文件已给出确切身份；只有不相等才能证明该 loop 与目标无关。
            continue;
        }
        for source in &swaps {
            let source_path = unescape_mount(source);
            let decoded_source = std::path::Path::new(&source_path);
            let loop_source = decoded_source == std::path::Path::new(&name)
                || decoded_source == std::path::Path::new(&format!("/dev/{name}"));
            if loop_source {
                return Ok(Occupancy::Used {
                    evidence: format!("the image or its loop device {name} is active swap"),
                });
            }
            let path_matches = match backing.as_ref() {
                // `source` 仍是 proc 原始文本；source_path 只用于上面的设备名判断与诊断。
                Some(backing) if is_path_source(source) => match mount_source_eq(source, backing) {
                    Ok(matches) => matches,
                    Err(error) => {
                        return Ok(Occupancy::Unknown {
                            why: format!(
                                "cannot compare the swap source {source_path} with loop \
                                     backing {}: {error}",
                                backing.display()
                            ),
                        });
                    }
                },
                _ => false,
            };
            if path_matches {
                return Ok(Occupancy::Used {
                    evidence: format!("the image or its loop device {name} is active swap"),
                });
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
    btrfs_occupancy(path, 0, "the image holds no loop binding")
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
    match btrfs_membership_at(path, base) {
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

/// 本宿主记录挂载来源的 `/proc` 文件。
const PROC_MOUNTS: &str = "/proc/self/mounts";
/// 本宿主记录活动 swap 的 `/proc` 文件。
const PROC_SWAPS: &str = "/proc/swaps";

fn block_occupancy(
    path: &std::path::Path,
    metadata: &std::fs::Metadata,
) -> PlatformResult<Occupancy> {
    block_occupancy_in(std::path::Path::new(SYSFS), path, metadata.rdev())
}

fn block_occupancy_in(
    sysfs: &std::path::Path,
    path: &std::path::Path,
    rdev: u64,
) -> PlatformResult<Occupancy> {
    block_occupancy_from(
        sysfs,
        std::path::Path::new(PROC_MOUNTS),
        std::path::Path::new(PROC_SWAPS),
        path,
        rdev,
        own_mountinfo,
        other_mountinfo,
    )
}

/// 按设备号核对整盘在 own/other mountinfo 中的直接挂载。
///
/// `/proc/self/mounts` 的来源比较需要可 stat 的设备路径；其它命名空间里可能仍挂着
/// 一个节点已被删除或路径不同的整盘，因此这里必须比较 mountinfo 的 `major:minor`。
/// 读取/枚举失败由调用方转成 Unknown；进程正常退出的竞态由 `other_mountinfo` 豁免。
fn mountinfo_occupancy(
    rdev: u64,
    read_own: impl FnOnce() -> PlatformResult<Vec<MountEntry>>,
    read_other: impl FnOnce() -> PlatformResult<Vec<NamespaceMounts>>,
) -> PlatformResult<Option<Occupancy>> {
    let target = (u64::from(libc::major(rdev)), u64::from(libc::minor(rdev)));
    for (device, mount_point) in read_own()? {
        if device == target {
            return Ok(Some(Occupancy::Used {
                evidence: format!("mounted from {}", mount_point.display()),
            }));
        }
    }
    for (pid, entries) in read_other()? {
        if let Some((_, mount_point)) = entries.into_iter().find(|(device, _)| *device == target) {
            let pid = match pid {
                Some(pid) => format!(" (pid {pid})"),
                None => " (pid unavailable)".to_owned(),
            };
            return Ok(Some(Occupancy::Used {
                evidence: format!(
                    "mounted at {} in another mount namespace{pid}",
                    mount_point.display()
                ),
            }));
        }
    }
    Ok(None)
}

/// 从给定的挂载表、交换表与命名空间扫描判定块设备占用。
///
/// 任一份 `/proc` 文本或命名空间事实读不出来都返回 [`Occupancy::Unknown`]，不能跳过
/// 继续——跳过会把已挂载或已用作 swap 的设备判成空闲。生产路径固定读本宿主事实；
/// 参数化只为让读失败路径可被测试直接覆盖。
fn block_occupancy_from(
    sysfs: &std::path::Path,
    mounts_path: &std::path::Path,
    swaps_path: &std::path::Path,
    path: &std::path::Path,
    rdev: u64,
    read_own_mountinfo: impl FnOnce() -> PlatformResult<Vec<MountEntry>>,
    read_other_mountinfo: impl FnOnce() -> PlatformResult<Vec<NamespaceMounts>>,
) -> PlatformResult<Occupancy> {
    let mounts = match read_mounts(mounts_path) {
        Ok(entries) => entries,
        Err(error) => {
            return Ok(Occupancy::Unknown {
                why: format!(
                    "cannot read the mount table {}: {error}",
                    mounts_path.display()
                ),
            });
        }
    };
    for (source, mount) in &mounts {
        if !is_path_source(source) {
            continue;
        }
        match mount_source_eq(source, path) {
            Ok(true) => {
                return Ok(Occupancy::Used {
                    evidence: format!("mounted from {}", mount.display()),
                });
            }
            Ok(false) => {}
            Err(error) => {
                return Ok(Occupancy::Unknown {
                    why: format!(
                        "cannot compare the mount source {} with {}: {error}",
                        unescape_mount(source),
                        path.display()
                    ),
                });
            }
        }
    }
    match mountinfo_occupancy(rdev, read_own_mountinfo, read_other_mountinfo) {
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
    for source in swaps {
        if !is_path_source(&source) {
            continue;
        }
        match mount_source_eq(&source, path) {
            Ok(true) => {
                return Ok(Occupancy::Used {
                    evidence: "active swap area".to_owned(),
                });
            }
            Ok(false) => {}
            Err(error) => {
                return Ok(Occupancy::Unknown {
                    why: format!(
                        "cannot compare the swap source {} with {}: {error}",
                        unescape_mount(&source),
                        path.display()
                    ),
                });
            }
        }
    }
    let directory = match rdev_sysfs_node(sysfs, rdev) {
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
            btrfs_occupancy(path, 0, "no holders")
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
/// 字节。第一份副本读不出才算读故障；后面的副本在短设备上越界是正常的，跳过。
/// `Ok(None)` 表示三份副本都不是 btrfs。
fn read_btrfs_superblock_at(
    path: &std::path::Path,
    base: u64,
) -> Result<Option<(Vec<u8>, u64)>, String> {
    let file =
        File::open(path).map_err(|error| format!("cannot open {}: {error}", path.display()))?;
    let mut buffer = vec![0u8; 4096];
    let mut first_error = None;
    for (index, offset) in BTRFS_SUPERBLOCK_OFFSETS.into_iter().enumerate() {
        let absolute = base.checked_add(offset).ok_or_else(|| {
            format!(
                "the btrfs superblock offset of {} overflows at {base}+{offset}",
                path.display()
            )
        })?;
        let read = match FileExt::read_at(&file, &mut buffer, absolute) {
            Ok(read) => read,
            Err(error) => {
                if index == 0 {
                    first_error = Some(format!(
                        "cannot read the btrfs superblock of {} at {absolute}: {error}",
                        path.display()
                    ));
                }
                continue;
            }
        };
        if read < BTRFS_MAGIC_AT.end || &buffer[BTRFS_MAGIC_AT] != BTRFS_MAGIC {
            continue;
        }
        buffer.truncate(read);
        return Ok(Some((buffer, absolute)));
    }
    match first_error {
        Some(why) => Err(why),
        None => Ok(None),
    }
}

/// 读超级块判断成员身份；读失败或字段不全都是未知，不是"不是 btrfs"。
///
/// `base` 是内容在目标里的起点，含义同 [`read_btrfs_superblock_at`]。
fn btrfs_membership_at(path: &std::path::Path, base: u64) -> BtrfsMembers {
    match read_btrfs_superblock_at(path, base) {
        Err(why) => BtrfsMembers::Unreadable(why),
        Ok(None) => BtrfsMembers::NotBtrfs,
        // 魔数已确认是 btrfs：字段不完整时按未知处理，不推断设备数量。
        Ok(Some((superblock, offset))) => match btrfs_facts(&superblock) {
            Some(facts) if facts.devices > 1 => BtrfsMembers::Multi(facts),
            Some(_) => BtrfsMembers::Single,
            None => BtrfsMembers::Unreadable(format!(
                "the btrfs superblock of {} at {offset} is too short to hold a device item",
                path.display()
            )),
        },
    }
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
            Ok(LoopBacking::FromBackingPath)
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
            "backing 已给出但无法 stat 时不能静默跳过"
        );

        // holders 来源存在却读不出来（同样用目录占位）：未知，不是空闲。
        let block_sysfs = root.join("block-sysfs");
        std::fs::create_dir_all(block_sysfs.join("class/block/sdz1")).expect("设备节点可建立");
        std::fs::write(block_sysfs.join("class/block/sdz1/dev"), b"0:0\n").expect("rdev 属性可写");
        std::fs::write(block_sysfs.join("class/block/sdz1/holders"), b"x")
            .expect("写成普通文件使 read_dir 失败");
        let no_matches = root.join("mounts-empty");
        std::fs::write(&no_matches, b"").expect("空挂载表可写");
        let no_swaps = root.join("swaps-empty");
        std::fs::write(&no_swaps, b"Filename Type Size Used Priority\n").expect("空交换表可写");
        let target = root.join("target-device");
        std::fs::write(&target, b"not a real block node").expect("仅用于路径 stat");
        assert!(
            matches!(
                block_occupancy_from(
                    &block_sysfs,
                    &no_matches,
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

        let occupancy = image_occupancy_from(&sysfs, &swaps, &image, file_identity(&image), false)
            .expect("可判定");
        let Occupancy::Used { evidence } = occupancy else {
            panic!("匹配 dev/ino 的 loop 应判为占用");
        };
        assert!(evidence.contains("loop7"), "{evidence}");

        let other = root.join("other.img");
        std::fs::write(&other, vec![0u8; 4096]).expect("另一镜像可写");
        assert!(matches!(
            image_occupancy_from(&sysfs, &swaps, &other, file_identity(&other), false)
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
            ),)
            .expect("可判定"),
            Occupancy::Idle
        ));

        assert!(matches!(
            image_occupancy_with(&sysfs, &swaps, &image, identity, false, |_| Err(
                io::Error::other("injected ioctl failure")
            ),)
            .expect("可判定"),
            Occupancy::Unknown { .. }
        ));
        std::fs::remove_dir_all(&root).expect("清理临时根");
    }

    #[test]
    fn an_unopenable_loop_without_usable_backing_is_unknown_not_unbound() {
        let root = temporary_root("loop-backing-required");
        let sysfs = root.join("sysfs");
        let loop_node = sysfs.join("block/loop3");
        std::fs::create_dir_all(loop_node.join("loop")).expect("loop sysfs 可建立");
        let image = root.join("image.img");
        std::fs::write(&image, vec![0u8; 4096]).expect("镜像可写");
        let swaps = root.join("swaps");
        std::fs::write(&swaps, b"Filename Type Size Used Priority\n").expect("空交换表可写");
        let identity = file_identity(&image);
        let probe = |backing_root: &Path| {
            image_occupancy_with(backing_root, &swaps, &image, identity, false, |_| {
                Ok(LoopBacking::FromBackingPath)
            })
            .expect("占用结论以 Unknown 返回")
        };

        assert!(
            matches!(probe(&sysfs), Occupancy::Unknown { .. }),
            "backing_file 缺失不能当成未绑定"
        );
        std::fs::write(loop_node.join("loop/backing_file"), b"\n").expect("空 backing_file 可写");
        assert!(
            matches!(probe(&sysfs), Occupancy::Unknown { .. }),
            "空 backing_file 不能当成未绑定"
        );
        std::fs::write(
            loop_node.join("loop/backing_file"),
            root.join("deleted.img").to_string_lossy().as_bytes(),
        )
        .expect("失效 backing 路径可写");
        assert!(
            matches!(probe(&sysfs), Occupancy::Unknown { .. }),
            "backing stat 失败不能当成身份不匹配"
        );

        let unbound = image_occupancy_with(&sysfs, &swaps, &image, identity, false, |_| {
            Ok(LoopBacking::Unbound)
        })
        .expect("ENXIO 是明确的未绑定");
        assert!(matches!(unbound, Occupancy::Idle));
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
        let mounts = root.join("mounts");
        let swaps = root.join("swaps");
        std::fs::write(&mounts, b"").expect("空挂载表");
        std::fs::write(&swaps, b"Filename Type Size Used Priority\n").expect("空 swap 表");
        let occupancy = block_occupancy_from(
            &sysfs,
            &mounts,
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
        let mounts = root.join("mounts");
        let swaps = root.join("swaps");
        std::fs::write(&mounts, b"").expect("空挂载表");
        std::fs::write(&swaps, b"Filename Type Size Used Priority\n").expect("空 swap 表");
        let probe = || {
            block_occupancy_from(
                &sysfs,
                &mounts,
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
        let rdev = 8 << 8; // 8:0，libc major/minor 可直接还原。
        let own = || Ok(vec![((8, 1), PathBuf::from("/mnt/partition-only"))]);
        let other = || {
            Ok(vec![(
                Some(4242),
                vec![((8, 0), PathBuf::from("/mnt/old-mount"))],
            )])
        };
        let Some(Occupancy::Used { evidence }) =
            mountinfo_occupancy(rdev, own, other).expect("命名空间可读")
        else {
            panic!("other namespace 中同一整盘 dev 必须判为占用");
        };
        assert!(evidence.contains("/mnt/old-mount"), "{evidence}");
        assert!(evidence.contains("pid 4242"), "{evidence}");
        assert!(evidence.contains("another mount namespace"), "{evidence}");

        let Some(Occupancy::Used { evidence }) = mountinfo_occupancy(
            rdev,
            || Ok(vec![((8, 0), PathBuf::from("/mnt/here"))]),
            || Ok(Vec::new()),
        )
        .expect("own 可读") else {
            panic!("own namespace 中同一整盘 dev 必须判为占用");
        };
        assert!(evidence.contains("/mnt/here"), "{evidence}");

        assert!(
            mountinfo_occupancy(
                rdev,
                || Ok(Vec::new()),
                || Err(PlatformError::io(
                    Path::new("/proc/777/mountinfo"),
                    io::Error::from(io::ErrorKind::PermissionDenied),
                )),
            )
            .is_err(),
            "other namespace 枚举失败必须上抛，由整盘判定转 Unknown"
        );
        let unrelated = mountinfo_occupancy(rdev, own, || {
            Ok(vec![(
                Some(4242),
                vec![((8, 17), PathBuf::from("/mnt/unrelated"))],
            )])
        })
        .expect("命名空间可读");
        assert_eq!(unrelated, None, "不相关 dev 不得终止后续占用检查");
    }

    #[test]
    fn whole_disk_namespace_failure_is_unknown_and_unrelated_dev_continues_to_swap() {
        let root = temporary_root("block-namespace-rdev");
        let sysfs = root.join("sysfs");
        std::fs::create_dir_all(sysfs.join("block")).expect("空 sysfs 可建立");
        let mounts = root.join("mounts");
        std::fs::write(&mounts, b"").expect("空 mounts 可写");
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
                    &mounts,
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
                    &mounts,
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
            "不相关命名空间挂载应继续检查 swap，并由相同文件身份命中"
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
        let missing_mounts = root.join("no-mounts");
        let missing_swaps = root.join("no-swaps");
        assert!(
            matches!(
                block_occupancy_from(
                    &sysfs,
                    &missing_mounts,
                    &missing_swaps,
                    std::path::Path::new("/dev/sdz1"),
                    0,
                    || Ok(Vec::new()),
                    || Ok(Vec::new()),
                )
                .expect("可判定"),
                Occupancy::Unknown { .. }
            ),
            "挂载表读不出时必须是未知，不能当成空闲"
        );

        // 挂载表可读但没有命中，交换表读不出：同样是未知。
        let mounts = root.join("mounts");
        std::fs::write(&mounts, b"/dev/other / ext4 rw 0 0\n").expect("挂载表可写");
        assert!(
            matches!(
                block_occupancy_from(
                    &sysfs,
                    &mounts,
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
}
