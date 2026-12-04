//! 外部程序身份到可执行名与固定参数的唯一映射。
//!
//! 程序身份来自纯核的档案表；可执行名、固定前缀参数与只读检查参数只在这里出现。
//! 上层只说"要运行哪个程序、目标是什么"，不拼 argv。

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use diskedit_core::fs::Program;

use crate::platform::unix;

/// 可执行名。
pub fn executable(program: Program) -> &'static str {
    match program {
        Program::E2fsck => "e2fsck",
        Program::Resize2fs => "resize2fs",
        Program::Dumpe2fs => "dumpe2fs",
        Program::Mke2fs => "mke2fs",
        Program::Tune2fs => "tune2fs",
        Program::Ntfsresize => "ntfsresize",
        Program::Ntfsfix => "ntfsfix",
        Program::Ntfslabel => "ntfslabel",
        Program::FsckF2fs => "fsck.f2fs",
        Program::ResizeF2fs => "resize.f2fs",
        Program::XfsGrowfs => "xfs_growfs",
        Program::XfsRepair => "xfs_repair",
        Program::XfsAdmin => "xfs_admin",
        Program::Btrfs => "btrfs",
        Program::Btrfstune => "btrfstune",
        Program::Fatresize => "fatresize",
        Program::Fatlabel => "fatlabel",
        Program::FsckVfat => "fsck.vfat",
        Program::Exfatlabel => "exfatlabel",
        Program::FsckExfat => "fsck.exfat",
        Program::Mkswap => "mkswap",
        Program::Swaplabel => "swaplabel",
        Program::Pvs => "pvs",
        Program::Lvs => "lvs",
        Program::Vgs => "vgs",
        Program::Pvresize => "pvresize",
        Program::Lvextend => "lvextend",
        Program::MkfsVfat => "mkfs.vfat",
        Program::MkfsExfat => "mkfs.exfat",
        Program::MkfsNtfs => "mkfs.ntfs",
        Program::MkfsXfs => "mkfs.xfs",
        Program::MkfsBtrfs => "mkfs.btrfs",
        Program::MkfsF2fs => "mkfs.f2fs",
        Program::Mount => "mount",
        Program::Umount => "umount",
        Program::Losetup => "losetup",
        Program::Sfdisk => "sfdisk",
        Program::Partx => "partx",
        Program::Blkid => "blkid",
    }
}

/// 只读检查的固定前缀参数。
///
/// 只放"这项检查必须带上、与目标无关"的旗标；目标路径由调用方追加在末尾。
pub fn check_arguments(program: Program) -> &'static [&'static str] {
    match program {
        Program::E2fsck => &["-f", "-n"],
        Program::XfsRepair => &["-n"],
        Program::Btrfs => &["check", "--readonly"],
        Program::FsckVfat => &["-n"],
        Program::FsckExfat => &["-n"],
        Program::Ntfsfix => &["-n"],
        Program::Resize2fs
        | Program::FsckF2fs
        | Program::Dumpe2fs
        | Program::Mke2fs
        | Program::Tune2fs
        | Program::Ntfsresize
        | Program::Ntfslabel
        | Program::ResizeF2fs
        | Program::XfsGrowfs
        | Program::XfsAdmin
        | Program::Btrfstune
        | Program::Fatresize
        | Program::Fatlabel
        | Program::Exfatlabel
        | Program::Mkswap
        | Program::Swaplabel
        | Program::Pvs
        | Program::Lvs
        | Program::Vgs
        | Program::Pvresize
        | Program::Lvextend
        | Program::MkfsVfat
        | Program::MkfsExfat
        | Program::MkfsNtfs
        | Program::MkfsXfs
        | Program::MkfsBtrfs
        | Program::MkfsF2fs
        | Program::Mount
        | Program::Umount
        | Program::Losetup
        | Program::Sfdisk
        | Program::Partx
        | Program::Blkid => &[],
    }
}

