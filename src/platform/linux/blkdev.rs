//! sysfs 里的块设备事实：拓扑、硬件身份、扇区大小与 holders 链。
//!
//! 本模块只回答"这块设备是什么"，不判定占用、不打开目标、不调整内核视图。
//! 需要这些事实的角色（身份、占用、挂载）各自调用这里，不再复制 sysfs 解析。

use std::fs::{File, OpenOptions};
use std::io;
use std::os::unix::fs::MetadataExt;
use std::os::unix::io::AsRawFd;
use std::path::Path;

use diskedit_core::fingerprint::Fingerprint;
use sha2::{Digest, Sha256};

use crate::platform::{PlatformError, PlatformResult};

/// sysfs 根；单元测试把它换成临时目录。
pub(super) const SYSFS: &str = "/sys";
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

/// 块设备在 sysfs 里的拓扑：整盘节点名，以及分区起点与长度（整盘为 `None`）。
pub(super) struct Topology {
    pub(super) disk: String,
    pub(super) partition: Option<(u64, u64)>,
}

/// 从设备节点名解析所在整盘与分区位置；没有 sysfs 节点时为 `None`。
pub(super) fn block_topology(name: &str) -> Option<Topology> {
    let directory = std::fs::canonicalize(Path::new(SYSFS).join("class/block").join(name)).ok()?;
    let is_partition = directory.join("partition").exists();
    let disk = if is_partition {
        directory.parent()?.file_name()?.to_str()?.to_owned()
    } else {
        directory.file_name()?.to_str()?.to_owned()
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

/// 块设备的稳定身份：硬件标识、loop 承载文件，或明确不可用。
pub(super) fn block_identity(
    path: &Path,
    metadata: &std::fs::Metadata,
) -> PlatformResult<Fingerprint> {
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| PlatformError::parse("block device path has no name"))?;
    let Some(topology) = block_topology(name) else {
        return Ok(Fingerprint::unusable([0u8; 32]));
    };
    // 分区身份必须带上所在整盘与分区自身的位置：同一块盘的不同分区是不同的目标。
    if let Some(fingerprint) = hardware_identity(&topology, metadata) {
        return Ok(fingerprint);
    }
    // loop 设备没有 WWN/EUI/序列号，但它的承载文件是稳定事实：文件身份 + 映射
    // 偏移/长度 + 分区起点与长度足以跨次识别同一目标。
    let sysfs = Path::new(SYSFS).join("class/block").join(&topology.disk);
    if let Some(fingerprint) = loop_identity(&sysfs, &topology, metadata) {
        return Ok(fingerprint);
    }
    Ok(Fingerprint::unusable([0u8; 32]))
}

/// 设备自身给出的稳定身份：WWN、序列号、dm/uuid、md/uuid。
fn hardware_identity(topology: &Topology, metadata: &std::fs::Metadata) -> Option<Fingerprint> {
    let base = Path::new(SYSFS).join("class/block").join(&topology.disk);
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
    hasher.update(metadata.len().to_le_bytes());
    Some(Fingerprint::strong(hasher.finalize().into()))
}

/// 序列号必须两次读取一致才算可重复；读一次就采信会把不稳定的值当身份。
fn stable_serial(path: &Path) -> Option<String> {
    let first = sysfs_text(path)?;
    let second = sysfs_text(path)?;
    (first == second).then_some(first)
}

/// loop 设备：承载文件身份 + 映射偏移/限长 + 分区位置。
///
/// `sysfs` 是该设备的 sysfs 目录；映射事实缺失时返回 `None`，不按 0 猜。
fn loop_identity(
    sysfs: &Path,
    topology: &Topology,
    metadata: &std::fs::Metadata,
) -> Option<Fingerprint> {
    let backing = sysfs_text(&sysfs.join("loop/backing_file"))?;
    let offset = sysfs_u64(&sysfs.join("loop/offset"))?;
    let sizelimit = sysfs_u64(&sysfs.join("loop/sizelimit"))?;
    // 承载文件的身份取自文件本身（设备号 + inode + 长度），不是 sysfs 路径字符串：
    // 同一路径被换成另一个文件时必须识别为不同目标。
    let file = std::fs::metadata(Path::new("/").join(&backing)).ok()?;
    let mut hasher = Sha256::new();
    hasher.update(b"loop\0");
    hasher.update(file.dev().to_le_bytes());
    hasher.update(file.ino().to_le_bytes());
    hasher.update(file.len().to_le_bytes());
    hasher.update(offset.to_le_bytes());
    hasher.update(sizelimit.to_le_bytes());
    hasher.update(metadata.len().to_le_bytes());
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

/// 用真实的 `BLKRRPART` 探测，而不是 `euid`/`CapEff` 之类的代理：重读分区表是
/// 幂等操作，能执行就说明本宿主具备块层能力。`EPERM`/`EACCES` 是能力缺失；
/// `EBUSY` 等其它错误说明能力在、只是设备正被占用，不能据此判为不支持。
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
    !matches!(
        io::Error::last_os_error().raw_os_error(),
        Some(libc::EPERM) | Some(libc::EACCES)
    )
}

/// 递归收集设备的上层 holders（阵列、dm、多路径）。`depth` 限制层数。
pub(super) fn holders(sysfs: &Path, name: &str) -> io::Result<Vec<String>> {
    let base = sysfs.join("class/block").join(name);
    if !base.exists() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("{} has no sysfs node", base.display()),
        ));
    }
    let mut found = Vec::new();
    let mut frontier = vec![(name.to_owned(), 0usize)];
    while let Some((current, level)) = frontier.pop() {
        if level >= HOLDERS_DEPTH {
            continue;
        }
        let directory = sysfs.join("class/block").join(&current).join("holders");
        let entries = match std::fs::read_dir(&directory) {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        for entry in entries {
            let holder = entry?.file_name().to_string_lossy().into_owned();
            if !found.contains(&holder) {
                found.push(holder.clone());
                frontier.push((holder, level + 1));
            }
        }
    }
    Ok(found)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::platform::linux::testutil::temporary_root;

    fn link_holder(sysfs: &Path, device: &str, holder: &str) {
        std::fs::create_dir_all(
            sysfs
                .join("class/block")
                .join(device)
                .join("holders")
                .join(holder),
        )
        .expect("holder 节点可建立");
    }

    #[test]
    fn holders_are_followed_through_every_layer() {
        let sysfs = temporary_root("b4");
        // sda1 被 md0 占用，md0 又叠在 dm-0 之上：只查一层会漏掉 dm-0。
        link_holder(&sysfs, "sda1", "md0");
        link_holder(&sysfs, "md0", "dm-0");
        let found = holders(&sysfs, "sda1").expect("可读 holders");
        assert!(found.contains(&"md0".to_owned()), "{found:?}");
        assert!(found.contains(&"dm-0".to_owned()), "{found:?}");

        // 空闲设备没有上层。
        std::fs::create_dir_all(sysfs.join("class/block/sdb")).expect("设备节点");
        assert!(holders(&sysfs, "sdb").expect("可读 holders").is_empty());

        // 超过上限的更深一层不再展开，但已有各层都保留。
        for depth in 0..HOLDERS_DEPTH + 2 {
            link_holder(&sysfs, &format!("h{depth}"), &format!("h{}", depth + 1));
        }
        link_holder(&sysfs, "sdc", "h0");
        assert!(holders(&sysfs, "sdc").expect("可读 holders").len() == HOLDERS_DEPTH);

        std::fs::remove_dir_all(&sysfs).expect("清理临时根");
    }

    #[test]
    fn a_loop_identity_without_its_mapping_facts_is_not_guessed() {
        // sysfs 缺 `loop/sizelimit` 时，身份不能把缺失当成 0：映射偏移与限长是
        // 跨次识别同一目标的依据，猜一个值继续就会把不同目标认成同一个。
        let root = temporary_root("loop-identity");
        let sysfs = root.join("sysfs");
        std::fs::create_dir_all(sysfs.join("loop")).expect("临时 sysfs 可建立");
        let backing = root.join("backing.img");
        std::fs::write(&backing, b"x").expect("承载文件可写");
        std::fs::write(
            sysfs.join("loop/backing_file"),
            format!("{}\n", backing.display()),
        )
        .expect("backing_file 可写");
        std::fs::write(sysfs.join("loop/offset"), b"0\n").expect("offset 可写");
        let metadata = std::fs::metadata(&backing).expect("元数据可读");
        let topology = Topology {
            disk: "loop0".to_owned(),
            partition: None,
        };
        assert!(
            loop_identity(&sysfs, &topology, &metadata).is_none(),
            "缺少 sizelimit 时不得按 0 拼出身份"
        );

        std::fs::write(sysfs.join("loop/sizelimit"), b"0\n").expect("sizelimit 可写");
        assert!(
            loop_identity(&sysfs, &topology, &metadata).is_some(),
            "映射事实齐全时应给出身份"
        );

        std::fs::remove_dir_all(&root).expect("清理临时根");
    }
}
