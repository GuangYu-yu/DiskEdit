//! `/proc` 里的分区、挂载与交换事实：严格记录解析、转义还原与命名空间枚举。
//!
//! 本模块只解析 `/proc` 文本，不决定"占用"或"挂载点"的业务结论；调用方按需要的
//! 事实各自组织答案。

use std::io;
use std::path::{Path, PathBuf};

use diskedit_core::policy::procfs::{
    CAP_SYS_PTRACE, USER_NS_INIT_INO, effective_capabilities_from_status,
    filesystem_gid_from_status, hidepid_enumeration_authorized, initial_pid_namespace_problem,
    supplementary_gids_from_status,
};

use crate::platform::unix::occupancy::{
    SwapEntry, invalid_record, parse_mountinfo, parse_swap_sources, significant_lines,
};
use crate::platform::{PlatformError, PlatformResult};

pub(super) use crate::platform::unix::occupancy::{MountEntry, NamespaceMounts, unescape_mount};

/// `/proc` 来源与调用方实际路径是否指向同一对象。
///
/// `left` 必须是直接从 `/proc` 记录取出的原始来源文本，本函数只按八进制转义还原
/// 一次；调用方不得预先还原。`right` 是调用方提供的实际路径，按原字符串使用，不再
/// 解码——真实文件名里的字面 `\040` 不能被第二次解码成空格。
///
/// 绝对路径来源必须成功 `stat`：普通文件比较 `(dev, ino)`，块设备比较 `st_rdev`；
/// 任一侧无法确认时返回错误，不能退回字面路径后宣布两者不同。`proc`、`tmpfs` 等
/// 非路径内核来源没有可与本地目标比较的文件身份，对本地设备目标返回不匹配；它们
/// 不承载这里检查的镜像或块设备。
#[cfg(test)]
pub(super) fn mount_source_eq(left: &str, right: impl AsRef<Path>) -> PlatformResult<bool> {
    use std::os::unix::fs::FileTypeExt;
    let left = unescape_mount(left);
    let left_path = Path::new(&left);
    if !left_path.is_absolute() {
        return Ok(false);
    }
    let left_metadata =
        std::fs::metadata(left_path).map_err(|error| PlatformError::io(left_path, error))?;
    let right_path = right.as_ref();
    let right_metadata =
        std::fs::metadata(right_path).map_err(|error| PlatformError::io(right_path, error))?;
    let left_block = left_metadata.file_type().is_block_device();
    let right_block = right_metadata.file_type().is_block_device();
    if left_block != right_block {
        return Ok(false);
    }
    if left_block {
        use std::os::unix::fs::MetadataExt;
        Ok(left_metadata.rdev() == right_metadata.rdev())
    } else {
        use std::os::unix::fs::MetadataExt;
        Ok(left_metadata.dev() == right_metadata.dev()
            && left_metadata.ino() == right_metadata.ino())
    }
}

/// 来源是否是需要文件系统身份比较的绝对路径。
pub(super) fn is_path_source(text: &str) -> bool {
    Path::new(&unescape_mount(text)).is_absolute()
}

/// `/proc/mounts` 的一条记录：未反转义的来源与已还原的挂载点。
pub(super) type MountSource = (String, PathBuf);

/// `/proc/partitions` 中一条仍注册的块设备记录。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct ProcPartition {
    pub(super) major: u32,
    pub(super) minor: u32,
    pub(super) name: String,
}

/// 严格读取 `/proc/partitions`。
///
/// 表头之外的每条记录必须恰有 major、minor、块数与名字四列。读取、表头或任一
/// 记录损坏都使整张表不可用；调用方不能把这种失败当成没有分区记录。
pub(super) fn read_partitions(path: &Path) -> io::Result<Vec<ProcPartition>> {
    let text = std::fs::read_to_string(path)?;
    let mut lines = text
        .lines()
        .enumerate()
        .filter(|(_, line)| !line.trim().is_empty())
        .map(|(index, line)| (index + 1, line));
    let Some((header_line, header)) = lines.next() else {
        return Err(invalid_record(path, 1, "missing the partitions header"));
    };
    let header: Vec<&str> = header.split_whitespace().collect();
    if header != ["major", "minor", "#blocks", "name"] {
        return Err(invalid_record(
            path,
            header_line,
            "expected the major minor #blocks name header",
        ));
    }

    let mut partitions = Vec::new();
    for (line_number, line) in lines {
        let fields: Vec<&str> = line.split_whitespace().collect();
        if fields.len() != 4 {
            return Err(invalid_record(
                path,
                line_number,
                "expected major, minor, block count and name fields",
            ));
        }
        let invalid_number = || invalid_record(path, line_number, "invalid device number or size");
        let major = fields[0].parse::<u32>().map_err(|_| invalid_number())?;
        let minor = fields[1].parse::<u32>().map_err(|_| invalid_number())?;
        fields[2].parse::<u64>().map_err(|_| invalid_number())?;
        partitions.push(ProcPartition {
            major,
            minor,
            name: fields[3].to_owned(),
        });
    }
    Ok(partitions)
}

/// 一个挂载命名空间里的 mountinfo 记录：设备号与挂载点。
///
/// 空行与注释行不是挂载记录；其余行字段不足或设备号非法都是无法判定，
/// 不能跳过之后把可能存在的挂载当成不存在。
pub(super) fn read_mountinfo(path: &Path) -> io::Result<Vec<MountEntry>> {
    let text = std::fs::read_to_string(path)?;
    parse_mountinfo(&text, path)
}

/// 读取 `/proc/mounts` 的来源与挂载点；关键字段损坏时按读取失败处理。
pub(super) fn read_mounts(path: &Path) -> io::Result<Vec<MountSource>> {
    let text = std::fs::read_to_string(path)?;
    let mut entries = Vec::new();
    for (line_number, line) in significant_lines(&text) {
        let fields: Vec<&str> = line.split_whitespace().collect();
        if fields.len() < 6
            || fields[4].parse::<u32>().is_err()
            || fields[5].parse::<u32>().is_err()
        {
            return Err(invalid_record(
                path,
                line_number,
                "expected source, mount point, filesystem, options, dump and pass fields",
            ));
        }
        entries.push((
            fields[0].to_owned(),
            PathBuf::from(unescape_mount(fields[1])),
        ));
    }
    Ok(entries)
}

/// 读取 `/proc/swaps` 的来源与 Type 字段，来源保留 procfs 转义，文件系统访问前用
/// [`unescape_mount`] 还原。每条记录必须有完整五列、合法计数与 `partition`/`file` 类型。
pub(super) fn read_swap_sources(path: &Path) -> io::Result<Vec<SwapEntry>> {
    let text = std::fs::read_to_string(path)?;
    parse_swap_sources(&text, path)
}

/// 打开命名空间文件并对其描述符取 `metadata`，取得命名空间对象的 inode。
///
/// `File::open` 跟随 `/proc/<pid>/ns/*` 符号链接落到 nsfs 对象；打开或 `fstat` 失败
/// 返回 `None`，由调用方按无法确认处理。
fn namespace_inode(path: &Path) -> Option<u64> {
    use std::os::unix::fs::MetadataExt;

    std::fs::File::open(path)
        .and_then(|file| file.metadata())
        .map(|metadata| metadata.ino())
        .ok()
}

