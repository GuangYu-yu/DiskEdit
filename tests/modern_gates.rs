//! 类级守卫：显式例外必须登记、写原语与转换不得越界、扫描原语只有一份。
//!
//! 这些规则针对“同一形态再出现一次”的风险，而不是某个具体文件；新增违规会
//! 直接让对应的类级用例变红，不需要再补一条实例测试。

use std::path::{Path, PathBuf};

mod support;

use support::{WalkOptions, code_only, comments_only, non_test_code, relative_path, rust_sources};

/// 允许出现的 `allow` 属性：文件、属性文本与理由。
const ALLOWED: &[(&str, &str, &str)] = &[
    (
        "src/platform/mod.rs",
        "#![allow(unsafe_code)]",
        "平台边界必须调用宿主 syscall，unsafe 只能在这里出现；上层仍按安全接口调用。",
    ),
    (
        "src/platform/linux/carrier/qemu.rs",
        "#[allow(clippy::too_many_arguments)]",
        "QEMU 命令行由设备、内核、initramfs 等多组事实拼成，拆成结构体只会隐藏调用形状。",
    ),
    (
        "crates/core/src/fs/program.rs",
        "#[allow(non_upper_case_globals)]",
        "程序常量沿用外部工具的真实名字，改名会让注册表与工具输出对不上。",
    ),
];

/// 允许执行持久化写原语的位置：平台层实现与文档生成器。
fn write_exempt(relative: &str) -> bool {
    relative.starts_with("src/platform/") || relative.starts_with("src/bin/")
}

const WRITE_PRIMITIVES: &[&str] = &[
    "fs::write(",
    "fs::rename(",
    "fs::remove_file(",
    "fs::remove_dir_all(",
    ".set_len(",
    "create_new(true)",
];

fn base() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn production_sources() -> Vec<(String, String)> {
    let mut errors = Vec::new();
    let sources = rust_sources(&base(), false, &mut errors)
        .unwrap_or_else(|errors| panic!("{}", errors.join("\n")));
    sources
        .into_iter()
        .map(|(path, text)| (relative_path(&base(), &path), text))
        .collect()
}

#[test]
fn every_allow_is_registered_with_a_reason() {
    let mut found = Vec::new();
    for (relative, text) in production_sources() {
        for line in non_test_code(&text).lines() {
            let trimmed = line.trim();
            if trimmed.starts_with("#[allow(") || trimmed.starts_with("#![allow(") {
                found.push((relative.clone(), trimmed.to_owned()));
            }
        }
    }
    for (file, attribute) in found.iter() {
        let registered = ALLOWED
            .iter()
            .any(|(path, text, _)| path == file && text == attribute);
        assert!(
            registered,
            "{file} 的 {attribute} 没有登记理由；新增例外必须同时写明为什么"
        );
    }
    for (file, attribute, reason) in ALLOWED {
        assert!(!reason.trim().is_empty(), "{file} 的 {attribute} 缺少理由");
        assert!(
            found
                .iter()
                .any(|(path, text)| path == file && text == attribute),
            "{file} 登记了 {attribute}，但源码里已经不存在"
        );
    }
}

#[test]
fn a_module_level_allow_stays_inside_the_platform_boundary() {
    for (relative, text) in production_sources() {
        for line in non_test_code(&text).lines() {
            if line.trim().starts_with("#![allow(") {
                assert!(
                    relative.starts_with("src/platform/"),
                    "{relative} 在平台之外使用模块级 allow：{line}"
                );
            }
        }
    }
}

#[test]
fn production_code_does_not_transmute() {
    let mut offenders = Vec::new();
    for (relative, text) in production_sources() {
        if code_only(&non_test_code(&text)).contains("transmute") {
            offenders.push(relative);
        }
    }
    assert!(
        offenders.is_empty(),
        "生产代码不得使用 transmute：{offenders:?}"
    );
}

#[test]
fn persistent_write_primitives_stay_in_the_platform() {
    let mut offenders = Vec::new();
    for (relative, text) in production_sources() {
        if write_exempt(&relative) {
            continue;
        }
        let code = code_only(&non_test_code(&text));
        for primitive in WRITE_PRIMITIVES {
            if code.contains(primitive) {
                offenders.push(format!("{relative} 使用 {primitive}"));
            }
        }
    }
    assert!(
        offenders.is_empty(),
        "持久化写原语越出平台层：{offenders:?}"
    );
}

