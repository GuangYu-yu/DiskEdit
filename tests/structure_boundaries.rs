//! 结构边界的机器闸：角色与文件一一对应、调度器不含能力字面量、
//! 文件系统尺寸回读登记完整、能力文件自带测试、生产模块不隐式继承父作用域。
//!
//! 这些约束指向"下一次变更的落点"，不是文件长度。新增一种文件系统时，
//! 尺寸回读必须落在 `catalog::Profile::size_readback`；新增一个平台角色时，实现必须落在同名文件；
//! 调度器只允许调用能力模块，不允许自己长出具体工具或文件系统分支。拆出的模块
//! 必须写明自己依赖父项的什么，而不是靠 `use super::*;` 把整个父作用域搬进来。

use std::path::{Path, PathBuf};

mod support;

/// 六个平台角色及其唯一实现文件；路径相对 `src/platform/linux`。
const ROLE_FILES: &[(&str, &str)] = &[
    ("TargetIo", "target.rs"),
    ("OccupancyProbe", "occupancy.rs"),
    ("MountControl", "mount.rs"),
    ("ToolRunner", "tools.rs"),
    ("RecordStore", "record.rs"),
    ("HostEnvironment", "host.rs"),
];

fn manifest_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).to_path_buf()
}

/// 收集目录下（含子目录）所有 `.rs` 文件。
fn rust_paths_under(root: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let mut pending = vec![root.to_path_buf()];
    while let Some(directory) = pending.pop() {
        for entry in std::fs::read_dir(&directory).expect("目录可读") {
            let path = entry.expect("目录项可读").path();
            if path.is_dir() {
                pending.push(path);
            } else if path.extension().is_some_and(|ext| ext == "rs") {
                found.push(path);
            }
        }
    }
    found.sort();
    found
}

/// 读源文件并把换行统一成 `\n`：闸门按行文本判断，不能随检出时的换行约定变化。
fn read_source(path: &Path) -> String {
    std::fs::read_to_string(path)
        .expect("源文件可读")
        .replace("\r\n", "\n")
}

/// 一段代码里出现的 glob 导入路径；注释与字符串不参与，跨行写法也能识别。
fn glob_imports(source: &str) -> Vec<String> {
    fn walk(tree: &syn::UseTree, prefix: &mut Vec<String>, found: &mut Vec<String>) {
        match tree {
            syn::UseTree::Path(path) => {
                prefix.push(path.ident.to_string());
                walk(&path.tree, prefix, found);
                prefix.pop();
            }
            syn::UseTree::Group(group) => {
                for item in &group.items {
                    walk(item, prefix, found);
                }
            }
            syn::UseTree::Glob(_) => found.push(prefix.join("::")),
            syn::UseTree::Name(_) | syn::UseTree::Rename(_) => {}
        }
    }
    let file = syn::parse_file(source).expect("生产代码应可解析");
    let mut found = Vec::new();
    for item in &file.items {
        if let syn::Item::Use(item) = item {
            walk(&item.tree, &mut Vec::new(), &mut found);
        }
    }
    found
}

/// `files` 是相对 linux 根目录的路径与源码。保持原有的角色文本计数口径；
/// 合成文件集让“重复实现”和“错误文件”两个拒绝分支可以独立自测。
fn linux_role_violations(files: &[(String, String)]) -> Vec<String> {
    let mut errors = Vec::new();
    for (role, expected) in ROLE_FILES {
        let needle = format!("impl {role} for LinuxPlatform");
        let mut matches = Vec::new();
        for (path, source) in files {
            let count = source.matches(&needle).count();
            for _ in 0..count {
                matches.push(path.as_str());
            }
        }
        if matches.len() != 1 || matches[0] != *expected {
            errors.push(format!(
                "角色 {role} 必须恰好出现一次且位于 {expected}，实际为 {matches:?}"
            ));
        }
    }
    errors
}

#[test]
fn every_linux_role_lives_in_exactly_one_named_file() {
    let directory = manifest_dir().join("src/platform/linux");
    let files: Vec<(String, String)> = rust_paths_under(&directory)
        .into_iter()
        .map(|path| {
            let relative = path
                .strip_prefix(&directory)
                .expect("实现文件在 linux 子树内")
                .to_string_lossy()
                .replace('\\', "/");
            (relative, read_source(&path))
        })
        .collect();
    let errors = linux_role_violations(&files);
    assert!(errors.is_empty(), "{}", errors.join("\n"));
}