/// 当前进程与 `/proc` 未同时处于初始 PID namespace 的原因；已确认时返回 `None`。
///
/// `/proc/self/ns/pid` 的 inode 等于初始 PID namespace 静态 inode，同时证明本进程处于
/// level 0 且解析 `/proc/self` 所用超块也属于初始 PID namespace。
pub(super) fn initial_pid_namespace_error() -> Option<String> {
    initial_pid_namespace_error_from(namespace_inode(Path::new("/proc/self/ns/pid")))
}

fn initial_pid_namespace_error_from(ns_ino: Option<u64>) -> Option<String> {
    initial_pid_namespace_problem(ns_ino).map(str::to_owned)
}

/// 本命名空间的 `/proc/self/mountinfo`。
pub(super) fn own_mountinfo() -> PlatformResult<Vec<MountEntry>> {
    read_mountinfo(Path::new("/proc/self/mountinfo"))
        .map_err(|error| PlatformError::io(Path::new("/proc/self/mountinfo"), error))
}

/// 其他可读挂载命名空间的 `mountinfo`。
///
/// 进程在枚举与读取之间退出时，`procfs` 可能返回 `NotFound`、`InvalidInput`
/// （退出任务已清空 `nsproxy`）或 `ESRCH`。读取失败后重新检查进程状态：已经消失或
/// 成为僵尸的进程跳过；仍存活却读不出来是"查询失败"，按整轮重扫处理，重扫耗尽后
/// 上抛为错误，由调用方转成 `Unknown`——不能静默跳过，否则跨命名空间的占用会被读成
/// 空闲。
pub(super) fn other_mountinfo() -> PlatformResult<Vec<NamespaceMounts>> {
    other_mountinfo_at(Path::new("/proc"), std::process::id())
}

/// 枚举 `proc_root` 下属于其他挂载命名空间的进程。
///
/// 只跳过 `self_pid` 不够：同一命名空间里的其他进程会读到与 `/proc/self/mountinfo`
/// 相同的记录，若当成 other 就会把本命名空间的挂载误报成 Elsewhere。测试用临时
/// proc 根中的普通文件及其硬链接表示相同的 ns 身份。
///
/// 目标 pid 目录、`ns/mnt` 或 `mountinfo` 的读取得到消失类错误（`NotFound`、
/// `InvalidInput`、`ESTALE` 或 `ESRCH`）而进程并未退出时，无法区分"进程刚退出"与
/// "PID 已被复用/正在退出"，本轮作废并整体重扫；重扫有界，耗尽后按最后一次底层错误
/// 上抛，仍按活进程读取失败对待。
pub(super) fn other_mountinfo_at(
    proc_root: &Path,
    self_pid: u32,
) -> PlatformResult<Vec<NamespaceMounts>> {
    let self_directory = proc_root.join("self");
    let self_ns_path = self_directory.join("ns/mnt");
    let self_ns = mount_namespace_identity(&self_ns_path).map_err(|error| {
        PlatformError::io(
            &self_ns_path,
            io::Error::new(
                error.kind(),
                format!("cannot identify the self mount namespace: {error}"),
            ),
        )
    })?;
    // hidepid 预检只读取本命名空间的 status/mounts，与进程退出竞态无关，跑一次。
    ensure_complete_process_enumeration(&self_directory.join("status"), &proc_root.join("mounts"))?;
    let mut last_unstable = None;
    for _ in 0..SCAN_ROUNDS {
        match enumerate_processes_once(proc_root, self_pid, self_ns) {
            ScanRound::Complete(found) => return Ok(found),
            ScanRound::Unstable(error) => last_unstable = Some(error),
            ScanRound::Fatal(error) => return Err(error),
        }
    }
    Err(last_unstable.expect("每轮都以 Unstable 结束才会耗尽，最后一次错误必然存在"))
}

/// 进程消失与 PID 复用竞态的整轮重扫上限。
const SCAN_ROUNDS: usize = 4;

/// 一轮进程枚举的结局。
enum ScanRound {
    /// 一轮完整枚举：每个可见 pid 的读取要么成功、要么确认进程已退出。
    Complete(Vec<NamespaceMounts>),
    /// 消失类错误叠加"进程未退出"：PID 疑似在枚举与读取之间被复用，本轮作废；
    /// 携带最后一次底层错误，供重扫耗尽后按原样上抛。
    Unstable(PlatformError),
    /// 与退出竞态无关的读取故障（权限、记录损坏等），直接上抛。
    Fatal(PlatformError),
}

/// 进程目录、`ns/mnt` 或 `mountinfo` 读取得到的消失类错误：对象刚被内核移除，或
/// 退出中的任务已清空可查询状态。
fn is_vanishing_error(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::NotFound | io::ErrorKind::InvalidInput
    ) || matches!(error.raw_os_error(), Some(libc::ESTALE) | Some(libc::ESRCH))
}

/// 枚举一轮 `proc_root` 下的 pid；消失类错误与未退出并存时终止本轮。
fn enumerate_processes_once(proc_root: &Path, self_pid: u32, self_ns: (u64, u64)) -> ScanRound {
    let entries = match std::fs::read_dir(proc_root) {
        Ok(entries) => entries,
        Err(error) => return ScanRound::Fatal(PlatformError::io(proc_root, error)),
    };
    let mut found = Vec::new();
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) => return ScanRound::Fatal(PlatformError::io(proc_root, error)),
        };
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        let Ok(pid) = name.parse::<u32>() else {
            continue;
        };
        if pid == self_pid {
            continue;
        }
        #[cfg(test)]
        per_pid_tick(pid);
        let directory = proc_root.join(&name);
        let ns_path = directory.join("ns/mnt");
        let namespace = match mount_namespace_identity(&ns_path) {
            Ok(identity) => identity,
            Err(_) if process_exited(&directory) => continue,
            Err(error) if is_vanishing_error(&error) => {
                return ScanRound::Unstable(PlatformError::io(&ns_path, error));
            }
            Err(error) => return ScanRound::Fatal(PlatformError::io(&ns_path, error)),
        };
        if namespace == self_ns {
            continue;
        }
        let path = directory.join("mountinfo");
        match read_mountinfo(&path) {
            Ok(entries) => found.push((Some(pid), entries)),
            Err(_) if process_exited(&directory) => {}
            Err(error) if is_vanishing_error(&error) => {
                return ScanRound::Unstable(PlatformError::io(&path, error));
            }
            Err(error) => return ScanRound::Fatal(PlatformError::io(&path, error)),
        }
    }
    ScanRound::Complete(found)
}

/// 处理每个 pid 前调用的测试注入点：在纯文件 mock 中制造"read_dir 可见、读取
/// 前消失或恢复"的时序；生产构建没有钩子。
#[cfg(test)]
fn per_pid_tick(pid: u32) {
    PER_PID_TICK.with(|slot| {
        if let Some(hook) = slot.borrow_mut().as_mut() {
            hook(pid);
        }
    });
}

#[cfg(test)]
type PerPidTick = Box<dyn FnMut(u32)>;

#[cfg(test)]
thread_local! {
    static PER_PID_TICK: std::cell::RefCell<Option<PerPidTick>> =
        std::cell::RefCell::new(None);
}

