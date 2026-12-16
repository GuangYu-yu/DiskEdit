//! Unix 外部程序定位与执行环境。
//!
//! 受信目录、环境白名单与 loop 设备名只在 POSIX 宿主成立；写入区间与卸载后
//! 清理的纯判据留在 `platform::execution`。

use std::ffi::{OsStr, OsString};
use std::path::{Component, Path, PathBuf};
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
/// - `PATH`：工具内部派生辅助程序时按受信路径查找；透传前只保留受信目录。
/// - `LANG` / `LC_ALL`：工具输出的本地化形式；缺失时工具回退默认 locale。
/// - `HOME`：读取用户级工具配置与默认值。
/// - `TMPDIR`：工具需要临时文件时的落点。
pub const ENVIRONMENT_WHITELIST: &[(&str, &str)] = &[
    (
        "PATH",
        "工具内部派生辅助程序时的受信查找路径（只含受信目录）",
    ),
    ("LANG", "工具输出与消息的本地化设置"),
    ("LC_ALL", "覆盖单个类别的本地化设置，优先级高于 LANG"),
    ("HOME", "读取用户级工具配置与默认值"),
    ("TMPDIR", "工具临时文件落点"),
];

/// 过滤父进程 PATH：仅保留规范化后落在受信目录前缀内的条目。
///
/// 每个条目先要求是绝对路径且不含 `.`/`..` 组件（字符串前缀判断会被
/// `/usr/bin/../tmp` 这类路径绕过），再取 `canonicalize`；规范化失败或规范
/// 路径不在受信目录内的条目丢弃，结果只放规范化路径并去重。没有受信条目或
/// 无法拼成路径串时返回 `None`，调用方不向子进程设置 PATH。
pub fn filtered_path(value: &OsStr) -> Option<OsString> {
    let mut trusted: Vec<PathBuf> = Vec::new();
    for directory in std::env::split_paths(value) {
        if !directory.is_absolute() {
            continue;
        }
        let relative_component = directory
            .components()
            .any(|component| matches!(component, Component::ParentDir | Component::CurDir))
            || directory
                .to_string_lossy()
                .split('/')
                .any(|segment| segment == "." || segment == "..");
        if relative_component {
            continue;
        }
        let Ok(canonical) = std::fs::canonicalize(&directory) else {
            continue;
        };
        if is_trusted_tool_dir(&canonical) && !trusted.contains(&canonical) {
            trusted.push(canonical);
        }
    }
    if trusted.is_empty() {
        return None;
    }
    std::env::join_paths(trusted).ok()
}

