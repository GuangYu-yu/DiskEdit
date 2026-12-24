//! Unix 外部程序定位与执行环境。
//!
//! 受信目录、环境白名单与 loop 设备名只在 POSIX 宿主成立；写入区间与卸载后
//! 清理的纯判据留在 `platform::execution`。

use std::ffi::{OsStr, OsString};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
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

/// 路径必须是绝对路径且不含 `.`/`..` 分量；规范化前先把可穿越形态挡掉。
fn has_plain_absolute_form(path: &Path) -> bool {
    path.is_absolute()
        && !path
            .components()
            .any(|component| matches!(component, Component::ParentDir | Component::CurDir))
        && !path
            .as_os_str()
            .as_bytes()
            .split(|byte| *byte == b'/')
            .any(|segment| segment == b"." || segment == b"..")
}

/// 解析受信工具目录：绝对无 `.`/`..` 分量，规范化后落在受信根（同样规范化后）
/// 的目录边界内，返回不含链接与遍历分量的规范目录路径；不满足时返回 `None`。
pub fn canonical_trusted_dir(directory: &Path) -> Option<PathBuf> {
    if !has_plain_absolute_form(directory) {
        return None;
    }
    let canonical = std::fs::canonicalize(directory).ok()?;
    let inside_trusted = TRUSTED_TOOL_DIRS.iter().any(|root| {
        std::fs::canonicalize(root)
            .ok()
            .is_some_and(|root_canonical| canonical.starts_with(root_canonical))
    });
    if !inside_trusted {
        return None;
    }
    let metadata = std::fs::metadata(&canonical).ok()?;
    metadata.is_dir().then_some(canonical)
}