#[test]
fn the_linux_role_guard_rejects_synthetic_duplicates_and_wrong_owners() {
    let valid: Vec<(String, String)> = ROLE_FILES
        .iter()
        .map(|(role, path)| {
            (
                (*path).to_owned(),
                format!("impl {role} for LinuxPlatform {{}}"),
            )
        })
        .collect();
    assert!(linux_role_violations(&valid).is_empty());

    let mut duplicate = valid.clone();
    duplicate.push((
        "target.rs".to_owned(),
        "impl HostEnvironment for LinuxPlatform {}".to_owned(),
    ));
    let errors = linux_role_violations(&duplicate);
    assert_eq!(errors.len(), 1, "{errors:#?}");
    assert!(errors[0].contains("HostEnvironment"), "{}", errors[0]);
    assert!(errors[0].contains("target.rs"), "{}", errors[0]);

    let mut wrong_owner = valid;
    let target = wrong_owner
        .iter_mut()
        .find(|(path, _)| path == "target.rs")
        .expect("TargetIo 登记项");
    target.1 = "impl HostEnvironment for LinuxPlatform {}".to_owned();
    let errors = linux_role_violations(&wrong_owner);
    assert!(
        errors.len() >= 2,
        "TargetIo 丢失与 HostEnvironment 错主都应报：{errors:#?}"
    );
}

#[test]
fn the_filesystem_dispatcher_has_no_capability_literals() {
    let path = manifest_dir().join("src/app/execute/filesystem/mod.rs");
    let source = read_source(&path);
    let production = support::comments_only(&support::non_test_code(&source));
    for literal in ["FsKind::", "Program::"] {
        assert!(
            !production.contains(literal),
            "文件系统调度器不得出现 {literal}；具体工具与族分支应落在能力模块"
        );
    }
}

#[test]
fn every_filesystem_declares_a_size_readback() {
    use diskedit_core::fs::{ContentKind, FsKind, catalog};
    for kind in FsKind::ALL {
        let readback = catalog::profile(ContentKind::Filesystem(kind)).size_readback;
        assert!(
            readback.is_probe() || readback.reason().is_some_and(|why| !why.is_empty()),
            "新增文件系统 {kind:?} 必须在档案里登记尺寸回读（探针或明确原因），否则扩容/收缩无法核对结果"
        );
    }
}

#[test]
fn the_resize_dispatcher_has_no_filesystem_literals() {
    let path = manifest_dir().join("src/app/decide/command/resize/mod.rs");
    let source = read_source(&path);
    let production = support::comments_only(&support::non_test_code(&source));
    for literal in ["FsKind::", "Program::", "ContentKind::Filesystem"] {
        assert!(
            !production.contains(literal),
            "resize 调度器不得出现 {literal}；表/文件系统/PV/搬迁判定应在各自文件"
        );
    }
}

const DECIDE_ROOT_FILES: &[&str] = &["mod.rs", "report_value.rs", "tests.rs"];

fn decide_root_violations(files: &[String]) -> Vec<String> {
    files
        .iter()
        .filter(|name| !DECIDE_ROOT_FILES.contains(&name.as_str()))
        .cloned()
        .collect()
}

#[test]
fn the_decide_root_holds_only_its_module_report_value_and_tests() {
    let directory = manifest_dir().join("src/app/decide");
    let mut files: Vec<String> = std::fs::read_dir(&directory)
        .expect("decide 目录可读")
        .filter_map(|entry| {
            let path = entry.ok()?.path();
            if !path.is_file() {
                return None;
            }
            path.file_name()?.to_str().map(str::to_owned)
        })
        .collect();
    files.sort();
    assert_eq!(
        files, DECIDE_ROOT_FILES,
        "decide 根只允许 mod.rs、report_value.rs 与由 mod.rs 显式引入的 tests.rs；新的判定域必须落成子目录"
    );
    assert!(
        files.contains(&"tests.rs".to_owned())
            && support::declares_cfg_test_module(&read_source(&directory.join("mod.rs")), "tests"),
        "tests.rs 只能作为 decide 根的显式外部测试模块存在"
    );
    assert!(decide_root_violations(&files).is_empty());
}

