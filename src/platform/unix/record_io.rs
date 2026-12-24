//! 目录 fd 锚定的临时文件写入与原子无覆盖落名原语。
//!
//! 临时文件以 `O_CREAT|O_EXCL|O_NOFOLLOW` 在同一父目录建立、0600 权限，完整写入
//! 并 `sync_all` 后通过 `linkat` 硬链接到正式名（不覆盖任何已有目录项）。正式名
//! 建立之前的失败只清理临时名并返回 `BeforeCommit`；正式名建立后的清理或目录
//! 同步失败返回 `StateUncertain`。

use std::ffi::{CStr, CString};
use std::fs::File;
use std::io::{self, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::sync::atomic::{AtomicU64, Ordering};

/// 独占新建失败时正式目录项是否可能已经建立。
#[derive(Debug)]
pub enum CreateExclusiveError {
    /// 正式名建立之前的失败：正式名未被本次调用创建或覆盖。
    BeforeCommit(io::Error),
    /// 正式名已由完整内容建立，但后续临时名清理或目录同步未完成。
    StateUncertain(io::Error),
}

/// 在 `directory` 下以 `name` 独占新建并写入 `bytes`；已有同名条目或符号链接时
/// 失败且不覆盖。临时名写入/同步失败时删除临时文件，正式名不出现。
pub fn create_exclusive_at(
    directory: &OwnedFd,
    name: &CStr,
    bytes: &[u8],
) -> Result<(), CreateExclusiveError> {
    let (temporary, mut file) =
        create_temporary(directory).map_err(CreateExclusiveError::BeforeCommit)?;
    let written = file.write_all(bytes).and_then(|()| file.sync_all());
    drop(file);
    if let Err(error) = written {
        drop(unlink_in(directory, &temporary));
        return Err(CreateExclusiveError::BeforeCommit(error));
    }

    let raw = unsafe {
        libc::linkat(
            directory.as_raw_fd(),
            temporary.as_ptr(),
            directory.as_raw_fd(),
            name.as_ptr(),
            0,
        )
    };
    if raw < 0 {
        let error = io::Error::last_os_error();
        drop(unlink_in(directory, &temporary));
        return Err(CreateExclusiveError::BeforeCommit(error));
    }

    // linkat 成功后正式目录项已包含完整落盘文件：此后任何清理/同步失败都属于状态不确定。
    let unlinked = unlink_in(directory, &temporary);
    let synced = sync_dir(directory);
    match (unlinked, synced) {
        (Ok(()), Ok(())) => Ok(()),
        (Err(error), _) | (Ok(()), Err(error)) => {
            drop(unlink_in(directory, &temporary));
            Err(CreateExclusiveError::StateUncertain(error))
        }
    }
}

/// 在同目录建立一个 0600 的临时文件，名字不与已有文件冲突。
pub fn create_temporary(directory: &OwnedFd) -> io::Result<(CString, File)> {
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

/// 相对父目录 fd 删除一个名字（不跟随链接）。
pub fn unlink_in(directory: &OwnedFd, name: &CStr) -> io::Result<()> {
    let raw = unsafe { libc::unlinkat(directory.as_raw_fd(), name.as_ptr(), 0) };
    if raw < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// 对目录 fd 执行 `fsync`，持久化目录项变更。
pub fn sync_dir(directory: &OwnedFd) -> io::Result<()> {
    let raw = unsafe { libc::fsync(directory.as_raw_fd()) };
    if raw < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;
    use std::sync::atomic::{AtomicU64 as TestCounter, Ordering as TestOrdering};

    static NEXT_DIR: TestCounter = TestCounter::new(1);

    fn scratch(tag: &str) -> std::path::PathBuf {
        let serial = NEXT_DIR.fetch_add(1, TestOrdering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "diskedit-record-io-{tag}-{}-{serial}",
            std::process::id()
        ));
        drop(std::fs::remove_dir_all(&root));
        std::fs::create_dir_all(&root).expect("临时测试目录可建立");
        root
    }

    fn assert_no_temp_files(root: &std::path::Path) {
        let leftovers: Vec<_> = std::fs::read_dir(root)
            .expect("目录可列")
            .map(|entry| entry.expect("目录项可读").file_name())
            .filter(|name| name.to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(leftovers.is_empty(), "不得残留临时文件：{leftovers:?}");
    }

    #[test]
    fn exclusive_create_refuses_existing_name_and_symlink() {
        let root = scratch("exists");
        let target = root.join("record.1.abandoned");
        std::fs::write(&target, b"sentinel-bytes").expect("预置文件可写");
        let dir_file = File::open(&root).expect("目录可打开");
        let dir_fd = OwnedFd::from(dir_file);
        let name = c"record.1.abandoned";
        match create_exclusive_at(&dir_fd, name, b"replacement") {
            Err(CreateExclusiveError::BeforeCommit(error)) => {
                assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
            }
            other => panic!("同名已存在必须返回 BeforeCommit(AlreadyExists)：{other:?}"),
        }
        assert_eq!(
            std::fs::read(&target).expect("原文件可读"),
            b"sentinel-bytes",
            "已存在同名条目内容不得被覆盖"
        );

        // 平台错误映射：AlreadyExists 必须保留 io::ErrorKind 供归档顺延编号；
        // StateUncertain 必须保留专用变体且 kind() 为 None（不进入顺延分支）。
        let platform_exists = crate::platform::PlatformError::io(
            std::path::Path::new("record.1.abandoned"),
            io::Error::from_raw_os_error(libc::EEXIST),
        );
        assert_eq!(
            platform_exists.kind(),
            Some(io::ErrorKind::AlreadyExists),
            "linkat EEXIST 转成 PlatformError 后必须保留 AlreadyExists"
        );
        let uncertain = crate::platform::PlatformError::record_state_uncertain(
            std::path::Path::new("record.1.abandoned"),
            io::Error::other("dir sync failed"),
        );
        assert_eq!(uncertain.kind(), None);
        assert!(matches!(
            uncertain,
            crate::platform::PlatformError::RecordStateUncertain { .. }
        ));

        let victim = root.join("victim");
        std::fs::write(&victim, b"victim-bytes").expect("目标文件可写");
        let link_name = root.join("record.2.abandoned");
        symlink(&victim, &link_name).expect("符号链接可建立");
        assert!(
            matches!(
                create_exclusive_at(&dir_fd, c"record.2.abandoned", b"payload"),
                Err(CreateExclusiveError::BeforeCommit(_))
            ),
            "同名符号链接不得被跟随或替换"
        );
        assert_eq!(std::fs::read(&victim).expect("目标可读"), b"victim-bytes");
        assert!(
            std::fs::symlink_metadata(&link_name)
                .expect("链接在")
                .file_type()
                .is_symlink()
        );

        create_exclusive_at(&dir_fd, c"record.3.abandoned", b"fresh-record")
            .expect("全新名字应可建立");
        assert_eq!(
            std::fs::read(root.join("record.3.abandoned")).expect("新记录可读"),
            b"fresh-record"
        );
        assert_no_temp_files(&root);
        drop(dir_fd);
        std::fs::remove_dir_all(&root).expect("清理临时目录");
    }

    #[test]
    fn exclusive_create_write_failure_leaves_no_official_entry() {
        const CHILD_ENV: &str = "DISKEDIT_RECORD_IO_RLIMIT_CHILD_DIR";
        if let Ok(child_dir) = std::env::var(CHILD_ENV) {
            unsafe {
                libc::signal(libc::SIGXFSZ, libc::SIG_IGN);
            }
            let limit = libc::rlimit {
                rlim_cur: 8,
                rlim_max: 64,
            };
            if unsafe { libc::setrlimit(libc::RLIMIT_FSIZE, &limit) } != 0 {
                std::process::exit(90);
            }
            let Ok(dir_file) = File::open(&child_dir) else {
                std::process::exit(91);
            };
            let dir_fd = OwnedFd::from(dir_file);
            let payload = vec![b'x'; 4096];
            let code = match create_exclusive_at(&dir_fd, c"record.1.abandoned", &payload) {
                Ok(()) => 0,
                Err(CreateExclusiveError::BeforeCommit(_)) => 21,
                Err(CreateExclusiveError::StateUncertain(_)) => 22,
            };
            std::process::exit(code);
        }

        let root = scratch("rlimit");
        let active = root.join("record");
        std::fs::write(&active, b"active-record").expect("活动记录可写");
        let exe = std::env::current_exe().expect("当前测试二进制可定位");
        let output = std::process::Command::new(exe)
            .arg("exclusive_create_write_failure_leaves_no_official_entry")
            .arg("--test-threads=1")
            .arg("--nocapture")
            .env(CHILD_ENV, &root)
            .output()
            .expect("子进程可启动");
        assert_eq!(
            output.status.code(),
            Some(21),
            "RLIMIT_FSIZE 截断写入必须返回正式名建立前的 I/O 失败：stdout={} stderr={}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(
            std::fs::read(&active).expect("活动记录可读"),
            b"active-record",
            "写失败不得改动原活动记录"
        );
        assert!(
            !root.join("record.1.abandoned").exists(),
            "写失败不得留下半截正式名 record.1.abandoned"
        );
        assert_eq!(
            std::fs::read_dir(&root).expect("目录可列").count(),
            1,
            "目录里只能剩下原活动记录，不能有半截正式名或残留临时文件"
        );
        std::fs::remove_dir_all(&root).expect("清理临时目录");
    }
}
