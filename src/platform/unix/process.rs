//! Unix 外部程序定位与执行环境。
//!
//! 受信目录、环境白名单与 loop 设备名只在 POSIX 宿主成立；写入区间与卸载后
//! 清理的纯判据留在 `platform::execution`。

use std::path::{Path, PathBuf};
use std::process::Command;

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

/// 工具定位失败的诊断文案：列出受信目录清单，让人一眼看出工具不在受信目录里，
/// 而不是 PATH 上随便某个位置。
pub fn locate_failure_message(name: &str) -> String {
    let dirs = TRUSTED_TOOL_DIRS.join(", ");
    format!("cannot locate {name} in trusted directories ({dirs})")
}

#[cfg(test)]
mod tests {
    use super::*;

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