/// 只允许在 `tests/support` 定义的扫描原语。
///
/// 名单按名字判，只挡同名重写；换个名字重写一份不会被这里挡住，那种情况靠评审。
const SCANNER_PRIMITIVES: &[&str] = &[
    "fn code_only(",
    "fn non_test_code(",
    "fn rust_sources(",
    "fn relative_path(",
];

/// `files` 的元素是（仓库相对路径，源码）。抽成纯函数让拒绝分支能用合成文件集自测，
/// 不必在真实 tests/ 下留下会被其他守卫扫到的假定义。
fn scanner_redeclarations(files: &[(String, String)]) -> Vec<String> {
    let mut offenders = Vec::new();
    for (relative, text) in files {
        if relative.starts_with("tests/support/") {
            continue;
        }
        for line in non_test_code(text).lines() {
            let trimmed = line.trim_start();
            for primitive in SCANNER_PRIMITIVES {
                if trimmed.starts_with(primitive) {
                    offenders.push(format!("{relative} 重新定义了 {primitive}"));
                }
            }
        }
    }
    offenders
}

#[test]
fn scanner_primitives_are_not_redeclared_in_test_targets() {
    let root = base().join("tests");
    let files = support::collect_text(
        &[root],
        &WalkOptions {
            collect_errors: true,
            ..WalkOptions::rust_text()
        },
    )
    .unwrap_or_else(|errors: Vec<String>| panic!("{}", errors.join("\n")));
    let files: Vec<(String, String)> = files
        .into_iter()
        .map(|(path, text)| (relative_path(&base(), &path), text))
        .collect();
    let offenders = scanner_redeclarations(&files);
    assert!(
        offenders.is_empty(),
        "扫描原语只允许定义在 tests/support：{offenders:?}"
    );

    // 同一 oracle 的拒绝侧：禁用重复判定时必须在这里失败，而不能因真实树干净而假绿。
    let synthetic = vec![(
        "tests/synthetic_replay.rs".to_owned(),
        "fn code_only(source: &str) -> String { source.to_owned() }".to_owned(),
    )];
    assert_eq!(
        scanner_redeclarations(&synthetic),
        vec!["tests/synthetic_replay.rs 重新定义了 fn code_only("]
    );
}

#[test]
fn the_scanner_redeclaration_guard_rejects_a_synthetic_second_definition() {
    let files = vec![
        (
            "tests/support/mod.rs".to_owned(),
            "pub fn code_only(source: &str) -> String { source.to_owned() }".to_owned(),
        ),
        (
            "tests/uses_support.rs".to_owned(),
            "use support::code_only;\nfn scans(source: &str) -> String { code_only(source) }"
                .to_owned(),
        ),
        (
            "tests/synthetic_replay.rs".to_owned(),
            "fn code_only(source: &str) -> String { source.to_owned() }".to_owned(),
        ),
    ];
    let offenders = scanner_redeclarations(&files);
    assert_eq!(
        offenders,
        vec!["tests/synthetic_replay.rs 重新定义了 fn code_only("]
    );
}

#[test]
fn code_only_blanks_raw_and_prefixed_literals() {
    let source = concat!(
        "// fn commented() {}\n",
        "/* fn block_commented() {} */\n",
        "fn real() { let a = r#\"fn hidden() {}\"#; }\n",
        "fn more() { let b = br\"fn binary() {}\"; let c = b'x'; }\n",
        "fn quoted() -> &'static str { \"fn ordinary() {}\" }\n",
    );
    let code = code_only(source);
    assert!(code.contains("fn real()"), "{code}");
    assert!(!code.contains("commented"), "行注释应被抹掉：{code}");
    assert!(!code.contains("block_commented"), "块注释应被抹掉：{code}");
    assert!(!code.contains("hidden"), "raw string 内容应被抹掉：{code}");
    assert!(!code.contains("binary"), "字节 raw string 应被抹掉：{code}");
    assert!(!code.contains("ordinary"), "普通字符串应被抹掉：{code}");
    assert!(!code.contains("fn b"), "字符字面量不应被当成定义：{code}");
}

