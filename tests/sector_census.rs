//! 扇区几何消费 Census：一次观察只允许一份解析后的几何上下文。
//!
//! 扫描生产源码（不含 `#[cfg(test)]` 块）中的扇区来源与回退形态：
//!
//! - 平台回退 `resolved_sector_size`、镜像 512 回退与 `sector_size().unwrap_or(...)`
//!   不得再散落在观察/判定/执行层；
//! - `TargetFacts` 只能通过 `target.sector_size()` 访问已解析几何，不能再读原始字段；
//! - 旧 GPT 站点与实际候选集合只能从 `SectorSize::ALLOWED` 派生，不得出现
//!   `[512, 4096]` 一类独立候选数组；
//! - 几何解析与候选枚举只允许在 `src/app/observe/geometry.rs` 和 core 扇区模块里发生。
//!
//! 门禁本身接受合成输入证明会变红：改写一处回退、直接读字段或硬编码候选数组都会
//! 让审计返回错误；登记表只记录允许的消费者锚点，并断言行数下限防空转。

use std::path::{Path, PathBuf};

mod support;

struct Rule {
    name: &'static str,
    needle: &'static str,
}

const RULES: &[Rule] = &[
    Rule {
        name: "resolved_sector_size_fallback",
        needle: "resolved_sector_size",
    },
    Rule {
        name: "image_fallback_512",
        needle: "unwrap_or(512",
    },
    Rule {
        name: "image_constant_fallback",
        needle: "unwrap_or(IMAGE_SECTOR_SIZE",
    },
    Rule {
        name: "sector_size_unwrap_or",
        needle: "sector_size().unwrap_or",
    },
    Rule {
        name: "hardcoded_candidate_pair",
        needle: "512,4096",
    },
    Rule {
        name: "hardcoded_candidate_pair_reversed",
        needle: "4096,512",
    },
];

/// 允许出现几何解析原语的唯一归属文件。
const GEOMETRY_OWNER: &str = "src/app/observe/geometry.rs";
const CORE_SECTOR_OWNER: &str = "crates/core/src/geometry/sector.rs";
const CORE_CREATE_OWNER: &str = "crates/core/src/table/create.rs";

struct Consumer {
    path: &'static str,
    anchor: &'static str,
}

/// 已登记的扇区消费者：每个消费点必须从 `TargetFacts`/几何上下文读取同一扇区。
const CONSUMERS: &[Consumer] = &[
    Consumer {
        path: GEOMETRY_OWNER,
        anchor: "handle.sector_size()",
    },
    Consumer {
        path: GEOMETRY_OWNER,
        anchor: "SectorSize::candidates",
    },
    Consumer {
        path: "src/app/observe/snapshot.rs",
        anchor: "GeometryContext",
    },
    Consumer {
        path: "src/app/observe/table.rs",
        anchor: "geometry.candidates()",
    },
    Consumer {
        path: "src/app/observe/filesystem.rs",
        anchor: "target.sector_size()",
    },
    Consumer {
        path: "src/app/observe/resize.rs",
        anchor: "target.sector_size()",
    },
    Consumer {
        path: "src/app/observe/edit.rs",
        anchor: "target.sector_size()",
    },
    Consumer {
        path: "src/app/observe/new.rs",
        anchor: "target.sector_size()",
    },
    Consumer {
        path: "src/app/decide/command/filesystem.rs",
        anchor: "target.sector_size()",
    },
    Consumer {
        path: "src/app/decide/command/new.rs",
        anchor: "target.sector_size()",
    },
    Consumer {
        path: "src/app/decide/command/edit.rs",
        anchor: "target.sector_size()",
    },
    Consumer {
        path: "src/app/decide/command/resize/mod.rs",
        anchor: "target.sector_size()",
    },
    Consumer {
        path: "src/app/decide/command/resize/table.rs",
        anchor: "target.sector_size()",
    },
    Consumer {
        path: "src/app/decide/command/resize/filesystem.rs",
        anchor: "target.sector_size()",
    },
    Consumer {
        path: "src/app/decide/command/resize/pv.rs",
        anchor: "target.sector_size()",
    },
    Consumer {
        path: "src/app/execute/filesystem/mod.rs",
        anchor: "planned_sector_size",
    },
    Consumer {
        path: "src/app/execute/preflight.rs",
        anchor: "GeometryContext::planned",
    },
    Consumer {
        path: CORE_CREATE_OWNER,
        anchor: "SectorSize::candidates",
    },
    Consumer {
        path: CORE_SECTOR_OWNER,
        anchor: "pub const ALLOWED",
    },
];

