//! 挂载、交换与承载路径可替换性的 POSIX 解析与纯判据。
//!
//! 纯文本解析与判据不直接访问内核文件，由调用方注入读到的记录或 `stat` 结果；
//! 设备号统一用 `(major, minor)` 数值比较，不依赖来源路径可 `stat`。

use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use crate::platform::{PlatformError, PlatformResult};

/// 一条挂载记录：设备号与挂载点。
pub type MountEntry = ((u64, u64), PathBuf);

/// 一个挂载命名空间的记录集。
pub type NamespaceMounts = (Option<u32>, Vec<MountEntry>);

/// 挂载记录把空格、制表、换行与反斜杠写成八进制转义，这里还原一次。
pub fn unescape_mount(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'\\'
            && index + 3 < bytes.len()
            && bytes[index + 1..index + 4]
                .iter()
                .all(|byte| (b'0'..=b'7').contains(byte))
        {
            let value = (bytes[index + 1] - b'0') * 64
                + (bytes[index + 2] - b'0') * 8
                + (bytes[index + 3] - b'0');
            out.push(value);
            index += 4;
        } else {
            out.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// 构造记录格式非法的错误，带文件标签与行号。
pub fn invalid_record(path: &Path, line: usize, why: impl AsRef<str>) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        format!(
            "{} contains an invalid record at line {}: {}",
            path.display(),
            line,
            why.as_ref()
        ),
    )
}

/// 跳过空行与 `#` 注释行，产出 `(1 起始行号, 原始行)`。
pub fn significant_lines(text: &str) -> impl Iterator<Item = (usize, &str)> {
    text.lines().enumerate().filter_map(|(index, line)| {
        let trimmed = line.trim();
        (!trimmed.is_empty() && !trimmed.starts_with('#')).then_some((index + 1, line))
    })
}

/// 解析 mountinfo 文本为 `(major, minor)` 与已还原挂载点；非法记录报错。
///
/// 字段切分与挂载点转义还原只在这里实现；调用方不得再按来源路径字符串自行切分。
pub fn parse_mountinfo(text: &str, path: &Path) -> io::Result<Vec<MountEntry>> {
    let mut entries = Vec::new();
    for (line_number, line) in significant_lines(text) {
        let fields: Vec<&str> = line.split_whitespace().collect();
        if fields.len() < 6 {
            return Err(invalid_record(
                path,
                line_number,
                "fewer than the six required mountinfo fields",
            ));
        }
        if fields[0].parse::<u64>().is_err() || fields[1].parse::<u64>().is_err() {
            return Err(invalid_record(
                path,
                line_number,
                "invalid mount or parent ID",
            ));
        }
        let Some((major, minor)) = fields[2].split_once(':') else {
            return Err(invalid_record(path, line_number, "device number lacks ':'"));
        };
        let (Ok(major), Ok(minor)) = (major.parse::<u64>(), minor.parse::<u64>()) else {
            return Err(invalid_record(
                path,
                line_number,
                "invalid major/minor number",
            ));
        };
        entries.push(((major, minor), PathBuf::from(unescape_mount(fields[4]))));
    }
    Ok(entries)
}

/// mountinfo 中命中目标设备号的挂载位置：本命名空间或其他命名空间。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MountInfoHit {
    /// 本命名空间中的挂载点。
    Here(PathBuf),
    /// 其他命名空间中的挂载点与进程号（进程号可能读不出）。
    Elsewhere {
        mount_point: PathBuf,
        pid: Option<u32>,
    },
}

/// 按目标设备号 `(major, minor)` 查找本命名空间与其他命名空间 mountinfo 的直接挂载。
///
/// 来源路径可能是已删除或容器内不可见的节点名，因此只对 mountinfo 的 `major:minor`
/// 比较，绝不 `stat` 来源路径。任一名称空间扫描失败上抛错误，由调用方转 `Unknown`。
/// 本函数只返回挂载位置事实，不构造占用类别，占用判据由 `linux/occupancy.rs` 收口。
pub fn mountinfo_hit(
    target: (u64, u64),
    read_own: impl FnOnce() -> PlatformResult<Vec<MountEntry>>,
    read_other: impl FnOnce() -> PlatformResult<Vec<NamespaceMounts>>,
) -> PlatformResult<Option<MountInfoHit>> {
    for (device, mount_point) in read_own()? {
        if device == target {
            return Ok(Some(MountInfoHit::Here(mount_point)));
        }
    }
    for (pid, entries) in read_other()? {
        if let Some((_, mount_point)) = entries.into_iter().find(|(device, _)| *device == target) {
            return Ok(Some(MountInfoHit::Elsewhere { mount_point, pid }));
        }
    }
    Ok(None)
}

