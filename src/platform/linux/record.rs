//! 记录位置上的文件操作：读、写、删、改名全部以父目录 fd 锚定。
//!
//! 记录目录按目标身份派生，里面的文件可能是写前分区表的原像；路径的任何一级
//! 都不跟随符号链接。父目录逐级 `O_NOFOLLOW|O_DIRECTORY` 打开后，最后一级用
//! `openat`/`unlinkat`/`renameat` 相对目录 fd 操作，因此父目录在检查之后被换成
//! 链接也不会把动作引到别处。
//!
//! 写入用同目录的临时名（`O_CREAT|O_EXCL`）创建、落盘后 `renameat` 到位；删除
//! 与改名之后都对目录 fd `fsync`，半成品不会以正式名出现。

use std::ffi::{CString, OsStr};
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use super::LinuxPlatform;
use crate::platform::{PlatformError, PlatformResult, RecordEntry, RecordStore, StateLock};

/// 读取记录位置；符号链接、目录、设备、FIFO 按"不是恢复记录"回答。
pub fn read(path: &Path) -> PlatformResult<RecordEntry> {
    entry(path).map_err(|error| PlatformError::io(path, error))
}

/// 记录操作失败时，正式目录项是否已经发生变更。
enum RecordError {
    /// 失败发生在正式目录项变更之前，不能据此推断它已经出现或消失。
    Io(io::Error),
    /// rename/unlink 已成功，随后的父目录同步失败。
    StateUncertain(io::Error),
}

impl From<io::Error> for RecordError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

impl RecordError {
    fn into_platform(self, path: &Path) -> PlatformError {
        match self {
            Self::Io(error) => PlatformError::io(path, error),
            Self::StateUncertain(error) => PlatformError::record_state_uncertain(path, error),
        }
    }
}

/// 以覆盖方式写记录位置；同目录临时名落盘后原子改名。
pub fn write(path: &Path, bytes: &[u8]) -> PlatformResult<()> {
    write_at(path, bytes).map_err(|error| error.into_platform(path))
}

/// 删除记录位置；不存在视为成功。
pub fn remove(path: &Path) -> PlatformResult<()> {
    remove_at(path).map_err(|error| error.into_platform(path))
}

/// 在同一目录内改名；目标已存在时原子替换。
pub fn rename(from: &Path, to: &Path) -> PlatformResult<()> {
    rename_at(from, to).map_err(|error| match error {
        RecordError::StateUncertain(_) => error.into_platform(to),
        RecordError::Io(_) => error.into_platform(from),
    })
}

/// 递归列出记录目录里指定文件名的条目，含符号链接与目录本身。
///
/// 不进入符号链接指向的目录：链接不是记录，也不会把链接目标的内容读进来。
pub fn list(root: &Path, name: &str) -> PlatformResult<crate::platform::RecordListing> {
    use crate::platform::RecordListing;

    let mut found = Vec::new();
    let error = match walk(root, name, &mut found, true) {
        Ok(()) => None,
        Err(WalkFailure::Root(error)) => {
            return Err(PlatformError::io(root, error));
        }
        Err(WalkFailure::Incomplete(error)) => Some(error.to_string()),
    };
    found.sort();
    Ok(RecordListing {
        entries: found,
        complete: error.is_none(),
        error,
    })
}

impl RecordStore for LinuxPlatform {
    fn state_root(&self) -> Option<PathBuf> {
        if let Some(root) = std::env::var_os("XDG_STATE_HOME") {
            return Some(PathBuf::from(root).join("diskedit"));
        }
        std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".local/state/diskedit"))
    }

    fn is_directory(&self, path: &Path) -> bool {
        path.is_dir()
    }

    fn list_record_entries(
        &self,
        root: &Path,
        name: &str,
    ) -> PlatformResult<crate::platform::RecordListing> {
        list(root, name)
    }

    fn read_record(&self, path: &Path) -> PlatformResult<RecordEntry> {
        read(path)
    }

    fn write_record(&self, path: &Path, bytes: &[u8]) -> PlatformResult<()> {
        write(path, bytes)
    }

    fn remove_record(&self, path: &Path) -> PlatformResult<()> {
        remove(path)
    }

    fn rename_record(&self, from: &Path, to: &Path) -> PlatformResult<()> {
        rename(from, to)
    }

    fn lock_state(&self, path: &Path) -> PlatformResult<Box<dyn StateLock>> {
        let (directory, name) =
            open_parent(path).map_err(|error| PlatformError::io(path, error))?;
        // 与记录文件相同：父目录已逐级锚定，末段用 openat + O_NOFOLLOW，
        // 不让状态锁路径上的符号链接把 flock 带到另一对象。O_CREAT 不含 O_EXCL，
        // 已存在的普通锁文件继续复用；不截断内容。
        let raw = unsafe {
            libc::openat(
                directory.as_raw_fd(),
                name.as_ptr(),
                libc::O_RDWR | libc::O_CREAT | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                0o666,
            )
        };
        if raw < 0 {
            return Err(PlatformError::io(path, io::Error::last_os_error()));
        }
        let file = unsafe { File::from_raw_fd(raw) };
        let result = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) };
        if result != 0 {
            return Err(PlatformError::io(path, io::Error::last_os_error()));
        }
        Ok(Box::new(ExclusiveLock { _file: file }))
    }
}