/// 当前 `/proc` 挂载给出的进程可见性策略。
#[derive(Debug, PartialEq, Eq)]
struct ProcVisibility {
    /// proc(5) 规定未指定 `hidepid=` 时默认为 0。
    hidepid: u8,
    /// `gid=GROUP` 中的授权组；未给出时没有组豁免。
    authorized_gid: Option<u32>,
}

/// 证明当前调用不会因 `hidepid>0` 漏掉其他用户的进程。
///
/// `hidepid=0/off`（包括未写该选项的默认情形）直接放行。非零模式按内核凭据规则判定：
/// 组比较使用 `Gid:` 第四列的文件系统组 `fsgid` 与 `Groups:` 补充组，且 `gid=` 选项、
/// `fsgid`、补充组与 `CapEff` 都只在当前进程处于初始用户命名空间
/// （`/proc/self/ns/user` inode 等于 `USER_NS_INIT_INO`）时采信。`hidepid=1/2` 允许
/// 匹配授权组的组豁免或初始用户命名空间的 `CAP_SYS_PTRACE`；`hidepid=4` 没有组豁免，
/// 只认初始用户命名空间的 `CAP_SYS_PTRACE`。预检通过后，真实的 `ns/mnt`/`mountinfo`
/// 读取失败（包括 LSM 拒绝）仍按活进程错误上抛，不会被跳过。
///
/// 无法读取 mounts 或 status、没有唯一 proc 挂载行、hidepid 模式未知或重复、`Gid:` 不是
/// 恰四列，或 `Groups:` 缺失或含非法 token 时一律返回错误。
fn ensure_complete_process_enumeration(
    status_path: &Path,
    mounts_path: &Path,
) -> PlatformResult<()> {
    let in_init_user_ns =
        namespace_inode(Path::new("/proc/self/ns/user")).is_some_and(|ino| ino == USER_NS_INIT_INO);
    ensure_complete_process_enumeration_with(status_path, mounts_path, in_init_user_ns)
}

fn ensure_complete_process_enumeration_with(
    status_path: &Path,
    mounts_path: &Path,
    in_init_user_ns: bool,
) -> PlatformResult<()> {
    let policy = proc_visibility(mounts_path)?;
    if policy.hidepid == 0 {
        return Ok(());
    }

    let status = std::fs::read_to_string(status_path)
        .map_err(|error| PlatformError::io(status_path, error))?;
    let fsgid = filesystem_gid_from_status(&status).ok_or_else(|| {
        PlatformError::parse(format!(
            "{} lacks a Gid field with exactly four decimal values; cannot compare the \
             filesystem gid under /proc hidepid={}",
            status_path.display(),
            policy.hidepid
        ))
    })?;
    let groups = supplementary_gids_from_status(&status).ok_or_else(|| {
        PlatformError::parse(format!(
            "{} lacks a parseable Groups field; cannot prove group authorization under \
             /proc hidepid={}",
            status_path.display(),
            policy.hidepid
        ))
    })?;
    let cap_sys_ptrace_effective = effective_capabilities_from_status(&status)
        .is_some_and(|capabilities| capabilities & (1u64 << CAP_SYS_PTRACE) != 0);
    if hidepid_enumeration_authorized(
        policy.hidepid,
        policy.authorized_gid,
        fsgid,
        &groups,
        cap_sys_ptrace_effective,
        in_init_user_ns,
    ) {
        return Ok(());
    }

    Err(PlatformError::parse(format!(
        "process credentials do not authorize complete process enumeration under /proc \
         hidepid={} (option gid {}, in initial user namespace: {in_init_user_ns}, CAP_SYS_PTRACE \
         effective in initial user namespace: {cap_sys_ptrace_effective}); the absence of mounts \
         in other namespaces cannot be proven",
        policy.hidepid,
        policy
            .authorized_gid
            .map_or_else(|| "<none>".to_owned(), |gid| gid.to_string()),
    )))
}

/// 读取唯一的 `/proc` proc 挂载行并解析可见性选项。
fn proc_visibility(mounts_path: &Path) -> PlatformResult<ProcVisibility> {
    let mounts = std::fs::read_to_string(mounts_path)
        .map_err(|error| PlatformError::io(mounts_path, error))?;
    let mut lines = mounts.lines().filter(|line| {
        let fields: Vec<&str> = line.split_whitespace().collect();
        fields.len() >= 4 && fields[1] == "/proc" && fields[2] == "proc"
    });
    let line = lines.next().ok_or_else(|| {
        PlatformError::parse(format!(
            "{} has no /proc proc mount line; cannot prove PID enumeration visibility",
            mounts_path.display()
        ))
    })?;
    if lines.next().is_some() {
        return Err(PlatformError::parse(format!(
            "{} has multiple /proc proc mount lines; cannot prove which hidepid/gid policy \
             applies",
            mounts_path.display()
        )));
    }

    let fields: Vec<&str> = line.split_whitespace().collect();
    let mut hidepid = None;
    let mut authorized_gid = None;
    for option in fields[3].split(',') {
        if option == "hidepid" {
            return Err(PlatformError::parse(format!(
                "{} has a valueless hidepid option for /proc",
                mounts_path.display()
            )));
        }
        if let Some(value) = option.strip_prefix("hidepid=") {
            // Linux v6.18 的 fs/proc/inode.c 与 include/linux/proc_fs.h：
            // 0=off、1=noaccess、2=invisible、4=ptraceable。这里只映射挂载选项，
            // 不把这些名称解释成各不相同的进程可见性保证。
            let named = match value {
                "off" => Some(0),
                "noaccess" => Some(1),
                "invisible" => Some(2),
                "ptraceable" => Some(4),
                _ => None,
            };
            let mode = named.or_else(|| {
                value
                    .parse::<u8>()
                    .ok()
                    .filter(|mode| matches!(mode, 0 | 1 | 2 | 4))
            });
            let Some(mode) = mode else {
                return Err(PlatformError::parse(format!(
                    "{} has unsupported hidepid option {value:?}; cannot prove complete PID \
                     enumeration",
                    mounts_path.display()
                )));
            };
            if hidepid.replace(mode).is_some() {
                return Err(PlatformError::parse(format!(
                    "{} has repeated hidepid options for /proc; cannot prove which visibility \
                     policy applies",
                    mounts_path.display()
                )));
            }
        }
        if let Some(value) = option.strip_prefix("gid=") {
            let gid = value.parse::<u32>().map_err(|_| {
                PlatformError::parse(format!(
                    "{} has invalid proc authorized gid {value:?}",
                    mounts_path.display()
                ))
            })?;
            if authorized_gid.is_some_and(|previous| previous != gid) {
                return Err(PlatformError::parse(format!(
                    "{} has conflicting proc gid options; cannot prove which group is \
                     authorized",
                    mounts_path.display()
                )));
            }
            authorized_gid = Some(gid);
        }
    }
    Ok(ProcVisibility {
        // proc(5): hidepid 未指定时默认为 0。
        hidepid: hidepid.unwrap_or(0),
        authorized_gid,
    })
}

/// `/proc/<pid>/ns/mnt` 是 nsfs 符号链接；`metadata` 跟随链接取得命名空间对象的
/// `(dev, ino)`，不能用会读到符号链接自身的 `symlink_metadata`。
fn mount_namespace_identity(path: &Path) -> io::Result<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;

    let metadata = std::fs::metadata(path)?;
    Ok((metadata.dev(), metadata.ino()))
}