/// 从已解析的 mountinfo 条目里取出指定 `(major, minor)` 的去重挂载点（保序）。
pub fn mount_points_for_target(target: (u64, u64), entries: Vec<MountEntry>) -> Vec<PathBuf> {
    let mut points: Vec<PathBuf> = Vec::new();
    for (device, mount_point) in entries {
        if device == target && !points.contains(&mount_point) {
            points.push(mount_point);
        }
    }
    points
}

/// 唯一挂载点判定：0 个为 `Ok(None)`，1 个为 `Ok(Some)`，多个为歧义错误。
pub fn unique_mount_point(device: &Path, points: Vec<PathBuf>) -> PlatformResult<Option<PathBuf>> {
    match points.as_slice() {
        [] => Ok(None),
        [only] => Ok(Some(only.clone())),
        _ => Err(PlatformError::parse(format!(
            "{} is mounted at more than one mount point: {}",
            device.display(),
            points
                .iter()
                .map(|point| point.display().to_string())
                .collect::<Vec<_>>()
                .join(", ")
        ))),
    }
}

/// 内核交换表中一项的类型。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SwapKind {
    /// 内核声明为块分区交换区域。
    Partition,
    /// 内核声明为普通文件交换区域。
    File,
}

/// 交换表中的一条记录：保留转义的来源文本与类型。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SwapEntry {
    pub source: String,
    pub kind: SwapKind,
}

/// 解析交换表文本；表头、列数、计数、绝对路径或 Type 列非法都报错。
///
/// Type 仅接受内核输出的 `partition` 与 `file`；其它值不能猜测成文件交换。
pub fn parse_swap_sources(text: &str, path: &Path) -> io::Result<Vec<SwapEntry>> {
    let mut lines = significant_lines(text);
    let Some((header_line, header)) = lines.next() else {
        return Err(invalid_record(path, 1, "missing the swaps header"));
    };
    if header.split_whitespace().next() != Some("Filename") {
        return Err(invalid_record(
            path,
            header_line,
            "missing the Filename header",
        ));
    }
    let mut entries = Vec::new();
    for (line_number, line) in lines {
        let fields: Vec<&str> = line.split_whitespace().collect();
        if fields.len() != 5
            || !Path::new(&unescape_mount(fields[0])).is_absolute()
            || fields[2].parse::<u64>().is_err()
            || fields[3].parse::<u64>().is_err()
            || fields[4].parse::<i64>().is_err()
        {
            return Err(invalid_record(
                path,
                line_number,
                "expected an absolute filename, type, size, used and priority",
            ));
        }
        let kind = match fields[1] {
            "partition" => SwapKind::Partition,
            "file" => SwapKind::File,
            _ => {
                return Err(invalid_record(
                    path,
                    line_number,
                    "swap type must be partition or file",
                ));
            }
        };
        entries.push(SwapEntry {
            source: fields[0].to_owned(),
            kind,
        });
    }
    Ok(entries)
}

/// 交换来源路径 `stat` 得到的节点类型与设备号事实。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SwapSourceStat {
    /// 源节点是否为块设备。
    pub is_block: bool,
    /// 源节点 `st_rdev` 的主设备号。
    pub major: u64,
    /// 源节点 `st_rdev` 的次设备号。
    pub minor: u64,
}

/// 判定一条交换表记录是否命中目标块设备 `(major, minor)` 的活动交换。
///
/// - 源 `stat` 失败对两种类型都返回错误（不折成 `false`）。
/// - `Type=partition` 的源必须是块设备；若是普通文件/字符设备等非块节点，属内核
///   类型与路径事实矛盾，返回错误而不是判不匹配。
/// - 块设备的 `partition` 与目标 `(major, minor)` 相等返回 `Ok(true)`，不等返回
///   `Ok(false)`（他盘交换不误拒本盘）；`file` 沿用源设备号比较口径。
pub fn match_swap_entry(
    entry: &SwapEntry,
    stat: io::Result<SwapSourceStat>,
    target: (u64, u64),
) -> Result<bool, io::Error> {
    let stat = stat?;
    if entry.kind == SwapKind::Partition && !stat.is_block {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "the swap table declares partition type for {}, but its source is not a block device",
                unescape_mount(&entry.source)
            ),
        ));
    }
    Ok((stat.major, stat.minor) == target)
}

