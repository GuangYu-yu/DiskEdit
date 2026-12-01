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

/// 身份接受判定只允许一份实现：[`Fingerprint::accepts`]。
///
/// 计划身份与这次观测是否互认，规则只能收在 core 的 `accepts` 里；任何在应用或平台
/// 层把 `.matches(` 与 `.is_declared()` 重新拼一遍的函数，都会与这份规则分叉。两层
/// 口径相反时，受控声明身份的目标会被误判成已变，因此同一函数体里两者同现即红，
/// 除 `accepts` 外不留例外。
#[test]
fn identity_acceptance_lives_in_one_predicate() {
    let base = Path::new(env!("CARGO_MANIFEST_DIR"));
    let roots = support::root_src_and_crates(base);
    let sources = support::collect_text(&roots, &support::WalkOptions::rust_text_track_errors())
        .unwrap_or_else(|errors| panic!("{}", errors.join("\n")));
    let mut errors = Vec::new();
    for (path, source) in &sources {
        audit_acceptance_split(path, source, &mut errors);
    }
    assert!(
        errors.is_empty(),
        "身份接受规则分叉：\n{}",
        errors.join("\n")
    );
}

fn audit_acceptance_split(path: &Path, source: &str, errors: &mut Vec<String>) {
    let code = support::code_only(&non_test_code(source));
    let relative = path
        .strip_prefix(env!("CARGO_MANIFEST_DIR"))
        .unwrap_or(path)
        .to_string_lossy()
        .replace('\\', "/");
    for (name, body) in function_bodies(&code) {
        if body.contains(".matches(") && body.contains(".is_declared()") {
            let allowed = relative == "crates/core/src/fingerprint.rs" && name == "accepts";
            if !allowed {
                errors.push(format!(
                    "{relative}::{name} 在同一函数体内重新组合 `matches()` 与 `is_declared()`；身份接受判定必须走 `Fingerprint::accepts()`"
                ));
            }
        }
    }
}

/// "占用末端越过可用末端"只在 `Resizable::last_usable()` 一处判定。
///
/// 同一事实只核对一次：上游给出已核对的可用末端后，`free_right`、`relocation_tail`
/// 等下游只做距离计算，不再各自比较占用末端是否越界；分叉出第二份判据，两层会给出
/// 相反的拒绝口径。
#[test]
fn occupied_end_past_usable_is_checked_only_in_last_usable() {
    let base = Path::new(env!("CARGO_MANIFEST_DIR"));
    let decide_root = base.join("src/app/decide");
    let sources = support::collect_text(
        &[decide_root],
        &support::WalkOptions::rust_text_track_errors(),
    )
    .unwrap_or_else(|errors| panic!("{}", errors.join("\n")));
    let mut errors = Vec::new();
    for (path, source) in &sources {
        audit_usable_boundary(path, source, &mut errors);
    }
    assert!(
        errors.is_empty(),
        "可用末端越界判据分叉：\n{}",
        errors.join("\n")
    );
}

fn audit_usable_boundary(path: &Path, source: &str, errors: &mut Vec<String>) {
    let code = support::code_only(&non_test_code(source));
    let relative = path
        .strip_prefix(env!("CARGO_MANIFEST_DIR"))
        .unwrap_or(path)
        .to_string_lossy()
        .replace('\\', "/");
    for (name, body) in function_bodies(&code) {
        if name == "last_usable" {
            continue;
        }
        if body_flags_past_usable(name, body) {
            errors.push(format!(
                "{relative}::{name} 复核了占用末端越过 last usable；该判定只允许在 `last_usable()` 一处"
            ));
        }
    }
}

/// 允许把"请求末端 / 搬迁计划末端"与可用末端比较的函数。
///
/// 这几个函数里的 `end`、`new_end` 是被请求出来的新末端，不是表里已有分区的占用末端；
/// 按标识符无法区分两者，只能按归属放行。
const END_REQUEST_OWNERS: &[&str] = &["resolve_end", "plan_relocations"];

/// 函数体里是否存在"占用末端 >/>= last_usable"的比较。选中分区末端与请求/计划末端
/// 对可用末端的比较属于各自独立的判据，不计在内。
fn body_flags_past_usable(name: &str, body: &str) -> bool {
    for line in body.lines() {
        let Some(rel) = line.find("last_usable") else {
            continue;
        };
        let before = &line[..rel];
        let Some(op_pos) = before.rfind(['>', '<']) else {
            continue;
        };
        let op = before[op_pos..].trim_start_matches('=').trim();
        if !matches!(op, ">" | ">=") {
            continue;
        }
        let operand = before[..op_pos]
            .trim()
            .rsplit(|c: char| !c.is_alphanumeric() && c != '_')
            .next()
            .unwrap_or("");
        let allowed = match operand {
            // 选中分区末端与搬迁后的起点：不可能是"表里占用末端"，无处歧义。
            "old_end" | "new_start" => true,
            // 请求末端与搬迁计划末端：只有拥有该判据的函数才允许比较。
            "end" | "new_end" => END_REQUEST_OWNERS.contains(&name),
            _ => false,
        };
        if !allowed {
            return true;
        }
    }
    false
}

/// 切出生产源码里每个函数的函数体：返回 `(函数名, 函数体)`。
///
/// 按 `fn ` 关键字定位签名，花括号配深取函数体；无函数体的 trait 声明直接跳过。
fn function_bodies(code: &str) -> Vec<(&str, &str)> {
    let mut bodies = Vec::new();
    let mut rest = code;
    while let Some(fn_at) = rest.find("fn ") {
        let after = &rest[fn_at + 3..];
        let Some(paren) = after.find('(') else { break };
        let name = after[..paren].trim().split('<').next().unwrap_or("").trim();
        let Some(brace_rel) = after[paren..].find('{') else {
            rest = after;
            continue;
        };
        let at = paren + brace_rel;
        let body = support::block_body(&after[at..]);
        bodies.push((name, body));
        rest = &after[at + body.len() + 2..];
    }
    bodies
}

/// 裁掉 `#[cfg(test)] mod tests` 之后的测试夹具代码。
fn non_test_code(source: &str) -> String {
    let mut out = Vec::new();
    for line in source.lines() {
        if line.trim_start().starts_with("mod tests") {
            break;
        }
        out.push(line);
    }
    out.join("\n")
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
