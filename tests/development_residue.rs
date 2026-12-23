//! 开发轮次编号与修改过程叙事的静态闸。
//!
//! 范围是 `src/`、`crates/core/src/` 的注释与 `tests/` 的完整源码和文件名。轮次编号与
//! 评审发现编号在 `tests/` 连同字符串、断言文本一起扫描；生产源码只扫注释，不扫字符串。
//! 操作顺序、状态变化和兼容格式描述不受限制。`accepted-residual` 登记的完整 D 标识与
//! `report-contract` 的完整 RC 标识按标识符豁免，没有文件级排除。

mod support;

use std::path::Path;

use support::{WalkOptions, comment_text, relative_path, root_src_core_and_tests};

const PLAN_PREFIX: &str = concat!("plan", "-v");
const REVIEW_PREFIX: &str = concat!("review", "-r");
const PROCESS_WORDS: &[&str] = &[
    concat!("原实", "现"),
    concat!("原", "先"),
    concat!("旧写", "法"),
    concat!("修", "复了"),
    concat!("历史", "遗留"),
    concat!("挪闸", "之前"),
];
const REPORT_CONTRACT_IDS: &[&str] = &[
    "RC-ROLLBACK-SUCCESS",
    "RC-SCAN-COMPLETE",
    "RC-POSTCONDITION-WRITTEN",
    "RC-DIAGNOSE-BOUNDED-UNKNOWN",
];

fn is_word_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_'
}

fn is_identifier_byte(byte: u8) -> bool {
    is_word_byte(byte) || byte == b'-'
}

fn prefixed_numbers(line: &str, prefix: &str) -> Vec<String> {
    line.match_indices(prefix)
        .filter_map(|(start, _)| {
            let digits = start + prefix.len();
            let bytes = line.as_bytes();
            let mut end = digits;
            while end < bytes.len() && bytes[end].is_ascii_digit() {
                end += 1;
            }
            (end > digits).then(|| line[start..end].to_owned())
        })
        .collect()
}

fn allowed_identifier(line: &str, start: usize, end: usize) -> bool {
    let bytes = line.as_bytes();
    let mut id_start = start;
    while id_start > 0 && is_identifier_byte(bytes[id_start - 1]) {
        id_start -= 1;
    }
    let mut id_end = end;
    while id_end < bytes.len() && is_identifier_byte(bytes[id_end]) {
        id_end += 1;
    }
    let id = &line[id_start..id_end];
    if id.starts_with("RC-") {
        return line.contains("report-contract:") && REPORT_CONTRACT_IDS.contains(&id);
    }
    if !id.starts_with("D-") {
        return false;
    }
    line.split("accepted-residual:")
        .nth(1)
        .and_then(|rest| rest.split_whitespace().next())
        .is_some_and(|registered| registered == id)
}

fn short_letter_numbers(line: &str) -> Vec<String> {
    let bytes = line.as_bytes();
    let mut found = Vec::new();
    for (index, &byte) in bytes.iter().enumerate() {
        if !matches!(byte, b'B' | b'K') {
            continue;
        }
        if index > 0 && is_word_byte(bytes[index - 1]) {
            continue;
        }
        let mut end = index + 1;
        while end < bytes.len() && bytes[end].is_ascii_digit() {
            end += 1;
        }
        let digits = end - index - 1;
        if !(1..=2).contains(&digits) || (end < bytes.len() && is_word_byte(bytes[end])) {
            continue;
        }
        if allowed_identifier(line, index, end) {
            continue;
        }
        found.push(line[index..end].to_owned());
    }
    found
}

fn k_suffix_tokens(line: &str) -> Vec<String> {
    let bytes = line.as_bytes();
    let mut found = Vec::new();
    for (index, _) in line.match_indices('_') {
        if !matches!(bytes.get(index + 1), Some(b'k' | b'K')) {
            continue;
        }
        let digits = index + 2;
        let mut end = digits;
        while end < bytes.len() && bytes[end].is_ascii_digit() {
            end += 1;
        }
        let count = end - digits;
        if (1..=2).contains(&count) && (end == bytes.len() || !is_word_byte(bytes[end])) {
            found.push(line[index..end].to_owned());
        }
    }
    found
}

