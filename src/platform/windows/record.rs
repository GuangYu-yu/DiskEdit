//! 记录位置上的文件操作。
//!
//! 位置上的东西必须是普通文件：符号链接、目录与其他类型一律回答"不是恢复记录"，
//! 读、写、删、改名都不跟随链接。写入用同目录的临时名落盘后原子改名，半成品不会
//! 以正式名出现。本后端不在删除与改名之后同步父目录，目录项掉电后的状态不作承诺。

use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::windows::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use crate::platform::{PlatformError, PlatformResult, RecordEntry};

/// 与 Linux 侧 `O_NOFOLLOW` 对应：打开最后一级时不解析重解析点。
/// 检查与打开之间路径被换成链接时，句柄落在链接本身上而不是链接目标，
/// 打开后按元数据拒绝，窗口即告封闭。
const OPEN_REPARSE_POINT_ITSELF: u32 = 0x0020_0000;

/// 读取记录位置；不是普通文件时给出明确结论，只有真读不到才是错误。
pub fn read(path: &Path) -> PlatformResult<RecordEntry> {
    let metadata = match std::fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(RecordEntry::Absent),
        Err(error) => return Err(PlatformError::io(path, error)),
    };
    if !metadata.is_file() {
        return Ok(RecordEntry::NotARecoveryFile);
    }
    let mut file = OpenOptions::new()
        .read(true)
        .custom_flags(OPEN_REPARSE_POINT_ITSELF)
        .open(path)
        .map_err(|error| PlatformError::io(path, error))?;
    let follows = file
        .metadata()
        .map_err(|error| PlatformError::io(path, error))?
        .file_type()
        .is_symlink();
    if follows {
        return Ok(RecordEntry::NotARecoveryFile);
    }
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)
        .map_err(|error| PlatformError::io(path, error))?;
    Ok(RecordEntry::Contents(bytes))
}

/// 以覆盖方式写记录位置；同目录临时名落盘后原子改名。
pub fn write(path: &Path, bytes: &[u8]) -> PlatformResult<()> {
    let directory = parent_of(path)?;
    let (temporary, mut file) = create_temporary(&directory)?;
    let result = file
        .write_all(bytes)
        .and_then(|()| file.sync_all())
        .map_err(|error| PlatformError::io(&temporary, error));
    drop(file);
    if let Err(error) = result {
        drop(std::fs::remove_file(&temporary));
        return Err(error);
    }
    match std::fs::rename(&temporary, path) {
        Ok(()) => Ok(()),
        Err(error) => {
            drop(std::fs::remove_file(&temporary));
            Err(PlatformError::io(path, error))
        }
    }
}

/// 删除记录位置；不存在视为成功。
///
/// 本后端不做父目录同步，掉电后目录项可能回退（删掉的记录重新出现）；其他 Win32
/// 目录刷新原语是否可用未验。POSIX 后端在返回前同步父目录。
pub fn remove(path: &Path) -> PlatformResult<()> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(PlatformError::io(path, error)),
    }
}

/// 在同一目录内改名；目标已存在时原子替换。
///
/// 目录项状态同 [`remove`]：本后端不做父目录同步，掉电后可能回退（刚换上的名字
/// 退回旧名，或新名消失）；其他 Win32 目录刷新原语是否可用未验。
pub fn rename(from: &Path, to: &Path) -> PlatformResult<()> {
    std::fs::rename(from, to).map_err(|error| PlatformError::io(from, error))
}

/// 递归列出记录目录里指定文件名的条目，不进入符号链接目录。
pub fn list(root: &Path, name: &str) -> PlatformResult<crate::platform::RecordListing> {
    use crate::platform::RecordListing;

    let mut found = Vec::new();
    let error = match walk(root, name, &mut found, true) {
        Ok(()) => None,
        Err(WalkFailure::Root(error)) => return Err(PlatformError::io(root, error)),
        Err(WalkFailure::Incomplete(error)) => Some(error.to_string()),
    };
    found.sort();
    Ok(RecordListing {
        entries: found,
        complete: error.is_none(),
        error,
    })
}

#[derive(Debug)]
enum WalkFailure {
    Root(io::Error),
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
        if path.file_name().is_some_and(|entry| entry == name) {
            found.push(path.clone());
        }
        // `DirEntry::file_type` 不跟随符号链接：链接目录不会被递归进入。
        if entry.file_type().map_err(WalkFailure::Incomplete)?.is_dir() {
            walk(&path, name, found, false)?;
        }
    }
    Ok(())
}

fn parent_of(path: &Path) -> PlatformResult<PathBuf> {
    match path.parent() {
        Some(parent) => Ok(parent.to_path_buf()),
        None => Err(PlatformError::parse("a record path has no parent")),
    }
}

/// 在同目录建立一个新名字的临时文件；`create_new` 保证不与已有文件冲突。
fn create_temporary(directory: &Path) -> PlatformResult<(PathBuf, File)> {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    loop {
        let serial = NEXT.fetch_add(1, Ordering::Relaxed);
        let name = format!(".record.{}.{serial}.tmp", std::process::id());
        let path = directory.join(name);
        match OpenOptions::new().write(true).create_new(true).open(&path) {
            Ok(file) => return Ok((path, file)),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(PlatformError::io(&path, error)),
        }
    }
}
