//! 铸造点与单一判据登记：每个关键类型、自由谓词与令牌铸造点只在它声明的文件里
//! 出现一次。
//!
//! 扫描范围是 `src` 与各 crate 的 `src`；登记表写名称、应当出现的文件与类别。
//!
//! 类型归属可以靠模块可见性表达，但"同一个谓词只实现一份"不能：Rust 不禁止把
//! 一段区间判断、一次来源比较原样抄成另一个自由函数，编译器不会把第二份判据判成
//! 错误。因此自由函数与铸造点在这里按源码登记，复制出第二份定义即由本闸报红。

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

mod support;

/// 登记条目的类别。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    /// 结构体定义：`struct Name`。
    Struct,
    /// 枚举定义：`enum Name`。
    Enum,
    /// 自由函数判据：全仓只能有一份 `fn Name(` 定义。
    FreeFunction,
    /// 令牌/凭据铸造点：全仓只能有一份 `fn Name(` 构造定义。
    MintPoint,
}

/// 一个登记条目。
struct Registration {
    name: &'static str,
    path: &'static str,
    kind: Kind,
}

const MINT_POINTS: &[Registration] = &[
    Registration {
        name: "Request",
        path: "src/app/observe/mod.rs",
        kind: Kind::Struct,
    },
    Registration {
        name: "Observation",
        path: "crates/core/src/evidence.rs",
        kind: Kind::Enum,
    },
    Registration {
        name: "Decision",
        path: "src/app/decide/mod.rs",
        kind: Kind::Enum,
    },
    Registration {
        name: "Plan",
        path: "src/app/decide/plan/model.rs",
        kind: Kind::Struct,
    },
    Registration {
        name: "Refusal",
        path: "src/app/decide/plan/refusal.rs",
        kind: Kind::Enum,
    },
    Registration {
        name: "ConfirmedPlan",
        path: "src/app/decide/plan/confirmed.rs",
        kind: Kind::Struct,
    },
    Registration {
        name: "Recorded",
        path: "src/app/execute/token.rs",
        kind: Kind::Struct,
    },
    Registration {
        name: "WriteChannel",
        path: "src/app/execute/write.rs",
        kind: Kind::Struct,
    },
    Registration {
        name: "ExecutionState",
        path: "src/app/execute/state.rs",
        kind: Kind::Enum,
    },
    Registration {
        name: "Outcome",
        path: "src/app/execute/mod.rs",
        kind: Kind::Struct,
    },
    Registration {
        name: "StrongFingerprint",
        path: "crates/core/src/fingerprint.rs",
        kind: Kind::Struct,
    },
    Registration {
        name: "GatePass",
        path: "src/app/execute/preflight.rs",
        kind: Kind::Struct,
    },
    Registration {
        name: "DeclaredIdentity",
        path: "src/app/decide/plan/identity.rs",
        kind: Kind::Struct,
    },
    Registration {
        name: "WriteIdentity",
        path: "src/app/decide/plan/identity.rs",
        kind: Kind::Enum,
    },
    Registration {
        name: "content_digest16",
        path: "crates/core/src/record/mod.rs",
        kind: Kind::FreeFunction,
    },
    Registration {
        name: "occupies_range",
        path: "crates/core/src/table/gpt/entries.rs",
        kind: Kind::FreeFunction,
    },
    Registration {
        name: "mount_source_eq",
        path: "src/platform/linux/procfs.rs",
        kind: Kind::FreeFunction,
    },
    Registration {
        name: "mint",
        path: "src/app/execute/token.rs",
        kind: Kind::MintPoint,
    },
    Registration {
        name: "recover_write",
        path: "src/app/decide/plan/model.rs",
        kind: Kind::MintPoint,
    },
    Registration {
        name: "try_strong",
        path: "crates/core/src/fingerprint.rs",
        kind: Kind::MintPoint,
    },
    Registration {
        name: "from_declared",
        path: "src/app/decide/plan/identity.rs",
        kind: Kind::MintPoint,
    },
];

#[test]
fn registered_names_are_unique() {
    let mut seen = BTreeSet::new();
    for point in MINT_POINTS {
        assert!(
            seen.insert(point.name),
            "{} 在登记表中有多余的一行",
            point.name
        );
    }
}

#[test]
fn each_name_is_registered_at_its_owning_file() {
    let base = Path::new(env!("CARGO_MANIFEST_DIR"));
    let sources = rust_sources(base).unwrap_or_else(|errors| panic!("{}", errors.join("\n")));
    audit(MINT_POINTS, &sources, base).unwrap_or_else(|errors| panic!("{}", errors.join("\n")));
}