fn round_tokens(line: &str) -> Vec<String> {
    let bytes = line.as_bytes();
    let mut found = Vec::new();
    for (index, _) in line.match_indices("round") {
        let end_prefix = index + "round".len();
        if index > 0 && is_word_byte(bytes[index - 1]) {
            continue;
        }
        let mut end = end_prefix;
        while end < bytes.len() && bytes[end].is_ascii_digit() {
            end += 1;
        }
        if end == end_prefix || (end < bytes.len() && is_word_byte(bytes[end])) {
            continue;
        }
        found.push(line[index..end].to_owned());
    }
    found
}

fn banned_tokens(line: &str) -> Vec<String> {
    let mut found = prefixed_numbers(line, PLAN_PREFIX);
    found.extend(prefixed_numbers(line, REVIEW_PREFIX));
    found.extend(round_tokens(line));
    found.extend(short_letter_numbers(line));
    found.extend(k_suffix_tokens(line));
    found.extend(
        PROCESS_WORDS
            .iter()
            .filter(|word| line.contains(**word))
            .map(|word| (*word).to_owned()),
    );
    found
}

fn comment_findings(source: &str) -> Vec<(usize, String)> {
    comment_text(source)
        .lines()
        .enumerate()
        .flat_map(|(index, line)| {
            banned_tokens(line)
                .into_iter()
                .map(move |token| (index + 1, token))
        })
        .collect()
}

/// 在完整源码（含字符串与断言文本）里查轮次编号。
fn round_findings(source: &str) -> Vec<(usize, String)> {
    source
        .lines()
        .enumerate()
        .flat_map(|(index, line)| {
            round_tokens(line)
                .into_iter()
                .chain(k_suffix_tokens(line))
                .map(move |token| (index + 1, token))
        })
        .collect()
}

fn review_finding_tokens(source: &str) -> Vec<String> {
    let bytes = source.as_bytes();
    let mut found = Vec::new();
    for (index, &byte) in bytes.iter().enumerate() {
        if !matches!(byte, b'C' | b'c') {
            continue;
        }
        if index > 0 && is_identifier_byte(bytes[index - 1]) {
            continue;
        }
        let mut end = index + 1;
        while end < bytes.len() && bytes[end].is_ascii_digit() {
            end += 1;
        }
        if end - index - 1 != 3 || (end < bytes.len() && is_identifier_byte(bytes[end])) {
            continue;
        }
        found.push(source[index..end].to_uppercase());
    }
    found
}

/// 生产源码只在注释投影里查评审编号；返回从 1 开始的行号与规范化编号。
fn production_review_findings(source: &str) -> Vec<(usize, String)> {
    comment_text(source)
        .lines()
        .enumerate()
        .flat_map(|(index, line)| {
            review_finding_tokens(line)
                .into_iter()
                .map(move |token| (index + 1, token))
        })
        .collect()
}

fn filename_tokens(name: &str) -> Vec<String> {
    let mut found = banned_tokens(name);
    let Some(stem) = name.strip_suffix(".rs") else {
        return found;
    };
    let bytes = stem.as_bytes();
    if bytes.first() == Some(&b'v') {
        let mut end = 1;
        while end < bytes.len() && bytes[end].is_ascii_digit() {
            end += 1;
        }
        if end > 1 && bytes.get(end) == Some(&b'_') {
            found.push(stem[..end].to_owned());
        }
    }
    found
}

