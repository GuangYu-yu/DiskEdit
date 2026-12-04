//! 结构仪器：依赖方向由 crate 图与可见性共同保证，此处核对 crate 图与平台假设。

use std::process::Command;

mod support;

fn metadata() -> serde_json::Value {
    let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".to_owned());
    let output = Command::new(cargo)
        .args(["metadata", "--no-deps", "--format-version", "1"])
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .output()
        .expect("cargo metadata 应可执行");
    assert!(
        output.status.success(),
        "cargo metadata 失败: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).expect("cargo metadata 输出应为 JSON")
}

#[test]
fn core_does_not_depend_on_the_package_root() {
    let meta = metadata();
    let packages = meta["packages"].as_array().expect("packages 应为数组");
    let core = packages
        .iter()
        .find(|pkg| pkg["name"] == "diskedit-core")
        .expect("工作区应包含 diskedit-core");
    let deps = core["dependencies"]
        .as_array()
        .expect("dependencies 应为数组");
    for dep in deps {
        assert_ne!(
            dep["name"].as_str(),
            Some("DiskEdit"),
            "纯核不得依赖包根: {dep:?}"
        );
        assert_eq!(dep["path"].as_str(), None, "纯核不得依赖路径包: {dep:?}");
    }
}

/// 平台假设按文件归属放行；未列出的路径一律禁止。
///
/// 每一行是 `(路径前缀, 允许的假设类别, 为什么属于该宿主)`。前缀按路径分量匹配，
/// `src/platform/mod.rs` 与 `src/platform/execution.rs`、`src/platform/probe.rs`
/// 不在表中，因此适用全部禁词。新增放行必须同时写明归属理由。
const PLATFORM_ASSUMPTION_OWNERS: &[(&str, &[&str], &str)] = &[
    (
        "src/platform/linux/",
        &[
            "platform::linux",
            "libc",
            "std::os::unix",
            "std::os::linux",
            "std::process::Command",
            "cfg(unix)",
            "errno",
            "/sys/",
            "/proc/",
            "/dev/",
            "/usr/bin",
            "ioctl",
            "BLKPG",
            "BTRFS_IOC",
            "mkfs.",
            "e2fsck",
            "resize2fs",
            "dumpe2fs",
            "tune2fs",
            "ntfsresize",
            "ntfsfix",
            "ntfslabel",
            "fsck.",
            "resize.f2fs",
            "xfs_growfs",
            "xfs_repair",
            "xfs_admin",
            "fatresize",
            "fatlabel",
            "exfatlabel",
            "mkswap",
            "swaplabel",
            "pvresize",
            "mkntfs",
            "losetup",
            "sfdisk",
            "partx",
        ],
        "Linux 后端：系统调用、sysfs/procfs、设备节点与外部工具只在此拼接",
    ),
    (
        "src/platform/mod.rs",
        &["target_os"],
        "平台选择是中立端口模块的唯一条件编译；宿主事实仍在各后端子树",
    ),
    (
        "src/platform/unix/",
        &[
            "libc",
            "std::os::unix",
            "std::process::Command",
            "/dev/",
            "/usr/bin",
            "e2fsck",
            "losetup",
        ],
        "Linux 与 macOS 共享的 POSIX 进程环境、受信目录、loop 设备名与页大小",
    ),
    (
        "src/platform/windows/",
        &[
            "platform::windows",
            "std::os::windows",
            "target_os",
            "errno",
        ],
        "Windows 后端：句柄、卷路径与 Win32 错误只在此出现",
    ),
    (
        "src/platform/macos/",
        &["platform::macos", "std::os::unix", "target_os"],
        "macOS 后端：宿主类型与 Unix 句柄只在此出现",
    ),
];

/// 全树平台假设普查：每个 `.rs` 文件按归属表决定允许项，其余文件适用全部禁词。
#[test]
fn platform_assumptions_stay_within_their_registered_owner() {
    const FORBIDDEN: &[&str] = &[
        "platform::linux",
        "platform::windows",
        "platform::macos",
        "libc",
        "nix",
        "std::os::unix",
        "std::os::linux",
        "std::os::windows",
        "std::process::Command",
        "target_os",
        "cfg(unix)",
        "errno",
        "/sys/",
        "/proc/",
        "/dev/",
        "/usr/bin",
        "ioctl",
        "BLKPG",
        "BTRFS_IOC",
        "mkfs.",
        "e2fsck",
        "resize2fs",
        "dumpe2fs",
        "tune2fs",
        "ntfsresize",
        "ntfsfix",
        "ntfslabel",
        "fsck.",
        "resize.f2fs",
        "xfs_growfs",
        "xfs_repair",
        "xfs_admin",
        "fatresize",
        "fatlabel",
        "exfatlabel",
        "mkswap",
        "swaplabel",
        "pvresize",
        "mkntfs",
        "losetup",
        "sfdisk",
        "partx",
    ];

    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut roots = support::root_src(root);
    roots.push(root.join("crates/core/src"));
    let files =
        support::collect_paths(&roots, &support::WalkOptions::rust_paths()).expect("源码遍历失败");
    assert!(files.len() > 50, "全树普查应覆盖全部产品源码");
    for (prefix, allowed, reason) in PLATFORM_ASSUMPTION_OWNERS {
        assert!(!reason.trim().is_empty(), "{prefix} 的归属理由不得为空");
        for needle in *allowed {
            assert!(
                FORBIDDEN.contains(needle),
                "{prefix} 放行的 `{needle}` 不在禁词表中，登记没有意义"
            );
        }
    }
    let mut violations = Vec::new();
    for file in files {
        let relative = file
            .strip_prefix(root)
            .expect("源码位于仓库根下")
            .to_string_lossy()
            .replace('\\', "/");
        let allowed = PLATFORM_ASSUMPTION_OWNERS
            .iter()
            .find(|(prefix, _, _)| relative.starts_with(prefix))
            .map(|(_, allowed, reason)| (*allowed, *reason));
        let text = std::fs::read_to_string(&file)
            .unwrap_or_else(|error| panic!("读 {} 失败: {error}", file.display()));
        let text = support::comments_only(&text);
        for needle in FORBIDDEN {
            if allowed.is_some_and(|(allowed, _)| allowed.contains(needle)) {
                continue;
            }
            if mentions(&text, needle) {
                let ownership = match allowed {
                    Some((_, reason)) => format!("归属理由不覆盖该假设：{reason}"),
                    None => "该文件没有宿主假设归属登记".to_owned(),
                };
                violations.push(format!("{relative}: `{needle}`（{ownership}）"));
            }
        }
    }
    assert!(
        violations.is_empty(),
        "平台假设越出登记归属：\n{}",
        violations.join("\n")
    );
}

/// 平台选择只许出现在 `src/platform/mod.rs`。
///
/// 条件编译散落各处时，换目录不能降低移植成本；这里把「只在平台层选平台」变成
/// 可静态核对的约束。
#[test]
fn platform_selection_lives_in_the_platform_module_only() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let files = support::collect_paths(
        &support::root_src(root),
        &support::WalkOptions::rust_paths(),
    )
    .expect("源码遍历失败");
    let platform_root = root.join("src/platform");
    for file in files {
        if file.starts_with(&platform_root) {
            continue;
        }
        let text = std::fs::read_to_string(&file)
            .unwrap_or_else(|error| panic!("读 {} 失败: {error}", file.display()));
        for needle in ["target_os =", "target_family =", "windows_subsystem"] {
            assert!(
                !mentions(&text, needle),
                "{} 出现了平台选择 `{needle}`；它只许留在 src/platform/",
                file.display()
            );
        }
    }
}