/// 清空子进程环境，只透传白名单中父进程实际设置的变量。
///
/// `PATH` 只保留父值中规范化后落在 [`TRUSTED_TOOL_DIRS`] 内的目录；过滤后为空时不设置
/// `PATH`，子进程按系统默认查找路径解析内部辅助程序。`LD_PRELOAD`/
/// `LD_LIBRARY_PATH`/`LD_AUDIT`/`LD_DEBUG`/`IFS` 等注入面不在白名单内，子进程
/// 不得看到父进程里的这类设置。
pub fn lock_environment(command: &mut Command) {
    command.env_clear();
    for (variable, _purpose) in ENVIRONMENT_WHITELIST {
        let Some(value) = std::env::var_os(variable) else {
            continue;
        };
        if *variable == "PATH" {
            if let Some(filtered) = filtered_path(&value) {
                command.env(variable, filtered);
            }
            continue;
        }
        command.env(variable, value);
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

    static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    struct PathGuard(Option<OsString>);

    impl Drop for PathGuard {
        fn drop(&mut self) {
            match &self.0 {
                Some(value) => unsafe { std::env::set_var("PATH", value) },
                None => unsafe { std::env::remove_var("PATH") },
            }
        }
    }

    fn canonical(path: &str) -> PathBuf {
        std::fs::canonicalize(path).expect("受信目录应存在")
    }

    #[test]
    fn lock_environment_filters_path_to_trusted_directories() {
        let _serial = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
        let _guard = PathGuard(std::env::var_os("PATH"));
        const INPUT: &str = "/tmp:/usr/bin:relative/bin:/usr/bin.evil:/bin";
        unsafe {
            std::env::set_var("PATH", INPUT);
        }
        let expected = filtered_path(OsStr::new(INPUT)).expect("应保留受信目录");
        let mut command = Command::new("/usr/bin/env");
        lock_environment(&mut command);

        let configured = command
            .get_envs()
            .find(|(name, _)| *name == "PATH")
            .and_then(|(_, value)| value)
            .map(OsStr::to_os_string);
        assert_eq!(
            configured,
            Some(expected.clone()),
            "子进程 PATH 只保留父环境里的受信目录"
        );
        let output = command.output().expect("运行 /usr/bin/env");
        let stdout = String::from_utf8_lossy(&output.stdout);
        let path_line = stdout
            .lines()
            .find(|line| line.starts_with("PATH="))
            .expect("子进程环境应输出 PATH");
        assert_eq!(
            path_line,
            format!("PATH={}", expected.to_string_lossy()),
            "子进程看到的 PATH 应与过滤结果一致"
        );
        let entries: Vec<PathBuf> = std::env::split_paths(&expected).collect();
        assert!(entries.contains(&canonical("/usr/bin")), "{entries:?}");
        for entry in &entries {
            assert!(is_trusted_tool_dir(entry), "非受信目录混入: {entry:?}");
        }
        for filtered in ["/tmp", "/usr/bin.evil", "relative/bin"] {
            assert!(
                !path_line.contains(filtered),
                "子进程 PATH 不得保留 {filtered}: {path_line}"
            );
        }
    }

    #[test]
    fn filtered_path_keeps_only_trusted_directories() {
        let kept = filtered_path(OsStr::new("/tmp:/usr/bin:relative/bin:/usr/bin.evil:/bin"))
            .expect("应保留受信目录");
        let entries: Vec<PathBuf> = std::env::split_paths(&kept).collect();
        assert!(
            entries.contains(&canonical("/usr/bin")),
            "受信规范目录必须保留: {entries:?}"
        );
        for entry in &entries {
            assert!(entry.is_absolute(), "{entry:?}");
            assert_eq!(
                entry,
                &std::fs::canonicalize(entry).expect("结果本身应可规范化"),
                "结果只能包含规范路径: {entries:?}"
            );
            assert!(is_trusted_tool_dir(entry), "{entry:?}");
        }
        for forbidden in ["/tmp", "/usr/bin.evil", "relative/bin"] {
            assert!(
                !entries.iter().any(|entry| entry == Path::new(forbidden)),
                "不得保留 {forbidden}: {entries:?}"
            );
        }

        let kept = filtered_path(OsStr::new("/sbin:/usr/local/sbin:/usr/sbin"))
            .expect("标准受信目录应保留");
        let entries: Vec<PathBuf> = std::env::split_paths(&kept).collect();
        assert!(entries.contains(&canonical("/usr/sbin")), "{entries:?}");
        for entry in &entries {
            assert!(is_trusted_tool_dir(entry), "{entry:?}");
        }

        assert_eq!(
            filtered_path(OsStr::new("/tmp:/opt/bin:relative/bin")),
            None
        );
        assert_eq!(filtered_path(OsStr::new("")), None);
    }

    #[test]
    fn filtered_path_rejects_parent_and_current_directory_components() {
        let usr_bin = canonical("/usr/bin");
        for input in [
            "/usr/bin/../tmp:/usr/bin",
            "/usr/bin//../tmp:/usr/bin",
            "/usr/local/bin/../../tmp:/usr/bin",
            "/usr/bin/./../tmp:/usr/bin",
            "/usr/bin/.:/usr/bin",
        ] {
            let kept = filtered_path(OsStr::new(input))
                .unwrap_or_else(|| panic!("应保留受信目录: {input}"));
            let text = kept.to_string_lossy().into_owned();
            assert!(!text.contains(".."), "{input}: {text}");
            assert!(!text.contains("/tmp"), "{input}: {text}");
            assert!(!text.contains("/usr/bin/."), "{input}: {text}");
            let entries: Vec<PathBuf> = std::env::split_paths(&kept).collect();
            assert!(entries.contains(&usr_bin), "{input}: {entries:?}");
            for entry in &entries {
                assert!(is_trusted_tool_dir(entry), "{input}: {entry:?}");
                assert_eq!(
                    entry,
                    &std::fs::canonicalize(entry).expect("结果已规范化"),
                    "{input}: {entries:?}"
                );
            }
        }
        assert_eq!(filtered_path(OsStr::new("/usr/bin/../tmp")), None);
    }

    #[test]
    fn lock_environment_omits_path_when_no_parent_entry_is_trusted() {
        let _serial = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
        let _guard = PathGuard(std::env::var_os("PATH"));
        unsafe {
            std::env::set_var("PATH", "/tmp:/opt/bin:relative/bin");
        }
        let mut command = Command::new("/usr/bin/env");
        lock_environment(&mut command);

        let configured = command
            .get_envs()
            .find(|(name, _)| *name == "PATH")
            .and_then(|(_, value)| value);
        assert_eq!(configured, None, "没有受信目录时不向子进程设置 PATH");
    }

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
