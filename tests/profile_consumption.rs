//! 档案字段消费：`Profile` 的每一列都要有对应的消费者。
//!
//! 动词列（`grow`/`shrink`/`attrs`/`check`/`mkfs`）与 [`Verb`] 变体一一对应，
//! 由 [`Profile::support`] 单点取用；其余非动词列的类型名必须在 `src/` 判定层被
//! 命名，否则该档案列写了却没人消费。
//!
//! `PENDING_REMOVAL` 列出暂时豁免消费审计的非动词列：移除后从此清单拿掉，闸随之
//! 收紧；清单里出现已经不存在的列会直接报红，防止豁免变成永久例外。清单为空时
//! 全部非动词列都必须有消费者。

use std::collections::BTreeSet;
use std::path::Path;

use diskedit_core::fs::catalog;
use diskedit_core::fs::{ContentKind, Verb};

mod support;

/// 待删的非动词列；移除后从此清单删除，闸随之收紧。
const PENDING_REMOVAL: &[&str] = &[];

#[test]
fn verb_columns_match_the_verb_enum() {
    let catalog = read_catalog();
    let fields = profile_fields(&catalog);
    let verb_fields: BTreeSet<String> = fields
        .iter()
        .filter(|(name, _)| VERB_NAMES.contains(&name.as_str()))
        .map(|(name, _)| name.clone())
        .collect();
    let expected: BTreeSet<String> = VERB_NAMES.iter().map(|name| name.to_string()).collect();
    assert_eq!(verb_fields, expected, "Profile 动词列与 Verb 变体不一致");
}

#[test]
fn every_audited_non_verb_column_type_is_named_in_src() {
    let catalog = read_catalog();
    let fields = profile_fields(&catalog);
    let base = Path::new(env!("CARGO_MANIFEST_DIR"));
    let sources =
        support::collect_text(&support::root_src(base), &support::WalkOptions::rust_text())
            .expect("源码读取失败");
    let code = sources
        .iter()
        .map(|(_, text)| {
            support::code_only(text)
                .lines()
                .filter(|line| !line.trim_start().starts_with("use "))
                .collect::<Vec<_>>()
                .join("\n")
        })
        .collect::<Vec<_>>()
        .join("\n");

    let field_names: BTreeSet<String> = fields.iter().map(|(name, _)| name.clone()).collect();
    for pending in PENDING_REMOVAL {
        assert!(
            field_names.contains(*pending),
            "PENDING_REMOVAL 里的列 `{pending}` 在 Profile 已不存在，豁免应删除"
        );
    }

    for (field, type_name) in &fields {
        if VERB_NAMES.contains(&field.as_str()) || PENDING_REMOVAL.contains(&field.as_str()) {
            continue;
        }
        let named = code.match_indices(type_name.as_str()).any(|(index, _)| {
            let rest = &code[index + type_name.len()..];
            rest.chars()
                .next()
                .is_none_or(|next| !next.is_alphanumeric() && next != '_')
        });
        assert!(
            named,
            "档案列 `{field}` 的类型 `{type_name}` 在 src/ 没有被命名（无消费者）"
        );
    }
}

#[test]
fn support_reaches_every_verb_column_for_every_family() {
    for kind in ContentKind::ALL {
        let row = catalog::profile(kind);
        for verb in [
            Verb::Grow,
            Verb::Shrink,
            Verb::Attrs,
            Verb::Check,
            Verb::Mkfs,
        ] {
            let _ = row.support(verb);
        }
    }
}

const VERB_NAMES: &[&str] = &["grow", "shrink", "attrs", "check", "mkfs"];

fn read_catalog() -> String {
    std::fs::read_to_string(
        env!("CARGO_MANIFEST_DIR").to_owned() + "/crates/core/src/fs/catalog.rs",
    )
    .unwrap_or_else(|error| panic!("读 catalog.rs 失败: {error}"))
}

/// `Profile` 结构体的 (字段名, 类型名)。
fn profile_fields(catalog: &str) -> Vec<(String, String)> {
    let code = support::code_only(catalog);
    let start = code
        .find("pub struct Profile")
        .expect("catalog.rs 中找不到 `pub struct Profile`")
        + "pub struct Profile".len();
    let body = support::block_body(&code[start..]);
    body.lines()
        .filter_map(|line| {
            let line = line.trim().trim_end_matches(',');
            let (field, ty) = line.split_once(':')?;
            let field = field.trim().trim_start_matches("pub").trim();
            let ty = ty.trim();
            if field.is_empty() || ty.is_empty() {
                return None;
            }
            Some((field.to_owned(), ty.to_owned()))
        })
        .collect()
}