const MIN_FILES: usize = 80;
const MIN_ANCHORS: usize = 19;

/// 建表/清理路径：不得出现硬编码的允许扇区数组，候选集合只能从 `SectorSize` 派生。
const CREATE_CLEANUP: &[&str] = &[
    "crates/core/src/table/create.rs",
    "src/app/observe/new.rs",
    "src/app/observe/table.rs",
    "src/app/decide/command/new.rs",
];

const ALLOWED_SECTORS: &[u64] = &[512, 1024, 2048, 4096, 8192, 16384, 32768, 65536];

/// 找出代码文本里的 `[..]` 字面量，其中两项以上且全部是允许扇区尺寸的数组视为硬编码候选。
fn hardcoded_sector_arrays(code: &str) -> Vec<String> {
    let bytes = code.as_bytes();
    let mut found = Vec::new();
    let mut index = 0usize;
    while index < bytes.len() {
        if bytes[index] != b'[' {
            index += 1;
            continue;
        }
        let start = index + 1;
        let mut end = start;
        while end < bytes.len() && bytes[end] != b']' && bytes[end] != b'\n' {
            end += 1;
        }
        if end < bytes.len() && bytes[end] == b']' {
            let inner = &code[start..end];
            if !inner.contains('[')
                && inner
                    .split(',')
                    .all(|part| part.trim().chars().all(|c| c.is_ascii_digit()))
            {
                let numbers: Vec<u64> = inner
                    .split(',')
                    .filter_map(|part| part.trim().parse::<u64>().ok())
                    .collect();
                if numbers.len() >= 2 && numbers.iter().all(|size| ALLOWED_SECTORS.contains(size)) {
                    found.push(format!("[{}]", inner.trim()));
                }
            }
        }
        index += 1;
    }
    found
}

#[test]
fn sector_geometry_has_one_authority_and_no_new_fallback() {
    let base = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut walk_errors = Vec::new();
    let sources = support::rust_sources(base, false, &mut walk_errors)
        .unwrap_or_else(|errors| panic!("{}", errors.join("\n")));
    let stats = audit(&sources, base).unwrap_or_else(|errors| panic!("{}", errors.join("\n")));
    assert!(
        stats.files >= MIN_FILES,
        "扫描覆盖不足（{} < {MIN_FILES}），门禁可能空转",
        stats.files
    );
    assert!(
        stats.anchors >= MIN_ANCHORS,
        "消费者锚点命中不足（{} < {MIN_ANCHORS}），登记表可能已漂移",
        stats.anchors
    );
}

#[derive(Debug, Default)]
struct Stats {
    files: usize,
    anchors: usize,
}

