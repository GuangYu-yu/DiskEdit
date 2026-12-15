//! Linux 宿主环境端口：目录生命周期与载体入口。
//!
//! 目录操作直接落在 `std::fs` 上；载体入口只是一次委托——按 `DISKEDIT_VM_BUNDLE`
//! 装配出来的载体在 `carrier` 子模块里，本文件不碰 QEMU、串口与会话。

use std::io;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Path, PathBuf};

use super::{LinuxPlatform, hex};
use crate::platform::{Carrier, HostEnvironment, PlatformError, PlatformResult, ToolRunner};

impl HostEnvironment for LinuxPlatform {
    fn carrier(&self) -> PlatformResult<Option<Box<dyn Carrier>>> {
        super::carrier::from_environment()
    }

    fn create_directory_all(&self, path: &Path) -> PlatformResult<()> {
        // 记录目录链 `<state_root>/images/<键>`：逐级按 0700 建出，只有属主能读——记录里
        // 存着写前的分区表。`state_root` 之上的中间层只建不核；`create_dir_all`
        // 会让 `state_root`/`images` 带上 umask 的 0755，故逐级 `DirBuilder::mode(0700)`。
        let images = path
            .parent()
            .ok_or_else(|| PlatformError::parse("the record directory has no parent"))?;
        let root = images
            .parent()
            .ok_or_else(|| PlatformError::parse("the record directory has no grandparent"))?;
        let mut created = Vec::new();
        if let Some(parent) = root.parent() {
            let mut missing = Vec::new();
            let mut current = parent;
            while !current.exists() {
                missing.push(current.to_path_buf());
                let Some(next) = current.parent() else { break };
                current = next;
            }
            std::fs::create_dir_all(parent).map_err(|error| PlatformError::io(parent, error))?;
            missing.reverse();
            created.extend(missing);
        }
        for directory in [root, images, path] {
            match std::fs::DirBuilder::new().mode(0o700).create(directory) {
                Ok(()) => created.push(directory.to_path_buf()),
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                Err(error) => return Err(PlatformError::io(directory, error)),
            }
            std::fs::set_permissions(directory, std::fs::Permissions::from_mode(0o700))
                .map_err(|error| PlatformError::io(directory, error))?;
        }
        for directory in created {
            super::record::sync_parent(&directory)
                .map_err(|error| PlatformError::io(&directory, error))?;
        }
        Ok(())
    }

    fn remove_directory(&self, path: &Path) -> PlatformResult<()> {
        match std::fs::remove_dir(path) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(PlatformError::io(path, error)),
        }
    }

    fn remove_directory_tree(&self, path: &Path) -> PlatformResult<()> {
        match std::fs::remove_dir_all(path) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(PlatformError::io(path, error)),
        }
    }

    fn temporary_directory(&self, tag: &str) -> PlatformResult<PathBuf> {
        let suffix = self.entropy(8)?;
        let name = format!("diskedit.{tag}.{}", hex(&suffix));
        let path = std::env::temp_dir().join(name);
        // 建立时即带 0700：后置条件在 `create` 这一次系统调用里成立。
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&path)
            .map_err(|error| PlatformError::io(&path, error))?;
        Ok(path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::platform::RecordStore;

    #[test]
    fn state_files_are_private_and_written_atomically() {
        let platform = LinuxPlatform;
        let base =
            std::env::temp_dir().join(format!("diskedit-state-private-{}", std::process::id()));
        drop(std::fs::remove_dir_all(&base));
        std::fs::create_dir_all(&base).expect("临时根可建立");
        let directory = base.join("images").join("abcdef");
        platform
            .create_directory_all(&directory)
            .expect("记录目录可建立");
        let mode_of = |path: &Path| {
            std::fs::metadata(path)
                .expect("目录元数据")
                .permissions()
                .mode()
                & 0o777
        };
        // 整条链都只对属主开放：状态根、`images`、键目录。`create_dir_all` 会把前两级
        // 建成 umask 的 0755，故这里逐级核对，缺一级就是别的账户能遍历记录。
        assert_eq!(mode_of(&base), 0o700, "状态根只对属主开放");
        assert_eq!(
            mode_of(&base.join("images")),
            0o700,
            "images 目录只对属主开放"
        );
        assert_eq!(mode_of(&directory), 0o700, "记录目录只对属主开放");

        let file = directory.join("record");
        platform.write_record(&file, b"record").expect("写记录文件");
        let file_mode = std::fs::metadata(&file)
            .expect("文件元数据")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(file_mode, 0o600, "记录文件只对属主可读写");

        let leftovers: Vec<String> = std::fs::read_dir(&directory)
            .expect("列目录")
            .filter_map(Result::ok)
            .filter(|entry| entry.file_name().to_string_lossy().ends_with(".tmp"))
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .collect();
        assert!(leftovers.is_empty(), "不应留下临时文件: {leftovers:?}");
        std::fs::remove_dir_all(&base).expect("清理临时根");
    }

    #[test]
    fn temporary_directory_is_owner_only() {
        let platform = LinuxPlatform;
        let path = platform
            .temporary_directory("owner-only")
            .expect("临时目录可建立");
        let mode = std::fs::metadata(&path)
            .expect("目录可读")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o700, "临时目录只对属主开放");
        std::fs::remove_dir_all(&path).expect("清理临时目录");
    }
}