/// `/proc/<pid>` 已不存在，或进程已是僵尸/退出态。
///
/// 僵尸仍保留 `/proc/<pid>` 目录，但已经没有可查询的挂载命名空间；只看目录是否
/// 存在会把它误判成“仍活着但读取失败”。`exists()` 会吞掉权限与 I/O 错误，因此
/// 这里只把确定的退出证据当成消失，其余状态继续按读取失败上抛。
fn process_exited(directory: &Path) -> bool {
    match std::fs::metadata(directory) {
        Ok(_) => {}
        Err(error) => return error.kind() == io::ErrorKind::NotFound,
    }
    let Ok(stat) = std::fs::read_to_string(directory.join("stat")) else {
        return false;
    };
    process_state(&stat).is_some_and(|state| matches!(state, b'Z' | b'X' | b'x'))
}

/// 从 `/proc/<pid>/stat` 取出进程状态；`comm` 可包含空格与右括号，故从最后一个
/// 右括号之后解析。
fn process_state(stat: &str) -> Option<u8> {
    let close = stat.rfind(')')?;
    stat[close + 1..]
        .split_whitespace()
        .next()
        .and_then(|field| field.as_bytes().first().copied())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::platform::linux::testutil::temporary_root;
    use std::cell::Cell;
    use std::rc::Rc;

    fn install_self_namespace(proc_root: &Path) -> PathBuf {
        let ns = proc_root.join("self/ns/mnt");
        std::fs::create_dir_all(ns.parent().expect("ns 父目录")).expect("self ns 目录可建");
        std::fs::write(&ns, b"self namespace").expect("self ns 身份文件可写");
        let self_directory = ns.parent().and_then(Path::parent).expect("self 目录");
        std::fs::write(
            self_directory.join("status"),
            "Uid:\t0\t0\t0\t0\nGid:\t0\t0\t0\t0\n",
        )
        .expect("self status 可写");
        std::fs::write(
            proc_root.join("mounts"),
            "proc /proc proc rw,nosuid,nodev,noexec,hidepid=0 0 0\n",
        )
        .expect("proc mounts 可写");
        ns
    }

    fn link_namespace(source: &Path, directory: &Path) {
        let ns = directory.join("ns/mnt");
        std::fs::create_dir_all(ns.parent().expect("ns 父目录")).expect("进程 ns 目录可建");
        std::fs::hard_link(source, ns).expect("同一 namespace 用同一 inode 表示");
    }

    fn write_status(root: &Path, gids: &str, groups: &str, cap_eff: &str) -> PathBuf {
        let status = root.join("status");
        std::fs::write(
            &status,
            format!("Gid:\t{gids}\nGroups:\t{groups}\nCapEff:\t{cap_eff}\n"),
        )
        .expect("status 可写");
        status
    }

    fn write_proc_mounts(root: &Path, options: &str) -> PathBuf {
        let mounts = root.join("mounts");
        std::fs::write(
            &mounts,
            format!("proc /proc proc rw,nosuid,nodev,noexec,{options} 0 0\n"),
        )
        .expect("proc mounts 可写");
        mounts
    }

    /// 给本轮测试安装每 pid 注入钩子，跑完即卸载。
    fn with_per_pid_tick(hook: impl FnMut(u32) + 'static, run: impl FnOnce()) {
        PER_PID_TICK.with(|slot| *slot.borrow_mut() = Some(Box::new(hook)));
        run();
        PER_PID_TICK.with(|slot| *slot.borrow_mut() = None);
    }

    #[test]
    fn omitted_hidepid_defaults_to_zero_and_needs_no_status_evidence() {
        let root = temporary_root("procfs-hidepid-default0");
        let missing_status = root.join("does-not-exist/status");
        let mounts = root.join("mounts");
        std::fs::write(&mounts, "proc /proc proc rw 0 0\n").expect("默认挂载行可写");
        assert_eq!(
            proc_visibility(&mounts).expect("挂载策略可读"),
            ProcVisibility {
                hidepid: 0,
                authorized_gid: None,
            }
        );
        ensure_complete_process_enumeration(&missing_status, &mounts)
            .expect("proc(5) 默认 hidepid=0，不需要读取 status 或 capability");

        let mounts = write_proc_mounts(&root, "hidepid=0,gid=1000");
        ensure_complete_process_enumeration(&missing_status, &mounts)
            .expect("显式 hidepid=0 同样不需要组/capability 证明");
        std::fs::remove_dir_all(&root).expect("清理临时根");
    }

    #[test]
    fn hidepid_numbers_and_names_share_the_authorization_boundary() {
        let root = temporary_root("procfs-hidepid-aliases");
        let missing_status = root.join("missing/status");
        let modes = [
            ("0", 0),
            ("00", 0),
            ("off", 0),
            ("1", 1),
            ("noaccess", 1),
            ("2", 2),
            ("invisible", 2),
            ("4", 4),
            ("04", 4),
            ("ptraceable", 4),
        ];

        for (option, mode) in modes {
            let mounts = write_proc_mounts(&root, &format!("hidepid={option}"));
            assert_eq!(
                proc_visibility(&mounts).expect("已知数字与名称").hidepid,
                mode,
                "hidepid={option}"
            );
            if mode == 0 {
                ensure_complete_process_enumeration(&missing_status, &mounts)
                    .expect("off 不需要读取授权凭据");
            } else {
                let unprivileged = write_status(&root, "1000\t1000\t1000\t1000", "1000", "0");
                let error = ensure_complete_process_enumeration_with(&unprivileged, &mounts, true)
                    .expect_err("无授权组/capability 时非 off 模式不能证明完整枚举");
                assert!(
                    error.to_string().contains(&format!("hidepid={mode}")),
                    "hidepid={option} 必须按模式 {mode} 授权，而不是按 off 放行：{error}"
                );
            }

            let fsgid_match = write_status(&root, "1000\t1000\t1000\t2000", "3000", "0");
            let mounts = write_proc_mounts(&root, &format!("hidepid={option},gid=2000,gid=2000"));
            if matches!(mode, 1 | 2) {
                ensure_complete_process_enumeration_with(&fsgid_match, &mounts, true)
                    .expect("初始用户命名空间内 fsgid 匹配可授权 hidepid=1/2");
                assert!(
                    ensure_complete_process_enumeration_with(&fsgid_match, &mounts, false).is_err(),
                    "非初始用户命名空间的 fsgid 不能授权 hidepid={option}"
                );
            } else if mode == 4 {
                assert!(
                    ensure_complete_process_enumeration_with(&fsgid_match, &mounts, true).is_err(),
                    "hidepid=4 没有组豁免"
                );
            }

            let authorized_cap =
                write_status(&root, "1000\t1000\t1000\t1000", "1000", "0000000000080000");
            let mounts = write_proc_mounts(&root, &format!("hidepid={option},gid=9999"));
            ensure_complete_process_enumeration_with(&authorized_cap, &mounts, true)
                .expect("初始用户命名空间的 CAP_SYS_PTRACE 可授权全部非 off 模式");
        }

        let authorized_cap =
            write_status(&root, "1000\t1000\t1000\t1000", "1000", "0000000000080000");
        for unknown in ["3", "5", "0x1", "OFF", "no_access", "ptraceable=1"] {
            let mounts = write_proc_mounts(&root, &format!("hidepid={unknown}"));
            assert!(
                proc_visibility(&mounts).is_err(),
                "未知值 {unknown:?} 必须拒绝"
            );
            assert!(
                ensure_complete_process_enumeration_with(&authorized_cap, &mounts, true).is_err(),
                "未知值 {unknown:?} 不能因已有授权而被忽略"
            );
        }

        for options in [
            "hidepid=off,hidepid=ptraceable",
            "hidepid=2,hidepid=invisible",
            "gid=1,gid=2",
        ] {
            let mounts = write_proc_mounts(&root, options);
            assert!(
                ensure_complete_process_enumeration_with(&authorized_cap, &mounts, true).is_err(),
                "重复 hidepid 或冲突 gid 必须拒绝：{options}"
            );
        }
        std::fs::remove_dir_all(&root).expect("清理临时根");
    }

    #[test]
    fn hidepid_modes_enforce_their_kernel_credential_rules() {
        let root = temporary_root("procfs-hidepid-kernel-rules");

        let ptraceable_gid = write_status(&root, "1000\t1000\t1000\t2000", "2000\t3000", "0");
        let mode4 = write_proc_mounts(&root, "hidepid=4,gid=2000");
        for in_init_user_ns in [true, false] {
            assert!(
                ensure_complete_process_enumeration_with(&ptraceable_gid, &mode4, in_init_user_ns,)
                    .is_err(),
                "hidepid=4 即使 fsgid/Groups 匹配也不给组豁免"
            );
        }
        assert!(
            ensure_complete_process_enumeration(&ptraceable_gid, &mode4).is_err(),
            "外层入口同样不能给 hidepid=4 组豁免"
        );

        // Gid 四列为 rgid、egid、sgid、fsgid：这里仅 egid=2000 匹配 gid=2000，fsgid=3000 不匹配。
        let egid_only = write_status(&root, "1000\t2000\t1000\t3000", "3000", "0");
        for mode in [1, 2] {
            let mounts = write_proc_mounts(&root, &format!("hidepid={mode},gid=2000"));
            assert!(
                ensure_complete_process_enumeration_with(&egid_only, &mounts, true).is_err(),
                "hidepid={mode} 只比 egid 相等而 fsgid 不同不能豁免"
            );
        }

        let fsgid_empty_groups = write_status(&root, "1\t2\t3\t2000", "", "0");
        let groups_match = write_status(&root, "1\t2\t3\t4000", "5000 2000", "0");
        for mode in [1, 2] {
            let mounts = write_proc_mounts(&root, &format!("hidepid={mode},gid=2000"));
            ensure_complete_process_enumeration_with(&fsgid_empty_groups, &mounts, true)
                .expect("Groups 为空列表但 fsgid 匹配时在初始用户命名空间内放行");
            ensure_complete_process_enumeration_with(&groups_match, &mounts, true)
                .expect("Groups 包含 option gid 时在初始用户命名空间内放行");
            assert!(
                ensure_complete_process_enumeration_with(&groups_match, &mounts, false).is_err(),
                "非初始用户命名空间内 Groups 匹配不能豁免 hidepid={mode}"
            );
        }

        let with_ptrace = write_status(&root, "1000\t1000\t1000\t1000", "1000", "0000000000080000");
        for mode in [1, 2, 4] {
            let mounts = write_proc_mounts(&root, &format!("hidepid={mode},gid=9999"));
            ensure_complete_process_enumeration_with(&with_ptrace, &mounts, true)
                .expect("初始用户命名空间的 CAP_SYS_PTRACE bit 授权 mode 1/2/4");
            assert!(
                ensure_complete_process_enumeration_with(&with_ptrace, &mounts, false).is_err(),
                "非初始用户命名空间的 CapEff bit 19 不能授权 hidepid={mode}"
            );
        }

        let mode1 = write_proc_mounts(&root, "hidepid=1,gid=2000");
        for gids in [
            "1000\t2000\t2000",
            "1000\t1000\t1000\t2000\t3000",
            "1000\t1000\t1000\txyz",
        ] {
            let malformed_gid = write_status(&root, gids, "2000", "0000000000080000");
            assert!(
                ensure_complete_process_enumeration_with(&malformed_gid, &mode1, true).is_err(),
                "Gid 非恰 4 个十进制列时必须拒绝：{gids:?}"
            );
        }

        let mode2 = write_proc_mounts(&root, "hidepid=2,gid=2000");
        let bad_groups = write_status(&root, "1\t1\t1\t2000", "2000\tbad", "0000000000080000");
        assert!(
            ensure_complete_process_enumeration_with(&bad_groups, &mode2, true).is_err(),
            "Groups 含非法 token 必须拒绝，不能当成空列表或忽略"
        );
        let missing_groups = root.join("missing-groups.status");
        std::fs::write(
            &missing_groups,
            "Gid:\t1\t1\t1\t2000\nCapEff:\t0000000000080000\n",
        )
        .expect("缺少 Groups 的 status 可写");
        assert!(
            ensure_complete_process_enumeration_with(&missing_groups, &mode2, true).is_err(),
            "Groups 字段缺失时必须拒绝，不能默认空集放行"
        );

        let ungrouped_fsgid = write_status(&root, "1000\t1000\t1000\t1000", "1000", "0");
        for mode in [1, 2] {
            let no_option_gid = write_proc_mounts(&root, &format!("hidepid={mode}"));
            assert!(
                ensure_complete_process_enumeration_with(&ungrouped_fsgid, &no_option_gid, true)
                    .is_err(),
                "挂载未给 gid= 时没有组豁免对象，fsgid/Groups 本身不授权"
            );
        }
        std::fs::remove_dir_all(&root).expect("清理临时根");
    }

    #[test]
    fn cap_sys_ptrace_bit_authorizes_hidepid_but_other_capability_bits_do_not() {
        const PTRACE: &str = "0000000000080000"; // 1 << 19
        let root = temporary_root("procfs-hidepid-cap");
        let status = write_status(&root, "0\t0\t0\t0", "0", PTRACE);
        assert_eq!(
            effective_capabilities_from_status(
                &std::fs::read_to_string(&status).expect("status 可读")
            ),
            Some(1 << CAP_SYS_PTRACE)
        );

        for mode in [1, 2, 4] {
            let mounts = write_proc_mounts(&root, &format!("hidepid={mode},gid=9999"));
            ensure_complete_process_enumeration_with(&status, &mounts, true)
                .expect("初始用户命名空间的 CAP_SYS_PTRACE 位可独立授权，不要求 uid/gid=0");
            assert!(
                ensure_complete_process_enumeration_with(&status, &mounts, false).is_err(),
                "非初始用户命名空间不能凭 CAP_SYS_PTRACE 位授权"
            );
        }

        let without_ptrace = write_status(&root, "0\t0\t0\t0", "0", "0000000000040000"); // 1 << 18
        let mounts = write_proc_mounts(&root, "hidepid=2");
        assert!(
            ensure_complete_process_enumeration_with(&without_ptrace, &mounts, true).is_err(),
            "其它 capability 位不能冒充 CAP_SYS_PTRACE"
        );
        std::fs::remove_dir_all(&root).expect("清理临时根");
    }

    #[test]
    fn root_without_cap_sys_ptrace_is_not_assumed_to_enumerate_every_pid() {
        let root = temporary_root("procfs-hidepid-root-cap");
        let mounts = write_proc_mounts(&root, "hidepid=2");
        let status = write_status(&root, "0\t0\t0\t0", "0", "0");
        let error = ensure_complete_process_enumeration_with(&status, &mounts, true)
            .expect_err("uid=gid=0 不能替代 capability 或授权组证明");
        assert!(error.to_string().contains("CAP_SYS_PTRACE"), "{error}");

        let missing = root.join("missing-cap.status");
        std::fs::write(&missing, "Uid:\t0\t0\t0\t0\nGid:\t0\t0\t0\t0\nGroups:\t0\n")
            .expect("缺少 CapEff 的 status 可写");
        assert!(
            ensure_complete_process_enumeration_with(&missing, &mounts, true).is_err(),
            "CapEff 缺失且组不匹配时不能证明完整枚举"
        );

        let invalid = write_status(&root, "0\t0\t0\t0", "0", "not-hex");
        assert!(
            ensure_complete_process_enumeration_with(&invalid, &mounts, true).is_err(),
            "CapEff 不可解析时不能当成无限制 root"
        );
        std::fs::remove_dir_all(&root).expect("清理临时根");
    }

    #[test]
    fn ambiguous_or_unknown_proc_visibility_remains_an_error() {
        let root = temporary_root("procfs-hidepid-conflicts");
        let status = write_status(&root, "1000\t1000\t1000\t1000", "1000", "0000000000080000");

        let unknown = write_proc_mounts(&root, "hidepid=3");
        assert!(proc_visibility(&unknown).is_err(), "未知模式必须拒绝");

        let repeated = write_proc_mounts(&root, "hidepid=0,hidepid=2");
        assert!(proc_visibility(&repeated).is_err(), "重复模式必须拒绝");

        let multiple = root.join("multiple-mounts");
        std::fs::write(
            &multiple,
            "proc /proc proc rw,hidepid=0 0 0\nproc /proc proc rw,hidepid=2 0 0\n",
        )
        .expect("多个 proc 挂载行可写");
        assert!(
            ensure_complete_process_enumeration_with(&status, &multiple, true).is_err(),
            "多个 /proc 挂载行不能任选其一"
        );
        std::fs::remove_dir_all(&root).expect("清理临时根");
    }

    #[test]
    fn hidepid_unknown_turns_other_namespace_enumeration_into_an_error() {
        let root = temporary_root("procfs-hidepid-at");
        let proc_root = root.join("proc");
        install_self_namespace(&proc_root);
        std::fs::write(
            proc_root.join("self/status"),
            "Uid:\t1000\t1000\t1000\t1000\nGid:\t1000\t1000\t1000\t1000\nGroups:\t1000\nCapEff:\t0\n",
        )
        .expect("非 root status 可写");
        std::fs::write(
            proc_root.join("mounts"),
            "proc /proc proc rw,hidepid=2 0 0\n",
        )
        .expect("hidepid=2 可写");
        let error = other_mountinfo_at(&proc_root, 1)
            .expect_err("受限枚举不能返回空 other 列表冒充无其他 namespace");
        assert!(error.to_string().contains("hidepid=2"), "{error}");
        std::fs::remove_dir_all(&root).expect("清理临时根");
    }

    #[test]
    fn an_unreadable_live_process_is_an_error_but_an_exited_one_is_skipped() {
        let root = temporary_root("procfs-enumerate");
        let proc_root = root.join("proc");
        install_self_namespace(&proc_root);
        let live = proc_root.join("243");
        let live_ns = live.join("ns/mnt");
        std::fs::create_dir_all(live_ns.parent().expect("ns 父目录")).expect("ns 目录可建");
        std::fs::write(live_ns, b"another namespace").expect("不同 ns 身份可写");
        std::fs::create_dir_all(live.join("mountinfo")).expect("不可读 mountinfo 可建");
        std::fs::write(
            live.join("stat"),
            "243 (short lived) R 1 243 243 0 -1 4194304 0 0 0 0 0 0 0 0 20 0 1 0 1\n",
        )
        .expect("存活状态可写");
        let error = other_mountinfo_at(&proc_root, 1).expect_err("存活进程不可读必须上抛");
        assert!(error.to_string().contains("mountinfo"), "{error}");

        std::fs::write(
            live.join("stat"),
            "243 (short lived) Z 1 243 243 0 -1 4194304 0 0 0 0 0 0 0 0 20 0 1 0 1\n",
        )
        .expect("僵尸状态可写");
        assert!(
            other_mountinfo_at(&proc_root, 1)
                .expect("退出进程应跳过")
                .is_empty()
        );
        std::fs::remove_dir_all(&root).expect("清理临时根");
    }

    fn write_mountinfo(directory: &Path, mount_point: &str) {
        std::fs::write(
            directory.join("mountinfo"),
            format!("36 35 8:1 / /{mount_point} rw - ext4 /dev/sda1 rw\n"),
        )
        .expect("mountinfo 可写");
    }

    #[test]
    fn same_mount_namespace_processes_are_not_reported_as_other() {
        let root = temporary_root("procfs-same-ns");
        let proc_root = root.join("proc");
        let self_ns = install_self_namespace(&proc_root);
        for pid in [101, 202] {
            let process = proc_root.join(pid.to_string());
            link_namespace(&self_ns, &process);
            write_mountinfo(&process, "same");
        }
        assert!(
            other_mountinfo_at(&proc_root, 1)
                .expect("同 ns 扫描应成功")
                .is_empty(),
            "同一 mnt namespace 的其他 pid 不得产生 other 事实"
        );
        std::fs::remove_dir_all(&root).expect("清理临时根");
    }

    #[test]
    fn a_process_in_another_mount_namespace_is_reported_with_its_pid() {
        let root = temporary_root("procfs-other-ns");
        let proc_root = root.join("proc");
        let self_ns = install_self_namespace(&proc_root);
        let same = proc_root.join("101");
        link_namespace(&self_ns, &same);
        write_mountinfo(&same, "same");

        let other = proc_root.join("4242");
        let other_ns = other.join("ns/mnt");
        std::fs::create_dir_all(other_ns.parent().expect("ns 父目录")).expect("ns 目录可建");
        std::fs::write(other_ns, b"other namespace").expect("不同 inode 的 ns 可写");
        write_mountinfo(&other, "other");

        let found = other_mountinfo_at(&proc_root, 1).expect("不同 ns 应可枚举");
        assert_eq!(found.len(), 1, "同 ns 进程必须先被排除：{found:?}");
        assert_eq!(found[0].0, Some(4242));
        assert_eq!(found[0].1.len(), 1);
        assert_eq!(found[0].1[0].1, PathBuf::from("/other"));
        std::fs::remove_dir_all(&root).expect("清理临时根");
    }

    #[test]
    fn an_unreadable_mount_namespace_is_an_error_for_a_live_process() {
        let root = temporary_root("procfs-ns-error");
        let proc_root = root.join("proc");
        install_self_namespace(&proc_root);
        let live = proc_root.join("243");
        std::fs::create_dir_all(live.join("ns")).expect("保留缺失的 ns/mnt");
        std::fs::write(
            live.join("stat"),
            "243 (short lived) R 1 243 243 0 -1 4194304 0 0 0 0 0 0 0 0 20 0 1 0 1\n",
        )
        .expect("存活状态可写");
        let error = other_mountinfo_at(&proc_root, 1)
            .expect_err("存活进程无法证明 namespace 时不能静默跳过");
        assert!(error.to_string().contains("ns/mnt"), "{error}");

        std::fs::write(
            live.join("stat"),
            "243 (short lived) Z 1 243 243 0 -1 4194304 0 0 0 0 0 0 0 0 20 0 1 0 1\n",
        )
        .expect("僵尸状态可写");
        assert!(
            other_mountinfo_at(&proc_root, 1)
                .expect("僵尸进程的 ns 读取竞态可跳过")
                .is_empty()
        );
        std::fs::remove_dir_all(&root).expect("清理临时根");
    }

    #[test]
    fn a_pid_that_vanishes_between_listing_and_reading_reschedules_the_round() {
        let root = temporary_root("procfs-rescan-recover");
        let proc_root = root.join("proc");
        install_self_namespace(&proc_root);
        let other = proc_root.join("4242");
        let other_ns = other.join("ns/mnt");
        std::fs::create_dir_all(other_ns.parent().expect("ns 父目录")).expect("ns 目录可建");
        std::fs::write(&other_ns, b"other namespace").expect("不同 inode 的 ns 身份可写");
        write_mountinfo(&other, "other");
        std::fs::write(
            other.join("stat"),
            "4242 (short lived) R 1 4242 4242 0 -1 4194304 0 0 0 0 0 0 0 0 20 0 1 0 1\n",
        )
        .expect("存活状态可写");

        let visits = Rc::new(Cell::new(0usize));
        let hook_visits = Rc::clone(&visits);
        let hook_ns = other_ns.clone();
        with_per_pid_tick(
            move |pid| {
                if pid != 4242 {
                    return;
                }
                let seen = hook_visits.get() + 1;
                hook_visits.set(seen);
                if seen == 1 {
                    std::fs::remove_file(&hook_ns).expect("第一轮模拟读取前的消失");
                } else {
                    std::fs::write(&hook_ns, b"other namespace").expect("重扫轮恢复 ns 身份");
                }
            },
            || {
                let found = other_mountinfo_at(&proc_root, 1).expect("重扫应完成整轮枚举");
                assert_eq!(found.len(), 1, "恢复后的唯一其他 ns 进程应入列：{found:?}");
                assert_eq!(found[0].0, Some(4242));
                assert_eq!(found[0].1.len(), 1);
            },
        );
        assert_eq!(visits.get(), 2, "第一轮因消失作废，第二轮才读到该进程");
        std::fs::remove_dir_all(&root).expect("清理临时根");
    }

    #[test]
    fn an_unresolvable_vanish_is_retried_to_the_bound_and_then_refused() {
        let root = temporary_root("procfs-rescan-bound");
        let proc_root = root.join("proc");
        install_self_namespace(&proc_root);
        let live = proc_root.join("243");
        std::fs::create_dir_all(live.join("ns")).expect("保留缺失的 ns/mnt");
        std::fs::write(
            live.join("stat"),
            "243 (short lived) R 1 243 243 0 -1 4194304 0 0 0 0 0 0 0 0 20 0 1 0 1\n",
        )
        .expect("存活状态可写");

        let visits = Rc::new(Cell::new(0usize));
        let hook_visits = Rc::clone(&visits);
        with_per_pid_tick(
            move |pid| {
                if pid == 243 {
                    hook_visits.set(hook_visits.get() + 1);
                }
            },
            || {
                let error = other_mountinfo_at(&proc_root, 1)
                    .expect_err("矛盾无法消解时按活进程读取失败拒绝");
                assert!(error.to_string().contains("ns/mnt"), "{error}");
            },
        );
        assert_eq!(visits.get(), SCAN_ROUNDS, "重扫应有界并重试到上限");
        std::fs::remove_dir_all(&root).expect("清理临时根");
    }

    #[test]
    fn exit_race_errors_are_rechecked_instead_of_treated_as_fatal() {
        for error in [
            io::Error::from(io::ErrorKind::NotFound),
            io::Error::from_raw_os_error(libc::EINVAL),
            io::Error::from_raw_os_error(libc::ESTALE),
            io::Error::from_raw_os_error(libc::ESRCH),
        ] {
            assert!(
                is_vanishing_error(&error),
                "exit-race error must trigger the bounded recheck: {error:?}"
            );
        }
        for error in [
            io::Error::from_raw_os_error(libc::EACCES),
            io::Error::from_raw_os_error(libc::EIO),
            io::Error::from_raw_os_error(libc::EISDIR),
        ] {
            assert!(
                !is_vanishing_error(&error),
                "non-exit error must stay fatal: {error:?}"
            );
        }
    }

    #[test]
    fn an_unreadable_self_namespace_is_an_error() {
        let root = temporary_root("procfs-self-ns-error");
        let proc_root = root.join("proc");
        std::fs::create_dir_all(proc_root.join("self/ns")).expect("self ns 目录可建");
        let error = other_mountinfo_at(&proc_root, 1)
            .expect_err("self namespace 无法读取时不能退化为只看 self mountinfo");
        assert!(
            error.to_string().contains("self mount namespace"),
            "{error}"
        );
        std::fs::remove_dir_all(&root).expect("清理临时根");
    }

    #[test]
    fn a_process_that_exited_is_skipped_but_an_unreadable_live_one_is_not() {
        let root = temporary_root("procfs-gone");
        let gone = root.join("999999");
        assert!(
            process_exited(&gone),
            "目录已经消失时，EINVAL 与 NotFound 都属于进程退出竞态"
        );

        let live = root.join("live");
        std::fs::create_dir_all(&live).expect("进程目录可建");
        assert!(
            !process_exited(&live),
            "没有退出证据时，读取故障不能被吞成空闲"
        );
        std::fs::write(
            live.join("stat"),
            "243 (short lived) R 1 243 243 0 -1 4194304 0 0 0 0 0 0 0 0 20 0 1 0 1\n",
        )
        .expect("存活状态可写");
        assert!(!process_exited(&live), "运行中的进程不能跳过");
        std::fs::write(
            live.join("stat"),
            "243 (short lived) Z 1 243 243 0 -1 4194304 0 0 0 0 0 0 0 0 20 0 1 0 1\n",
        )
        .expect("僵尸状态可写");
        assert!(process_exited(&live), "僵尸进程没有可查询的挂载命名空间");

        let unreadable = live.join("mountinfo");
        std::fs::create_dir_all(&unreadable).expect("用目录制造读取失败");
        assert!(
            read_mountinfo(&unreadable).is_err(),
            "夹具必须真的让 mountinfo 读取失败"
        );
        std::fs::remove_dir_all(&root).expect("清理临时根");
    }

    #[test]
    fn malformed_mountinfo_is_an_error_and_blank_or_comment_lines_are_ignored() {
        let root = temporary_root("procfs-bad-line");
        let path = root.join("mountinfo");
        std::fs::write(
            &path,
            "\n# not a mount record\n36 35 0:32 / / rw - proc proc rw\n",
        )
        .expect("合法 mountinfo 可写");
        let entries = read_mountinfo(&path).expect("空行与注释不应误判");
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].0, (0, 32));

        std::fs::write(&path, "36 35 not-a-device / / rw - proc proc rw\n")
            .expect("坏设备号记录可写");
        let error = read_mountinfo(&path).expect_err("非法设备号不能静默跳过");
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);

        std::fs::write(&path, "36 35 0:32\n").expect("短记录可写");
        assert!(read_mountinfo(&path).is_err(), "字段不足必须报错");
        std::fs::remove_dir_all(&root).expect("清理临时根");
    }

    #[test]
    fn partitions_are_parsed_as_kernel_membership_records_without_host_assertions() {
        let root = temporary_root("procfs-partitions");
        let path = root.join("partitions");
        std::fs::write(
            &path,
            "major minor  #blocks  name\n\n   8        0  1000000 sda\n   8        1   500000 sda1\n 259        7        0 nvme0n1p7\n",
        )
        .expect("临时 partitions 可写");
        let records = read_partitions(&path).expect("合法记录可解析");
        assert_eq!(
            records,
            vec![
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
                ProcPartition {
                    major: 259,
                    minor: 7,
                    name: "nvme0n1p7".to_owned(),
                },
            ]
        );

        std::fs::write(&path, "major minor #blocks name\n").expect("空分区表可写");
        assert!(
            read_partitions(&path)
                .expect("只有合法表头是空成员集")
                .is_empty()
        );

        for contents in [
            "",
            "major minor #blocks name\n8 0 1000 sda\n8 1 bad sda1\n",
            "major minor #blocks name\n8 1 1000\n",
            "major minor #blocks name\n8:1 1000 sda1\n",
            "major minor #blocks name\n8 1 1000 sda1 extra\n",
            "wrong header\n8 1 1000 sda1\n",
        ] {
            std::fs::write(&path, contents).expect("写入畸形 partitions");
            assert!(
                read_partitions(&path).is_err(),
                "缺失表头、短行、额外列或非法数字必须失败：{contents:?}"
            );
        }
        assert!(read_partitions(&root.join("missing")).is_err());
        std::fs::remove_dir_all(&root).expect("清理临时根");
    }

    #[test]
    fn malformed_swap_record_is_an_error() {
        let root = temporary_root("procfs-swaps");
        let path = root.join("swaps");
        std::fs::write(
            &path,
            "Filename Type Size Used Priority\n/dev/sda1 partition 1024 0 -2\n",
        )
        .expect("交换表可写");
        let entries = read_swap_sources(&path).expect("合法记录");
        assert_eq!(entries[0].source, "/dev/sda1");
        assert_eq!(
            entries[0].kind,
            crate::platform::unix::occupancy::SwapKind::Partition
        );
        std::fs::write(
            &path,
            "Filename Type Size Used Priority\n/dev/sda1 partition nope 0 -2\n",
        )
        .expect("坏记录可写");
        assert!(read_swap_sources(&path).is_err());
        std::fs::write(
            &path,
            "Filename Type Size Used Priority\n/dev/sda1 unknown-type 1024 0 -2\n",
        )
        .expect("未知类型记录可写");
        assert!(read_swap_sources(&path).is_err(), "未知 Type 必须解析失败");
        std::fs::remove_dir_all(&root).expect("清理临时根");
    }

    #[test]
    fn mount_source_eq_uses_file_identity_and_reports_unstatable_paths() {
        let root = temporary_root("mount-source");
        let target = root.join("diskedit mount source.img");
        std::fs::write(&target, b"x").expect("镜像可写");
        let target_text = target.to_string_lossy().into_owned();
        let escaped = target_text.replace(' ', "\\040");
        assert!(
            mount_source_eq(&escaped, &target_text).expect("两个来源都可 stat"),
            "八进制转义还原后两侧应判同一对象"
        );

        let hard_link = root.join("hard-link.img");
        std::fs::hard_link(&target, &hard_link).expect("临时文件系统支持硬链接");
        let renamed = root.join("renamed.img");
        std::fs::rename(&hard_link, &renamed).expect("硬链接可改名");
        assert!(
            mount_source_eq(&escaped, &renamed).expect("别名可 stat"),
            "硬链接与改名后的同一 inode 必须匹配"
        );

        let other = root.join("other.img");
        std::fs::write(&other, b"y").expect("另一文件可写");
        assert!(
            !mount_source_eq(&escaped, &other).expect("两个对象可 stat"),
            "不同对象必须判不同"
        );
        let missing = root.join("missing.img");
        assert!(
            mount_source_eq(&missing.to_string_lossy(), &target_text,).is_err(),
            "来源无法 stat 时不能退回字面路径并返回 false"
        );

        // 实际文件名含字面反斜杠序列。proc 原文必须把反斜杠自身转义为 \134；
        // right 是实际路径，不能再把其中的 \040 解码成空格。
        let literal = root.join(r"literal\040name.img");
        std::fs::write(&literal, b"literal").expect("含字面转义序列的镜像可写");
        let decoded = root.join("literal name.img");
        std::fs::write(&decoded, b"decoded").expect("解码后的另一路径可写");
        let literal_text = literal.to_string_lossy().into_owned();
        let raw_literal = literal_text.replace('\\', "\\134");
        assert!(
            mount_source_eq(&raw_literal, &literal_text).expect("字面反斜杠路径可 stat"),
            "原始来源只解码一次，right 必须按实际 OS 字符串使用"
        );
        assert!(
            !mount_source_eq(&raw_literal, &decoded).expect("两个不同对象都可 stat"),
            "不能把实际路径中的 \\040 二次解码后匹配到另一文件"
        );

        assert!(!is_path_source("proc"), "非路径内核来源不参与文件身份比较");
        std::fs::remove_dir_all(&root).expect("清理临时根");
    }

    #[test]
    fn only_initial_pid_namespace_inode_passes_block_probe_gate() {
        assert_eq!(
            initial_pid_namespace_error_from(Some(0xEFFF_FFFC)),
            None,
            "初始 PID namespace 静态 inode 放行"
        );
        for ns_ino in [
            Some(0xEFFF_FFFD),
            Some(0xEFFF_FFFB),
            Some(4_026_532_346),
            Some(0xF000_0000),
            None,
        ] {
            assert!(
                initial_pid_namespace_error_from(ns_ino).is_some(),
                "非初始 inode 或打开失败必须给出失败原因：{ns_ino:?}"
            );
        }
    }

    #[test]
    fn namespace_inode_follows_the_opened_object_and_fails_closed_on_missing() {
        use std::os::unix::fs::MetadataExt;

        let root = temporary_root("procfs-ns-inode");
        let file_path = root.join("ns-file");
        std::fs::write(&file_path, b"namespace").expect("临时命名空间文件可写");
        assert_eq!(
            namespace_inode(&file_path),
            Some(std::fs::metadata(&file_path).expect("元数据可读").ino())
        );
        assert_eq!(namespace_inode(&root.join("missing-ns")), None);
        std::fs::remove_dir_all(&root).expect("清理临时根");
    }
}