#[test]
fn comments_and_test_filenames_carry_no_development_residue() {
    let base = Path::new(env!("CARGO_MANIFEST_DIR"));
    let files = support::collect_text(
        &root_src_core_and_tests(base),
        &WalkOptions::rust_text_track_errors(),
    )
    .unwrap_or_else(|errors| panic!("源码遍历失败：{}", errors.join("\n")));
    assert!(!files.is_empty(), "扫描面不得为空");

    let mut comment_lines = 0usize;
    let mut violations = Vec::new();
    for (path, source) in &files {
        let relative = relative_path(base, path);
        let in_tests = path.starts_with(base.join("tests"));
        let comments = comment_text(source);
        comment_lines += comments
            .lines()
            .filter(|line| !line.trim().is_empty())
            .count();
        for (line, token) in comment_findings(source) {
            violations.push(format!("{relative}:{line}: {token}"));
        }
        if in_tests {
            for (line, token) in round_findings(source) {
                violations.push(format!("{relative}:{line}: {token}"));
            }
            for token in review_finding_tokens(source) {
                violations.push(format!("{relative}: 测试文本含评审发现编号 {token}"));
            }
        } else {
            for (line, token) in production_review_findings(source) {
                violations.push(format!("{relative}:{line}: 生产注释含评审发现编号 {token}"));
            }
        }
        if in_tests && let Some(name) = path.file_name().and_then(|name| name.to_str()) {
            for token in filename_tokens(name) {
                violations.push(format!("{relative}: 文件名含 {token}"));
            }
        }
    }
    violations.sort();
    violations.dedup();
    assert!(comment_lines > 0, "注释扫描不得空转");
    assert!(
        violations.is_empty(),
        "开发过程残留只描述修改历史，不描述当前行为：\n{}",
        violations.join("\n")
    );
}

#[test]
fn the_judgement_rejects_each_development_form() {
    let plan = concat!("plan", "-v", "11");
    let review = concat!("review", "-r", "14");
    assert_eq!(banned_tokens(plan), vec![plan.to_owned()]);
    assert_eq!(banned_tokens(review), vec![review.to_owned()]);
    let round_marker = concat!("round", "9");
    assert_eq!(banned_tokens(round_marker), vec![round_marker.to_owned()]);
    assert!(banned_tokens("my_round9").is_empty());
    assert!(banned_tokens("roundtable").is_empty());
    let hyphenated_prefix = concat!("diskedit-", "round", "9", "-p01-cli");
    assert_eq!(
        banned_tokens(hyphenated_prefix),
        vec![round_marker.to_owned()]
    );
    let hyphenated_tail = concat!("round", "9", "-p01");
    assert_eq!(
        banned_tokens(hyphenated_tail),
        vec![round_marker.to_owned()]
    );
    let in_message = concat!("fn f() { assert!(false, \"", "round", "9", " 失败\"); }\n");
    assert_eq!(
        round_findings(in_message),
        vec![(1usize, round_marker.to_owned())]
    );
    let in_path = concat!("let root = \"/tmp/diskedit-", "round", "9", "-p01-cli\";");
    assert_eq!(
        round_findings(in_path),
        vec![(1usize, round_marker.to_owned())]
    );
    assert!(round_findings("let path = \"my_round9\";").is_empty());
    let finding = concat!("C0", "03");
    assert!(
        review_finding_tokens(concat!("foo_", "C0", "03")).is_empty(),
        "前面是下划线时属于更长的标识符"
    );
    assert!(
        review_finding_tokens(concat!("C0", "03", "_case")).is_empty(),
        "后面是下划线时属于更长的标识符"
    );
    assert!(
        review_finding_tokens(concat!("RC-", "C0", "03")).is_empty(),
        "前面是连字符时属于更长的标识符"
    );
    assert_eq!(
        review_finding_tokens(concat!("C0", "03")),
        vec![finding.to_owned()],
        "独立的三位评审编号仍拒绝"
    );
    let test_text = format!("fn f() {{ let marker = \"{finding}\"; }}");
    assert_eq!(
        review_finding_tokens(&test_text),
        vec![finding.to_owned()],
        "测试原文连同字符串一起扫描"
    );
    assert!(
        review_finding_tokens(concat!("C0", "3")).is_empty(),
        "两位编号不属于本闸"
    );
    assert!(
        review_finding_tokens(concat!("C0", "003")).is_empty(),
        "四位编号不得截断成三位"
    );
    assert!(
        review_finding_tokens(&format!(
            "let {} = 1; // RC-SCAN-COMPLETE",
            concat!("c", "1")
        ))
        .is_empty()
    );
    assert!(review_finding_tokens("fn retry_count() {}").is_empty());

    let production_comment = format!("// 按 {} 补上的拒绝分支", finding.to_lowercase());
    assert_eq!(
        production_review_findings(&production_comment),
        vec![(1usize, finding.to_owned())]
    );
    let product_string = format!("const HELP: &str = \"{finding}\";");
    assert!(
        production_review_findings(&product_string).is_empty(),
        "产品字符串不是过程注释"
    );
    let b24 = concat!("B", "24");
    let k11 = concat!("K", "11");
    assert_eq!(banned_tokens(b24), vec![b24.to_owned()]);
    assert_eq!(
        banned_tokens(&format!("按 {k11} 处理")),
        vec![k11.to_owned()]
    );
    for word in PROCESS_WORDS {
        assert_eq!(banned_tokens(word), vec![(*word).to_owned()]);
    }
    let k1 = concat!("_k", "1");
    assert_eq!(
        banned_tokens(&format!("fn f{k1}() {{}}")),
        vec![k1.to_owned()]
    );
    let k2_fn = format!("fn f{}() {{}}", concat!("_k", "2"));
    assert_eq!(round_findings(&k2_fn).len(), 1);
    assert!(k_suffix_tokens(concat!("_k", "123")).is_empty());
    assert!(k_suffix_tokens(concat!("_k", "8s")).is_empty());
    assert!(k_suffix_tokens(concat!("_K", "8s")).is_empty());
    let upper_label = concat!("_K", "1");
    assert_eq!(
        k_suffix_tokens(upper_label),
        vec![upper_label.to_owned()],
        "大写 K 词尾编号同样须识别"
    );
    assert_eq!(
        banned_tokens(&format!("fn f{upper_label}() {{}}")),
        vec![upper_label.to_owned()]
    );
    assert_eq!(
        round_findings(&format!("fn f{upper_label}() {{}}")).len(),
        1
    );
}

