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

#[cfg(test)]
mod tests {
    use diskedit_core::fs::{MkfsKind, Program};

    use super::*;

    fn args_of(kind: MkfsKind, label: Option<&str>) -> (Program, Vec<String>) {
        mkfs_invocation(kind, label).expect("家庭有建卷程序")
    }

    #[test]
    fn mkfs_arguments_follow_the_family() {
        assert_eq!(
            args_of(MkfsKind::Ext4, None),
            (Program::Mke2fs, vec!["-t".to_owned(), "ext4".to_owned()])
        );
        assert_eq!(
            args_of(MkfsKind::Xfs, None),
            (Program::MkfsXfs, vec!["-f".to_owned()])
        );
        assert_eq!(
            args_of(MkfsKind::Btrfs, None),
            (Program::MkfsBtrfs, vec!["-f".to_owned()])
        );
        assert_eq!(
            args_of(MkfsKind::F2fs, Some("data")),
            (
                Program::MkfsF2fs,
                vec!["-f".to_owned(), "-l".to_owned(), "data".to_owned()]
            )
        );
        assert_eq!(
            args_of(MkfsKind::Vfat, Some("BOOT")),
            (Program::MkfsVfat, vec!["-n".to_owned(), "BOOT".to_owned()])
        );
    }

    #[test]
    fn lvm_mkfs_has_no_tool() {
        assert!(mkfs_invocation(MkfsKind::Lvm2Pv, None).is_none());
    }
}
