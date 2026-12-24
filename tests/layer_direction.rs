//! 结构仪器：依赖方向由 crate 图与可见性共同保证，此处核对 crate 图与平台假设。

use std::collections::{BTreeSet, HashMap};

use syn::visit::Visit;
use syn::{ItemUse, Path, UseTree};

mod support;

const APP_MOD_RS: &str = "src/app/mod.rs";

fn metadata() -> serde_json::Value {
    let output = support::process::cargo("layer-direction-metadata")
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
        "crates/core/src/policy/procfs.rs",
        &["/proc/"],
        "procfs 权限与命名空间纯判据模块：错误提示指明无法打开的 procfs 命名空间文件，自身不做文件或系统调用",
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
        let text = support::comments_only(&support::production_source(&file, &text));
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
fn platform_projection_removes_test_literals_but_keeps_production_ones() {
    let source = concat!(
        "const DEVICE: &str = \"/dev/sda\";\n",
        "#[cfg(test)]\n",
        "mod tests { const TEST_DEVICE: &str = \"/dev/sdb\"; }\n",
    );
    let production = support::comments_only(&support::non_test_code(source));
    assert!(mentions(&production, "/dev/"));
    assert!(
        !production.contains("sdb"),
        "测试字面量必须随 cfg(test) 移除"
    );

    let test_only = "#[cfg(test)] mod tests { const PROC: &str = \"/proc/mounts\"; }";
    let production = support::comments_only(&support::non_test_code(test_only));
    assert!(!mentions(&production, "/proc/"));
}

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
fn super_paths_are_resolved_from_the_files_module() {
    let execute_lvm = vec!["execute".to_owned(), "lvm".to_owned()];
    assert_eq!(
        app_module_of_path(
            &syn::parse_str("super::lvm::LvmError").unwrap(),
            &execute_lvm
        ),
        Some("execute".to_owned())
    );
    assert_eq!(
        app_module_of_path(
            &syn::parse_str("super::super::lvm::LvmError").unwrap(),
            &execute_lvm
        ),
        Some("lvm".to_owned())
    );
    assert_eq!(
        app_module_of_path(
            &syn::parse_str("super::super::decide::Step").unwrap(),
            &execute_lvm
        ),
        Some("decide".to_owned())
    );
    assert_eq!(
        app_module_of_path(
            &syn::parse_str("crate::app::observe::Request").unwrap(),
            &execute_lvm
        ),
        Some("observe".to_owned())
    );
}

#[test]
fn decide_call_guard_covers_imports_aliases_and_super_paths() {
    for source in [
        "use crate::app::decide::admission::release::admit;\nfn f() { admit(); }",
        "use crate::app::decide::admission::release::admit as gate;\nfn f() { gate(); }",
        "fn f() { super::super::decide::admission::release::admit(); }",
        "fn f() { crate::app::decide::admission::release::admit(); }",
    ] {
        assert_eq!(decide_calls(source).len(), 1, "应识别判定调用：{source}");
    }
    for source in [
        "use crate::app::decide::{ConfirmedPlan, Step};\nfn f(p: &ConfirmedPlan) { let _ = Step::new(); }",
        "fn f() { let _ = crate::app::decide::PropertyValue::Text(String::new()); }",
    ] {
        assert!(
            decide_calls(source).is_empty(),
            "类型构造不应误报：{source}"
        );
    }
}

#[test]
fn dependency_projection_keeps_real_edges_and_drops_test_only_edges() {
    let source = concat!(
        "use crate::app::observe::Request;\n",
        "fn production(_: Request) {}\n",
        "#[cfg(test)]\n",
        "mod tests { use crate::app::report::Report; }\n",
    );
    let production = support::non_test_code(source);
    let syntax = syn::parse_file(&production).expect("生产投影可解析");
    let mut deps = AppDependencies::new(vec!["report".to_owned(), "exit".to_owned()]);
    deps.visit_file(&syntax);
    assert!(deps.modules.contains_key("observe"));
    assert!(!deps.modules.contains_key("report"));
}

#[test]
fn decide_call_guard_still_sees_production_after_removing_test_modules() {
    let source = concat!(
        "fn production_call() { crate::app::decide::admission::release::admit(); }\n",
        "#[cfg(test)]\n",
        "mod tests {\n",
        "fn helper() { crate::app::decide::confirm(); }\n",
        "}\n",
    );
    let production = support::non_test_code(source);
    assert_eq!(decide_calls(&production).len(), 1);
    assert!(
        decide_calls(source).len() >= 2,
        "原始样本应同时含测试与生产调用"
    );

    let test_only = "#[cfg(test)] mod tests { fn helper() { crate::app::decide::confirm(); } }";
    assert!(decide_calls(&support::non_test_code(test_only)).is_empty());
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

#[derive(Debug, Eq, PartialEq)]
struct AppModuleInventory {
    /// 所有顶层声明，包括仅测试模块；caller 对账不能漏掉它们。
    all: BTreeSet<String>,
    /// 参与生产依赖 DAG 的顶层模块。
    production: BTreeSet<String>,
    /// `#[cfg(test)]` 声明的顶层模块；其文件内容不进入生产依赖检查。
    test_only: BTreeSet<String>,
}

/// 从 `app/mod.rs` 读取实际声明的顶层模块，避免静态名单漏登记后跳过整个目录。
fn app_module_inventory(source: &str) -> AppModuleInventory {
    let syntax = syn::parse_file(source).expect("src/app/mod.rs 应可解析");
    let mut inventory = AppModuleInventory {
        all: BTreeSet::new(),
        production: BTreeSet::new(),
        test_only: BTreeSet::new(),
    };
    for item in syntax.items {
        let syn::Item::Mod(module) = item else {
            continue;
        };
        let name = module.ident.to_string();
        let test_only = module.attrs.iter().any(|attr| {
            attr.path().is_ident("cfg")
                && attr.parse_args::<syn::Ident>().is_ok_and(|id| id == "test")
        });
        inventory.all.insert(name.clone());
        if test_only {
            inventory.test_only.insert(name);
        } else {
            inventory.production.insert(name);
        }
    }
    inventory
}

/// 单个文件的层间差集；`caller` 不在实际模块全集或 DAG 中时直接报红。
fn app_file_violations(
    relative: &std::path::Path,
    caller: &str,
    dependencies: &AppDependencies,
    allowed: &[(&str, &[&str])],
    app_modules: &AppModuleInventory,
) -> Vec<String> {
    let mut violations = Vec::new();
    let display = relative.display();
    if !app_modules.all.contains(caller) {
        violations.push(format!(
            "{display}: caller `{caller}` 未在 src/app/mod.rs 登记"
        ));
        return violations;
    }
    if app_modules.test_only.contains(caller) {
        return violations;
    }
    let Some((_, permitted_edges)) = allowed.iter().find(|(name, _)| *name == caller) else {
        violations.push(format!(
            "{display}: caller `{caller}` 未登记 ALLOWED_APP_EDGES"
        ));
        return violations;
    };
    for (callee, reexport) in &dependencies.modules {
        if callee == caller {
            continue;
        }
        if *reexport {
            violations.push(format!("{display}: 不得跨层 re-export {callee}"));
        }
        if !permitted_edges.contains(&callee.as_str()) {
            violations.push(format!(
                "{display}: {caller} → {callee} 不在 ALLOWED_APP_EDGES"
            ));
        }
    }
    for (callee, use_path) in &dependencies.globs {
        if callee == caller && callee != "<app>" {
            continue;
        }
        violations.push(format!(
            "{display}: 生产代码不得用跨层 glob 导入 `{use_path}::*`（{caller} → {callee}）"
        ));
    }
    violations
}

/// app 内层依赖只允许 `app::ALLOWED_APP_EDGES` 列出的方向。
///
/// 语法树解析显式 use、类型/表达式路径、别名与 use glob；`super` 路径按文件模块
/// 层级归一。跨层 `pub use` 与生产代码中的跨层 glob 一律禁止，即使 DAG 允许该方向。
/// 不展开 glob 的可见符号，也不检查宏生成路径或函数内声明的局部模块别名。
#[test]
fn app_layer_edges_match_the_declared_dag() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let app = root.join("src/app");
    let allowed = diskedit::app::ALLOWED_APP_EDGES;
    let app_modules = app_module_inventory(
        &std::fs::read_to_string(root.join(APP_MOD_RS)).expect("读取 app/mod.rs"),
    );
    let allowed_modules: BTreeSet<&str> = allowed.iter().map(|(name, _)| *name).collect();
    let declared: BTreeSet<&str> = app_modules.production.iter().map(String::as_str).collect();
    assert_eq!(
        allowed_modules, declared,
        "src/app/mod.rs 的顶层模块与 ALLOWED_APP_EDGES 必须逐一对账"
    );

    let files = support::collect_paths(
        std::slice::from_ref(&app),
        &support::WalkOptions::rust_paths(),
    )
    .expect("遍历 app 源码失败");
    let mut violations = Vec::new();
    for file in files {
        let relative = file.strip_prefix(&app).expect("app 内文件");
        if relative == std::path::Path::new("mod.rs") {
            continue;
        }
        let module_path = file_module(relative);
        let caller = module_path
            .first()
            .unwrap_or_else(|| panic!("{} 没有可对账的顶层模块", relative.display()))
            .clone();
        let original = std::fs::read_to_string(&file).expect("读取源文件");
        let source = support::production_source(&file, &original);
        let syntax = syn::parse_file(&source)
            .unwrap_or_else(|error| panic!("{} 不是合法 Rust：{error}", file.display()));
        let mut deps = AppDependencies::new(module_path);
        deps.visit_file(&syntax);
        for mut violation in app_file_violations(relative, &caller, &deps, allowed, &app_modules) {
            if violation.contains("glob") {
                let line = deps
                    .globs
                    .iter()
                    .find_map(|(_, path)| glob_source_line(&original, path));
                if let Some(line) = line {
                    violation = violation.replacen(
                        &format!("{}:", relative.display()),
                        &format!("{}:{line}:", relative.display()),
                        1,
                    );
                }
            }
            violations.push(violation);
        }
    }
    assert!(
        violations.is_empty(),
        "发现未登记的 app 跨层依赖：\n{}",
        violations.join("\n")
    );
}

/// 在未裁剪的原文件里定位 glob；生产投影可能删掉测试行，不能直接用投影行号。
fn glob_source_line(original: &str, use_path: &str) -> Option<usize> {
    let code = support::code_only(original);
    let last = use_path.rsplit("::").next()?;
    code.lines().enumerate().find_map(|(index, line)| {
        let trimmed = line.trim();
        let prefix = trimmed
            .strip_prefix("use ")
            .or_else(|| trimmed.strip_prefix("pub use "))?;
        let tree = prefix.strip_suffix(';')?.trim();
        let tree = tree.strip_suffix("::*")?;
        let matches = tree == use_path
            || tree
                .strip_prefix("crate::")
                .is_some_and(|tail| tail == use_path)
            || (use_path.starts_with("super") && mentions(line, last));
        matches.then_some(index + 1)
    })
}

#[test]
fn app_module_reconciliation_rejects_an_extra_caller_and_keeps_test_modules() {
    let modules = app_module_inventory(concat!(
        "pub mod cli;\n",
        "pub mod decide;\n",
        "#[cfg(test)]\nmod tests;\n",
        "mod inline { pub fn kept() {} }\n",
    ));
    assert_eq!(
        modules,
        AppModuleInventory {
            all: BTreeSet::from([
                "cli".to_owned(),
                "decide".to_owned(),
                "tests".to_owned(),
                "inline".to_owned(),
            ]),
            production: BTreeSet::from([
                "cli".to_owned(),
                "decide".to_owned(),
                "inline".to_owned(),
            ]),
            test_only: BTreeSet::from(["tests".to_owned()]),
        }
    );
    let deps = AppDependencies::new(vec!["future".to_owned()]);
    let allowed = [("cli", &[][..])];
    let violations = app_file_violations(
        std::path::Path::new("future/mod.rs"),
        "future",
        &deps,
        &allowed,
        &modules,
    );
    assert!(
        violations
            .iter()
            .any(|violation| violation.contains("未在 src/app/mod.rs 登记")),
        "额外 caller 必须拒侧，不能 continue：{violations:?}"
    );

    let test_deps = AppDependencies::new(vec!["tests".to_owned()]);
    assert!(
        app_file_violations(
            std::path::Path::new("tests.rs"),
            "tests",
            &test_deps,
            &allowed,
            &modules,
        )
        .is_empty(),
        "顶层 cfg(test) 模块不要求生产 DAG 条目"
    );
}

#[test]
fn production_cross_layer_globs_are_rejected_in_every_app_layer() {
    let modules = AppModuleInventory {
        all: BTreeSet::from([
            "cli".to_owned(),
            "observe".to_owned(),
            "decide".to_owned(),
            "report".to_owned(),
            "execute".to_owned(),
        ]),
        production: BTreeSet::new(),
        test_only: BTreeSet::new(),
    };
    let allowed = [
        ("cli", &["observe", "decide", "report", "execute"][..]),
        ("observe", &["decide"][..]),
        ("decide", &["report"][..]),
        ("report", &["execute"][..]),
        ("execute", &["decide"][..]),
    ];
    for (caller, current, source, callee) in [
        (
            "observe",
            vec!["observe".to_owned()],
            "use crate::app::decide::*;",
            "decide",
        ),
        (
            "decide",
            vec!["decide".to_owned(), "plan".to_owned()],
            "use super::super::report::*;",
            "report",
        ),
        (
            "report",
            vec!["report".to_owned()],
            "use crate::app::execute::*;",
            "execute",
        ),
        (
            "cli",
            vec!["cli".to_owned()],
            "use crate::app::observe::*;",
            "observe",
        ),
        (
            "execute",
            vec!["execute".to_owned()],
            "use crate::app::decide::*;",
            "decide",
        ),
    ] {
        let syntax = syn::parse_file(source).expect("合成 use 可解析");
        let mut deps = AppDependencies::new(current);
        deps.visit_file(&syntax);
        let violations = app_file_violations(
            std::path::Path::new("synthetic.rs"),
            caller,
            &deps,
            &allowed,
            &modules,
        );
        assert!(
            violations
                .iter()
                .any(|violation| { violation.contains("glob") && violation.contains(callee) }),
            "{caller} 的跨层 glob 必须被拒绝：{violations:?}"
        );
    }

    for (caller, current, source) in [
        ("observe", vec!["observe".to_owned()], "use crate::app::*;"),
        (
            "decide",
            vec!["decide".to_owned(), "plan".to_owned()],
            "use super::super::*;",
        ),
    ] {
        let syntax = syn::parse_file(source).expect("合成 app 根 glob 可解析");
        let mut deps = AppDependencies::new(current);
        deps.visit_file(&syntax);
        let violations = app_file_violations(
            std::path::Path::new("synthetic-root-glob.rs"),
            caller,
            &deps,
            &allowed,
            &modules,
        );
        assert!(
            violations
                .iter()
                .any(|violation| violation.contains("glob") && violation.contains("<app>")),
            "指向 app 根的 glob 也必须拒绝：{violations:?}"
        );
    }

    let test_only = concat!(
        "#[cfg(test)]\n",
        "mod tests { use super::*; use crate::app::decide::*; }\n"
    );
    let production = support::non_test_code(test_only);
    let syntax = syn::parse_file(&production).expect("测试模块裁剪后仍可解析");
    let mut deps = AppDependencies::new(vec!["observe".to_owned()]);
    deps.visit_file(&syntax);
    assert!(deps.globs.is_empty(), "测试模块内 glob 应豁免");

    let same_layer = "mod child { use super::*; }";
    let syntax = syn::parse_file(same_layer).expect("同层 glob 可解析");
    let mut deps = AppDependencies::new(vec!["observe".to_owned(), "records".to_owned()]);
    deps.visit_file(&syntax);
    let violations = app_file_violations(
        std::path::Path::new("observe/records.rs"),
        "observe",
        &deps,
        &allowed,
        &modules,
    );
    assert!(
        !violations
            .iter()
            .any(|violation| violation.contains("glob")),
        "同层 super::* 不是跨层依赖：{violations:?}"
    );
}

/// `execute → decide` 只允许类型与计划值，不允许调用判定函数。
///
/// 先收集 execute 内所有指向 decide 的导入及其别名，再把调用表达式的路径解析到
/// 这些导入；直接全路径调用、`use decide::admit` 后调用、别名调用都在检查范围内。
/// 类型位置的 `ConfirmedPlan` 与结构体构造不算函数调用。
#[test]
fn execute_does_not_call_decide_functions() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let execute = root.join("src/app/execute");
    let files = support::collect_paths(&[execute], &support::WalkOptions::rust_paths())
        .expect("遍历 execute 源码失败");
    let mut violations = Vec::new();
    for file in files {
        let source = std::fs::read_to_string(&file).expect("读取源文件");
        let source = support::production_source(&file, &source);
        for call in decide_calls(&source) {
            violations.push(format!("{}: {call}", file.display()));
        }
    }
    assert!(
        violations.is_empty(),
        "execute 不得调用 decide 函数：\n{}",
        violations.join("\n")
    );
}

