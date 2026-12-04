//! 建卷程序与固定参数。
//!
//! 新增文件系统族的建卷形态只改本表；设备路径由调用方追加。

use diskedit_core::fs::{MkfsKind, Program};

pub(super) fn mkfs_invocation(
    kind: MkfsKind,
    label: Option<&str>,
) -> Option<(Program, Vec<String>)> {
    let (program, force, ext, label_flag) = match kind {
        MkfsKind::Ext2 => (Program::Mke2fs, false, Some("ext2"), "-L"),
        MkfsKind::Ext3 => (Program::Mke2fs, false, Some("ext3"), "-L"),
        MkfsKind::Ext4 => (Program::Mke2fs, false, Some("ext4"), "-L"),
        MkfsKind::Xfs => (Program::MkfsXfs, true, None, "-L"),
        MkfsKind::Btrfs => (Program::MkfsBtrfs, true, None, "-L"),
        MkfsKind::F2fs => (Program::MkfsF2fs, true, None, "-l"),
        MkfsKind::Vfat => (Program::MkfsVfat, false, None, "-n"),
        MkfsKind::Exfat => (Program::MkfsExfat, false, None, "-L"),
        MkfsKind::Ntfs => (Program::MkfsNtfs, false, None, "-L"),
        MkfsKind::Swap => (Program::Mkswap, false, None, "-L"),
        MkfsKind::Lvm2Pv => return None,
    };
    let mut args = Vec::new();
    if force {
        args.push("-f".to_owned());
    }
    if let Some(ext) = ext {
        args.push("-t".to_owned());
        args.push(ext.to_owned());
    }
    if let Some(label) = label {
        args.push(label_flag.to_owned());
        args.push(label.to_owned());
    }
    Some((program, args))
}
