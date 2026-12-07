//! occupancy 角色：判定目标是否被占用。
//!
//! 占用来源有三类：挂载与活动 swap、块设备上层 holders、多设备 btrfs 成员。
//! 读不出的事实一律报 `Unknown`，不折叠成"空闲"。

use std::fs::File;
use std::io;
use std::os::unix::fs::{FileExt, FileTypeExt};

use super::blkdev::{SYSFS, holders};
use super::procfs::mount_source_eq;
use super::{LinuxPlatform, hex};
use crate::platform::{Occupancy, OccupancyProbe, PlatformError, PlatformResult};

impl OccupancyProbe for LinuxPlatform {
    fn occupancy(&self, path: &std::path::Path) -> PlatformResult<Occupancy> {
        let metadata = std::fs::metadata(path).map_err(|error| PlatformError::io(path, error))?;
        if metadata.file_type().is_block_device() {
            block_occupancy(path, &metadata)
        } else {
            image_occupancy(path)
        }
    }

    fn occupancy_for_lvm(&self, path: &std::path::Path) -> PlatformResult<Occupancy> {
        let metadata = std::fs::metadata(path).map_err(|error| PlatformError::io(path, error))?;
        if metadata.file_type().is_block_device() {
            return block_occupancy(path, &metadata);
        }
        image_occupancy_allow_dm(path)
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

fn image_occupancy(path: &std::path::Path) -> PlatformResult<Occupancy> {
    image_occupancy_in(std::path::Path::new(SYSFS), path, false)
}

/// 与 [`image_occupancy`] 相同，但只为 DM 栈持有的 loop 不算占用。
///
/// 这是 LVM2 PV 收尾的占用判定：pvresize 只改 PV 元数据，持有该分区的 dm 栈不解析
/// 这部分字节。其余持有者（未挂载的 md、另一个 loop 等）与挂载仍按占用拒绝。
fn image_occupancy_allow_dm(path: &std::path::Path) -> PlatformResult<Occupancy> {
    image_occupancy_in(std::path::Path::new(SYSFS), path, true)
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

/// 镜像的占用判定：任何 loop 绑定、任何多设备 btrfs 成员都算占用。
///
/// `allow_dm` 时只为 DM 栈持有的 loop 不计入（见 [`image_occupancy_allow_dm`]）。
fn image_occupancy_in(
    sysfs: &std::path::Path,
    path: &std::path::Path,
    allow_dm: bool,
) -> PlatformResult<Occupancy> {
    let canonical = std::fs::canonicalize(path).map_err(|error| PlatformError::io(path, error))?;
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
        let backing = match loop_backing_file(&entry.path()) {
            Ok(Some(backing)) => backing,
            Ok(None) => continue,
            Err(error) => {
                return Ok(Occupancy::Unknown {
                    why: format!(
                        "cannot read the loop backing file of {}: {error}",
                        entry.file_name().to_string_lossy()
                    ),
                });
            }
        };
        let resolved = std::fs::canonicalize(&backing).unwrap_or(backing);
        if resolved != canonical {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        let mut holders = Vec::new();
        if allow_dm && let Ok(entries) = std::fs::read_dir(entry.path().join("holders")) {
            for holder in entries.flatten() {
                holders.push(holder.file_name().to_string_lossy().into_owned());
            }
            holders.sort();
            if !holders.is_empty() && holders.iter().all(|holder| holder.starts_with("dm-")) {
                continue;
            }
        }
        return Ok(Occupancy::Used {
            evidence: if holders.is_empty() {
                format!("bound to a block device through {name}")
            } else {
                format!("bound through {name} and held by {}", holders.join(", "))
            },
        });
    }
    btrfs_occupancy(path, 0, "the image holds no loop binding")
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
    _metadata: &std::fs::Metadata,
) -> PlatformResult<Occupancy> {
    block_occupancy_in(std::path::Path::new(SYSFS), path)
}

fn block_occupancy_in(
    sysfs: &std::path::Path,
    path: &std::path::Path,
) -> PlatformResult<Occupancy> {
    block_occupancy_from(
        sysfs,
        std::path::Path::new(PROC_MOUNTS),
        std::path::Path::new(PROC_SWAPS),
        path,
    )
}

/// 从给定的挂载表与交换表判定块设备占用。
///
/// 两份 `/proc` 文本各是一类占用证据；任一份读不出来都返回 [`Occupancy::Unknown`]，
/// 不能跳过继续——跳过会把已挂载或已用作 swap 的设备判成空闲。生产路径固定读本宿主
/// 的两份 `/proc` 文件；参数化只为让读失败路径可被测试直接覆盖。
fn block_occupancy_from(
    sysfs: &std::path::Path,
    mounts_path: &std::path::Path,
    swaps_path: &std::path::Path,
    path: &std::path::Path,
) -> PlatformResult<Occupancy> {
    let target = path.to_string_lossy();
    let mounts = match read_occupancy_source(mounts_path, "mount table") {
        Ok(text) => text,
        Err(unknown) => return Ok(unknown),
    };
    if let Some(mount) = mounts
        .lines()
        .filter_map(|line| line.split_whitespace().next())
        .find(|source| mount_source_eq(source, &target))
    {
        return Ok(Occupancy::Used {
            evidence: format!("mounted from {mount}"),
        });
    }
    let swaps = match read_occupancy_source(swaps_path, "swap table") {
        Ok(text) => text,
        Err(unknown) => return Ok(unknown),
    };
    if swaps
        .lines()
        .skip(1)
        .filter_map(|line| line.split_whitespace().next())
        .any(|source| mount_source_eq(source, &target))
    {
        return Ok(Occupancy::Used {
            evidence: "active swap area".to_owned(),
        });
    }
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| PlatformError::parse("block device path has no name"))?;
    match holders(sysfs, name) {
        Ok(names) if !names.is_empty() => Ok(Occupancy::Used {
            evidence: format!("held by {}", names.join(", ")),
        }),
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

/// 读一份占用事实来源；读失败是 [`Occupancy::Unknown`]，不是"没有占用"。
fn read_occupancy_source(path: &std::path::Path, what: &str) -> Result<String, Occupancy> {
    std::fs::read_to_string(path).map_err(|error| Occupancy::Unknown {
        why: format!("cannot read the {what} {}: {error}", path.display()),
    })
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
        // 魔数已确认是 btrfs：字段读不全就不再往下猜，按未知处理。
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
    use super::*;
    use crate::platform::linux::testutil::temporary_root;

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

        let root = temporary_root("b17");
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
        let Occupancy::MultiDeviceBtrfsMember { evidence } =
            image_occupancy_in(&empty_sysfs, &image, false).expect("可判定")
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
            image_occupancy_in(&empty_sysfs, &image, false).expect("可判定"),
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

        let root = temporary_root("b20");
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
        let root = temporary_root("b19");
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
        let root = temporary_root("b18");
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
        assert!(
            matches!(
                image_occupancy_in(&sysfs, &image, false).expect("可判定"),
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
        let root = temporary_root("r23");
        let sysfs = root.join("sysfs");
        // loop 设备目录存在，但承载文件读不出来（这里用一个目录占住该路径）。
        std::fs::create_dir_all(sysfs.join("block/loop0/loop/backing_file"))
            .expect("不可读的承载文件节点可建立");
        let image = root.join("idle.img");
        std::fs::write(&image, vec![0u8; 4096]).expect("镜像可写");
        assert!(
            matches!(
                image_occupancy_in(&sysfs, &image, false).expect("可判定"),
                Occupancy::Unknown { .. }
            ),
            "sysfs 读失败必须是未知，不能当成空闲"
        );

        // holders 来源存在却读不出来（同样用目录占位）：未知，不是空闲。
        let block_sysfs = root.join("block-sysfs");
        std::fs::create_dir_all(block_sysfs.join("class/block/sdz1")).expect("设备节点可建立");
        std::fs::write(block_sysfs.join("class/block/sdz1/holders"), b"x")
            .expect("写成普通文件使 read_dir 失败");
        let no_matches = root.join("mounts-empty");
        std::fs::write(&no_matches, b"").expect("空挂载表可写");
        let no_swaps = root.join("swaps-empty");
        std::fs::write(&no_swaps, b"Filename Type Size Used Priority\n").expect("空交换表可写");
        assert!(
            matches!(
                block_occupancy_from(
                    &block_sysfs,
                    &no_matches,
                    &no_swaps,
                    std::path::Path::new("/dev/sdz1")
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
    fn an_unreadable_proc_occupancy_source_is_unknown_not_idle() {
        let root = temporary_root("r24");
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
                    std::path::Path::new("/dev/sdz1")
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
                    std::path::Path::new("/dev/sdz1")
                )
                .expect("可判定"),
                Occupancy::Unknown { .. }
            ),
            "交换表读不出时必须是未知，不能当成没有占用"
        );

        std::fs::remove_dir_all(&root).expect("清理临时根");
    }
}
