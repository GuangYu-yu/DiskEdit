//! 铸造点登记：每个不变量关键类型只在它声明的文件里定义一次。
//!
//! 扫描范围是 `src` 与各 crate 的 `src`；登记表只写类型名与它应当出现的文件。

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

/// 一个类型的定义位置。
struct MintPoint {
    name: &'static str,
    path: &'static str,
}

const MINT_POINTS: &[MintPoint] = &[
    MintPoint {
        name: "Request",
        path: "src/app/observe/mod.rs",
    },
    MintPoint {
        name: "Observation",
        path: "crates/core/src/evidence.rs",
    },
    MintPoint {
        name: "Decision",
        path: "src/app/decide/mod.rs",
    },
    MintPoint {
        name: "Plan",
        path: "src/app/decide/plan.rs",
    },
    MintPoint {
        name: "Refusal",
        path: "src/app/decide/refusal.rs",
    },
    MintPoint {
        name: "ConfirmedPlan",
        path: "src/app/decide/confirmed.rs",
    },
    MintPoint {
        name: "Recorded",
        path: "src/app/execute/token.rs",
    },
    MintPoint {
        name: "WriteChannel",
        path: "src/app/execute/write.rs",
    },
    MintPoint {
        name: "ExecutionState",
        path: "src/app/execute/state.rs",
    },
    MintPoint {
        name: "Outcome",
        path: "src/app/execute/mod.rs",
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
fn each_type_is_minted_at_its_registered_file() {
    let base = Path::new(env!("CARGO_MANIFEST_DIR"));
    audit(MINT_POINTS, &rust_sources(base), base)
        .unwrap_or_else(|errors| panic!("{}", errors.join("\n")));
}

#[test]
fn a_second_mint_site_is_reported() {
    let points = [MintPoint {
        name: "Plan",
        path: "a.rs",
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

/// 每个登记类型恰好定义一次，且定义文件就是登记的文件。
fn audit(
    points: &[MintPoint],
    sources: &[(PathBuf, String)],
    base: &Path,
) -> Result<(), Vec<String>> {
    let mut errors = Vec::new();
    for point in points {
        let expected = base.join(point.path);
        let found: Vec<&PathBuf> = sources
            .iter()
            .filter(|(_, text)| {
                defines(text, "struct", point.name) + defines(text, "enum", point.name) > 0
            })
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

/// 生产源码：`src` 与各 crate 的 `src`。
fn rust_sources(base: &Path) -> Vec<(PathBuf, String)> {
    let mut roots = vec![base.join("src")];
    if let Ok(entries) = std::fs::read_dir(base.join("crates")) {
        for entry in entries.flatten() {
            let src = entry.path().join("src");
            if src.is_dir() {
                roots.push(src);
            }
        }
    }
    let mut files = Vec::new();
    for root in roots {
        collect(&root, &mut files);
    }
    files.sort_by(|left, right| left.0.cmp(&right.0));
    files
}

fn collect(directory: &Path, files: &mut Vec<(PathBuf, String)>) {
    let Ok(entries) = std::fs::read_dir(directory) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect(&path, files);
        } else if path.extension().and_then(|extension| extension.to_str()) == Some("rs") {
            let Ok(text) = std::fs::read_to_string(&path) else {
                continue;
            };
            files.push((path, text));
        }
    }
}

/// 统计 `pub <keyword> <name>` 的出现次数，要求名字后面是边界字符（不是标识符）。
fn defines(source: &str, keyword: &str, name: &str) -> usize {
    let marker = format!("pub {keyword} {name}");
    source
        .match_indices(&marker)
        .filter(|(index, _)| {
            let rest = &source[index + marker.len()..];
            rest.chars()
                .next()
                .is_none_or(|next| !next.is_alphanumeric() && next != '_')
        })
        .count()
}
