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
use diskedit_core::fs::{ContentKind, Program, Verb};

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

/// 每个族的每个动词列：步骤里的程序都要出现在 [`Profile::required_programs`] 的结果里。
///
/// 只读每一格、不断言任何东西的遍历不会失败——`support` 是对 `Verb` 的穷尽 match，
/// 类型系统已经保证它可读，所以那样的用例是空转。这里改成比对同一格的两处派生：
/// 步骤清单与必需程序清单不一致（去重把某个程序吃掉、或多出步骤之外的一个以上
/// 程序）就红。
#[test]
fn every_verb_cell_agrees_with_its_required_programs() {
    for kind in ContentKind::ALL {
        let row = catalog::profile(kind);
        for verb in Verb::ALL {
            let programs = row.required_programs(verb);
            let mut distinct: Vec<Program> = Vec::new();
            if let catalog::Support::Tools(steps) = row.support(verb) {
                assert!(
                    !steps.is_empty(),
                    "{kind:?} 的 {verb:?} 列声称可用却没有步骤"
                );
                for step in steps {
                    if !distinct.contains(&step.program) {
                        distinct.push(step.program);
                    }
                }
            }
            for program in &distinct {
                assert!(
                    programs.contains(program),
                    "{kind:?} 的 {verb:?} 步骤程序 {program:?} 不在必需程序里",
                );
            }
            // 步骤之外只允许一个写后尺寸回读探针，且它只挂在扩缩两个方向上。
            assert!(
                programs.len() <= distinct.len() + 1,
                "{kind:?} 的 {verb:?} 必需程序多出步骤之外不止一个：{programs:?}",
            );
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