/// 当前身份对目录是否具备直接写权限或可随时 `chmod` 取得写权限的条件。
///
/// root 与目录属主恒可取得写权限（属主对自己目录 `chmod` 不受当前权限位限制）；
/// 其余身份按有效组/补充组写位或其他用户写位判定。
pub fn directory_writable(
    mode: u32,
    dir_uid: u32,
    dir_gid: u32,
    euid: u32,
    egid: u32,
    groups: &[u32],
) -> bool {
    if euid == 0 || dir_uid == euid {
        return true;
    }
    if dir_gid == egid || groups.contains(&dir_gid) {
        mode & 0o020 != 0
    } else {
        mode & 0o002 != 0
    }
}

/// 当前用户是否能在目录中替换指定属主 `entry_uid` 的目录项。
///
/// 在 `directory_writable` 之上处理 sticky 位：含 sticky 时只有目录属主、目录项属主
/// 或 root 能替换该目录项。
pub fn entry_replaceable_in_dir(
    mode: u32,
    dir_uid: u32,
    dir_gid: u32,
    entry_uid: u32,
    euid: u32,
    egid: u32,
    groups: &[u32],
) -> bool {
    directory_writable(mode, dir_uid, dir_gid, euid, egid, groups)
        && (mode & 0o1000 == 0 || dir_uid == euid || entry_uid == euid || euid == 0)
}

/// 读取当前进程的补充组列表；任一次 `getgroups` 返回负值都返回错误。
pub fn supplementary_groups() -> io::Result<Vec<u32>> {
    let count = unsafe { libc::getgroups(0, std::ptr::null_mut()) };
    if count < 0 {
        return Err(io::Error::last_os_error());
    }
    if count == 0 {
        return Ok(Vec::new());
    }
    let mut groups = vec![0 as libc::gid_t; count as usize];
    let filled = unsafe { libc::getgroups(count, groups.as_mut_ptr()) };
    if filled < 0 {
        return Err(io::Error::last_os_error());
    }
    groups.truncate(filled as usize);
    Ok(groups)
}

/// 可注入补充组读取结果的承载路径可替换性判定。
///
/// 补充组读取失败立即返回 `Err`。随后从直接父目录逐级向上检查：若当前用户能在
/// 某级目录替换其内那一级目录项（直接替换目标文件，或替换包含它的子目录链），
/// 目标路径就可被替换；任一祖先 `metadata` 失败都返回 `Err`。
pub fn backing_path_is_replaceable_with(
    backing: &Path,
    groups: io::Result<Vec<u32>>,
) -> io::Result<bool> {
    let groups = groups?;
    let euid = unsafe { libc::geteuid() } as u32;
    if euid == 0 {
        return Ok(true);
    }
    let egid = unsafe { libc::getegid() } as u32;
    // 目标文件不存在时不存在他人目录项属主：新建目录项在 sticky 目录里也允许，按 euid 处理。
    let mut entry_uid = match std::fs::metadata(backing) {
        Ok(metadata) => metadata.uid(),
        Err(error) if error.kind() == io::ErrorKind::NotFound => euid,
        Err(error) => return Err(error),
    };
    let parent = backing
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    for directory in parent.ancestors().filter(|dir| !dir.as_os_str().is_empty()) {
        let metadata = std::fs::metadata(directory)?;
        if entry_replaceable_in_dir(
            metadata.mode(),
            metadata.uid(),
            metadata.gid(),
            entry_uid,
            euid,
            egid,
            &groups,
        ) {
            return Ok(true);
        }
        entry_uid = metadata.uid();
    }
    Ok(false)
}