#[test]
fn comments_only_keeps_literal_anchors_and_blanks_comment_examples() {
    let source = concat!(
        "// node.join(\"partition\"); let fake = number as u32;\n",
        "let path = node.join(\"partition\");\n",
        "let number = text.trim().parse::<u32>()?;\n",
    );
    let uncommented = comments_only(source);
    assert!(
        !uncommented.contains("fake"),
        "注释示例必须抹掉：{uncommented}"
    );
    assert!(
        uncommented.contains("join(\"partition\")"),
        "路径字面量是扫描锚点，不能随注释一起抹掉：{uncommented}"
    );
}

#[test]
fn the_guard_visits_every_source_tree() {
    let seen: Vec<String> = production_sources()
        .into_iter()
        .map(|(relative, _)| relative)
        .collect();
    for prefix in ["src/app/", "src/platform/", "crates/"] {
        assert!(
            seen.iter().any(|path| path.starts_with(prefix)),
            "类级守卫没有看到 {prefix}"
        );
    }
    assert!(
        Path::new("src/app/cli/parse.rs").exists(),
        "守卫的根目录必须指向仓库"
    );
}

/// `unwrap_or(true)` 会把读失败折成“成立”；只有这两处保守默认允许存在。
const TRUE_DEFAULTS: &[(&str, &str)] = &[
    (
        "src/app/observe/new.rs",
        "记录没有任何帧时按未收尾处理：缺帧不能证明写入尚未开始。",
    ),
    (
        "src/app/execute/transaction.rs",
        "清理前的不变量检查无法读出结论时按“需要处理”继续，不能折成“已完成”。",
    ),
];

#[test]
fn conservative_true_defaults_are_registered() {
    let mut found = Vec::new();
    for (relative, text) in production_sources() {
        let code = code_only(&non_test_code(&text));
        if code.contains("unwrap_or(true)") {
            found.push(relative);
        }
    }
    let registered: Vec<String> = TRUE_DEFAULTS
        .iter()
        .map(|(file, _)| (*file).to_owned())
        .collect();
    let mut found_sorted = found.clone();
    found_sorted.sort();
    let mut registered_sorted = registered.clone();
    registered_sorted.sort();
    assert_eq!(
        found_sorted, registered_sorted,
        "unwrap_or(true) 的站点与登记不一致；新增站点必须说明为什么缺证据时按“成立”处理"
    );
    for (file, reason) in TRUE_DEFAULTS {
        assert!(!reason.trim().is_empty(), "{file} 的保守默认缺少理由");
    }
}

#[test]
fn a_missing_file_type_is_never_flattened_to_false() {
    let mut offenders = Vec::new();
    for (relative, text) in production_sources() {
        if code_only(&non_test_code(&text)).contains("unwrap_or(false)") {
            offenders.push(relative);
        }
    }
    assert!(offenders.is_empty(), "缺证据不得折成“不是”：{offenders:?}");
}

/// `join("partition")` 是字符串字面量，因此这里只去注释、不能清空字面量。
/// 返回从 1 开始的违规行号；窗口覆盖读取后的 match/解析分支。
fn lossy_sysfs_partition_casts(source: &str) -> Vec<usize> {
    let code = comments_only(&non_test_code(source));
    let lines: Vec<&str> = code.lines().collect();
    let mut flagged = Vec::new();
    for (index, line) in lines.iter().enumerate() {
        if !line.contains("join(\"partition\")") {
            continue;
        }
        let window = lines[index..(index + 6).min(lines.len())].join("\n");
        if window.contains("as u32") {
            flagged.push(index + 1);
        }
    }
    flagged
}