#[test]
fn a_second_mint_site_is_reported() {
    let points = [Registration {
        name: "Plan",
        path: "a.rs",
        kind: Kind::Struct,
    }];
    let sources = [
        (PathBuf::from("a.rs"), "pub struct Plan;".to_owned()),
        (PathBuf::from("b.rs"), "pub struct Plan;".to_owned()),
    ];
    let errors = audit(&points, &sources, Path::new("")).expect_err("第二处定义必须报出");
    assert!(
        errors.iter().any(|error| error.contains("b.rs")),
        "应指出第二处定义的文件：{errors:?}"
    );
}

#[test]
fn a_second_copy_of_a_predicate_is_reported() {
    let points = [Registration {
        name: "occupies_range",
        path: "a.rs",
        kind: Kind::FreeFunction,
    }];
    let sources = [
        (
            PathBuf::from("a.rs"),
            "pub fn occupies_range(entry: &u64) -> Option<u64> { None }".to_owned(),
        ),
        (
            PathBuf::from("b.rs"),
            "fn occupies_range(_entry: &u64) -> Option<u64> { None }".to_owned(),
        ),
    ];
    let errors = audit(&points, &sources, Path::new("")).expect_err("第二份判据必须报出");
    assert!(
        errors.iter().any(|error| error.contains("b.rs")),
        "应指出第二份判据的文件：{errors:?}"
    );
}

#[test]
fn a_commented_or_quoted_definition_is_not_a_second_mint_site() {
    let points = [Registration {
        name: "Plan",
        path: "a.rs",
        kind: Kind::Struct,
    }];
    let sources = [
        (PathBuf::from("a.rs"), "pub struct Plan;".to_owned()),
        (
            PathBuf::from("b.rs"),
            "// pub struct Plan;\n/* pub struct Plan; */\nconst NOTE: &str = \"pub struct Plan\";\n"
                .to_owned(),
        ),
    ];
    audit(&points, &sources, Path::new("")).expect("注释与字面量里的同形文本不应算作定义");
}

/// 每个登记条目恰好定义一次，且定义文件就是登记的文件。
fn audit(
    points: &[Registration],
    sources: &[(PathBuf, String)],
    base: &Path,
) -> Result<(), Vec<String>> {
    let mut errors = Vec::new();
    for point in points {
        let expected = base.join(point.path);
        let found: Vec<&PathBuf> = sources
            .iter()
            .filter(|(_, text)| defines(text, point.kind, point.name) > 0)
            .map(|(path, _)| path)
            .collect();
        if found != vec![&expected] {
            errors.push(format!(
                "{} 应在 {} 恰好定义一次，实际出现在 {:?}",
                point.name, point.path, found
            ));
        }
    }
    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors)
    }
}

/// 生产源码：`src` 与各 crate 的 `src`；读不到任何一处都是错误，不当作空。
fn rust_sources(base: &Path) -> Result<Vec<(PathBuf, String)>, Vec<String>> {
    let mut errors = Vec::new();
    let roots = support::root_src_and_crate_srcs(base, &mut errors);
    let mut files = support::collect_text(&roots, &support::WalkOptions::rust_text_track_errors())?;
    files.sort_by(|left, right| left.0.cmp(&right.0));
    Ok(files)
}

/// 按类别统计登记名的定义次数。
fn defines(source: &str, kind: Kind, name: &str) -> usize {
    let code = support::code_only(source);
    match kind {
        Kind::Struct => defines_keyword(&code, "struct", name),
        Kind::Enum => defines_keyword(&code, "enum", name),
        Kind::FreeFunction | Kind::MintPoint => defines_fn(&code, name),
    }
}

/// 统计 `pub <keyword> <name>` 的出现次数，要求名字后面是边界字符。
fn defines_keyword(code: &str, keyword: &str, name: &str) -> usize {
    let marker = format!("pub {keyword} {name}");
    code.match_indices(&marker)
        .filter(|(index, _)| {
            let rest = &code[index + marker.len()..];
            rest.chars()
                .next()
                .is_none_or(|next| !next.is_alphanumeric() && next != '_')
        })
        .count()
}

/// 统计 `fn name(` 的出现次数，要求名字前是标识符边界、名字后紧跟 `(`。
fn defines_fn(code: &str, name: &str) -> usize {
    let marker = format!("fn {name}");
    let mut count = 0;
    let mut from = 0;
    while let Some(at) = code[from..].find(&marker) {
        let absolute = from + at;
        let before = code[..absolute].chars().next_back();
        let leading = before.is_none_or(|prev| !prev.is_alphanumeric() && prev != '_');
        let after = code[absolute + marker.len()..].chars().next();
        if leading && after == Some('(') {
            count += 1;
        }
        from = absolute + marker.len();
    }
    count
}