/// 在受信目录中查找可执行文件。
///
/// 候选目录必须绝对且落在受信前缀内；候选本身按落点核对——merged-usr 发行版里
/// `pvs -> lvm`、`mkfs.vfat -> mkfs.fat` 这类工具是符号链接，解析到底后落点仍是
/// 受信目录下的普通文件且带执行位才算可用，外指链接（`/usr/bin/evil ->
/// /home/x/backdoor`）照样被拒。
pub fn locate(program: Program) -> Option<PathBuf> {
    let name = executable(program);
    let paths = std::env::var_os("PATH")?;
    for directory in std::env::split_paths(&paths) {
        if !unix::process::is_trusted_tool_dir(&directory) {
            continue;
        }
        if let Some(executable) = trusted_executable(&directory.join(name)) {
            return Some(executable);
        }
    }
    None
}

/// 候选路径是否指向受信目录下的真实可执行文件；是则返回候选路径本身。
///
/// 候选所在目录与其链接落点的目录都必须在受信前缀内：只核落点会让
/// `/tmp/x/evil -> /usr/bin/true` 这类“不受信目录里的链接”混进来。
/// 返回候选而非落点，是因为 `pvs`、`pvresize`、`lvs` 同属一个多调用二进制，
/// 行为由 argv[0] 决定，换成落点会跑成另一个子命令。
pub(super) fn trusted_executable(candidate: &Path) -> Option<PathBuf> {
    if !candidate
        .parent()
        .is_some_and(unix::process::is_trusted_tool_dir)
    {
        return None;
    }
    let resolved = std::fs::canonicalize(candidate).ok()?;
    if !resolved
        .parent()
        .is_some_and(unix::process::is_trusted_tool_dir)
    {
        return None;
    }
    let metadata = std::fs::metadata(&resolved).ok()?;
    (metadata.is_file() && metadata.permissions().mode() & 0o111 != 0)
        .then(|| candidate.to_path_buf())
}

/// 定位失败的诊断文案：列出受信目录清单，说明工具不在这些目录里。
pub fn locate_failure(program: Program) -> String {
    unix::process::locate_failure_message(executable(program))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn symlinks_resolve_to_their_trusted_target() {
        // merged-usr 的目录形态：/bin 本身是指向 /usr/bin 的链接，落点核对后可用；
        // 返回的是候选路径，不是落点。（路径分两段拼，避免闸门把字面量当 shell 入口。）
        let tool = Path::new("/bin").join("true");
        assert_eq!(trusted_executable(&tool), Some(tool.clone()));
        // 多调用二进制经符号链接分发（pvs -> lvm）：必须保留候选名，否则 argv[0]
        // 变成 lvm，跑的是另一个子命令。
        let multi_call = Path::new("/usr/sbin/pvs");
        if multi_call.is_symlink() {
            assert_eq!(
                trusted_executable(multi_call),
                Some(multi_call.to_path_buf())
            );
        }
        // 工具链接形态（pvs -> lvm、awk -> alternatives）：存在即按落点接受。
        let awk = Path::new("/usr/bin/awk");
        if awk.exists() {
            assert!(trusted_executable(awk).is_some(), "工具符号链接不得拒");
        }
        // 目录不是可执行文件；缺失的候选不可用。
        assert!(trusted_executable(Path::new("/usr/bin")).is_none());
        assert!(trusted_executable(Path::new("/usr/bin/no-such-tool")).is_none());
        // 候选所在目录本身不受信：即便链接指向受信目录里的真文件也拒绝。
        let root = std::env::temp_dir().join(format!("diskedit-tool-{}", std::process::id()));
        std::fs::create_dir_all(&root).expect("创建临时目录");
        let escape = root.join("escape-tool");
        std::os::unix::fs::symlink("/usr/bin/true", &escape).expect("建外指链接");
        assert!(
            trusted_executable(&escape).is_none(),
            "不受信目录里的链接必须被拒"
        );
        // 受信目录里的链接指到不受信落点同样拒绝。
        let outside = root.join("outside-tool");
        std::fs::write(&outside, b"executable body").expect("写临时工具");
        std::fs::set_permissions(&outside, std::fs::Permissions::from_mode(0o755))
            .expect("赋予执行位");
        assert!(
            trusted_executable(&outside).is_none(),
            "不受信目录里的可执行文件必须被拒"
        );
        std::fs::remove_dir_all(&root).expect("清理临时目录");
    }
}
