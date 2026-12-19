//! 记录位置上的文件操作。
//!
//! 位置上的东西必须是普通文件：符号链接、目录联接与其他重解析点一律不跟随；
//! 读返回"不是恢复记录"，写、删、改名与锁文件打开都拒绝该位置。写入用同目录的
//! 临时名落盘后原子改名，半成品不会以正式名出现。父目录路径中的中间组件按 Win32
//! 路径解析，不逐级检查其重解析点；本后端也不在删除与改名之后同步父目录，目录项
//! 掉电后的状态不作承诺。

use std::fs::{File, Metadata, OpenOptions};
use std::io::{self, Read, Write};
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use diskedit_core::record::{HEADER_LEN, MAX_PAYLOAD_BYTES};

use crate::platform::{PlatformError, PlatformResult, RecordEntry};

/// 与 Linux 侧 `O_NOFOLLOW` 对应：打开最后一级时不解析重解析点。
/// 检查与打开之间路径被换成链接时，句柄落在链接本身上而不是链接目标，
/// 打开后按元数据拒绝，窗口即告封闭。
pub(super) const OPEN_REPARSE_POINT_ITSELF: u32 = 0x0020_0000;

/// Win32 `FILE_ATTRIBUTE_REPARSE_POINT`：符号链接、目录联接与其他重解析点都带此位。
const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0000_0400;

/// 一份合法记录文件的最大字节数：固定头加上声明的载荷上限。
///
/// 解码按头之后的字节数对照 [`MAX_PAYLOAD_BYTES`]，更大的文件在读取前就拒绝。
const MAX_RECORD_FILE_BYTES: u64 = MAX_PAYLOAD_BYTES as u64 + HEADER_LEN as u64;

pub(super) fn is_reparse_point(metadata: &Metadata) -> bool {
    metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
}

fn is_plain_file(metadata: &Metadata) -> bool {
    metadata.is_file() && !is_reparse_point(metadata)
}

/// 重解析点位置的拒绝错误；`activity` 说明哪种操作不跟随该位置。
pub(super) fn reparse_point_error(path: &Path, activity: &str) -> PlatformError {
    PlatformError::parse(format!(
        "{} is a link or reparse point; {activity}",
        path.display()
    ))
}

/// 拒绝在重解析点位置上执行文件操作；路径不存在按可创建/可删除处理。
pub(super) fn reject_reparse_point(path: &Path, activity: &str) -> PlatformResult<()> {
    match std::fs::symlink_metadata(path) {
        Ok(metadata) if is_reparse_point(&metadata) => Err(reparse_point_error(path, activity)),
        Ok(_) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(PlatformError::io(path, error)),
    }
}

fn oversized_record(path: &Path, len: u64) -> PlatformError {
    PlatformError::io(
        path,
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("record file has {len} bytes, above the {MAX_RECORD_FILE_BYTES}-byte limit"),
        ),
    )
}

/// 读取记录位置；不是普通文件或重解析点时给出明确结论，只有真读不到才是错误。
pub fn read(path: &Path) -> PlatformResult<RecordEntry> {
    let metadata = match std::fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(RecordEntry::Absent),
        Err(error) => return Err(PlatformError::io(path, error)),
    };
    if !is_plain_file(&metadata) {
        return Ok(RecordEntry::NotARecoveryFile);
    }
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(OPEN_REPARSE_POINT_ITSELF)
        .open(path)
        .map_err(|error| PlatformError::io(path, error))?;
    let opened = file
        .metadata()
        .map_err(|error| PlatformError::io(path, error))?;
    if !is_plain_file(&opened) {
        return Ok(RecordEntry::NotARecoveryFile);
    }
    if opened.len() > MAX_RECORD_FILE_BYTES {
        return Err(oversized_record(path, opened.len()));
    }
    let mut bytes = Vec::new();
    file.take(MAX_RECORD_FILE_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| PlatformError::io(path, error))?;
    if bytes.len() as u64 > MAX_RECORD_FILE_BYTES {
        return Err(oversized_record(path, bytes.len() as u64));
    }
    Ok(RecordEntry::Contents(bytes))
}

/// 以覆盖方式写记录位置；同目录临时名落盘后原子改名。
pub fn write(path: &Path, bytes: &[u8]) -> PlatformResult<()> {
    match std::fs::symlink_metadata(path) {
        Ok(metadata) if !is_plain_file(&metadata) => {
            return Err(PlatformError::parse(format!(
                "{} is not a plain record file; refusing to replace it",
                path.display()
            )));
        }
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(PlatformError::io(path, error)),
    }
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

/// 新建记录位置；目标已存在时失败且不改写已有内容。
pub fn create(path: &Path, bytes: &[u8]) -> PlatformResult<()> {
    reject_reparse_point(path, "record operations do not follow it")?;
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .custom_flags(OPEN_REPARSE_POINT_ITSELF)
        .open(path)
        .map_err(|error| PlatformError::io(path, error))?;
    let written = file
        .write_all(bytes)
        .and_then(|()| file.sync_all())
        .map_err(|error| PlatformError::io(path, error));
    drop(file);
    if let Err(error) = written {
        drop(std::fs::remove_file(path));
        return Err(error);
    }
    Ok(())
}

/// 删除记录位置；不存在视为成功。
///
/// 本后端不做父目录同步，掉电后目录项可能回退（删掉的记录重新出现）；其他 Win32
/// 目录刷新原语是否可用未验。POSIX 后端在返回前同步父目录。
pub fn remove(path: &Path) -> PlatformResult<()> {
    reject_reparse_point(path, "record operations do not follow it")?;
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(PlatformError::io(path, error)),
    }
}

/// 在同一目录内改名；目标已存在时原子替换。
///
/// 源与目标位置的重解析点都被拒绝。目录项状态同 [`remove`]：本后端不做父目录
/// 同步，掉电后可能回退（刚换上的名字退回旧名，或新名消失）；其他 Win32 目录
/// 刷新原语是否可用未验。
pub fn rename(from: &Path, to: &Path) -> PlatformResult<()> {
    reject_reparse_point(from, "record operations do not follow it")?;
    reject_reparse_point(to, "record operations do not follow it")?;
    std::fs::rename(from, to).map_err(|error| PlatformError::io(from, error))
}

/// 打开记录目录的互斥锁文件；锁文件位置本身是重解析点时拒绝。
pub fn lock(path: &Path) -> PlatformResult<File> {
    reject_reparse_point(path, "record operations do not follow it")?;
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .custom_flags(OPEN_REPARSE_POINT_ITSELF)
        .open(path)
        .map_err(|error| PlatformError::io(path, error))?;
    let metadata = file
        .metadata()
        .map_err(|error| PlatformError::io(path, error))?;
    if !is_plain_file(&metadata) {
        return Err(PlatformError::parse(format!(
            "{} is not a plain lock file",
            path.display()
        )));
    }
    Ok(file)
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
        let metadata = std::fs::symlink_metadata(&path).map_err(WalkFailure::Incomplete)?;
        // 符号链接、目录联接与其他重解析点目录都不进入，避免枚举跑出记录根。
        if metadata.is_dir() && !is_reparse_point(&metadata) {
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