struct AppDependencies {
    /// 当前文件相对 `app` 的模块路径；`mod.rs` 不增加模块段。
    current: Vec<String>,
    /// 被引用的顶层模块，以及该引用是否为 `pub use`。
    modules: HashMap<String, bool>,
    /// 未展开的 use glob：(顶层模块, 完整路径文本)。
    globs: Vec<(String, String)>,
}

impl AppDependencies {
    fn new(current: Vec<String>) -> Self {
        Self {
            current,
            modules: HashMap::new(),
            globs: Vec::new(),
        }
    }

    fn record_module(&mut self, module: String, reexport: bool) {
        *self.modules.entry(module).or_insert(false) |= reexport;
    }
}

impl<'ast> Visit<'ast> for AppDependencies {
    fn visit_item_use(&mut self, item: &'ast ItemUse) {
        let reexport = matches!(item.vis, syn::Visibility::Public(_));
        collect_use_paths(item, &mut |path, _local| {
            if let Some(module) = app_module_of_path(path, &self.current) {
                self.record_module(module, reexport);
            }
        });
        collect_use_globs(&item.tree, &mut |path| {
            let Some(path) = path else { return };
            let Some(resolved) = resolved_app_path(path, &self.current) else {
                return;
            };
            let scope = resolved
                .first()
                .cloned()
                .unwrap_or_else(|| "<app>".to_owned());
            self.globs.push((scope, quote_path(path)));
        });
        syn::visit::visit_item_use(self, item);
    }

