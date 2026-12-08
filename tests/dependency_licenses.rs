//! 依赖许可证表与 Cargo 清单的包名对账。
//!
//! `LICENSES/README.md` 的依赖表是给人看的，许可证正文与版本号都是人工判断；
//! 机器只能核对一件事：表里的包名与两个 `Cargo.toml` 声明的外部直接依赖（含
//! dev 依赖与目标条件依赖）是同一个集合。本仓库不把锁文件入库，因此不核对版本。

use std::collections::BTreeSet;
use std::path::PathBuf;

fn root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn read(relative: &str) -> String {
    std::fs::read_to_string(root().join(relative))
        .unwrap_or_else(|error| panic!("读取 {relative} 失败: {error}"))
}

/// 清单里声明的外部直接依赖：任一 `*dependencies]` 段下的键，跳过 `path` 引入的仓内包。
fn declared_dependencies(manifest: &str) -> BTreeSet<String> {
    let mut dependencies = BTreeSet::new();
    let mut in_dependencies = false;
    for line in manifest.lines() {
        let line = line.trim();
        if line.starts_with('[') {
            in_dependencies = line.trim_end_matches(']').ends_with("dependencies");
            continue;
        }
        if !in_dependencies || line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((name, value)) = line.split_once('=') else {
            continue;
        };
        if value.contains("path") {
            continue;
        }
        let name = name.trim().trim_matches('"').replace('-', "_");
        if !name.is_empty() {
            dependencies.insert(name);
        }
    }
    dependencies
}

/// 表格首列：跳过表头与分隔行。
fn table_dependencies(markdown: &str) -> BTreeSet<String> {
    markdown
        .lines()
        .filter_map(|line| {
            let line = line.trim();
            let cells = line.strip_prefix("| ")?;
            let name = cells.split('|').next()?.trim();
            if name.is_empty() || name == "依赖" || name.starts_with('-') {
                return None;
            }
            Some(name.replace('-', "_"))
        })
        .collect()
}

#[test]
fn licence_table_names_match_declared_dependencies() {
    let mut declared = declared_dependencies(&read("Cargo.toml"));
    declared.extend(declared_dependencies(&read("crates/core/Cargo.toml")));

    let documented = table_dependencies(&read("LICENSES/README.md"));

    let missing: Vec<&String> = declared.difference(&documented).collect();
    let stale: Vec<&String> = documented.difference(&declared).collect();
    assert!(
        missing.is_empty() && stale.is_empty(),
        "依赖表与 Cargo 清单不一致\n  清单有、表中无：{missing:?}\n  表中有、清单无：{stale:?}"
    );
    assert!(
        !declared.is_empty(),
        "解析不到任何依赖：清单格式变了或解析失效"
    );
}

/// 夹具：解析器本身要能把注释、path 依赖与目标条件段分开处理。
#[test]
fn manifest_parser_ignores_comments_and_path_dependencies() {
    let manifest = "\
[dependencies]
inside = \"1\"
local = { package = \"x\", path = \"../x\" }
# commented = \"1\"

[target.'cfg(unix)'.dependencies]
conditional = \"0.2\"

[profile.release]
not_a_dependency = \"1\"
";
    let parsed = declared_dependencies(manifest);
    assert_eq!(
        parsed,
        BTreeSet::from(["conditional".to_owned(), "inside".to_owned()])
    );
}
