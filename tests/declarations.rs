//! 负向声明三方对账：源码 `// accepted-residual: D-XXX` 记号、英文 internals 的
//! HTML 注释、中文 internals 的 HTML 注释，三处编号集合必须一一相等；记号出处文件必须存在。
//!
//! 编号只活在源码记号与文档注释两处；正文散文不出现编号。

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

mod support;

#[test]
fn code_markers_match_the_residual_declarations() {
    let base = Path::new(env!("CARGO_MANIFEST_DIR"));

    let sources = support::collect_text(
        &support::root_src_and_crates(base),
        &support::WalkOptions::rust_text(),
    )
    .expect("源码读取失败");
    let marked = support::marked_residual_ids(&sources);

    // 记号出处：编号 -> 留下记号的源码文件。
    let mut site: BTreeMap<String, &PathBuf> = BTreeMap::new();
    for (path, text) in &sources {
        for id in support::residual_ids_in_text(text) {
            site.entry(id).or_insert(path);
        }
    }

    let en_text = read_internals(base, "docs/en/internals.md");
    let zh_text = read_internals(base, "docs/zh/internals.md");
    let en_ids = support::documented_residual_ids(&en_text);
    let zh_ids = support::documented_residual_ids(&zh_text);

    compare(&marked, &en_ids, "源码记号", "英文 internals 注释");
    compare(&marked, &zh_ids, "源码记号", "中文 internals 注释");

    // 每个记号的出处文件必须真实存在。
    for id in &marked {
        let path = site
            .get(id.as_str())
            .unwrap_or_else(|| panic!("编号 {id} 缺少记号出处"));
        assert!(
            path.is_file(),
            "记号 {id} 的出处文件不存在: {}",
            path.display()
        );
    }
}

/// 两边集合必须 1:1：多、少都红。
fn compare(left: &BTreeSet<String>, right: &BTreeSet<String>, left_name: &str, right_name: &str) {
    let missing: Vec<&String> = left.difference(right).collect();
    let unknown: Vec<&String> = right.difference(left).collect();
    assert!(
        missing.is_empty() && unknown.is_empty(),
        "{left_name} 与 {right_name} 不一致：缺 {missing:?}，未登记 {unknown:?}"
    );
}

fn read_internals(base: &Path, relative: &str) -> String {
    std::fs::read_to_string(base.join(relative))
        .unwrap_or_else(|error| panic!("读取 {relative} 失败: {error}"))
}
