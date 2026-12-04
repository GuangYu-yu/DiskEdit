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
/// 进程已退出（`NotFound`）正常跳过；`mountinfo` 存在却读不出来是"查询失败"，上行
/// 为错误，由调用方转成 `Unknown`——不能静默跳过，否则跨命名空间的占用会被读成空闲。
pub(super) fn other_mountinfo() -> PlatformResult<Vec<NamespaceMounts>> {
    let entries =
        std::fs::read_dir("/proc").map_err(|error| PlatformError::io(Path::new("/proc"), error))?;
    let mut found = Vec::new();
    for entry in entries.flatten() {
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        let Ok(pid) = name.parse::<u32>() else {
            continue;
        };
        if pid == std::process::id() {
            continue;
        }
        let path = Path::new("/proc").join(&name).join("mountinfo");
        match read_mountinfo(&path) {
            Ok(entries) => found.push((Some(pid), entries)),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(PlatformError::io(&path, error)),
        }
    }
    Ok(found)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::platform::linux::testutil::temporary_root;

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