    fn visit_type_path(&mut self, path: &'ast syn::TypePath) {
        self.record_path(&path.path, false);
        syn::visit::visit_type_path(self, path);
    }

    fn visit_expr_path(&mut self, path: &'ast syn::ExprPath) {
        self.record_path(&path.path, false);
        syn::visit::visit_expr_path(self, path);
    }
}

impl AppDependencies {
    fn record_path(&mut self, path: &Path, reexport: bool) {
        if let Some(module) = app_module_of_path(path, &self.current) {
            self.record_module(module, reexport);
        }
    }
}

/// 文件相对 `app` 的模块路径。`foo.rs` 与 `foo/mod.rs` 都属于 `foo` 模块；
/// `foo/bar.rs` 属于 `foo::bar`。
fn file_module(relative: &std::path::Path) -> Vec<String> {
    let mut parts: Vec<String> = relative
        .components()
        .filter_map(|component| {
            let std::path::Component::Normal(name) = component else {
                return None;
            };
            Some(name.to_string_lossy().into_owned())
        })
        .collect();
    if parts.last().is_some_and(|name| name == "mod.rs") {
        parts.pop();
    } else if let Some(name) = parts.last_mut() {
        *name = name.strip_suffix(".rs").unwrap_or(name).to_owned();
    }
    parts
}

