//! 外部程序定位与执行环境的中立判据。
//!
//! 平台子树在定位工具、起子进程前先过这里的纯判据：受信目录、环境白名单、
//! loop 设备名形态。具体系统调用（可执行位、符号链接、进程派生）留在各平台子树。

use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::platform::ToolRun;

/// 只接受这些固定前缀下的可执行文件；PATH 里出现的其它目录（用户私目录、
/// 临时目录、当前目录）不作为工具定位来源。
pub const TRUSTED_TOOL_DIRS: &[&str] = &[
    "/bin",
    "/usr/bin",
    "/sbin",
    "/usr/sbin",
    "/usr/local/bin",
    "/usr/local/sbin",
];

/// 目录是否落在受信前缀内；非绝对路径一律不算受信。
///
/// 按 Unix 路径形态做字符串前缀匹配：必须以 `/` 开头，且与受信前缀相等或落在
/// 其下一级目录内，避免 `/usr/bin.evil` 这类前缀串扰。
pub fn is_trusted_tool_dir(directory: &Path) -> bool {
    let text = directory.to_string_lossy();
    let text = text.as_ref();
    if !text.starts_with('/') {
        return false;
    }
    TRUSTED_TOOL_DIRS
        .iter()
        .any(|prefix| text == *prefix || text.starts_with(&format!("{prefix}/")))
}

/// 子进程环境白名单：(变量名, 用途)。其余父进程环境一律不透传给工具。
///
/// - `PATH`：工具内部派生辅助程序时按受信路径查找；本进程定位工具用绝对路径。
/// - `LANG` / `LC_ALL`：工具输出的本地化形式；缺失时工具回退默认 locale。
/// - `HOME`：读取用户级工具配置与默认值。
/// - `TMPDIR`：工具需要临时文件时的落点。
pub const ENVIRONMENT_WHITELIST: &[(&str, &str)] = &[
    ("PATH", "工具内部派生辅助程序时的受信查找路径"),
    ("LANG", "工具输出与消息的本地化设置"),
    ("LC_ALL", "覆盖单个类别的本地化设置，优先级高于 LANG"),
    ("HOME", "读取用户级工具配置与默认值"),
    ("TMPDIR", "工具临时文件落点"),
];

/// 清空子进程环境，只透传白名单中父进程实际设置的变量。
///
/// `LD_PRELOAD`/`LD_LIBRARY_PATH`/`LD_AUDIT`/`LD_DEBUG`/`IFS` 等注入面不在
/// 白名单内，子进程不得看到父进程里的这类设置。
pub fn lock_environment(command: &mut Command) {
    command.env_clear();
    for (variable, _purpose) in ENVIRONMENT_WHITELIST {
        if let Some(value) = std::env::var_os(variable) {
            command.env(variable, value);
        }
    }
}

/// `losetup --show` 输出必须是 `/dev/loopN` 形态；其它路径（块设备、普通文件、
/// 相对路径、目录串）不作为绑定设备名。
pub fn validate_loop_device(raw: &str) -> Option<PathBuf> {
    let device = raw.trim();
    let rest = device.strip_prefix("/dev/loop")?;
    if rest.is_empty() || !rest.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    Some(PathBuf::from(device))
}

/// 写入区间 `[offset, offset + buf_len)` 是否落在目标长度之内。
///
/// 越界或 u64 溢出时返回 `InvalidInput`；调用方把路径包成 [`PlatformError::Io`]。
/// 文件与块设备两个分支共用这一条判据，差别只在长度取自此刻元数据还是打开时记下的值。
pub fn write_range_end(offset: u64, buf_len: usize, target_len: u64) -> Result<u64, io::Error> {
    let end = offset
        .checked_add(buf_len as u64)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "write range overflows u64"))?;
    if end > target_len {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("write [{offset}, {end}) extends past the target length {target_len}"),
        ));
    }
    Ok(end)
}

/// 工具定位失败的诊断文案：列出受信目录清单，让人一眼看出工具不在受信目录里，
/// 而不是 PATH 上随便某个位置。
pub fn locate_failure_message(name: &str) -> String {
    let dirs = TRUSTED_TOOL_DIRS.join(", ");
    format!("cannot locate {name} in trusted directories ({dirs})")
}