/// 目录是否为受信工具目录；以 `canonical_trusted_dir` 为唯一判据。
pub fn is_trusted_tool_dir(directory: &Path) -> bool {
    canonical_trusted_dir(directory).is_some()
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

/// 过滤父进程 PATH：仅保留经 `canonical_trusted_dir` 判定的受信规范目录。
///
/// 非绝对路径、含 `.`/`..` 分量或规范化后不在受信根边界内的条目一律丢弃；
/// 结果只放规范化路径并去重。没有受信条目或无法拼成路径串时返回 `None`，
/// 调用方不向子进程设置 PATH。
pub fn filtered_path(value: &OsStr) -> Option<OsString> {
    let mut trusted: Vec<PathBuf> = Vec::new();
    for directory in std::env::split_paths(value) {
        if let Some(canonical) = canonical_trusted_dir(&directory)
            && !trusted.contains(&canonical)
        {
            trusted.push(canonical);
        }
    }
    if trusted.is_empty() {
        return None;
    }
    std::env::join_paths(trusted).ok()
}

/// 校验候选工具路径并返回规范化父目录加原文件名的可执行路径。
///
/// 父目录必须经 [`canonical_trusted_dir`] 落在受信目录内；候选文件本身经符号链接
/// 解析后落点也必须在受信目录内，且是普通文件并带执行位。返回值保留原候选文件名
/// （如 `pvs` 多调用链接名），而父目录已规范化、不含 `..` 与符号链接。
pub fn trusted_executable(candidate: &Path) -> Option<PathBuf> {
    let file_name = candidate.file_name()?;
    let canonical_parent = canonical_trusted_dir(candidate.parent()?)?;
    let result = canonical_parent.join(file_name);
    let resolved = std::fs::canonicalize(&result).ok()?;
    let resolved_parent = resolved.parent()?;
    if !is_trusted_tool_dir(resolved_parent) {
        return None;
    }
    let metadata = std::fs::metadata(&resolved).ok()?;
    (metadata.is_file() && metadata.permissions().mode() & 0o111 != 0).then_some(result)
}

/// 在给定 PATH 中按受信目录判据查找工具 `name`；返回规范化父目录下的候选路径。
pub fn locate_in_paths(paths: &OsStr, name: &str) -> Option<PathBuf> {
    let name_path = Path::new(name);
    if name.is_empty()
        || name == "."
        || name == ".."
        || name_path.file_name() != Some(OsStr::new(name))
    {
        return None;
    }
    for directory in std::env::split_paths(paths) {
        if let Some(executable) = trusted_executable(&directory.join(name)) {
            return Some(executable);
        }
    }
    None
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
pub(crate) static PATH_ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[cfg(test)]
mod tests {
    use super::*;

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
        let _serial = PATH_ENV_LOCK
            .lock()
            .unwrap_or_else(|error| error.into_inner());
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
        let _serial = PATH_ENV_LOCK
            .lock()
            .unwrap_or_else(|error| error.into_inner());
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
        let local_sbin = Path::new("/usr/local/sbin");
        assert_eq!(is_trusted_tool_dir(local_sbin), local_sbin.is_dir());
        assert!(!is_trusted_tool_dir(Path::new("./bin")));
        assert!(!is_trusted_tool_dir(Path::new("/opt/bin")));
        assert!(!is_trusted_tool_dir(Path::new("/tmp")));
        assert!(!is_trusted_tool_dir(Path::new("bin")));
        assert!(!is_trusted_tool_dir(Path::new("/usr")));
    }

    #[test]
    fn trusted_tool_dir_rejects_parent_and_current_components() {
        for path in [
            "/usr/bin/../../tmp/escape",
            "/usr/local/bin/../../tmp/escape",
            "/usr/bin/./../sbin",
            "/bin/../lib",
        ] {
            assert!(
                !is_trusted_tool_dir(Path::new(path)),
                "含 .. 或 . 分量的目录不得判为受信工具目录：{path}"
            );
        }
        assert_eq!(
            filtered_path(OsStr::new("/usr/bin/../../tmp/escape")),
            None,
            "只含 .. 穿越条目的 PATH 不得产出受信 PATH"
        );
    }

    #[test]
    fn canonical_trusted_dir_canonicalizes_root_aliases_and_rejects_non_dirs() {
        assert_eq!(
            canonical_trusted_dir(Path::new("/bin")),
            Some(std::fs::canonicalize("/bin").expect("/bin 可规范化"))
        );
        assert_eq!(canonical_trusted_dir(Path::new("/usr")), None);
        assert_eq!(canonical_trusted_dir(Path::new("/usr/bin/true")), None);
        assert_eq!(canonical_trusted_dir(Path::new("/usr/bin/.")), None);
        assert_eq!(canonical_trusted_dir(Path::new("/usr/bin//../tmp")), None);
    }

    #[test]
    fn trusted_executable_keeps_name_and_canonicalizes_parent() {
        let expected_echo = canonical_trusted_dir(Path::new("/bin"))
            .expect("/bin 受信")
            .join("echo");
        let canon_p = canonical_trusted_dir(Path::new("/bin/echo").parent().unwrap());
        assert!(canon_p.is_some(), "step1 canon_parent None: {:?}", canonical_trusted_dir(Path::new("/bin/echo").parent().unwrap()));
        let joined = canon_p.unwrap().join("echo");
        let res = std::fs::canonicalize(&joined);
        assert!(res.is_ok(), "step2 canonicalize failed for {joined:?}: {res:?}");
        let res = res.unwrap();
        let rp_trusted = is_trusted_tool_dir(res.parent().unwrap());
        assert!(rp_trusted, "step3 resolved_parent not trusted: resolved={res:?} rp={:?}", res.parent());
        let m = std::fs::metadata(&res).unwrap();
        assert!(m.is_file() && m.permissions().mode() & 0o111 != 0, "step4 not executable: mode={:o} is_file={}", m.permissions().mode(), m.is_file());
        let got = trusted_executable(Path::new("/bin/echo")).expect("all substeps passed yet trusted_executable returned None");
        assert_eq!(got, expected_echo);
        assert_eq!(got.file_name(), Some(OsStr::new("echo")));
        assert!(!got.components().any(|c| c == Component::ParentDir));

        // 符号链接别名目录作父目录时返回规范化后的真实受信目录，而非链接别名。
        let root =
            std::env::temp_dir().join(format!("diskedit-tool-parent-{}", std::process::id()));
        drop(std::fs::remove_dir_all(&root));
        std::fs::create_dir_all(&root).expect("临时目录可建");
        let alias = root.join("trusted-link");
        std::os::unix::fs::symlink("/bin", &alias).expect("建立指向 /bin 的链接");
        let via_alias = alias.join("echo");
        let found = trusted_executable(&via_alias).expect("指向受信目录的别名父目录解析后可用");
        assert_eq!(
            found.parent(),
            canonical_trusted_dir(Path::new("/bin")).as_deref()
        );
        assert_eq!(found.file_name(), Some(OsStr::new("echo")));

        for bad in [
            "/usr/bin/../../tmp/escape",
            "/usr/bin/no-such-tool",
            "bin/echo",
            "/usr/bin",
        ] {
            assert!(
                trusted_executable(Path::new(bad)).is_none(),
                "{bad} 必须被拒"
            );
        }

        // 不受信目录里的链接即便指向 /bin/echo 也拒绝（父目录不受信）。
        let outside = root.join("escape-tool");
        std::os::unix::fs::symlink("/bin/echo", &outside).expect("建外指链接");
        assert!(trusted_executable(&outside).is_none());
        std::fs::remove_dir_all(&root).expect("清理临时目录");
    }

    #[test]
    fn locate_in_paths_skips_traversal_and_preserves_multicall_name() {
        let paths = OsStr::new("/bin/../../tmp/escape:/tmp:relative:/bin");
        let found = locate_in_paths(paths, "echo").expect("受信 /bin 中应找到 echo");
        assert_eq!(
            found,
            canonical_trusted_dir(Path::new("/bin"))
                .expect("/bin 受信")
                .join("echo")
        );
        assert_eq!(found.file_name(), Some(OsStr::new("echo")));
        assert_eq!(
            locate_in_paths(OsStr::new("/bin/../../tmp/escape:/tmp"), "echo"),
            None
        );
        assert_eq!(locate_in_paths(OsStr::new("/bin"), "../bin/echo"), None);
        assert_eq!(locate_in_paths(OsStr::new("/bin"), "subdir/echo"), None);

        let multi =
            locate_in_paths(OsStr::new("/bin:/usr/bin"), "sh").expect("sh 必在 /bin 或 /usr/bin");
        assert_eq!(multi.file_name(), Some(OsStr::new("sh")));
        let parent = multi.parent().expect("有父目录");
        assert_eq!(Some(parent.to_path_buf()), canonical_trusted_dir(parent));
        assert!(is_trusted_tool_dir(parent));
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