/// 把 `crate::app::<module>` 或从当前文件解析的 `super::<module>` 归一到顶层模块。
fn app_module_of_path(path: &Path, current: &[String]) -> Option<String> {
    resolved_app_path(path, current)?.first().cloned()
}

/// 解析到 `app` 之下的模块路径；空向量表示 app 根。
fn resolved_app_path(path: &Path, current: &[String]) -> Option<Vec<String>> {
    let segments: Vec<String> = path
        .segments
        .iter()
        .map(|segment| segment.ident.to_string())
        .collect();
    if let Some(position) = segments.iter().position(|segment| segment == "app") {
        return Some(segments[position + 1..].to_vec());
    }
    if segments.first().is_some_and(|first| first == "super") {
        let supers = segments
            .iter()
            .take_while(|segment| *segment == "super")
            .count();
        // `super` 从当前模块的父模块开始；每多一个再向上一层。
        let keep = current.len().checked_sub(supers)?;
        let mut resolved = current[..keep].to_vec();
        resolved.extend_from_slice(&segments[supers..]);
        return Some(resolved);
    }
    None
}

#[derive(Default)]
struct DecideImports {
    /// 本地名称 -> decide 中的完整路径。
    names: HashMap<String, String>,
}

impl<'ast> Visit<'ast> for DecideImports {
    fn visit_item_use(&mut self, item: &'ast ItemUse) {
        collect_use_paths(item, &mut |path, local| {
            let segments: Vec<String> = path
                .segments
                .iter()
                .map(|segment| segment.ident.to_string())
                .collect();
            if !segments.iter().any(|segment| segment == "decide") {
                return;
            }
            if local != "*" && local != "_" {
                self.names.insert(local.to_owned(), segments.join("::"));
            }
        });
        syn::visit::visit_item_use(self, item);
    }
}

