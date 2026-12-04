//! 拒绝面满射：`Refusal` 的每个变体在判定/执行面至少有一处构造点。
//!
//! 变体定义在 `refusal.rs`，退出映射在 `report/exit.rs`；这两处是声明面，不计构造点。
//! 其余 `src/` 源码里找不到构造点的变体就是不可达死变体，闸即报出。

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

mod support;

/// 声明面：变体定义与退出码映射，不计构造点。
const EXCLUDED: &[&str] = &["src/app/decide/plan/refusal.rs", "src/app/report/exit.rs"];

#[test]
fn every_refusal_variant_is_constructed_outside_the_declaration() {
    let base = Path::new(env!("CARGO_MANIFEST_DIR"));
    let variants = refusal_variants(&base.join("src/app/decide/plan/refusal.rs"));
    assert!(!variants.is_empty(), "未能从 refusal.rs 解析出任何变体");

    let sources =
        support::collect_text(&support::root_src(base), &support::WalkOptions::rust_text())
            .expect("源码读取失败");
    let constructed = constructed_variants(&sources, &variants);

    let missing: Vec<&String> = variants
        .iter()
        .filter(|variant| !constructed.contains(*variant))
        .collect();
    assert!(
        missing.is_empty(),
        "这些 Refusal 变体在 src/ 没有构造点（死变体）：{missing:?}"
    );
    support::evidence::record(&support::evidence::Run {
        gate: "contract",
        anchors: &[
            "tests/refusal_surface.rs::every_refusal_variant_is_constructed_outside_the_declaration",
        ],
        executor: "cargo-test",
        acceleration: "none",
        passed: 1,
        failed: 0,
        skipped: 0,
        not_applicable: None,
        no_network: false,
    });
}

/// 解析 `pub enum Refusal` 块内的变体名。
fn refusal_variants(path: &Path) -> BTreeSet<String> {
    let text = std::fs::read_to_string(path)
        .unwrap_or_else(|error| panic!("读 {} 失败: {error}", path.display()));
    support::enum_variants(&support::code_only(&text), "Refusal")
}

/// 在非声明面源码里统计每个变体是否被构造。
fn constructed_variants(
    sources: &[(PathBuf, String)],
    variants: &BTreeSet<String>,
) -> BTreeSet<String> {
    let mut found = BTreeSet::new();
    for (path, text) in sources {
        let relative = path
            .strip_prefix(env!("CARGO_MANIFEST_DIR"))
            .unwrap_or(path)
            .to_string_lossy()
            .replace('\\', "/");
        if EXCLUDED.contains(&relative.as_str()) {
            continue;
        }
        let code = support::code_only(text);
        for variant in variants {
            let token = format!("Refusal::{variant}");
            let constructed = code.match_indices(&token).any(|(index, _)| {
                let rest = &code[index + token.len()..];
                rest.chars()
                    .next()
                    .is_none_or(|next| !next.is_alphanumeric() && next != '_')
            });
            if constructed {
                found.insert(variant.clone());
            }
        }
    }
    found
}
