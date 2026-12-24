//! 负向声明三方对账：源码 `// accepted-residual: D-XXX` 记号、英文 internals 的
//! HTML 注释、中文 internals 的 HTML 注释，三处编号集合必须一一相等；记号出处文件必须存在。
//!
//! 编号只活在源码记号与文档注释两处；正文散文不出现编号。

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use diskedit::app::cli::declare::{Arity, COMMANDS, OPTIONS};

mod support;
/// 报告契约：ID、源码锚点文件与中英文文档必须同时存在。
const REPORT_CONTRACTS: &[(&str, &str)] = &[
    ("RC-ROLLBACK-SUCCESS", "src/app/report/exit.rs"),
    ("RC-SCAN-COMPLETE", "src/app/report/json.rs"),
    (
        "RC-POSTCONDITION-WRITTEN",
        "src/app/execute/postcondition.rs",
    ),
    ("RC-DIAGNOSE-BOUNDED-UNKNOWN", "src/app/execute/diagnose.rs"),
];

#[test]
fn reporting_contracts_are_declared_on_all_three_sides() {
    let base = Path::new(env!("CARGO_MANIFEST_DIR"));
    let en = read_internals(base, "docs/en/internals.md");
    let zh = read_internals(base, "docs/zh/internals.md");
    for (id, anchor) in REPORT_CONTRACTS {
        let source = std::fs::read_to_string(base.join(anchor))
            .unwrap_or_else(|error| panic!("读取 {anchor} 失败: {error}"));
        assert!(
            source.contains(&format!("report-contract: {id}")),
            "{anchor} 缺少报告契约记号 {id}"
        );
        assert!(
            en.contains(&format!("<!-- report-contract: {id} -->")),
            "英文 internals 缺少 {id}"
        );
        assert!(
            zh.contains(&format!("<!-- report-contract: {id} -->")),
            "中文 internals 缺少 {id}"
        );
    }

    let source_ids: BTreeSet<String> = support::collect_text(
        &support::root_src_and_crates(base),
        &support::WalkOptions::rust_text(),
    )
    .expect("源码读取失败")
    .iter()
    .flat_map(|(_, text)| report_contract_ids(text))
    .collect();
    let registered: BTreeSet<String> = REPORT_CONTRACTS
        .iter()
        .map(|(id, _)| (*id).to_owned())
        .collect();
    assert_eq!(source_ids, registered, "报告契约登记与源码记号必须一一对应");
}

fn report_contract_ids(text: &str) -> BTreeSet<String> {
    text.lines()
        .filter_map(|line| line.split("report-contract: ").nth(1))
        .filter_map(|rest| rest.split_whitespace().next())
        .map(str::to_owned)
        .collect()
}

/// 已接受的 residual 与必须留下实现记号的源码锚点。
///
/// 新增 residual 时同时登记这里、源码与中英文 internals；只做三边集合相等会让
/// 三处一起删除同一条也变绿，因此现有承诺由这张表另行固定。
const RESIDUALS: &[(&str, &[&str])] = &[
    ("D-MKFS", &["src/app/decide/command/mkfs.rs"]),
    ("D-ONLINE", &["src/app/execute/resize.rs"]),
    ("D-CRC", &["crates/core/src/record/codec.rs"]),
    (
        "D-4",
        &["src/platform/mod.rs", "src/platform/windows/mod.rs"],
    ),
    ("D-DECIDABLE", &["src/app/lvm/mod.rs"]),
    ("D-ENV-WSL", &["src/platform/mod.rs"]),
    ("D-ENV-ROOT", &["src/platform/mod.rs"]),
    ("D-ENV-QEMU", &["src/platform/mod.rs"]),
    ("D-GUEST-SCOPE", &["src/platform/linux/carrier/mod.rs"]),
    ("D-WAIT-DSTATE", &["src/platform/linux/tools.rs"]),
];