/// 一个源文件内的 decide 函数调用；类型关联函数与枚举构造不在此列。
fn decide_calls(source: &str) -> Vec<String> {
    let syntax = syn::parse_file(source).expect("execute 源文件应可解析");
    let mut imports = DecideImports::default();
    imports.visit_file(&syntax);
    let mut calls = Vec::new();
    collect_calls(&syntax, &imports.names, &mut calls);
    calls
}

fn collect_calls(file: &syn::File, imports: &HashMap<String, String>, calls: &mut Vec<String>) {
    struct Calls<'a> {
        imports: &'a HashMap<String, String>,
        calls: &'a mut Vec<String>,
    }

    impl<'ast> Visit<'ast> for Calls<'_> {
        fn visit_expr_call(&mut self, call: &'ast syn::ExprCall) {
            if let syn::Expr::Path(expr) = &*call.func {
                let segments: Vec<String> = expr
                    .path
                    .segments
                    .iter()
                    .map(|segment| segment.ident.to_string())
                    .collect();
                if let Some(position) = segments.iter().position(|segment| segment == "decide") {
                    let after = &segments[position + 1..];
                    // 全路径中的类型段（含模块路径）以大写开头；最后一段才是调用名。
                    let is_type_associated = after.len() >= 2
                        && after[after.len() - 2].starts_with(|ch: char| ch.is_ascii_uppercase());
                    if after
                        .last()
                        .is_some_and(|name| name.starts_with(|ch: char| ch.is_ascii_lowercase()))
                        && !is_type_associated
                    {
                        self.calls.push(quote_path(&expr.path));
                    }
                } else if let Some(resolved) =
                    segments.first().and_then(|first| self.imports.get(first))
                {
                    let type_associated = segments.len() >= 2
                        && segments[segments.len() - 2]
                            .starts_with(|ch: char| ch.is_ascii_uppercase());
                    let local_call = segments
                        .last()
                        .is_some_and(|name| name.starts_with(|ch: char| ch.is_ascii_lowercase()));
                    if local_call && !type_associated {
                        self.calls
                            .push(format!("{resolved}::{}", segments[1..].join("::")));
                    }
                }
            }
            syn::visit::visit_expr_call(self, call);
        }
    }

    Calls { imports, calls }.visit_file(file);
}