#[test]
fn guard_detector_matches_identifiers_not_substrings() {
    assert!(mentions("let fd = libc::open(path);", "libc"));
    assert!(mentions("use std::os::unix::fs::FileExt;", "std::os::unix"));
    assert!(mentions("std::fs::read(\"/sys/block\")", "/sys/"));
    assert!(mentions("command: \"partx\"", "partx"));
    assert!(!mentions("Exfatlabel::write", "fatlabel"));
    assert!(!mentions("Repartx", "partx"));
    assert!(!mentions("mkfs_xfs", "mkfs."));
}

/// app 内层依赖只允许 `app::ALLOWED_APP_EDGES` 列出的方向。
///
/// 扫描真实源码而不是文档：新增一个未登记的兄弟模块引用即红。`decide` 的
/// 函数调用另有一道单独的闸，见 [`execute_does_not_call_decide_functions`]。
#[test]
fn app_layer_edges_match_the_declared_dag() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let app = root.join("src/app");
    let allowed = diskedit::app::ALLOWED_APP_EDGES;
    let modules = [
        "cli", "report", "execute", "decide", "observe", "lvm", "recovery",
    ];
    let files = support::collect_paths(
        std::slice::from_ref(&app),
        &support::WalkOptions::rust_paths(),
    )
    .expect("遍历 app 源码失败");
    let mut violations = Vec::new();
    for file in files {
        let relative = file.strip_prefix(&app).expect("app 内文件");
        let Some(caller) = relative.components().next() else {
            continue;
        };
        let caller = caller.as_os_str().to_string_lossy();
        if !modules.contains(&caller.as_ref()) {
            continue;
        }
        let text = std::fs::read_to_string(&file).expect("读取源文件");
        for callee in modules {
            if callee == caller {
                continue;
            }
            let needle = format!("crate::app::{callee}");
            if !mentions(&text, &needle) {
                continue;
            }
            let permitted = allowed
                .iter()
                .find(|(name, _)| *name == caller)
                .is_some_and(|(_, edges)| edges.contains(&callee));
            if !permitted {
                violations.push(format!(
                    "{}: {caller} → {callee} 不在 ALLOWED_APP_EDGES",
                    relative.display()
                ));
            }
        }
    }
    assert!(
        violations.is_empty(),
        "发现未登记的 app 跨层依赖：\n{}",
        violations.join("\n")
    );
}