/// 卸载成功（退出码 0）才允许回收挂载点临时目录。
///
/// 卸载失败、被信号终止或结局不可知（超时、等待失败）都保留目录：文件系统还
/// 挂着时删掉挂载点会留下残留挂载点，故删除必须排在成功卸载之后。
pub fn may_remove_after_umount(run: &ToolRun) -> bool {
    run.succeeded()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::platform::{IndeterminateReason, ToolOutcome};

    #[test]
    fn only_absolute_trusted_prefix_dirs_are_accepted() {
        assert!(is_trusted_tool_dir(Path::new("/usr/bin")));
        assert!(is_trusted_tool_dir(Path::new("/bin")));
        assert!(is_trusted_tool_dir(Path::new("/usr/local/sbin")));
        assert!(!is_trusted_tool_dir(Path::new("./bin")));
        assert!(!is_trusted_tool_dir(Path::new("/opt/bin")));
        assert!(!is_trusted_tool_dir(Path::new("/tmp")));
        assert!(!is_trusted_tool_dir(Path::new("bin")));
    }

    #[test]
    fn the_whitelist_excludes_environment_injection_surface() {
        let blacklist = [
            "LD_PRELOAD",
            "LD_LIBRARY_PATH",
            "LD_AUDIT",
            "LD_DEBUG",
            "LD_PROFILE",
            "IFS",
            "PYTHONPATH",
            "PERL5LIB",
        ];
        for blocked in blacklist {
            assert!(
                !ENVIRONMENT_WHITELIST
                    .iter()
                    .any(|(name, _)| name == &blocked),
                "{blocked} 不得进入子进程环境白名单"
            );
        }
        for (name, purpose) in ENVIRONMENT_WHITELIST {
            assert!(!purpose.is_empty(), "{name} 的用途必须写明");
        }
    }

    #[test]
    fn write_range_end_rejects_a_past_end_or_overflow() {
        let error = write_range_end(4095, 3, 4096).expect_err("越过末尾必须拒绝");
        assert!(error.to_string().contains("extends past"), "{error}");
        let error = write_range_end(u64::MAX, 2, u64::MAX).expect_err("区间溢出 u64 必须拒绝");
        assert!(error.to_string().contains("overflows u64"), "{error}");
    }

    #[test]
    fn write_range_end_accepts_an_in_range_write() {
        let end = write_range_end(4090, 3, 4096).expect("区间内写入成立");
        assert_eq!(end, 4093);
        let end = write_range_end(0, 4096, 4096).expect("贴末尾写入成立");
        assert_eq!(end, 4096);
    }

    #[test]
    fn mount_point_is_removed_only_after_a_successful_umount() {
        let ok = ToolRun {
            outcome: ToolOutcome::Succeeded,
            stdout: String::new(),
            stderr: String::new(),
        };
        assert!(may_remove_after_umount(&ok), "卸载成功才回收目录");
        let failed = ToolRun {
            outcome: ToolOutcome::Failed(1),
            stdout: String::new(),
            stderr: String::new(),
        };
        assert!(!may_remove_after_umount(&failed), "卸载失败必须保留目录");
        let signaled = ToolRun {
            outcome: ToolOutcome::Indeterminate(IndeterminateReason::TimedOut),
            stdout: String::new(),
            stderr: String::new(),
        };
        assert!(
            !may_remove_after_umount(&signaled),
            "被信号终止必须保留目录"
        );
    }

    #[test]
    fn locate_failure_message_lists_the_trusted_dirs() {
        let message = locate_failure_message("e2fsck");
        assert!(message.contains("e2fsck"), "{message}");
        assert!(message.contains("trusted directories"), "{message}");
        for dir in TRUSTED_TOOL_DIRS {
            assert!(message.contains(dir), "{message} 应列出受信目录 {dir}");
        }
    }

    #[test]
    fn a_non_loop_path_is_rejected_as_device() {
        assert!(validate_loop_device("/dev/loop0").is_some());
        assert!(validate_loop_device("/dev/loop12").is_some());
        assert!(validate_loop_device("/dev/sda1").is_none());
        assert!(validate_loop_device("loop0").is_none());
        assert!(validate_loop_device("/dev/loop").is_none());
        assert!(validate_loop_device("/dev/loop0p1").is_none());
        assert!(validate_loop_device("/etc/passwd").is_none());
    }
}
