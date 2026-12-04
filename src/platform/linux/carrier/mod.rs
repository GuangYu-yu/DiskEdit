//! Linux 虚拟机载体：清单校验、QEMU 启动、串口会话与来宾工作进程。
//!
//! 宿主做不了的在线文件系统操作交给来宾；记录、锁与退出码仍留在宿主。来宾是同一
//! 二进制的隐藏入口 `__worker`，不对用户开放。只有配置了 `DISKEDIT_VM_BUNDLE`
//! 才存在载体，未配置时上层照常走本机路径。

pub mod manifest;
pub mod protocol;
pub mod qemu;
pub mod session;
pub mod worker;

use std::io;
use std::os::fd::RawFd;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use super::{LinuxPlatform, hex};
use crate::platform::{
    Carrier, CarrierHost, DiskWriteRequest, OnlineReport, OnlineRequest, PlatformError,
    PlatformResult, ToolRunner,
};

/// 载体 bundle 的环境变量名。
pub const BUNDLE_ENV: &str = "DISKEDIT_VM_BUNDLE";

/// 从环境读取并校验载体；未配置时为 `None`，配置了但任何一项不符都是失败。
pub fn from_environment() -> PlatformResult<Option<Box<dyn Carrier>>> {
    match manifest::Bundle::resolve()? {
        Some(bundle) => Ok(Some(Box::new(VmCarrier { bundle }))),
        None => Ok(None),
    }
}

/// 一台校验通过的载体。
struct VmCarrier {
    bundle: manifest::Bundle,
}

impl Carrier for VmCarrier {
    fn online_grow(&self, request: &OnlineRequest) -> PlatformResult<OnlineReport> {
        let disk = session::Disk::open(&request.disk)?;
        let mut guest =
            session::Session::open(&self.bundle, &disk, request.sector_size, carrier_token())?;
        let report = guest.online_grow(request)?;
        Ok(report)
    }

    fn write_disk(&self, request: &DiskWriteRequest) -> PlatformResult<()> {
        let disk = session::Disk::open(&request.disk)?;
        let mut guest =
            session::Session::open(&self.bundle, &disk, request.sector_size, carrier_token())?;
        guest.write_disk(request)
    }
}

impl CarrierHost for LinuxPlatform {
    fn carrier(&self) -> PlatformResult<Option<Box<dyn Carrier>>> {
        from_environment()
    }

    fn create_directory_all(&self, path: &Path) -> PlatformResult<()> {
        use std::os::unix::fs::DirBuilderExt;
        // 记录目录链 `<state_root>/images/<键>`：逐级按 0700 建出，只有属主能读——记录里
        // 存着写前的分区表。`state_root` 之上的中间层只建不核；`create_dir_all`
        // 会让 `state_root`/`images` 带上 umask 的 0755，故逐级 `DirBuilder::mode(0700)`。
        let images = path
            .parent()
            .ok_or_else(|| PlatformError::parse("the record directory has no parent"))?;
        let root = images
            .parent()
            .ok_or_else(|| PlatformError::parse("the record directory has no grandparent"))?;
        if let Some(parent) = root.parent() {
            std::fs::create_dir_all(parent).map_err(|error| PlatformError::io(parent, error))?;
        }
        for directory in [root, images, path] {
            match std::fs::DirBuilder::new().mode(0o700).create(directory) {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                Err(error) => return Err(PlatformError::io(directory, error)),
            }
            std::fs::set_permissions(directory, std::fs::Permissions::from_mode(0o700))
                .map_err(|error| PlatformError::io(directory, error))?;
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
        std::fs::create_dir_all(&path).map_err(|error| PlatformError::io(&path, error))?;
        Ok(path)
    }

    fn restrict_directory(&self, path: &Path) -> PlatformResult<()> {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))
            .map_err(|error| PlatformError::io(path, error))
    }
}

/// 读取 fd 的打开标志；块层要求继承 fd 以读写方式打开且带 `O_DIRECT`，
/// 才能与 `-blockdev` 的 `cache.direct=on` 一致。
pub(super) fn fd_flags(fd: RawFd) -> std::io::Result<i32> {
    // SAFETY: fcntl 只读取该描述符自身的状态标志。
    unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFL);
        if flags == -1 {
            Err(std::io::Error::last_os_error())
        } else {
            Ok(flags)
        }
    }
}

/// 描述符是否以读写方式打开且保留了 `O_DIRECT`。
pub(super) fn direct_io_matches(flags: i32) -> bool {
    (flags & libc::O_ACCMODE) == libc::O_RDWR && (flags & libc::O_DIRECT) != 0
}

/// 会话令牌：只用来发现宿主与来宾接错通道，不承担安全边界。
fn carrier_token() -> String {
    use std::hash::{BuildHasher, Hasher};
    use std::time::{SystemTime, UNIX_EPOCH};
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|value| value.as_nanos())
        .unwrap_or(0);
    let mut hasher = std::collections::hash_map::RandomState::new().build_hasher();
    hasher.write_u128(nanos);
    let seed = hasher.finish();
    let mut hasher = std::collections::hash_map::RandomState::new().build_hasher();
    hasher.write_u64(seed ^ u64::from(std::process::id()));
    format!("{seed:016x}{:016x}", hasher.finish())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::platform::RecordStore;

    #[test]
    fn state_files_are_private_and_written_atomically() {
        let platform = LinuxPlatform;
        let base = std::env::temp_dir().join(format!("diskedit-b5-{}", std::process::id()));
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
    fn restricted_directory_is_owner_only() {
        let root = std::env::temp_dir().join(format!("diskedit-r14-{}", std::process::id()));
        drop(std::fs::remove_dir_all(&root));
        std::fs::create_dir_all(&root).expect("临时根可建立");
        LinuxPlatform.restrict_directory(&root).expect("目录可收敛");
        let mode = std::fs::metadata(&root)
            .expect("目录可读")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o700, "临时目录只对属主开放");
        std::fs::remove_dir_all(&root).expect("清理临时根");
    }
}
