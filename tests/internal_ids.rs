//! 生产代码的字符串字面量里不得出现内部编号。
//!
//! 编号形态是闭集：`D-` 后接大写字母、数字或连字符，`T` 后接四位数字，`GPT-` 后接数字。
//! 这些编号属于任务与记录体系，出现在用户可见文本里就是泄漏。扫描面是 `src/` 与
//! `crates/*/src` 的字面量视图（[`support::literal_text`]）；注释里的编号是正当的，
//! 不参与判红。
//!
//! 边界：只认字面量里逐字拼出的编号。运行时拼出来的同名文本不在识别面内。

mod support;

use std::path::Path;

use support::{WalkOptions, collect_text, literal_text, relative_path, root_src_and_crate_srcs};

/// 从字面量视图里取出所有内部编号。
fn violations(view: &str) -> Vec<String> {
    let bytes = view.as_bytes();
    let mut found = Vec::new();
    let mut index = 0;
    while index < bytes.len() {
        let d_prefixed = bytes[index] == b'D' && bytes.get(index + 1) == Some(&b'-');
        let gpt_prefixed = bytes[index..].starts_with(b"GPT-");
        if d_prefixed || gpt_prefixed {
            let head = if gpt_prefixed { 4 } else { 2 };
            let mut end = index + head;
            while end < bytes.len()
                && (bytes[end].is_ascii_uppercase()
                    || bytes[end].is_ascii_digit()
                    || bytes[end] == b'-')
            {
                end += 1;
            }
            if end > index + head {
                found.push(view[index..end].to_owned());
                index = end;
                continue;
            }
        } else if bytes[index] == b'T' {
            let mut end = index + 1;
            while end < bytes.len() && bytes[end].is_ascii_digit() {
                end += 1;
            }
            if end - index - 1 == 4 {
                found.push(view[index..end].to_owned());
                index = end;
                continue;
            }
        }
        index += 1;
    }
    found
}

#[test]
fn string_literals_carry_no_internal_ids() {
    let base = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut errors = Vec::new();
    let roots = root_src_and_crate_srcs(base, &mut errors);
    assert!(errors.is_empty(), "源码遍历失败：{errors:?}");
    let files = collect_text(&roots, &WalkOptions::rust_text())
        .unwrap_or_else(|errors| panic!("源码遍历失败：{}", errors.join("\n")));

    let mut spans = 0usize;
    let mut offenders = Vec::new();
    for (path, text) in &files {
        let (view, count) = literal_text(text);
        spans += count;
        for id in violations(&view) {
            offenders.push(format!("{}: {id}", relative_path(base, path)));
        }
    }
    assert!(!files.is_empty(), "扫描面必须覆盖 src/ 与 crates/*/src");
    assert!(spans > 0, "字面量跨度为 0，说明扫描面或词法器失效");
    assert!(
        offenders.is_empty(),
        "生产代码的字面量里出现内部编号：{offenders:?}"
    );
}

/// 夹具：判据本身要能分开「字面量里的编号」与「注释里的编号」。
#[test]
fn the_judgement_reads_literals_and_ignores_comments() {
    let leaked = "fn f() -> &'static str { \"D-ABC-1\" }\n";
    let (view, spans) = literal_text(leaked);
    assert!(spans > 0, "夹具应有字面量");
    assert_eq!(violations(&view), vec!["D-ABC-1".to_owned()]);

    let commented = "// 记录 D-ABC-1 与 T1234 与 GPT-7 的来历\nfn f() {}\n";
    let (view, _) = literal_text(commented);
    assert!(
        violations(&view).is_empty(),
        "注释里的编号不应被判红：{:?}",
        violations(&view)
    );

    let task = "let note = \"T1234\";\n";
    assert_eq!(violations(&literal_text(task).0), vec!["T1234".to_owned()]);
}
