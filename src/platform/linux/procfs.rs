//! `/proc` 里的挂载与交换事实：转义还原、挂载记录与命名空间枚举。
//!
//! 本模块只解析 `/proc` 文本，不决定"占用"或"挂载点"的业务结论；调用方按需要的
//! 事实各自组织答案。

use std::io;
use std::path::{Path, PathBuf};

use crate::platform::{PlatformError, PlatformResult};

/// 一条挂载记录：设备号与挂载点。
pub(super) type MountEntry = ((u64, u64), PathBuf);

/// 一个挂载命名空间的记录集。
pub(super) type NamespaceMounts = (Option<u32>, Vec<MountEntry>);

/// 两条挂载/交换记录的来源路径是否指向同一对象。
///
/// 两边都先按 `/proc` 八进制转义还原，再各自 canonicalize；解析不到时回退到
/// 还原后的字面路径。来源比较只保留这一份口径，不在别处另写一套转义或归一化。
pub(super) fn mount_source_eq(left: &str, right: &str) -> bool {
    fn resolve(text: &str) -> PathBuf {
        let raw = PathBuf::from(unescape_mount(text));
        std::fs::canonicalize(&raw).unwrap_or(raw)
    }
    resolve(left) == resolve(right)
}

/// `/proc/self/mounts` 把空格、制表、换行与反斜杠写成八进制转义。
pub(super) fn unescape_mount(text: &str) -> String {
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

/// 一个挂载命名空间里的挂载记录：设备号与挂载点。
pub(super) fn read_mountinfo(path: &Path) -> io::Result<Vec<MountEntry>> {
    let text = std::fs::read_to_string(path)?;
    let mut entries = Vec::new();
    for line in text.lines() {
        let mut fields = line.split_whitespace();
        let Some(_id) = fields.next() else { continue };
        let Some(_parent) = fields.next() else {
            continue;
        };
        let Some(dev) = fields.next() else { continue };
        let Some((major, minor)) = dev.split_once(':') else {
            continue;
        };
        let (Ok(major), Ok(minor)) = (major.parse::<u64>(), minor.parse::<u64>()) else {
            continue;
        };
        let Some(_root) = fields.next() else { continue };
        let Some(mount_point) = fields.next() else {
            continue;
        };
        entries.push(((major, minor), PathBuf::from(unescape_mount(mount_point))));
    }
    Ok(entries)
}

/// 本命名空间的 `/proc/self/mountinfo`。
pub(super) fn own_mountinfo() -> PlatformResult<Vec<MountEntry>> {
    read_mountinfo(Path::new("/proc/self/mountinfo"))
        .map_err(|error| PlatformError::io(Path::new("/proc/self/mountinfo"), error))
}

/// 其他可读挂载命名空间的 `mountinfo`。
///
/// 进程在枚举与读取之间退出时，`procfs` 可能返回 `NotFound`，也可能对退出中的
/// 进程返回 `InvalidInput`。读取失败后重新检查进程状态：已经消失或成为僵尸的进程
/// 跳过；仍存活却读不出来是"查询失败"，上抛为错误，由调用方转成 `Unknown`——
/// 不能静默跳过，否则跨命名空间的占用会被读成空闲。
pub(super) fn other_mountinfo() -> PlatformResult<Vec<NamespaceMounts>> {
    other_mountinfo_at(Path::new("/proc"), std::process::id())
}

/// 枚举 `proc_root` 下的进程；测试用临时目录注入退出态与不可读的 mountinfo。
fn other_mountinfo_at(proc_root: &Path, self_pid: u32) -> PlatformResult<Vec<NamespaceMounts>> {
    let entries =
        std::fs::read_dir(proc_root).map_err(|error| PlatformError::io(proc_root, error))?;
    let mut found = Vec::new();
    for entry in entries.flatten() {
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        let Ok(pid) = name.parse::<u32>() else {
            continue;
        };
        if pid == self_pid {
            continue;
        }
        let directory = proc_root.join(&name);
        let path = directory.join("mountinfo");
        match read_mountinfo(&path) {
            Ok(entries) => found.push((Some(pid), entries)),
            Err(_) if process_exited(&directory) => {}
            Err(error) => return Err(PlatformError::io(&path, error)),
        }
    }
    Ok(found)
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

    #[test]
    fn an_unreadable_live_process_is_an_error_but_an_exited_one_is_skipped() {
        let root = temporary_root("procfs-enumerate");
        let proc_root = root.join("proc");
        let live = proc_root.join("243");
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
    fn mount_source_eq_decodes_escape_slash_and_canonicalizes_both_sides() {
        let root = temporary_root("m6");
        let target = root.join("diskedit m6.img");
        std::fs::write(&target, b"x").expect("镜像可写");
        let target_text = target.to_string_lossy().into_owned();
        let escaped = target_text.replace(' ', "\\040");
        let with_slash = format!("{target_text}/");
        assert!(
            mount_source_eq(&escaped, &target_text),
            "八进制转义还原后两侧应判同一对象"
        );
        assert!(
            mount_source_eq(&target_text, &with_slash),
            "尾斜杠不改变对象归属"
        );
        assert!(
            !mount_source_eq(&escaped, "/dev/does/not/match"),
            "不同对象必须判不同"
        );
        std::fs::remove_dir_all(&root).expect("清理临时根");
    }
}
