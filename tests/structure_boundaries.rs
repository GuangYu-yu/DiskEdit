//! 结构边界的机器闸：角色与文件一一对应、调度器不含能力字面量、
//! 文件系统尺寸回读登记完整、能力文件自带测试、生产模块不隐式继承父作用域。
//!
//! 这些约束指向"下一次变更的落点"，不是文件长度。新增一种文件系统时，
//! 尺寸回读必须落在 `verify.rs`；新增一个平台角色时，实现必须落在同名文件；
//! 调度器只允许调用能力模块，不允许自己长出具体工具或文件系统分支。拆出的模块
//! 必须写明自己依赖父项的什么，而不是靠 `use super::*;` 把整个父作用域搬进来。

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// 六个平台角色及其唯一实现文件；路径相对 `src/platform/linux`。
const ROLE_FILES: &[(&str, &str)] = &[
    ("TargetIo", "target.rs"),
    ("OccupancyProbe", "occupancy.rs"),
    ("MountControl", "mount.rs"),
    ("ToolRunner", "tools.rs"),
    ("RecordStore", "record.rs"),
    ("CarrierHost", "carrier/mod.rs"),
];

fn manifest_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).to_path_buf()
}

/// 收集目录下（含子目录）所有 `.rs` 文件。
fn rust_sources(root: &Path) -> Vec<PathBuf> {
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

/// 去掉整行注释：注释里写出同样字样不应满足"已登记"或"未出现"的文本断言。
fn without_comment_lines(source: &str) -> String {
    source
        .lines()
        .filter(|line| {
            let line = line.trim_start();
            !(line.starts_with("//") || line.starts_with("/*"))
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn every_linux_role_lives_in_exactly_one_named_file() {
    let directory = manifest_dir().join("src/platform/linux");
    let expected: BTreeMap<&str, &str> = ROLE_FILES.iter().copied().collect();
    let mut counts: BTreeMap<String, usize> = BTreeMap::new();
    let mut by_file: BTreeMap<PathBuf, Vec<String>> = BTreeMap::new();

    for path in rust_sources(&directory) {
        let text = read_source(&path);
        for (role, _) in ROLE_FILES {
            let needle = format!("impl {role} for LinuxPlatform");
            let count = text.matches(&needle).count();
            if count > 0 {
                *counts.entry((*role).to_owned()).or_default() += count;
                by_file
                    .entry(path.clone())
                    .or_default()
                    .extend(std::iter::repeat_n((*role).to_owned(), count));
            }
        }
    }

    for (role, file) in &expected {
        assert_eq!(
            counts.get(*role).copied().unwrap_or(0),
            1,
            "角色 {role} 必须恰好有一个 `impl {role} for LinuxPlatform`"
        );
        let owner = rust_sources(&directory)
            .into_iter()
            .find(|path| {
                by_file
                    .get(path)
                    .is_some_and(|roles| roles.iter().any(|found| found == role))
            })
            .expect("角色有实现文件");
        let relative = owner
            .strip_prefix(&directory)
            .expect("实现文件在 linux 子树内");
        assert_eq!(
            relative,
            Path::new(file),
            "角色 {role} 的实现必须在 {file}，实际在 {}",
            relative.display()
        );
    }
}

#[test]
fn the_filesystem_dispatcher_has_no_capability_literals() {
    let path = manifest_dir().join("src/app/execute/filesystem/mod.rs");
    let source = read_source(&path);
    let production = source
        .split("#[cfg(test)]")
        .next()
        .expect("调度器有生产代码");
    for literal in ["FsKind::", "Program::"] {
        assert!(
            !production.contains(literal),
            "文件系统调度器不得出现 {literal}；具体工具与族分支应落在能力模块"
        );
    }
}

#[test]
fn every_filesystem_registers_a_size_probe() {
    let path = manifest_dir().join("src/app/execute/filesystem/verify.rs");
    let source = read_source(&path);
    let production = without_comment_lines(production_source(&source));
    for kind in diskedit_core::fs::FsKind::ALL {
        let needle = format!("FsKind::{kind:?}");
        assert!(
            production.contains(&needle),
            "新增文件系统 {kind:?} 必须在 verify.rs 登记尺寸回读，否则扩容/收缩无法核对结果"
        );
    }
}

#[test]
fn the_resize_dispatcher_has_no_filesystem_literals() {
    let path = manifest_dir().join("src/app/decide/command/resize/mod.rs");
    let source = read_source(&path);
    let production = source
        .split("#[cfg(test)]")
        .next()
        .expect("调度器有生产代码");
    for literal in ["FsKind::", "Program::", "ContentKind::Filesystem"] {
        assert!(
            !production.contains(literal),
            "resize 调度器不得出现 {literal}；表/文件系统/PV/搬迁判定应在各自文件"
        );
    }
}

#[test]
fn the_decide_root_holds_only_the_module_and_report_value() {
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
        files,
        ["mod.rs", "report_value.rs"],
        "decide 根只允许 mod.rs 与 report_value.rs；新的判定域必须落成子目录，不能回到扁平文件"
    );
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
            source.contains("#[cfg(test)]\nmod tests {"),
            "{} 必须把测试留在自己文件里；能力与用例分居两处会让拆分假成立",
            path.display()
        );
        checked += 1;
    }
    assert!(checked >= 7, "至少应检查全部能力模块，实际 {checked}");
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
            source.contains("#[cfg(test)]\nmod tests {"),
            "{} 必须把测试留在自己文件里；判定与用例分居两处会让拆分假成立",
            path.display()
        );
        checked += 1;
    }
    assert!(checked >= 4, "至少应检查全部判定模块，实际 {checked}");
}

/// 去掉文件末尾的测试模块，只留生产代码。
///
/// 测试模块统一写作 `#[cfg(test)]\nmod tests {`，且在文件中位于最后；`mod.rs` 里
/// 另有 `#[cfg(test)] mod testing;` 声明，因为不匹配该串而保留在生产前缀中，
/// 但它只是一行声明，不构成依赖隐藏。
fn production_source(source: &str) -> &str {
    source
        .find("#[cfg(test)]\nmod tests {")
        .map_or(source, |index| &source[..index])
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
        for path in rust_sources(&directory) {
            if path.file_name().and_then(|name| name.to_str()) == Some("testing.rs") {
                continue;
            }
            let source = read_source(&path);
            let glob = production_source(&source).lines().find(|line| {
                let line = line.trim_start();
                line.starts_with("use super::") && line.contains("::*")
            });
            assert!(
                glob.is_none(),
                "{} 的生产代码不得用 glob 导入父/姐妹模块（{}）；请显式列出所依赖的名字，否则一处导入变化会静默波及全部引用方",
                path.display(),
                glob.unwrap_or("").trim()
            );
            checked += 1;
        }
    }
    assert!(checked >= 10, "至少应检查全部拆分模块，实际 {checked}");
}

/// `execute` 对 `decide` 的调用门禁按导入名解析；glob 导入会让函数名脱离该门禁。
#[test]
fn execute_does_not_glob_import_decide() {
    let directory = manifest_dir().join("src/app/execute");
    for path in rust_sources(&directory) {
        let source = read_source(&path);
        for line in source.lines() {
            let line = line.trim_start();
            assert!(
                !(line.starts_with("use ") && line.contains("decide") && line.contains("::*")),
                "{} 用 glob 导入了 decide（{}）：判定调用会绕过 execute→decide 的调用门禁，请按名导入",
                path.display(),
                line.trim()
            );
        }
    }
}