/// 当前有效用户是否可替换 `backing` 路径上的目录项；权限或组信息不可读时报错。
pub fn backing_path_is_replaceable(backing: &Path) -> io::Result<bool> {
    backing_path_is_replaceable_with(backing, supplementary_groups())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn block_mount_uses_mountinfo_rdev_and_ignores_unstatable_sources() {
        // mountinfo 来源字段里出现一个本机不可 stat 的 /dev/vda（253:0），以及目标 8:0。
        let text = concat!(
            "36 35 253:0 / /mnt/vda rw - ext4 /dev/vda rw\n",
            "36 36 8:0 / /mnt/target\\040disk rw - ext4 /dev/sda rw\n",
        );
        let parsed = parse_mountinfo(text, Path::new("mountinfo")).expect("mountinfo 可解析");
        let got =
            mountinfo_hit((8, 0), || Ok(parsed.clone()), || Ok(Vec::new())).expect("查询成功");
        assert_eq!(
            got,
            Some(MountInfoHit::Here(PathBuf::from("/mnt/target disk"))),
            "目标块设备在 mountinfo 中按设备号挂载时必须命中并还原挂载点，不能被无关不可 stat 来源挡住：{got:?}"
        );

        // 目标 8:16 不在 mountinfo 里：返回 None 让后续占用来源继续，不返回错误。
        assert_eq!(
            mountinfo_hit(
                (8, 16),
                || Ok(parsed),
                || Ok(vec![(
                    Some(7),
                    vec![((8, 17), PathBuf::from("/mnt/other"))]
                )]),
            )
            .expect("查询成功"),
            None
        );

        // 其他命名空间命中返回 Elsewhere 与 pid。
        assert_eq!(
            mountinfo_hit(
                (8, 0),
                || Ok(Vec::new()),
                || Ok(vec![(Some(4242), vec![((8, 0), PathBuf::from("/mnt/ns"))])]),
            )
            .expect("查询成功"),
            Some(MountInfoHit::Elsewhere {
                mount_point: PathBuf::from("/mnt/ns"),
                pid: Some(4242),
            })
        );
    }

    #[test]
    fn mount_points_match_target_rdev_uniquely() {
        let entries = parse_mountinfo(
            concat!(
                "36 35 253:0 / /mnt/vda rw - ext4 /dev/vda rw\n",
                "36 36 8:1 / /mnt/one rw - ext4 /dev/sda1 rw\n",
            ),
            Path::new("mountinfo"),
        )
        .expect("mountinfo 可解析");
        assert_eq!(
            mount_points_for_target((8, 1), entries.clone()),
            vec![PathBuf::from("/mnt/one")]
        );
        assert_eq!(
            unique_mount_point(
                Path::new("dev"),
                mount_points_for_target((8, 1), entries.clone())
            )
            .expect("唯一挂载点"),
            Some(PathBuf::from("/mnt/one"))
        );
        assert_eq!(
            unique_mount_point(Path::new("dev"), mount_points_for_target((8, 9), entries))
                .expect("未挂载"),
            None
        );
        let duplicate = vec![(PathBuf::from("/mnt/a")), (PathBuf::from("/mnt/b"))];
        let error =
            unique_mount_point(Path::new("dev"), duplicate).expect_err("多个挂载点必须报歧义");
        assert!(
            error.to_string().contains("more than one mount point"),
            "{error}"
        );
    }

    #[test]
    fn swap_type_and_partition_node_contradiction_are_not_idle() {
        let label = Path::new("swaps");
        for bad in ["bogus", "", "Block", "swap"] {
            let text = format!("Filename Type Size Used Priority\n/dev/sda1 {bad} 1024 0 -2\n");
            assert!(
                parse_swap_sources(&text, label).is_err(),
                "未知 Type {bad:?} 必须拒绝"
            );
        }
        let ok = parse_swap_sources(
            "Filename Type Size Used Priority\n/dev/sda1 partition 1024 0 -2\n/swapfile file 1024 0 -2\n",
            label,
        )
        .expect("partition 与 file 类型合法");
        assert_eq!(ok[0].kind, SwapKind::Partition);
        assert_eq!(ok[1].kind, SwapKind::File);

        // 内核声明 partition swap，但路径上是普通文件：不得判为 Ok(false)（非活动）。
        let contradiction = match_swap_entry(
            &ok[0],
            Ok(SwapSourceStat {
                is_block: false,
                major: 0,
                minor: 0,
            }),
            (8, 1),
        );
        assert!(
            contradiction.is_err(),
            "Type=partition 的源不是块设备是事实矛盾，必须报错而非判 false：{contradiction:?}"
        );
        // 即使 st_rdev 数值撞上目标，非块节点（如字符设备/伪造节点）也不能判 true。
        assert!(
            match_swap_entry(
                &ok[0],
                Ok(SwapSourceStat {
                    is_block: false,
                    major: 8,
                    minor: 1,
                }),
                (8, 1),
            )
            .is_err()
        );
        let probe = crate::app::observe::Probe::from_result(
            contradiction.map_err(|e| PlatformError::io(Path::new("/dev/sda1"), e)),
            "swap",
        );
        assert!(
            matches!(probe, crate::app::observe::Probe::Unknown { .. }),
            "上层从错误得到的必须是 Probe::Unknown：{probe:?}"
        );

        // 其他块设备的 partition swap 明确不匹配目标，不误伤。
        assert!(matches!(
            match_swap_entry(
                &ok[0],
                Ok(SwapSourceStat {
                    is_block: true,
                    major: 8,
                    minor: 2,
                }),
                (8, 1),
            ),
            Ok(false)
        ));
        // 同一分区命中。
        assert!(matches!(
            match_swap_entry(
                &ok[0],
                Ok(SwapSourceStat {
                    is_block: true,
                    major: 8,
                    minor: 1,
                }),
                (8, 1),
            ),
            Ok(true)
        ));
        // stat 失败保持失败关闭，不折成 false（File 与 Partition 都一样）。
        assert!(
            match_swap_entry(
                &ok[0],
                Err(io::Error::from(io::ErrorKind::NotFound)),
                (8, 1)
            )
            .is_err()
        );
        assert!(
            match_swap_entry(
                &ok[1],
                Err(io::Error::from(io::ErrorKind::PermissionDenied)),
                (8, 1)
            )
            .is_err()
        );
        // File 类型沿用设备号比较口径：普通文件 rdev 0:0 不等于分区目标。
        assert!(matches!(
            match_swap_entry(
                &ok[1],
                Ok(SwapSourceStat {
                    is_block: false,
                    major: 0,
                    minor: 0,
                }),
                (8, 1),
            ),
            Ok(false)
        ));
    }

    #[test]
    fn backing_replaceability_owner_groups_sticky_and_groups_error() {
        // 属主目录即便当前 0555，属主也能 chmod 加写位后替换目录项。
        assert!(
            entry_replaceable_in_dir(0o0555, 1000, 1000, 1000, 1000, 1000, &[]),
            "目录属主是 euid 时恒可替换（可先 chmod），0555 不得判 false"
        );
        // 补充组在属组内且有组写位。
        assert!(entry_replaceable_in_dir(
            0o770,
            0,
            2000,
            0,
            1000,
            1000,
            &[2000]
        ));
        // 非补充组成员没有组写位可借。
        assert!(!entry_replaceable_in_dir(
            0o770,
            0,
            2000,
            0,
            1000,
            1000,
            &[1000]
        ));
        // root 拥有的 0755 目录对普通非属主不可写不可替换。
        assert!(!entry_replaceable_in_dir(
            0o755,
            0,
            0,
            0,
            1000,
            1000,
            &[1000]
        ));
        // sticky 目录里非属主不能替换别人拥有的目录项；属主自己的项可以。
        assert!(!entry_replaceable_in_dir(
            0o1777,
            0,
            0,
            2001,
            1000,
            1000,
            &[1000]
        ));
        assert!(entry_replaceable_in_dir(
            0o1777,
            0,
            0,
            1000,
            1000,
            1000,
            &[1000]
        ));

        // getgroups 失败必须返回 Err，不能清空组后继续判。
        assert!(
            backing_path_is_replaceable_with(
                Path::new("nonexistent-backing-file"),
                Err(io::Error::from(io::ErrorKind::PermissionDenied)),
            )
            .is_err(),
            "补充组信息不可读时必须失败关闭返回 Err"
        );

        // 真实目录验证属主 0555 子目录仍可由属主替换其中项；root 0755 对非 root 不可替换。
        let root =
            std::env::temp_dir().join(format!("diskedit-backing-perm-{}", std::process::id()));
        drop(std::fs::remove_dir_all(&root));
        std::fs::create_dir_all(&root).expect("临时目录可建");
        // 目标条目尚未存在但父目录属主是 euid（非 sticky）：应判 Ok(true) 而非 NotFound 错误。
        assert!(
            backing_path_is_replaceable(&root.join("not-yet-existing-backing.img"))
                .expect("父目录可读时应可判定"),
            "属主目录中尚未存在的 backing 路径仍可由属主替换/建立"
        );
        let strict = root.join("strict");
        std::fs::create_dir_all(&strict).expect("子目录可建");
        let file = strict.join("backing.img");
        std::fs::write(&file, b"other backing").expect("backing 文件可写");
        if unsafe { libc::geteuid() } != 0 {
            std::fs::set_permissions(&strict, std::fs::Permissions::from_mode(0o555))
                .expect("设 0555");
            let verdict = backing_path_is_replaceable(&file);
            std::fs::set_permissions(&strict, std::fs::Permissions::from_mode(0o755))
                .expect("恢复 0755");
            assert!(verdict.expect("可判定"), "属主对自己 0555 目录应判可替换");
        }
        std::fs::remove_dir_all(&root).expect("清理临时目录");
    }
}