/// 文件描述符关闭即释放 `flock`；字段只为持有生命周期。
struct ExclusiveLock {
    _file: std::fs::File,
}

impl StateLock for ExclusiveLock {}

#[derive(Debug)]
enum WalkFailure {
    /// 扫描根自身打不开：没有可报告的扫描结果。
    Root(io::Error),
    /// 根以下任一目录或目录项读取失败：保留已发现条目。
    Incomplete(io::Error),
}

fn walk(
    directory: &Path,
    name: &str,
    found: &mut Vec<PathBuf>,
    root: bool,
) -> Result<(), WalkFailure> {
    let entries = std::fs::read_dir(directory).map_err(|error| {
        if root {
            WalkFailure::Root(error)
        } else {
            WalkFailure::Incomplete(error)
        }
    })?;
    for entry in entries {
        let entry = entry.map_err(WalkFailure::Incomplete)?;
        let path = entry.path();
        let file_type = entry.file_type().map_err(WalkFailure::Incomplete)?;
        if path.file_name().is_some_and(|entry| entry == name) {
            found.push(path.clone());
        }
        // `DirEntry::file_type` 不跟随符号链接：链接目录不会被递归进入。
        if file_type.is_dir() {
            walk(&path, name, found, false)?;
        }
    }
    Ok(())
}

/// 打开记录位置并分类；`Err` 只表示"读不到"，`NotARecoveryFile` 是明确结果。
fn entry(path: &Path) -> io::Result<RecordEntry> {
    let Some(name) = path.file_name() else {
        return Ok(RecordEntry::NotARecoveryFile);
    };
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let directory = match open_directory(parent) {
        Ok(directory) => directory,
        Err(error) => return classify(error, Entry::Directory),
    };
    let name = c_name(name)?;
    // `O_NONBLOCK` 让 FIFO 的打开不阻塞；读到内容前先 `fstat` 判定类型。
    let raw = unsafe {
        libc::openat(
            directory.as_raw_fd(),
            name.as_ptr(),
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC | libc::O_NOCTTY,
        )
    };
    if raw < 0 {
        return classify(io::Error::last_os_error(), Entry::Last);
    }
    let mut file = unsafe { File::from_raw_fd(raw) };
    let metadata = file.metadata()?;
    if !metadata.file_type().is_file() {
        return Ok(RecordEntry::NotARecoveryFile);
    }
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    Ok(RecordEntry::Contents(bytes))
}

fn write_at(path: &Path, bytes: &[u8]) -> Result<(), RecordError> {
    let (directory, name) = open_parent(path)?;
    let (temporary, mut file) = create_temporary(&directory)?;
    let result = file
        .write_all(bytes)
        .and_then(|()| file.sync_all())
        .map_err(RecordError::Io);
    drop(file);
    let result =
        result.and_then(|()| rename_in(&directory, &temporary, &name).map_err(RecordError::Io));
    if result.is_err() {
        drop(unlink_in(&directory, &temporary));
    }
    result?;
    sync(&directory).map_err(RecordError::StateUncertain)
}

fn remove_at(path: &Path) -> Result<(), RecordError> {
    let (directory, name) = open_parent(path)?;
    match unlink_in(&directory, &name) {
        Ok(()) => sync(&directory).map_err(RecordError::StateUncertain),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(RecordError::Io(error)),
    }
}

fn rename_at(from: &Path, to: &Path) -> Result<(), RecordError> {
    let (from_directory, from_name) = open_parent(from)?;
    let (to_directory, to_name) = open_parent(to)?;
    // `renameat` 的两个叶子名都不跟随链接；父目录 fd 已在打开时锚定。
    let raw = unsafe {
        libc::renameat(
            from_directory.as_raw_fd(),
            from_name.as_ptr(),
            to_directory.as_raw_fd(),
            to_name.as_ptr(),
        )
    };
    if raw < 0 {
        return Err(RecordError::Io(io::Error::last_os_error()));
    }
    // 同一个目录时只需同步一次。
    if from_directory.as_raw_fd() == to_directory.as_raw_fd() {
        return sync(&from_directory).map_err(RecordError::StateUncertain);
    }
    sync(&from_directory).map_err(RecordError::StateUncertain)?;
    sync(&to_directory).map_err(RecordError::StateUncertain)
}

