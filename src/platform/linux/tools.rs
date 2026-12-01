//! 外部程序身份到可执行名与固定参数的唯一映射。
//!
//! 程序身份来自纯核的档案表；可执行名、固定前缀参数与只读检查参数只在这里出现。
//! 上层只说"要运行哪个程序、目标是什么"，不拼 argv。

use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;

use diskedit_core::fs::Program;

use crate::platform::execution;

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
/// 只接受固定受信前缀下的普通文件：目录必须绝对且落在受信前缀内，候选不得是
/// 符号链接，且必须带可执行位。PATH 里的其它目录、相对目录、软链与无执行位文件
/// 一律不作为工具来源。
pub fn locate(program: Program) -> Option<PathBuf> {
    let name = executable(program);
    let paths = std::env::var_os("PATH")?;
    for directory in std::env::split_paths(&paths) {
        if !execution::is_trusted_tool_dir(&directory) {
            continue;
        }
        let candidate = directory.join(name);
        let metadata = match std::fs::symlink_metadata(&candidate) {
            Ok(metadata) => metadata,
            Err(_) => continue,
        };
        let file_type = metadata.file_type();
        if file_type.is_symlink() || !file_type.is_file() {
            continue;
        }
        if metadata.permissions().mode() & 0o111 == 0 {
            continue;
        }
        return Some(candidate);
    }
    None
}

/// 定位失败的诊断文案：列出受信目录清单，说明工具不在这些目录里。
pub fn locate_failure(program: Program) -> String {
    execution::locate_failure_message(executable(program))
}