#[test]
fn code_markers_match_the_residual_declarations() {
    let base = Path::new(env!("CARGO_MANIFEST_DIR"));
    let registered: BTreeSet<String> = RESIDUALS.iter().map(|(id, _)| (*id).to_owned()).collect();
    assert_eq!(registered.len(), RESIDUALS.len(), "residual 登记有重复编号");

    let sources = support::collect_text(
        &support::root_src_and_crates(base),
        &support::WalkOptions::rust_text(),
    )
    .expect("源码读取失败");
    let mut site: BTreeMap<String, BTreeSet<PathBuf>> = BTreeMap::new();
    for (path, text) in &sources {
        for token in support::residual_marker_tokens(text) {
            let id = support::residual_ids_in_text(&format!("accepted-residual: {token}"))
                .into_iter()
                .next()
                .unwrap_or_else(|| panic!("{} 的 residual 记号 `{token}` 无效", path.display()));
            site.entry(id).or_default().insert(path.clone());
        }
    }
    let marked: BTreeSet<String> = site.keys().cloned().collect();
    assert_eq!(
        marked, registered,
        "源码 residual 与 RESIDUALS 必须一一对应"
    );

    for (id, anchors) in RESIDUALS {
        let actual = site.get(*id).expect("已登记 residual 的源码记号");
        for anchor in *anchors {
            let path = base.join(anchor);
            assert!(path.is_file(), "{id} 的锚点不存在: {anchor}");
            assert!(
                actual.contains(&path),
                "{id} 缺少锚点 {anchor} 的 accepted-residual 记号"
            );
        }
    }

    let en_text = read_internals(base, "docs/en/internals.md");
    let zh_text = read_internals(base, "docs/zh/internals.md");
    for (name, text) in [("英文 internals", &en_text), ("中文 internals", &zh_text)] {
        for token in support::residual_marker_tokens(text) {
            assert!(
                !support::residual_ids_in_text(&format!("accepted-residual: {token}")).is_empty(),
                "{name} 的 residual 记号 `{token}` 无效"
            );
        }
        let documented = support::documented_residual_ids(text);
        assert_eq!(documented, registered, "{name} residual 与登记表不一致");
    }
}

fn read_internals(base: &Path, relative: &str) -> String {
    std::fs::read_to_string(base.join(relative))
        .unwrap_or_else(|error| panic!("读取 {relative} 失败: {error}"))
}

/// 双语参考的选项表与形态语法必须来自同一份声明：声明有、译文漏，或取值域/形态
/// 与声明不一致，都在这里红。
#[test]
fn both_references_cover_declared_options_variants_and_domains() {
    let base = Path::new(env!("CARGO_MANIFEST_DIR"));
    let documents = [
        (
            "docs/en/reference.md",
            read_internals(base, "docs/en/reference.md"),
        ),
        (
            "docs/zh/reference.md",
            read_internals(base, "docs/zh/reference.md"),
        ),
    ];
    for (path, text) in &documents {
        let normalized = text.replace("\\|", "|");
        for definition in OPTIONS {
            let row = normalized
                .lines()
                .find(|line| line.starts_with(&format!("| `{}` |", definition.name)))
                .unwrap_or_else(|| panic!("{path} 缺少选项行 {}", definition.name));
            match definition.domain.arity() {
                Arity::Switch => assert!(
                    row.contains("| — |"),
                    "{path} 的 {} 取值列应为 —：{row}",
                    definition.name
                ),
                Arity::Value => assert!(
                    row.contains(&format!("| `{}` |", definition.domain.display())),
                    "{path} 的 {} 取值列应为 {}：{row}",
                    definition.name,
                    definition.domain.display()
                ),
            }
        }
        for command in COMMANDS {
            for variant in command.variants {
                let form = format!("DiskEdit {} {}", command.name, variant.syntax);
                assert!(normalized.contains(&form), "{path} 缺少声明形态 `{form}`");
            }
        }
    }
}
