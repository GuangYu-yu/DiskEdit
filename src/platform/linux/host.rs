//! Linux 宿主环境端口：目录生命周期与载体入口。
//!
//! 宿主目录操作与载体环境入口；目录链逐级锚定且不跟随符号链接，载体的装配、
//! QEMU、串口与会话都在 `carrier` 子模块。

use std::ffi::{CString, OsStr};
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Component, Path, PathBuf};

use super::record::c_name;
use super::{LinuxPlatform, hex};
use crate::platform::{Carrier, HostEnvironment, PlatformError, PlatformResult, ToolRunner};

impl HostEnvironment for LinuxPlatform {
    fn carrier(&self) -> PlatformResult<Option<Box<dyn Carrier>>> {
        super::carrier::from_environment()
    }

    fn create_directory_all(&self, path: &Path) -> PlatformResult<()> {
        // 逐级从已打开的父目录出发，用 `O_NOFOLLOW|O_DIRECTORY` 打开或建立记录
        // 目录链；符号链接与非目录一律失败，新建目录只在自己的目录描述符上设
        // 0700，已存在的上级目录不改权限，末级目标目录无论新旧都收紧到 0700。
        let created = create_directory_chain(path, true)?;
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
        let parent = std::env::temp_dir();
        // 补齐缺失的上级目录，已存在的目录不改动权限。
        for directory in create_directory_chain(&parent, false)? {
            super::record::sync_parent(&directory)
                .map_err(|error| PlatformError::io(&directory, error))?;
        }
        let suffix = self.entropy(8)?;
        let name = format!("diskedit.{tag}.{}", hex(&suffix));
        let path = parent.join(name);
        create_exclusive_private_directory(&path)?;
        Ok(path)
    }
}

/// 逐级建立目录链，返回由本次调用建立的目录路径。
///
/// 每一级都从已打开的父目录出发，缺失的目录按 0700 建立，符号链接与非目录
/// 一律失败；新建目录只在自身的目录描述符上设 0700，上级已存在的目录不改
/// 权限，`tighten_final` 为真时末级目标目录无论新旧都收紧到 0700。
fn create_directory_chain(path: &Path, tighten_final: bool) -> PlatformResult<Vec<PathBuf>> {
    let absolute = path.is_absolute();
    let mut traversed = if absolute {
        PathBuf::from("/")
    } else {
        PathBuf::new()
    };
    let mut directory = open_anchor(absolute)?;
    let mut created = Vec::new();
    let components: Vec<Component<'_>> = path.components().collect();
    let final_index = components
        .iter()
        .rposition(|component| !matches!(component, Component::CurDir));
    for (index, component) in components.into_iter().enumerate() {
        match component {
            Component::RootDir | Component::CurDir => continue,
            Component::Prefix(_) => {
                return Err(PlatformError::parse(format!(
                    "{} has a path component that is not supported on this host",
                    path.display()
                )));
            }
            Component::ParentDir => {
                let mut component_path = traversed.clone();
                if !component_path.pop() && !absolute {
                    component_path.push(component.as_os_str());
                }
                let (child, _) = open_or_create_child(
                    &directory,
                    component.as_os_str(),
                    false,
                    false,
                    &component_path,
                )?;
                directory = child;
                traversed = component_path;
            }
            Component::Normal(name) => {
                let component_path = traversed.join(name);
                let tighten = tighten_final && final_index == Some(index);
                let (child, made) =
                    open_or_create_child(&directory, name, true, tighten, &component_path)?;
                directory = child;
                if made {
                    created.push(component_path.clone());
                }
                traversed = component_path;
            }
        }
    }
    Ok(created)
}

/// 打开绝对路径的 `/` 或相对路径的当前目录作为锚点。
fn open_anchor(absolute: bool) -> PlatformResult<OwnedFd> {
    let anchor = if absolute { "/" } else { "." };
    let name = CString::new(anchor).expect("锚点不含 NUL");
    let raw = unsafe {
        libc::open(
            name.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
        )
    };
    if raw < 0 {
        return Err(PlatformError::io(
            Path::new(anchor),
            io::Error::last_os_error(),
        ));
    }
    Ok(unsafe { OwnedFd::from_raw_fd(raw) })
}