#[test]
fn decide_root_still_rejects_any_stray_file() {
    let files = ["mod.rs", "report_value.rs", "tests.rs", "stray.rs"]
        .into_iter()
        .map(str::to_owned)
        .collect::<Vec<_>>();
    assert_eq!(decide_root_violations(&files), ["stray.rs"]);
}

#[test]
fn every_filesystem_capability_keeps_its_tests_next_to_it() {
    let directory = manifest_dir().join("src/app/execute/filesystem");
    let mut checked = 0;
    for entry in std::fs::read_dir(&directory).expect("filesystem 目录可读") {
        let path = entry.expect("目录项可读").path();
        let name = path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("");
        if path.extension().and_then(|ext| ext.to_str()) != Some("rs")
            || matches!(name, "mod.rs" | "testing.rs")
        {
            continue;
        }
        let source = read_source(&path);
        assert!(
            keeps_its_own_tests(&source),
            "{} 必须把测试留在自己文件里；能力与用例分居两处会让拆分假成立",
            path.display()
        );
        checked += 1;
    }
    // 六个能力文件：online/property/resize/swap/verify/wipe。建卷由 core 的
    // catalog::mkfs_invocation 承担，不属于这六个 app 能力模块。
    assert!(checked >= 6, "至少应检查全部能力模块，实际 {checked}");
}

#[test]
fn every_resize_capability_keeps_its_tests_next_to_it() {
    let directory = manifest_dir().join("src/app/decide/command/resize");
    let mut checked = 0;
    for entry in std::fs::read_dir(&directory).expect("resize 目录可读") {
        let path = entry.expect("目录项可读").path();
        if path.extension().and_then(|ext| ext.to_str()) != Some("rs")
            || path.file_name().and_then(|name| name.to_str()) == Some("mod.rs")
        {
            continue;
        }
        let source = read_source(&path);
        assert!(
            keeps_its_own_tests(&source),
            "{} 必须把测试留在自己文件里；判定与用例分居两处会让拆分假成立",
            path.display()
        );
        checked += 1;
    }
    assert!(checked >= 4, "至少应检查全部判定模块，实际 {checked}");
}

/// 文件必须自带测试模块：`mod tests` 出现在代码里，却不在测试代码被切掉之后的生产视图里。
///
/// 判据只看 [`support::non_test_code`] 的行为，不认测试模块写在文件哪一行、前面有没有
/// 空行、是不是 `pub mod tests`、是不是 `mod tests;` 声明；写死某一种排布会让换一种
/// 写法就静默通过。
fn keeps_its_own_tests(source: &str) -> bool {
    let all = support::code_only(source);
    let production = support::code_only(&support::non_test_code(source));
    all.contains("mod tests") && !production.contains("mod tests")
}

#[test]
fn split_modules_name_their_dependencies_instead_of_importing_globs() {
    let roots = [
        "src/app/execute/filesystem",
        "src/app/decide/command/resize",
    ];
    let mut checked = 0;
    for root in roots {
        let directory = manifest_dir().join(root);
        for path in rust_paths_under(&directory) {
            if path.file_name().and_then(|name| name.to_str()) == Some("testing.rs") {
                continue;
            }
            let source = read_source(&path);
            let globs = glob_imports(&support::non_test_code(&source));
            let parent = globs
                .iter()
                .find(|path| *path == "super" || path.starts_with("super::"));
            assert!(
                parent.is_none(),
                "{} 的生产代码不得用 glob 导入父/姐妹模块（{}）；请显式列出所依赖的名字，否则一处导入变化会静默波及全部引用方",
                path.display(),
                parent.map_or("", String::as_str)
            );
            checked += 1;
        }
    }
    assert!(checked >= 10, "至少应检查全部拆分模块，实际 {checked}");
}

/// `execute` 对 `decide` 的调用门禁按导入名解析；任何 glob 导入都会让名字脱离该门禁。
#[test]
fn execute_production_has_no_glob_imports() {
    let directory = manifest_dir().join("src/app/execute");
    for path in rust_paths_under(&directory) {
        if matches!(
            path.file_name().and_then(|name| name.to_str()),
            Some("tests.rs" | "testing.rs")
        ) {
            continue;
        }
        let source = read_source(&path);
        let globs = glob_imports(&support::non_test_code(&source));
        assert!(
            globs.is_empty(),
            "{} 用 glob 导入（{}）：判定与写入调用会绕过按名门禁，请显式导入",
            path.display(),
            globs.join(", ")
        );
    }
}