fn audit(sources: &[(PathBuf, String)], base: &Path) -> Result<Stats, Vec<String>> {
    let mut errors = Vec::new();
    let mut stats = Stats::default();

    for (path, source) in sources {
        let relative = support::relative_path(base, path);
        if !relative.starts_with("src/") && !relative.starts_with("crates/") {
            continue;
        }
        stats.files += 1;
        let code = support::code_only(&support::non_test_code(source));
        let compact: String = code.chars().filter(|c| !c.is_whitespace()).collect();

        for rule in RULES {
            if compact.matches(rule.needle).count() > 0 {
                errors.push(format!(
                    "{relative} 命中禁止形态 `{}`（{}）：扇区解析必须走唯一几何上下文",
                    rule.needle, rule.name
                ));
            }
        }
        if CREATE_CLEANUP.contains(&relative.as_str()) {
            for literal in hardcoded_sector_arrays(&code) {
                errors.push(format!(
                    "{relative} 建表/清理路径硬编码扇区候选数组 `{literal}`：必须从 `SectorSize` 派生"
                ));
            }
        }

        // 原始字段读取：`target.sector_size` 后紧跟 `(` 才是方法调用。
        let mut from = 0usize;
        while let Some(at) = compact[from..].find("target.sector_size") {
            let absolute = from + at;
            let after = compact[absolute + "target.sector_size".len()..]
                .chars()
                .next();
            if after != Some('(') {
                errors.push(format!(
                    "{relative} 直接读取 `target.sector_size` 字段：必须经 `target.sector_size()` 统一几何口径"
                ));
            }
            from = absolute + "target.sector_size".len();
        }

        // 句柄扇区事实只能在几何归属模块读取（平台实现自身的 `fn sector_size` 不算）。
        if relative != GEOMETRY_OWNER
            && relative.starts_with("src/app/")
            && code.contains("handle.sector_size(")
        {
            errors.push(format!(
                "{relative} 绕开几何上下文直接读取 `handle.sector_size()`：解析只允许在 {GEOMETRY_OWNER}"
            ));
        }
        if relative != GEOMETRY_OWNER
            && relative.starts_with("src/app/")
            && code.contains("request.sector_size()")
        {
            errors.push(format!(
                "{relative} 绕开几何上下文直接读取 `request.sector_size()`：解析只允许在 {GEOMETRY_OWNER}"
            ));
        }
    }

    for consumer in CONSUMERS {
        let found = sources.iter().any(|(path, source)| {
            support::relative_path(base, path) == consumer.path
                && support::code_only(&support::non_test_code(source)).contains(consumer.anchor)
        });
        if found {
            stats.anchors += 1;
        } else {
            errors.push(format!(
                "登记消费者 {consumer_path} 缺少锚点 `{anchor}`：几何消费点已漂移",
                consumer_path = consumer.path,
                anchor = consumer.anchor
            ));
        }
    }

    if errors.is_empty() {
        Ok(stats)
    } else {
        Err(errors)
    }
}

#[test]
fn census_goes_red_on_a_new_direct_fallback_and_green_when_removed() {
    let base = Path::new(env!("CARGO_MANIFEST_DIR"));
    let bad = "fn probe(handle: &dyn TargetHandle, target: &TargetFacts) -> u64 {\n\
        let bytes = handle.resolved_sector_size().unwrap_or(512);\n\
        let field = target.sector_size;\n\
        let table = vec![512, 4096];\n\
        let fallback = view\n            .sector_size()\n            .unwrap_or(512);\n\
        bytes + field + table[0] + fallback\n\
    }\n";
    let sources = vec![(base.join("src/app/observe/fabricated.rs"), bad.to_owned())];
    let errors = audit(&sources, base).expect_err("新的直接回退必须导致门禁变红");
    let text = errors.join("\n");
    for needle in [
        "resolved_sector_size",
        "unwrap_or(512",
        "sector_size().unwrap_or",
        "target.sector_size",
        "512,4096",
    ] {
        assert!(
            text.contains(needle),
            "合成负例应报告 `{needle}`，实际：{text}"
        );
    }

    let good = "fn probe(target: &TargetFacts) -> u64 {\n\
        target.sector_size()\n\
    }\n";
    let sources = vec![(base.join("src/app/observe/geometry.rs"), good.to_owned())];
    let errors = audit(&sources, base).err().unwrap_or_default();
    assert!(
        !errors
            .iter()
            .any(|error| error.contains("禁止形态") || error.contains("直接读取")),
        "恢复为统一访问器后不应再命中禁止形态：{errors:?}"
    );
}

#[test]
fn create_and_cleanup_paths_cannot_hardcode_any_allowed_sector_array() {
    let synthetic = "fn sites() -> Vec<u64> { vec![1024, 2048] }\n";
    assert_eq!(
        hardcoded_sector_arrays(synthetic),
        vec!["[1024, 2048]".to_owned()],
        "合成负例必须被判为硬编码候选数组"
    );
    assert!(
        hardcoded_sector_arrays("fn sites() -> Vec<u64> { vec![0, 1, 2] }").is_empty(),
        "非扇区数组不得误报"
    );
    let base = Path::new(env!("CARGO_MANIFEST_DIR"));
    let bad = base.join("src/app/observe/new.rs");
    let mut fabricated = std::fs::read_to_string(&bad).expect("建表观察源码可读");
    fabricated.push_str("\nfn synthetic_candidates() -> [u64; 2] { [2048, 8192] }\n");
    let sources = vec![(bad, fabricated)];
    let errors = audit(&sources, base).expect_err("建表路径硬编码候选数组必须变红");
    assert!(
        errors
            .iter()
            .any(|error| error.contains("硬编码扇区候选数组")),
        "{errors:?}"
    );
}