/// 在已锚定的父目录下打开一级目录；`create` 为真时以 0700 建立缺失目录。
///
/// 返回目录描述符以及该级是否由本次调用建立。已存在的一级必须是非链接目录；
/// 新建目录只在重开得到的描述符上 `fchmod` 到 0700，不按路径改权限。`tighten`
/// 为真时，已存在的目标目录也在自己的描述符上收紧到 0700。
fn open_or_create_child(
    parent: &OwnedFd,
    name: &OsStr,
    create: bool,
    tighten: bool,
    path: &Path,
) -> PlatformResult<(OwnedFd, bool)> {
    let name = c_name(name).map_err(|error| PlatformError::io(path, error))?;
    loop {
        let raw = unsafe {
            libc::openat(
                parent.as_raw_fd(),
                name.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        if raw >= 0 {
            let child = unsafe { OwnedFd::from_raw_fd(raw) };
            if tighten && unsafe { libc::fchmod(child.as_raw_fd(), 0o700) } != 0 {
                return Err(PlatformError::io(path, io::Error::last_os_error()));
            }
            return Ok((child, false));
        }
        let error = io::Error::last_os_error();
        if !create || error.raw_os_error() != Some(libc::ENOENT) {
            return Err(PlatformError::io(path, error));
        }
        let made = unsafe { libc::mkdirat(parent.as_raw_fd(), name.as_ptr(), 0o700) };
        if made == 0 {
            let raw = unsafe {
                libc::openat(
                    parent.as_raw_fd(),
                    name.as_ptr(),
                    libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                )
            };
            if raw < 0 {
                return Err(PlatformError::io(path, io::Error::last_os_error()));
            }
            let child = unsafe { OwnedFd::from_raw_fd(raw) };
            if unsafe { libc::fchmod(child.as_raw_fd(), 0o700) } != 0 {
                return Err(PlatformError::io(path, io::Error::last_os_error()));
            }
            return Ok((child, true));
        }
        let error = io::Error::last_os_error();
        if error.raw_os_error() != Some(libc::EEXIST) {
            return Err(PlatformError::io(path, error));
        }
        // 并发建立时回到 openat 按现有目录重新打开；若对方放的是链接则被 O_NOFOLLOW 拒绝。
    }
}

/// 独占建立仅属主可访问的临时目录；已存在路径直接失败，不复用也不改动。
fn create_exclusive_private_directory(path: &Path) -> PlatformResult<()> {
    // 非递归 `create` 只建最后一级，名字已存在时返回 AlreadyExists。
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(path)
        .map_err(|error| PlatformError::io(path, error))?;
    if let Err(error) = verify_private_directory(path) {
        drop(std::fs::remove_dir(path));
        return Err(error);
    }
    Ok(())
}

/// 以不跟随链接的方式打开目录，确认它是当前用户所有的 0700 目录。
fn verify_private_directory(path: &Path) -> PlatformResult<()> {
    let directory = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_DIRECTORY)
        .open(path)
        .map_err(|error| PlatformError::io(path, error))?;
    let metadata = directory
        .metadata()
        .map_err(|error| PlatformError::io(path, error))?;
    // SAFETY: geteuid 不读取或写入调用方内存。
    let expected_uid = unsafe { libc::geteuid() };
    if !metadata.file_type().is_dir()
        || metadata.uid() != expected_uid
        || metadata.mode() & 0o777 != 0o700
    {
        return Err(PlatformError::parse(format!(
            "{} is not a 0700 directory owned by this user",
            path.display()
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use super::*;
    use crate::platform::RecordStore;
    use crate::platform::linux::testutil::temporary_root;

    fn mode_of(path: &Path) -> u32 {
        std::fs::metadata(path)
            .expect("目录元数据")
            .permissions()
            .mode()
            & 0o777
    }

    #[test]
    fn state_files_are_private_and_written_atomically() {
        let platform = LinuxPlatform;
        let base = temporary_root("state-private");
        let existing_mode = mode_of(&base);
        let directory = base.join("images").join("abcdef");
        platform
            .create_directory_all(&directory)
            .expect("记录目录可建立");
        // 新建的 `images` 与键目录只对属主开放；已存在的状态根保持原权限不动。
        assert_eq!(mode_of(&base), existing_mode, "已存在的状态根不改权限");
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
    fn a_missing_temporary_parent_is_created_without_tightening_existing_directories() {
        let base = temporary_root("temporary-parent");
        let existing = base.join("existing");
        std::fs::create_dir(&existing).expect("既有目录可建");
        std::fs::set_permissions(&existing, std::fs::Permissions::from_mode(0o755))
            .expect("权限可设");
        let parent = existing.join("missing").join("tmp");
        let created = create_directory_chain(&parent, false).expect("缺失上级应可创建");
        assert_eq!(created.len(), 2, "只报告本次新建的两级目录");
        assert_eq!(mode_of(&parent), 0o700);
        assert_eq!(mode_of(&existing), 0o755, "既有目录权限不变");
        std::fs::remove_dir_all(&base).expect("清理测试根目录");
    }

    #[test]
    fn directory_creation_refuses_symlinks_and_non_directories() {
        let root = temporary_root("directory-chain-links");
        let target = root.join("target");
        std::fs::create_dir(&target).expect("目标目录可建立");
        let link = root.join("state");
        std::os::unix::fs::symlink(&target, &link).expect("符号链接可建立");
        let error = LinuxPlatform
            .create_directory_all(&link.join("images").join("key"))
            .expect_err("中间一级是符号链接必须拒绝");
        assert!(error.to_string().contains("state"), "{error}");
        assert!(!target.join("images").exists(), "不得穿过链接建立目录");

        let blocker = root.join("blocker");
        std::fs::write(&blocker, b"file").expect("占位文件可写");
        let error = LinuxPlatform
            .create_directory_all(&blocker.join("images").join("key"))
            .expect_err("中间一级不是目录必须拒绝");
        assert!(error.to_string().contains("blocker"), "{error}");
        assert!(blocker.is_file(), "占位文件保持不变");

        let final_link = root.join("images").join("key");
        std::fs::create_dir_all(final_link.parent().expect("父目录")).expect("images 可建立");
        std::os::unix::fs::symlink(&target, &final_link).expect("末级符号链接可建立");
        assert!(
            LinuxPlatform.create_directory_all(&final_link).is_err(),
            "末级符号链接必须拒绝"
        );
        assert!(!target.join("key").exists(), "不得把链接目标当目录");
        std::fs::remove_dir_all(&root).expect("清理临时根");
    }

    #[test]
    fn an_existing_record_directory_is_tightened_without_touching_existing_parents() {
        let root = temporary_root("existing-record-directory");
        let state = root.join("state");
        let images = state.join("images");
        let key = images.join("key");
        std::fs::create_dir_all(&key).expect("预存目录链可建立");
        for directory in [&state, &images, &key] {
            std::fs::set_permissions(directory, std::fs::Permissions::from_mode(0o755))
                .expect("权限可设置");
        }
        LinuxPlatform
            .create_directory_all(&key)
            .expect("记录目录可收紧");
        assert_eq!(mode_of(&key), 0o700, "目标记录目录只归属主");
        assert_eq!(mode_of(&images), 0o755, "已存在的上级目录不改权限");
        assert_eq!(mode_of(&state), 0o755, "已存在的状态根不改权限");
        std::fs::remove_dir_all(&root).expect("清理临时根");
    }

    #[test]
    fn temporary_directory_is_owner_only() {
        let platform = LinuxPlatform;
        let path = platform
            .temporary_directory("owner-only")
            .expect("临时目录可建立");
        assert_eq!(mode_of(&path), 0o700, "临时目录只对属主开放");
        std::fs::remove_dir_all(&path).expect("清理临时目录");
    }

    #[test]
    fn exclusive_private_directory_refuses_existing_and_loose_directories() {
        let root = temporary_root("exclusive-private-directory");
        let fresh = root.join("fresh");
        create_exclusive_private_directory(&fresh).expect("新目录可建立");
        assert_eq!(mode_of(&fresh), 0o700);
        let error = create_exclusive_private_directory(&fresh).expect_err("同名已存在时不得复用");
        assert_eq!(error.kind(), Some(io::ErrorKind::AlreadyExists), "{error}");

        let loose = root.join("loose");
        std::fs::create_dir(&loose).expect("预存目录可建立");
        std::fs::set_permissions(&loose, std::fs::Permissions::from_mode(0o755))
            .expect("权限可设置");
        let error = verify_private_directory(&loose).expect_err("宽松权限必须拒绝");
        assert!(error.to_string().contains("0700"), "{error}");
        assert_eq!(mode_of(&loose), 0o755, "被拒绝的目录不改动权限");
        std::fs::remove_dir_all(&root).expect("清理临时根");
    }
}