#[test]
fn current_behavior_and_registered_identifiers_pass() {
    let ordinary = "// 写盘之前复核；未使用的分支改为拒绝；几何描述盘上状态。";
    assert!(banned_tokens(ordinary).is_empty());
    assert!(k_suffix_tokens("fn walk_items() {} fn key_1() {} fn work_k() {}").is_empty());
    let residual = format!("D-{}", concat!("B", "24"));
    assert!(banned_tokens(&format!("// accepted-residual: {residual} — 保留边界")).is_empty());
    assert!(banned_tokens("// report-contract: RC-ROLLBACK-SUCCESS").is_empty());
    let unknown_contract = format!("// report-contract: RC-{}", concat!("K", "11"));
    assert!(!banned_tokens(&unknown_contract).is_empty());
    assert!(!banned_tokens(&format!("// {residual} 没有登记记号")).is_empty());

    let source = format!(
        "fn f() {{ let label = \"{}\"; }}\n// 当前不变量\n",
        concat!("plan", "-v", "11")
    );
    assert!(comment_findings(&source).is_empty());
}

#[test]
fn test_filename_generation_prefixes_are_rejected() {
    let old_name = concat!("v", "11_plan.rs");
    let generation = concat!("v1", "1");
    assert_eq!(filename_tokens(old_name), vec![generation.to_owned()]);
    assert!(filename_tokens("plan_validation.rs").is_empty());
    assert!(filename_tokens("cli_types_flags_usage.rs").is_empty());
    let round_marker = concat!("round", "9");
    let round_filename = concat!("diskedit-", "round", "9", "-p01-cli.rs");
    assert_eq!(
        filename_tokens(round_filename),
        vec![round_marker.to_owned()]
    );
    assert!(filename_tokens(concat!("my_", "round", "9", ".rs")).is_empty());
}