/// `execute → decide` 只允许类型与计划值；调用判定函数会绕过“判定先铸造、
/// 执行只复核”的边界。这里用调用形态的白名单核对每个命中。
#[test]
fn execute_does_not_call_decide_functions() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let execute = root.join("src/app/execute");
    let files = support::collect_paths(&[execute], &support::WalkOptions::rust_paths())
        .expect("遍历 execute 源码失败");
    let mut violations = Vec::new();
    for file in files {
        if file.file_name().is_some_and(|name| name == "tests.rs") {
            continue;
        }
        let text = std::fs::read_to_string(&file).expect("读取源文件");
        for line in text.lines() {
            let mut from = 0;
            while let Some(offset) = line[from..].find("decide::") {
                let start = from + offset;
                let tail = &line[start + "decide::".len()..];
                let path_len = tail
                    .find(|ch: char| !(ch.is_ascii_alphanumeric() || ch == '_' || ch == ':'))
                    .unwrap_or(tail.len());
                let path = &tail[..path_len];
                let last = path.rsplit("::").next().unwrap_or(path);
                let after = tail[path_len..].trim_start();
                let is_call =
                    after.starts_with('(') && last.starts_with(|ch: char| ch.is_ascii_lowercase());
                if is_call {
                    violations.push(format!("{}: {line}", file.display()));
                }
                from = start + "decide::".len();
            }
        }
    }
    assert!(
        violations.is_empty(),
        "execute 出现白名单之外的 decide 路径（疑似调用判定函数）：\n{}",
        violations.join("\n")
    );
}

/// 以标识符边界查找：`Exfatlabel` 不算出现 `fatlabel`。
fn mentions(text: &str, needle: &str) -> bool {
    let mut from = 0;
    while let Some(offset) = text[from..].find(needle) {
        let start = from + offset;
        let end = start + needle.len();
        let before_ok = text[..start]
            .chars()
            .next_back()
            .is_none_or(|ch| !is_ident(ch));
        let after_ok = if needle.ends_with(|ch: char| is_ident(ch)) {
            text[end..].chars().next().is_none_or(|ch| !is_ident(ch))
        } else {
            true
        };
        if before_ok && after_ok {
            return true;
        }
        from = start + needle.len();
    }
    false
}

fn is_ident(ch: char) -> bool {
    ch.is_ascii_alphanumeric() || ch == '_'
}

/// LVM 的两个写入口只允许在 execute 中调用；查询与选择不在此列。
#[test]
fn lvm_write_entrypoints_are_only_reachable_from_execute() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let app = root.join("src/app");
    let files = support::collect_paths(
        std::slice::from_ref(&app),
        &support::WalkOptions::rust_paths(),
    )
    .expect("遍历 app 失败");
    let mut violations = Vec::new();
    for file in files {
        let text = std::fs::read_to_string(&file).expect("读取源文件");
        let is_definition = file.ends_with("lvm/mod.rs");
        for line in text.lines() {
            if !(line.contains("grow_chain") || line.contains("shrink_pv")) {
                continue;
            }
            if is_definition && line.trim_start().starts_with("pub(crate) fn") {
                continue;
            }
            if file.starts_with(app.join("execute")) && !line.trim_start().starts_with("//!") {
                continue;
            }
            if line.trim_start().starts_with("//") {
                continue;
            }
            violations.push(format!("{}: {line}", file.display()));
        }
    }
    assert!(
        violations.is_empty(),
        "LVM 写入口越界：\n{}",
        violations.join("\n")
    );
}