fn quote_path(path: &Path) -> String {
    path.segments
        .iter()
        .map(|segment| segment.ident.to_string())
        .collect::<Vec<_>>()
        .join("::")
}

/// 收集 glob 之前的完整前缀；`super::*` 的前缀就是 `super`。
fn collect_use_globs(tree: &UseTree, visit: &mut impl FnMut(Option<&Path>)) {
    fn walk(tree: &UseTree, prefix: &mut Vec<String>, visit: &mut impl FnMut(Option<&Path>)) {
        match tree {
            UseTree::Path(path) => {
                prefix.push(path.ident.to_string());
                walk(&path.tree, prefix, visit);
                prefix.pop();
            }
            UseTree::Glob(_) if prefix.is_empty() => visit(None),
            UseTree::Glob(_) => visit(Some(&path_from_idents(prefix))),
            UseTree::Group(group) => {
                for item in &group.items {
                    walk(item, prefix, visit);
                }
            }
            UseTree::Name(_) | UseTree::Rename(_) => {}
        }
    }
    walk(tree, &mut Vec::new(), visit);
}

fn collect_use_paths(item: &ItemUse, visit: &mut impl FnMut(&Path, &str)) {
    fn walk(tree: &UseTree, prefix: &mut Vec<String>, visit: &mut impl FnMut(&Path, &str)) {
        match tree {
            UseTree::Path(path) => {
                prefix.push(path.ident.to_string());
                walk(&path.tree, prefix, visit);
                prefix.pop();
            }
            UseTree::Name(name) => {
                prefix.push(name.ident.to_string());
                let path = path_from_idents(prefix);
                visit(&path, &name.ident.to_string());
                prefix.pop();
            }
            UseTree::Rename(rename) => {
                prefix.push(rename.ident.to_string());
                let path = path_from_idents(prefix);
                visit(&path, &rename.rename.to_string());
                prefix.pop();
            }
            UseTree::Glob(_) => {}
            UseTree::Group(group) => {
                for item in &group.items {
                    walk(item, prefix, visit);
                }
            }
        }
    }
    let mut prefix = Vec::new();
    walk(&item.tree, &mut prefix, visit);
}

fn path_from_idents(idents: &[String]) -> Path {
    syn::parse_str(&idents.join("::")).expect("合法 use 路径")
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
