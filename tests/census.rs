//! M11 身份判定 Census：指纹身份不得走派生 `==`。
//!
//! 身份是否指向同一目标只由 [`Fingerprint::matches`]（以及
//! [`StrongFingerprint`]/[`DeclaredIdentity`] 上的同名方法）判定；两个不可用等级
//! 指纹按派生相等会被判成同一目标，正是本闸要堵的缺陷。
//!
//! 类型层替代：`Fingerprint` 及其包装身份类型不实现 `PartialEq`/`Eq`，因此对身份值
//! 使用 `==`/`!=`、放进 `HashMap`/`BTreeMap`/`HashSet` 作键在编译期就过不了。本闸在
//! 文本面枚举剩余可回潮形态：派生被加回、显式构造子参与比较或作集合键、断言直接比较
//! 身份值；新增一处即红。
//!
//! 类型表达不了的部分：编译器只在具体使用点报类型错误，无法阻止后人把派生重新加回
//! 类型定义上；派生面与显式构造子用法由本文本闸登记。

use std::path::{Path, PathBuf};

mod support;

/// 身份家族类型名；`Strength` 只是等级判别式，不在此列。
const FAMILY: &[&str] = &[
    "Fingerprint",
    "StrongFingerprint",
    "DeclaredIdentity",
    "WriteIdentity",
];

/// 身份家族的构造子路径前缀。
const CONSTRUCTORS: &[&str] = &[
    "Fingerprint::",
    "StrongFingerprint::",
    "DeclaredIdentity::",
    "WriteIdentity::",
];

/// 构造子后紧跟这些取值访问器时，被比较的不是身份值本身（等级、字节、声明标记等）。
const NON_IDENTITY_ACCESSORS: &[&str] = &[
    ".strength(",
    ".bytes(",
    ".is_declared(",
    ".source_flags(",
    ".try_strong(",
    ".matches(",
];

#[test]
fn identity_types_do_not_derive_equality_and_are_not_compared_by_operator() {
    let base = Path::new(env!("CARGO_MANIFEST_DIR"));
    let sources = rust_sources(base).unwrap_or_else(|errors| panic!("{}", errors.join("\n")));
    let mut errors = Vec::new();
    for (path, source) in &sources {
        audit(path, source, &mut errors);
    }
    assert!(errors.is_empty(), "身份比较回潮：\n{}", errors.join("\n"));
}

fn audit(path: &Path, source: &str, errors: &mut Vec<String>) {
    let code = support::code_only(source);
    let relative = path
        .strip_prefix(env!("CARGO_MANIFEST_DIR"))
        .unwrap_or(path)
        .to_string_lossy()
        .replace('\\', "/");

    derive_ban(&code, &relative, errors);

    for (line_index, line) in code.lines().enumerate() {
        let line_number = line_index + 1;
        if bare_identity_constructor(line) {
            if line.contains("==") || line.contains("!=") {
                errors.push(format!(
                    "{relative}:{line_number} 身份构造子参与 `==`/`!=` 比较；身份判定必须走 `matches()`：{line}"
                ));
            }
            if line.contains("assert_eq!") || line.contains("assert_ne!") {
                errors.push(format!(
                    "{relative}:{line_number} 断言直接比较身份值；应按 `matches()` 或逐字段核对：{line}"
                ));
            }
        }
        if mentions_family_name(line)
            && (line.contains("HashMap<")
                || line.contains("BTreeMap<")
                || line.contains("HashSet<"))
        {
            errors.push(format!(
                "{relative}:{line_number} 身份类型被用作集合键；身份不能进集合判重：{line}"
            ));
        }
    }
}

/// 家族类型的 `#[derive(...)]` 不得列出 `PartialEq`/`Eq`。
fn derive_ban(code: &str, relative: &str, errors: &mut Vec<String>) {
    let mut lines = code.lines();
    while let Some(line) = lines.next() {
        let Some(derive) = line.trim().strip_prefix("#[derive(") else {
            continue;
        };
        let derive = derive.trim_end_matches(']');
        // 找紧随其后的项名；derive 与项之间允许空行与其它属性。
        let mut item_name: Option<&str> = None;
        for following in lines.by_ref() {
            let trimmed = following.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') {
                continue;
            }
            let head = trimmed
                .strip_prefix("pub(crate) ")
                .or_else(|| trimmed.strip_prefix("pub "))
                .unwrap_or(trimmed);
            if let Some(rest) = head.strip_prefix("struct ") {
                item_name = Some(rest.split([' ', '<', '{', '(']).next().unwrap_or(rest));
            } else if let Some(rest) = head.strip_prefix("enum ") {
                item_name = Some(rest.split([' ', '<', '{', '(']).next().unwrap_or(rest));
            }
            break;
        }
        let Some(name) = item_name else { continue };
        if FAMILY.contains(&name) && (derive.contains("PartialEq") || derive.contains("Eq")) {
            errors.push(format!(
                "{relative}：身份类型 `{name}` 的 derive 列出了 `PartialEq`/`Eq`；身份比较只能走 `matches()`"
            ));
        }
    }
}

/// 行内是否出现“裸身份值”构造子：构造子没有被取值访问器紧接着取走非身份字段。
fn bare_identity_constructor(line: &str) -> bool {
    CONSTRUCTORS.iter().any(|marker| {
        let Some(at) = line.find(marker) else {
            return false;
        };
        let after = &line[at + marker.len()..];
        // 构造子实参收尾后若紧跟取值访问器，被比较的是等级/字节等字段，不是身份值。
        let closes = after.find(')').map(|close| &after[close + 1..]);
        match closes {
            Some(after_paren) => !NON_IDENTITY_ACCESSORS
                .iter()
                .any(|accessor| after_paren.starts_with(accessor)),
            None => true,
        }
    })
}

fn mentions_family_name(line: &str) -> bool {
    FAMILY.iter().any(|name| line.contains(*name))
}

/// 生产源码：`src`、`tests` 与各 crate 的 `src`；读不到任何一处都是错误，不当作空。
fn rust_sources(base: &Path) -> Result<Vec<(PathBuf, String)>, Vec<String>> {
    let mut errors = Vec::new();
    let roots = support::root_src_tests_and_crate_srcs(base, &mut errors);
    let mut files = support::collect_text(&roots, &support::WalkOptions::rust_text_track_errors())?;
    files.sort_by(|left, right| left.0.cmp(&right.0));
    Ok(files)
}