#[test]
fn the_sysfs_partition_attribute_is_parsed_losslessly() {
    let mut offenders = Vec::new();
    for (relative, text) in production_sources() {
        for line in lossy_sysfs_partition_casts(&text) {
            offenders.push(format!("{relative}:{line}"));
        }
    }
    assert!(
        offenders.is_empty(),
        "sysfs 分区号不得用 as u32 截断：{offenders:?}"
    );

    // 拒绝侧与真实扫描共用同一判定；删掉 join("partition") 锚点或 as u32 判定
    // 都会使本测试失败，而不是只留下一个永不触发的正向扫描。
    let cast = concat!(
        "fn partition_number(node: &Path) -> Result<u32, Error> {\n",
        "    let text = std::fs::read_to_string(node.join(\"partition\"))?;\n",
        "    let number = match text.trim().parse::<u64>() {\n",
        "        Ok(number) => number as u32,\n",
        "        Err(_) => return Err(Error::Invalid),\n",
        "    };\n",
        "    Ok(number)\n",
        "}\n",
    );
    assert_eq!(lossy_sysfs_partition_casts(cast), vec![2]);
}

#[test]
fn the_sysfs_guard_catches_a_synthetic_cast_but_not_parse() {
    let cast = r#"
fn partition_number(node: &Path) -> Result<u32, Error> {
    let text = std::fs::read_to_string(node.join("partition"))?;
    let number = match text.trim().parse::<u64>() {
        Ok(number) => number as u32,
        Err(_) => return Err(Error::Invalid),
    };
    Ok(number)
}
"#;
    assert_eq!(lossy_sysfs_partition_casts(cast), vec![3]);

    let parsed = r#"
fn partition_number(node: &Path) -> Result<u32, Error> {
    let text = std::fs::read_to_string(node.join("partition"))?;
    let number = match text.trim().parse::<u32>() {
        Ok(number) => number,
        Err(_) => return Err(Error::Invalid),
    };
    Ok(number)
}
"#;
    assert!(
        lossy_sysfs_partition_casts(parsed).is_empty(),
        "显式 parse 并处理失败不是 as 截断"
    );
}

// `non_test_code` 的控制用例：三份闸共用这个切法，它退回旧行为时最先在这里红。

/// 独立成行的 `#[cfg(test)] mod x;` 只跳自己那一行，后面的生产项必须还在。
#[test]
fn a_declaration_only_test_module_does_not_swallow_following_items() {
    let source = "pub fn before() {}\n#[cfg(test)]\nmod testutil;\npub fn after() {}\n";
    let production = non_test_code(source);
    assert!(production.contains("pub fn before"), "{production}");
    assert!(production.contains("pub fn after"), "{production}");
    assert!(!production.contains("mod testutil"), "{production}");
}

/// 属性与声明写在同一行时，同样只跳这一行。
#[test]
fn an_inline_declaration_only_test_module_keeps_following_items() {
    let source = "pub fn before() {}\n#[cfg(test)] mod testutil;\npub fn after() {}\n";
    let production = non_test_code(source);
    assert!(production.contains("pub fn after"), "{production}");
    assert!(!production.contains("testutil"), "{production}");
}

/// 属性与 item 之间夹着文档注释，item 整段（含文档）一起切掉。
#[test]
fn a_test_item_behind_a_doc_comment_is_removed_whole() {
    let source = concat!(
        "pub fn visible() {}\n",
        "#[cfg(test)]\n",
        "/// 只给测试用的构造器。\n",
        "pub fn for_test() {}\n",
        "pub fn tail() {}\n",
    );
    let production = non_test_code(source);
    assert!(production.contains("pub fn visible"), "{production}");
    assert!(production.contains("pub fn tail"), "{production}");
    assert!(!production.contains("for_test"), "{production}");
    assert!(
        !production.contains("只给测试用"),
        "测试项的文档注释必须随项切掉，否则投影不是可解析的 Rust：{production}"
    );
}

/// 测试项前面的文档注释与属性属于该项，不能留在空处。
#[test]
fn a_doc_comment_above_the_test_attribute_is_removed_with_the_item() {
    let source = concat!(
        "pub fn keep() {}\n",
        "/// 仅供测试模块构造。\n",
        "#[cfg(test)]\n",
        "pub(crate) const fn for_test() -> u8 { 0 }\n",
        "pub fn also_keep() {}\n",
    );
    let production = non_test_code(source);
    assert!(production.contains("pub fn keep"), "{production}");
    assert!(production.contains("pub fn also_keep"), "{production}");
    assert!(!production.contains("for_test"), "{production}");
    assert!(!production.contains("仅供测试模块构造"), "{production}");
}