/// 打开父目录并取出叶子名；父目录的每一级都不跟随符号链接。
fn open_parent(path: &Path) -> io::Result<(OwnedFd, CString)> {
    let Some(name) = path.file_name() else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "a record path has no final name",
        ));
    };
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let directory = open_directory(parent)?;
    Ok((directory, c_name(name)?))
}

/// 在同目录建立一个 0600 的临时文件，名字不与已有文件冲突。
fn create_temporary(directory: &OwnedFd) -> io::Result<(CString, File)> {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    loop {
        let serial = NEXT.fetch_add(1, Ordering::Relaxed);
        let name = format!(".record.{}.{serial}.tmp", std::process::id());
        let name = CString::new(name).expect("临时名不含 NUL");
        let raw = unsafe {
            libc::openat(
                directory.as_raw_fd(),
                name.as_ptr(),
                libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                0o600,
            )
        };
        if raw >= 0 {
            return Ok((name, unsafe { File::from_raw_fd(raw) }));
        }
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::AlreadyExists {
            return Err(error);
        }
    }
}

fn rename_in(directory: &OwnedFd, from: &CString, to: &CString) -> io::Result<()> {
    let raw = unsafe {
        libc::renameat(
            directory.as_raw_fd(),
            from.as_ptr(),
            directory.as_raw_fd(),
            to.as_ptr(),
        )
    };
    if raw < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn unlink_in(directory: &OwnedFd, name: &CString) -> io::Result<()> {
    let raw = unsafe { libc::unlinkat(directory.as_raw_fd(), name.as_ptr(), 0) };
    if raw < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn sync(directory: &OwnedFd) -> io::Result<()> {
    let raw = unsafe { libc::fsync(directory.as_raw_fd()) };
    if raw < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// 同步一个目录在其父目录中的目录项。
pub(super) fn sync_parent(path: &Path) -> io::Result<()> {
    let (directory, _) = open_parent(path)?;
    sync(&directory)
}

/// 逐级打开目录：锚点之后每一级都带 `O_NOFOLLOW|O_DIRECTORY`。
fn open_directory(path: &Path) -> io::Result<OwnedFd> {
    let anchor = if path.is_absolute() { "/" } else { "." };
    let raw = unsafe {
        libc::open(
            CString::new(anchor)?.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
        )
    };
    if raw < 0 {
        return Err(io::Error::last_os_error());
    }
    let mut directory = unsafe { OwnedFd::from_raw_fd(raw) };
    for component in path.components() {
        let name = match component {
            Component::RootDir | Component::CurDir => continue,
            Component::Prefix(prefix) => c_name(prefix.as_os_str())?,
            Component::ParentDir | Component::Normal(_) => c_name(component.as_os_str())?,
        };
        let raw = unsafe {
            libc::openat(
                directory.as_raw_fd(),
                name.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        if raw < 0 {
            return Err(io::Error::last_os_error());
        }
        directory = unsafe { OwnedFd::from_raw_fd(raw) };
    }
    Ok(directory)
}

/// 出错的是哪一级：只有最后一级缺失才算"没有记录"。
#[derive(Clone, Copy)]
enum Entry {
    Directory,
    Last,
}

/// 把系统调用错误分成"不存在""不是记录""读不到"。
fn classify(error: io::Error, level: Entry) -> io::Result<RecordEntry> {
    match error.raw_os_error() {
        // 中间一级是符号链接、或者不是目录。
        Some(libc::ELOOP | libc::ENOTDIR) if matches!(level, Entry::Directory) => {
            Ok(RecordEntry::NotARecoveryFile)
        }
        Some(libc::ELOOP) => Ok(RecordEntry::NotARecoveryFile),
        // Unix socket 以 O_RDONLY|O_NONBLOCK 打开会得到 ENXIO。最后一级的任何
        // 非普通文件都归为"不是恢复文件"，不能落到"不可读"。
        Some(libc::ENXIO) if matches!(level, Entry::Last) => Ok(RecordEntry::NotARecoveryFile),
        Some(libc::ENOENT) => Ok(RecordEntry::Absent),
        _ => Err(error),
    }
}

fn c_name(name: &OsStr) -> io::Result<CString> {
    CString::new(name.as_bytes()).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "a path component contains a NUL byte",
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::platform::RecordStore;
    use crate::platform::linux::testutil::temporary_root;

    #[test]
    fn lock_state_refuses_a_final_symlink_without_following_it() {
        let root = temporary_root("state-lock-nofollow");
        let link = root.join("lock");
        let target = root.join("must-not-be-created");
        std::os::unix::fs::symlink(&target, &link).expect("符号链接可建立");
        let error = match LinuxPlatform.lock_state(&link) {
            Ok(_) => panic!("锁文件末段符号链接必须拒绝"),
            Err(error) => error,
        };
        assert!(error.to_string().contains("symbolic links"), "{error}");
        assert!(!target.exists(), "不得跟随链接创建或打开链接目标");
        std::fs::remove_dir_all(&root).expect("清理临时根");
    }
}
