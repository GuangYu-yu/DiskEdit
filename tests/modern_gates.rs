//! 类级守卫：显式例外必须登记、写原语与转换不得越界、扫描原语只有一份。
//!
//! 这些规则针对“同一形态再出现一次”的风险，而不是某个具体文件；新增违规会
//! 直接让对应的类级用例变红，不需要再补一条实例测试。

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use syn::visit::Visit as _;

mod support;

use support::process_command::{command_new_calls, process_command_imports};
use support::{
    WalkOptions, code_only, comments_only, literal_text, non_test_code, relative_path, rust_sources,
};

/// 允许出现的 `allow` 属性：文件、属性文本与理由。
const ALLOWED: &[(&str, &str, &str)] = &[
    (
        "src/platform/mod.rs",
        "#![allow(unsafe_code)]",
        "平台边界必须调用宿主 syscall，unsafe 只能在这里出现；上层仍按安全接口调用。",
    ),
    (
        "src/platform/mod.rs",
        "#[cfg_attr(not(target_os = \"linux\"), allow(dead_code))]",
        "载体计划身份只在 Linux 后端读取；其他目标保留同一平台端口类型，但不把未使用方法当成死代码。",
    ),
    (
        "src/platform/mod.rs",
        "#[cfg_attr(not(target_os = \"linux\"), allow(dead_code))]",
        "载体计划长度只在 Linux 后端读取；其他目标保留同一平台端口类型，但不把未使用方法当成死代码。",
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
    (
        "src/app/cli/declare.rs",
        "#[allow(clippy::too_many_arguments)]",
        "命令面形态构造器是静态表格数据，一次调用同时给出语法、白名单、判别项、目标后缀、位置参数、值域覆盖、效果与示例；拆成中间结构只会把同一行声明拆散。",
    ),
];

/// 允许执行持久化写原语的位置：平台层实现与文档生成器。
fn write_exempt(relative: &str) -> bool {
    relative.starts_with("src/platform/") || relative.starts_with("src/bin/")
}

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

/// 生产 AST 全集：纯 AST 剔除测试项，并跳过外部 `#[cfg(test)]` 子模块文件。
fn production_ast_sources() -> Vec<(String, syn::File)> {
    let base = base();
    let mut out = Vec::new();
    for (relative, text) in production_sources() {
        if support::is_cfg_test_module(&base.join(&relative)) {
            continue;
        }
        out.push((relative, support::production_ast::production_ast(&text)));
    }
    assert!(
        out.len() >= 90,
        "生产 AST 文件数不得异常缩水（检查路径或过滤条件失效）：{}",
        out.len()
    );
    out
}

/// 从属性的 token 流里收集直接 `allow(...)` 与 `cfg_attr(..., allow(...))`。
///
/// 只展开一层 cfg_attr 的参数，不把 `cfg_attr` 里的其他配置误当成 allow；也不扫描
/// 宏展开后生成的属性。返回的是完整属性文本，供存在性差集逐字登记。
fn allow_attributes(file: &syn::File, source: &str) -> Vec<String> {
    struct Allows {
        attributes: Vec<String>,
        direct_counts: BTreeMap<String, usize>,
    }

    impl<'ast> syn::visit::Visit<'ast> for Allows {
        fn visit_attribute(&mut self, attribute: &'ast syn::Attribute) {
            let is_allow = attribute.path().is_ident("allow");
            let is_cfg_attr = attribute.path().is_ident("cfg_attr");
            if is_allow || (is_cfg_attr && cfg_attr_contains_allow(&attribute.meta)) {
                let text = normalized_attribute(attribute);
                if is_allow {
                    *self.direct_counts.entry(text.clone()).or_insert(0) += 1;
                }
                self.attributes.push(text);
            }
        }
    }

    let mut visitor = Allows {
        attributes: Vec::new(),
        direct_counts: BTreeMap::new(),
    };
    syn::visit::Visit::visit_file(&mut visitor, file);

    // `macro_rules!` 的函数体在 AST 中只是 token 流。逐行补回其中的直接 allow，
    // 但按同一文本的数量扣除 AST 已覆盖项；宏内 cfg_attr 仍未展开，不在此推断。
    for line in source.lines() {
        let Some(text) = line_direct_allow_attribute(line) else {
            continue;
        };
        if let Some(remaining) = visitor.direct_counts.get_mut(&text)
            && *remaining > 0
        {
            *remaining -= 1;
            continue;
        }
        visitor.attributes.push(text);
    }
    visitor.attributes
}

/// 截取行首完整的直接 allow 属性；属性后可能与项写在同一行。
fn line_direct_allow_attribute(line: &str) -> Option<String> {
    let line = line.trim_start();
    if !(line.starts_with("#[allow(") || line.starts_with("#![allow(")) {
        return None;
    }
    let mut depth = 0usize;
    for (index, byte) in line.bytes().enumerate() {
        match byte {
            b'[' => depth += 1,
            b']' => {
                depth -= 1;
                if depth == 0 {
                    return Some(canonical_attribute(&line[..=index]));
                }
            }
            _ => {}
        }
    }
    None
}

fn cfg_attr_contains_allow(meta: &syn::Meta) -> bool {
    let syn::Meta::List(list) = meta else {
        return false;
    };
    let Ok(arguments) = list.parse_args_with(
        syn::punctuated::Punctuated::<syn::Meta, syn::Token![,]>::parse_terminated,
    ) else {
        return false;
    };
    arguments.iter().skip(1).any(|argument| match argument {
        argument if argument.path().is_ident("allow") => true,
        syn::Meta::List(_) if argument.path().is_ident("cfg_attr") => {
            cfg_attr_contains_allow(argument)
        }
        syn::Meta::Path(_) | syn::Meta::List(_) | syn::Meta::NameValue(_) => false,
    })
}

fn normalized_attribute(attribute: &syn::Attribute) -> String {
    let syn::Meta::List(list) = &attribute.meta else {
        panic!(
            "allow/cfg_attr 属性应是参数列表：{}",
            attribute.path().segments.len()
        );
    };
    let style = match attribute.style {
        syn::AttrStyle::Outer => "#[",
        syn::AttrStyle::Inner(_) => "#![",
    };
    let path = list
        .path
        .segments
        .iter()
        .map(|segment| segment.ident.to_string())
        .collect::<Vec<_>>()
        .join("::");
    let tokens: String = list.tokens.to_string().split_whitespace().collect();
    format!("{style}{path}({tokens})]")
}

/// 源码登记保留可读空格；比较时统一去掉 token 间空白。
fn canonical_attribute(text: &str) -> String {
    text.split_whitespace().collect()
}

/// `(文件, 规范化属性)` 集合的未登记项与失效登记项。
fn allow_registration_differences(
    found: &[(String, String)],
    registered: &[(&str, &str, &str)],
) -> (Vec<String>, Vec<String>) {
    let mut found_counts = BTreeMap::<(&str, &str), usize>::new();
    for (file, attribute) in found {
        *found_counts
            .entry((file.as_str(), attribute.as_str()))
            .or_insert(0) += 1;
    }
    let mut registered_counts = BTreeMap::<(&str, String), usize>::new();
    for (file, attribute, reason) in registered {
        assert!(!reason.trim().is_empty(), "{file} 的 {attribute} 缺少理由");
        *registered_counts
            .entry((file, canonical_attribute(attribute)))
            .or_insert(0) += 1;
    }

    let mut unregistered = Vec::new();
    for ((file, attribute), count) in &found_counts {
        let extra = count.saturating_sub(
            *registered_counts
                .get(&(*file, (*attribute).to_owned()))
                .unwrap_or(&0),
        );
        for _ in 0..extra {
            unregistered.push(format!("{file}: {attribute}"));
        }
    }
    let mut missing = Vec::new();
    for ((file, attribute), count) in &registered_counts {
        let absent =
            count.saturating_sub(*found_counts.get(&(*file, attribute.as_str())).unwrap_or(&0));
        for _ in 0..absent {
            missing.push(format!("{file}: 登记了 {attribute}，但源码里已经不存在"));
        }
    }
    (unregistered, missing)
}

fn parse_production(path: &str, source: &str) -> syn::File {
    syn::parse_file(source).unwrap_or_else(|error| panic!("{path} 生产投影无法解析：{error}"))
}

#[test]
fn every_allow_is_registered_with_a_reason() {
    let mut found = Vec::new();
    for (relative, text) in production_sources() {
        let production = non_test_code(&text);
        let syntax = parse_production(&relative, &production);
        for attribute in allow_attributes(&syntax, &production) {
            found.push((relative.clone(), attribute));
        }
    }
    let (unregistered, missing) = allow_registration_differences(&found, ALLOWED);
    assert!(
        unregistered.is_empty(),
        "以下 allow 没有登记理由；新增例外必须同时写明为什么：\n{}",
        unregistered.join("\n")
    );
    assert!(
        missing.is_empty(),
        "以下登记属性已不存在：\n{}",
        missing.join("\n")
    );
}

#[test]
fn cfg_attr_allows_join_registration_and_missing_existence_checks() {
    let source = concat!(
        "#[cfg_attr(not(target_os = \"linux\"), allow(dead_code))]\n",
        "fn only_used_on_linux() {}\n"
    );
    let syntax = syn::parse_file(source).expect("合成属性可解析");
    let found: Vec<(String, String)> = allow_attributes(&syntax, source)
        .into_iter()
        .map(|attribute| ("src/synthetic.rs".to_owned(), attribute))
        .collect();
    assert_eq!(
        found,
        vec![(
            "src/synthetic.rs".to_owned(),
            canonical_attribute("#[cfg_attr(not(target_os = \"linux\"), allow(dead_code))]")
        )]
    );

    let registered = [(
        "src/synthetic.rs",
        "#[cfg_attr(not(target_os = \"linux\"), allow(dead_code))]",
        "合成拒侧理由",
    )];
    let (unregistered, missing) = allow_registration_differences(&found, &registered);
    assert!(unregistered.is_empty() && missing.is_empty());

    let (unregistered, _) = allow_registration_differences(&found, &[]);
    assert_eq!(unregistered.len(), 1, "cfg_attr allow 必须进入未登记差集");
    let (_, missing) = allow_registration_differences(&[], &registered);
    assert_eq!(missing.len(), 1, "登记后不存在仍必须报红");

    let direct_source = "#[allow(dead_code)] fn f() {}";
    let direct = syn::parse_file(direct_source).unwrap();
    assert_eq!(allow_attributes(&direct, direct_source).len(), 1);
    let macro_source = concat!(
        "macro_rules! program {() => {\n",
        "    #[allow(non_upper_case_globals)]\n",
        "    impl Program {}\n",
        "};}\n"
    );
    let macro_file = syn::parse_file(macro_source).unwrap();
    let macro_attributes = allow_attributes(&macro_file, macro_source);
    assert_eq!(
        macro_attributes.len(),
        1,
        "宏内直接 allow 需补扫一次，不能重复"
    );
    let nested_source =
        "#[cfg_attr(unix, cfg_attr(not(target_os = \"linux\"), allow(dead_code)))] fn f() {}";
    let nested = syn::parse_file(nested_source).unwrap();
    assert_eq!(
        allow_attributes(&nested, nested_source).len(),
        1,
        "嵌套 cfg_attr 内层的 allow 也必须进入差集"
    );
    let other_source = "#[cfg_attr(unix, path = \"unix.rs\")] mod platform;";
    let other_cfg = syn::parse_file(other_source).unwrap();
    assert!(
        allow_attributes(&other_cfg, other_source).is_empty(),
        "不能把 cfg_attr 的非 allow 参数扩大成豁免"
    );
}

fn inner_allow_count(file: &syn::File) -> usize {
    struct InnerAllows {
        count: usize,
    }
    impl<'ast> syn::visit::Visit<'ast> for InnerAllows {
        fn visit_attribute(&mut self, attr: &'ast syn::Attribute) {
            if matches!(attr.style, syn::AttrStyle::Inner(_)) && attr.path().is_ident("allow") {
                self.count += 1;
            }
            syn::visit::visit_attribute(self, attr);
        }
    }
    let mut visitor = InnerAllows { count: 0 };
    syn::visit::Visit::visit_file(&mut visitor, file);
    visitor.count
}

#[test]
fn a_module_level_allow_stays_inside_the_platform_boundary() {
    let mut inner_in_platform = 0usize;
    for (relative, file) in production_ast_sources() {
        let count = inner_allow_count(&file);
        if count > 0 {
            assert!(
                relative.starts_with("src/platform/"),
                "{relative} 在平台之外使用模块级内层 allow 属性"
            );
        }
        if relative.starts_with("src/platform/") {
            inner_in_platform += count;
        }
    }
    assert!(
        inner_in_platform >= 1,
        "平台内层 allow 扫描必须命中非零锚点"
    );
}

fn has_transmute_call(file: &syn::File) -> bool {
    struct TransmutePath {
        found: bool,
    }
    impl<'ast> syn::visit::Visit<'ast> for TransmutePath {
        fn visit_path(&mut self, path: &'ast syn::Path) {
            if path.segments.iter().any(|seg| seg.ident == "transmute") {
                self.found = true;
            }
            syn::visit::visit_path(self, path);
        }
    }
    let mut visitor = TransmutePath { found: false };
    syn::visit::Visit::visit_file(&mut visitor, file);
    visitor.found
}

#[test]
fn production_code_does_not_transmute() {
    let mut offenders = Vec::new();
    for (relative, file) in production_ast_sources() {
        if has_transmute_call(&file) {
            offenders.push(relative);
        }
    }
    assert!(
        offenders.is_empty(),
        "生产代码不得使用 transmute：{offenders:?}"
    );
}

/// 按 AST 调用形态识别持久写原语；不受空白、注释、字符串字面量、`fs` 别名、
/// `File::create` 或 `OpenOptions` 布尔构造器干扰。
fn write_primitive_calls(file: &syn::File) -> usize {
    const FS_METHODS: &[&str] = &["write", "rename", "remove_file", "remove_dir_all", "copy"];
    struct Writes {
        count: usize,
        fs_aliases: BTreeSet<String>,
        fs_imports: BTreeSet<String>,
        file_aliases: BTreeSet<String>,
    }
    impl Writes {
        fn record_use_tree(&mut self, tree: &syn::UseTree, under_std: bool, under_fs: bool) {
            match tree {
                syn::UseTree::Path(path) => {
                    let next_std = under_std || path.ident == "std";
                    let next_fs = under_fs || (next_std && path.ident == "fs");
                    self.record_use_tree(&path.tree, next_std, next_fs);
                }
                syn::UseTree::Name(name) => {
                    let ident = name.ident.to_string();
                    if under_fs {
                        if FS_METHODS.contains(&ident.as_str()) {
                            self.fs_imports.insert(ident);
                        } else if ident == "File" {
                            self.file_aliases.insert("File".to_owned());
                        } else if ident == "self" {
                            self.fs_aliases.insert("fs".to_owned());
                        }
                    } else if under_std && ident == "fs" {
                        self.fs_aliases.insert("fs".to_owned());
                    }
                }
                syn::UseTree::Rename(rename) => {
                    let ident = rename.ident.to_string();
                    if under_fs {
                        if FS_METHODS.contains(&ident.as_str()) {
                            self.fs_imports.insert(rename.rename.to_string());
                        } else if ident == "File" {
                            self.file_aliases.insert(rename.rename.to_string());
                        } else if ident == "self" {
                            self.fs_aliases.insert(rename.rename.to_string());
                        }
                    } else if under_std && ident == "fs" {
                        self.fs_aliases.insert(rename.rename.to_string());
                    }
                }
                syn::UseTree::Group(group) => {
                    for item in &group.items {
                        self.record_use_tree(item, under_std, under_fs);
                    }
                }
                syn::UseTree::Glob(_) => {
                    if under_fs {
                        self.fs_imports
                            .extend(FS_METHODS.iter().map(|name| (*name).to_owned()));
                    } else if under_std {
                        self.fs_aliases.insert("fs".to_owned());
                    }
                }
            }
        }
    }
    impl<'ast> syn::visit::Visit<'ast> for Writes {
        fn visit_item_use(&mut self, item: &'ast syn::ItemUse) {
            self.record_use_tree(&item.tree, false, false);
            syn::visit::visit_item_use(self, item);
        }
        fn visit_expr_call(&mut self, call: &'ast syn::ExprCall) {
            if let syn::Expr::Path(path) = &*call.func {
                let segments: Vec<String> = path
                    .path
                    .segments
                    .iter()
                    .map(|seg| seg.ident.to_string())
                    .collect();
                let fs_call = segments.len() >= 2
                    && self.fs_aliases.contains(&segments[segments.len() - 2])
                    && segments
                        .last()
                        .is_some_and(|last| FS_METHODS.contains(&last.as_str()));
                let imported_fs_call = segments.len() == 1
                    && segments
                        .first()
                        .is_some_and(|name| self.fs_imports.contains(name));
                let creates_file = segments.len() >= 2
                    && self.file_aliases.contains(&segments[segments.len() - 2])
                    && segments
                        .last()
                        .is_some_and(|last| last == "create" || last == "create_new");
                if fs_call || imported_fs_call || creates_file {
                    self.count += 1;
                }
            }
            syn::visit::visit_expr_call(self, call);
        }

        fn visit_expr_method_call(&mut self, call: &'ast syn::ExprMethodCall) {
            let true_bool_argument = call.args.len() == 1
                && matches!(
                    call.args.first(),
                    Some(syn::Expr::Lit(lit)) if matches!(&lit.lit, syn::Lit::Bool(b) if b.value)
                );
            let is_create_new_true = call.method == "create_new" && true_bool_argument;
            let is_open_options_write = matches!(
                call.method.to_string().as_str(),
                "write" | "append" | "create"
            ) && true_bool_argument;
            if call.method == "set_len" || is_create_new_true || is_open_options_write {
                self.count += 1;
            }
            syn::visit::visit_expr_method_call(self, call);
        }
    }
    let mut visitor = Writes {
        count: 0,
        fs_aliases: ["fs".to_owned()].into_iter().collect(),
        fs_imports: BTreeSet::new(),
        file_aliases: ["File".to_owned()].into_iter().collect(),
    };
    syn::visit::Visit::visit_file(&mut visitor, file);
    visitor.count
}

#[test]
fn persistent_write_ast_guard_catches_alias_and_create_forms() {
    for source in [
        "use std::fs as files; fn f() { files::write(p, b); }",
        "use std::fs::{self as files}; fn f() { files::write(p, b); }",
        "use std::fs::{copy}; fn f() { copy(a, b); }",
        "fn f() { File::create(p); }",
        "use std::fs::File as F; fn f(p: &Path) { F::create(p); }",
        "fn f() { OpenOptions::new().write(true).open(p); }",
        "fn f() { OpenOptions::new().append(true).open(p); }",
        "fn f() { handle.set_len(0); }",
    ] {
        let file = syn::parse_file(source).expect("synthetic source parses");
        assert!(
            write_primitive_calls(&file) > 0,
            "persistent write gate must catch: {source}"
        );
    }
}

#[test]
fn persistent_write_primitives_stay_in_the_platform() {
    let mut offenders = Vec::new();
    let mut exempt_hits = 0usize;
    for (relative, file) in production_ast_sources() {
        let hits = write_primitive_calls(&file);
        if write_exempt(&relative) {
            exempt_hits += hits;
            continue;
        }
        if hits > 0 {
            offenders.push(format!("{relative} 有 {hits} 处持久写原语调用"));
        }
    }
    assert!(
        offenders.is_empty(),
        "持久化写原语越出平台层：{offenders:?}"
    );
    assert!(
        exempt_hits >= 10,
        "平台层写原语 AST 扫描必须命中足够的真实调用（命中数 {exempt_hits}）"
    );
}

/// 只允许在 `tests/support` 定义的扫描原语。
///
/// 名单按函数名判（AST `ItemFn` 签名，覆盖 `pub`/`unsafe`/`const`/任意空白），
/// 只覆盖同名重写；换名重写不在本检查范围内。
const SCANNER_PRIMITIVES: &[&str] = &[
    "code_only",
    "non_test_code",
    "rust_sources",
    "relative_path",
];

/// `files` 的元素是（仓库相对路径，源码）。抽成纯函数让拒绝分支能用合成文件集自测，
/// 不必在真实 tests/ 下留下会被其他守卫扫到的假定义。
fn scanner_redeclarations(files: &[(String, String)]) -> Vec<String> {
    struct Decls {
        hits: Vec<String>,
    }
    impl<'ast> syn::visit::Visit<'ast> for Decls {
        fn visit_item_fn(&mut self, item: &'ast syn::ItemFn) {
            if SCANNER_PRIMITIVES.contains(&item.sig.ident.to_string().as_str()) {
                self.hits.push(format!("{}(...)", item.sig.ident));
            }
            syn::visit::visit_item_fn(self, item);
        }
    }

    let mut offenders = Vec::new();
    for (relative, text) in files {
        if relative.starts_with("tests/support/") {
            continue;
        }
        let syntax = syn::parse_file(text).expect("测试目标源码应可解析");
        let mut decls = Decls { hits: Vec::new() };
        syn::visit::Visit::visit_file(&mut decls, &syntax);
        for name in decls.hits {
            offenders.push(format!("{relative} 重新定义了 fn {name}"));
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
    assert!(
        files.len() >= 50,
        "tests/ 下测试目标文件扫描下限：{}",
        files.len()
    );
    let offenders = scanner_redeclarations(&files);
    assert!(
        offenders.is_empty(),
        "扫描原语只允许定义在 tests/support：{offenders:?}"
    );

    let synthetic = vec![(
        "tests/synthetic_replay.rs".to_owned(),
        "pub unsafe fn  code_only (source: &str) -> String { source.to_owned() }".to_owned(),
    )];
    assert_eq!(
        scanner_redeclarations(&synthetic),
        vec!["tests/synthetic_replay.rs 重新定义了 fn code_only(...)"]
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
        vec!["tests/synthetic_replay.rs 重新定义了 fn code_only(...)"]
    );
}

/// 返回直接读取 `CARGO_BIN_EXE_DiskEdit` 的 `env!` 调用数。
fn direct_product_binary_env_reads(source: &str) -> usize {
    struct Reads {
        count: usize,
    }

    impl<'ast> syn::visit::Visit<'ast> for Reads {
        fn visit_macro(&mut self, mac: &'ast syn::Macro) {
            if mac.path.is_ident("env") && mac.tokens.to_string().contains("CARGO_BIN_EXE_DiskEdit")
            {
                self.count += 1;
            }
            syn::visit::visit_macro(self, mac);
        }
    }

    let syntax = syn::parse_file(source).expect("测试源码应可解析");
    let mut visitor = Reads { count: 0 };
    syn::visit::Visit::visit_file(&mut visitor, &syntax);
    visitor.count
}

fn process_constructor_violations(relative: &str, source: &str) -> Vec<String> {
    let mut violations = Vec::new();
    let imports = process_command_imports(source);
    if imports > 0 {
        violations.push(format!(
            "{relative}: {imports} 处导入 std::process::Command；测试进程构造统一经 support::process，命令对象留在 support/process.rs"
        ));
    }
    let constructors = command_new_calls(source);
    if constructors > 0 {
        violations.push(format!(
            "{relative}: {constructors} 处 Command::new；改用 support::process 的 product/external/cargo/docsgen，统一临时 HOME/XDG/TMP 生命周期"
        ));
    }
    let product_paths = direct_product_binary_env_reads(source);
    if product_paths > 0 {
        violations.push(format!(
            "{relative}: {product_paths} 处直接读取产品路径；改用 support::process::Scenario::binary 或 diskedit"
        ));
    }
    violations
}

#[test]
fn test_processes_enter_only_through_the_isolated_support_constructors() {
    let tests = base().join("tests");
    let files = support::collect_text(
        &[tests],
        &WalkOptions {
            collect_errors: true,
            ..WalkOptions::rust_text()
        },
    )
    .unwrap_or_else(|errors| panic!("{}", errors.join("\n")));
    let mut violations = Vec::new();
    for (path, source) in files {
        let relative = relative_path(&base(), &path);
        if relative == "tests/support/process.rs" {
            continue;
        }
        violations.extend(process_constructor_violations(&relative, &source));
    }
    assert!(
        violations.is_empty(),
        "发现绕过统一入口的测试进程构造：\n{}",
        violations.join("\n")
    );

    let saved_binary = concat!(
        "fn run(program: std::path::PathBuf) {{\n",
        "    let binary = support::process::Scenario::binary();\n",
        "    let _ = std::process::Command::new(binary);\n",
        "    let _ = std::process::Command::new(program);\n",
        "}}\n"
    );
    assert_eq!(command_new_calls(saved_binary), 2);
    let aliased = concat!(
        "use std::process::Command as Process;\n",
        "use std::process::Command as Other;\n",
        "fn run() { let _ = Process::new(\"diskedit\"); let _ = Other::new(\"other\"); }\n"
    );
    assert_eq!(command_new_calls(aliased), 2);
    let aliased_violations = process_constructor_violations("tests/synthetic_alias.rs", aliased);
    assert_eq!(aliased_violations.len(), 2, "{aliased_violations:?}");
    assert!(
        aliased_violations
            .iter()
            .any(|violation| violation.contains("2 处导入 std::process::Command")),
        "{aliased_violations:?}"
    );
    assert!(
        aliased_violations
            .iter()
            .any(|violation| violation.contains("2 处 Command::new")),
        "{aliased_violations:?}"
    );
    let synthetic_violations =
        process_constructor_violations("tests/synthetic_saved_binary.rs", saved_binary);
    assert_eq!(synthetic_violations.len(), 1, "{synthetic_violations:?}");
    assert!(
        synthetic_violations[0].contains("2 处 Command::new"),
        "先保存 Scenario::binary()/PathBuf 后的裸构造也必须使门禁变红：{synthetic_violations:?}"
    );
    assert_eq!(
        command_new_calls(
            "fn run(mut command: std::process::Command) { command.arg(\"--version\").output(); }"
        ),
        0,
        "类型标注与 output 调用不是构造点"
    );
    assert_eq!(
        command_new_calls(
            "fn run() { let _ = support::process::external(\"git\", \"synthetic\"); }"
        ),
        0
    );

    let direct_env = concat!(
        "fn run() {{\n",
        "    let _ = std::process::Command::new(env!(\"CARGO_BIN_EXE_DiskEdit\"));\n",
        "}}\n"
    );
    assert_eq!(direct_product_binary_env_reads(direct_env), 1);
}

#[test]
fn the_process_import_gate_rejects_every_std_command_form() {
    for source in [
        "use std::process::Command;",
        "use std::process::Command as Process;",
        "use std::process::{self, Command};",
        "use std::process::{Command as Process, Stdio};",
        "use std::{process::{Command}};",
        "use ::std::process::Command;",
        "use ::std::process::Command as Process;",
        "use std::process::*;",
    ] {
        assert_eq!(
            process_command_imports(source),
            1,
            "必须拒绝导入形式：{source}"
        );
    }
    for source in [
        "use std::process::Stdio;",
        "use std::process::{Output, Stdio};",
        "use other::Command;",
        "use other::Command as Alias;",
        "use std::process;",
        "use std::process::{self};",
        "use diskedit::app::observe::Command;",
    ] {
        assert_eq!(
            process_command_imports(source),
            0,
            "不得误报非目标路径：{source}"
        );
    }
}

#[test]
fn command_constructor_gate_is_order_independent_and_resolves_aliases_by_path() {
    let function_before_use = concat!(
        "fn run() { let _ = Process::new(\"diskedit\"); }\n",
        "use std::process::Command as Process;\n"
    );
    assert_eq!(command_new_calls(function_before_use), 1);
    let violations =
        process_constructor_violations("tests/synthetic_order.rs", function_before_use);
    assert_eq!(violations.len(), 2, "{violations:?}");
    assert!(
        violations
            .iter()
            .any(|violation| violation.contains("1 处导入 std::process::Command")),
        "{violations:?}"
    );
    assert!(
        violations
            .iter()
            .any(|violation| violation.contains("1 处 Command::new")),
        "{violations:?}"
    );

    let grouped = concat!(
        "use std::process::{self, Command as Process, Stdio};\n",
        "fn run() { let _ = Process::new(\"diskedit\"); }\n"
    );
    assert_eq!(command_new_calls(grouped), 1);
    assert_eq!(process_command_imports(grouped), 1);

    let nested = concat!(
        "use std::{process::{Command as Process}};\n",
        "fn run() { let _ = Process::new(\"diskedit\"); }\n"
    );
    assert_eq!(command_new_calls(nested), 1);
    assert_eq!(process_command_imports(nested), 1);

    let foreign_alias = concat!(
        "use other::Command as Alias;\n",
        "fn run() { let _ = Alias::new(\"other\"); }\n"
    );
    assert_eq!(command_new_calls(foreign_alias), 0);
    assert_eq!(process_command_imports(foreign_alias), 0);

    let qualified = concat!(
        "fn run() {\n",
        "    let _ = <std::process::Command>::new(\"diskedit\");\n",
        "    let _ = <Command>::new(\"diskedit\");\n",
        "}\n"
    );
    assert_eq!(command_new_calls(qualified), 2);

    let aliased_qself = concat!(
        "use std::process::Command as Process;\n",
        "fn run() { let _ = <Process>::new(\"diskedit\"); }\n"
    );
    assert_eq!(command_new_calls(aliased_qself), 1);

    let foreign_qself = concat!(
        "use other::Command as Alias;\n",
        "fn run() { let _ = <Alias>::new(\"other\"); }\n"
    );
    assert_eq!(command_new_calls(foreign_qself), 0);
}

#[test]
fn command_constructor_gate_resolves_process_modules_type_aliases_and_scopes() {
    let module_import = concat!(
        "use std::process;\n",
        "fn run() { let _ = process::Command::new(\"diskedit\"); }\n"
    );
    assert_eq!(command_new_calls(module_import), 1);
    assert_eq!(process_command_imports(module_import), 0);
    let violations = process_constructor_violations("tests/synthetic_module.rs", module_import);
    assert_eq!(violations.len(), 1, "{violations:?}");
    assert!(
        violations[0].contains("1 处 Command::new"),
        "{violations:?}"
    );

    let module_alias = concat!(
        "use std::process as p;\n",
        "fn run() { let _ = p::Command::new(\"diskedit\"); }\n"
    );
    assert_eq!(command_new_calls(module_alias), 1);
    assert_eq!(process_command_imports(module_alias), 0);

    for source in [
        "use std::{process};\nfn run() { let _ = process::Command::new(\"x\"); }",
        "use std::{process as p};\nfn run() { let _ = p::Command::new(\"x\"); }",
        "use std::process::{self};\nfn run() { let _ = process::Command::new(\"x\"); }",
        "use std::process::{self as p};\nfn run() { let _ = p::Command::new(\"x\"); }",
        "use std::{process::{self as p}};\nfn run() { let _ = p::Command::new(\"x\"); }",
    ] {
        assert_eq!(command_new_calls(source), 1, "应识别模块绑定：{source}");
    }

    let type_alias = concat!(
        "type C = std::process::Command;\n",
        "fn run() { let _ = C::new(\"x\"); let _ = <C>::new(\"y\"); }\n"
    );
    assert_eq!(command_new_calls(type_alias), 2);
    let chained_alias = concat!(
        "type A = std::process::Command;\n",
        "type B = A;\n",
        "fn run() { let _ = B::new(\"x\"); }\n"
    );
    assert_eq!(command_new_calls(chained_alias), 1);
    let module_type_alias = concat!(
        "type P = std::process;\n",
        "fn run() { let _ = P::Command::new(\"x\"); }\n"
    );
    assert_eq!(command_new_calls(module_type_alias), 1);

    let sibling_modules = concat!(
        "mod a {\n",
        "    use std::process::Command as X;\n",
        "    fn run() { let _ = X::new(\"a\"); }\n",
        "}\n",
        "mod b {\n",
        "    use other::T as X;\n",
        "    fn run() { let _ = X::new(\"b\"); }\n",
        "}\n"
    );
    assert_eq!(command_new_calls(sibling_modules), 1);
    let sibling_module_aliases = concat!(
        "mod a {\n",
        "    use std::process as p;\n",
        "    fn run() { let _ = p::Command::new(\"a\"); }\n",
        "}\n",
        "mod b {\n",
        "    fn run() { let _ = p::Command::new(\"b\"); }\n",
        "}\n"
    );
    assert_eq!(command_new_calls(sibling_module_aliases), 1);

    let sibling_functions = concat!(
        "fn a() { use std::process::Command as X; let _ = X::new(\"a\"); }\n",
        "fn b() { let _ = X::new(\"b\"); }\n"
    );
    assert_eq!(command_new_calls(sibling_functions), 1);
    let inner_shadow = concat!(
        "use std::process::Command as X;\n",
        "fn run() { use other::T as X; let _ = X::new(\"x\"); }\n"
    );
    assert_eq!(command_new_calls(inner_shadow), 0);

    let module_use_after_function = concat!(
        "fn run() { let _ = p::Command::new(\"x\"); }\n",
        "use std::process as p;\n"
    );
    assert_eq!(command_new_calls(module_use_after_function), 1);
    let nested_block = concat!(
        "fn run() {\n",
        "    use std::process as p;\n",
        "    { let _ = p::Command::new(\"x\"); }\n",
        "}\n"
    );
    assert_eq!(command_new_calls(nested_block), 1);

    let foreign_bare = concat!(
        "use other::Command;\n",
        "fn run() { let _ = Command::new(\"x\"); }\n"
    );
    assert_eq!(command_new_calls(foreign_bare), 1);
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
        "src/app/execute/transaction/session.rs",
        "记录帧列表为空时按未终结处理：缺帧不能证明记录已收尾或被清理。",
    ),
];

fn bool_unwrap_calls(file: &syn::File, want: bool) -> usize {
    struct Defaults {
        want: bool,
        count: usize,
    }
    impl<'ast> syn::visit::Visit<'ast> for Defaults {
        fn visit_expr_method_call(&mut self, call: &'ast syn::ExprMethodCall) {
            if call.method == "unwrap_or"
                && call.args.len() == 1
                && matches!(
                    call.args.first(),
                    Some(syn::Expr::Lit(lit)) if matches!(&lit.lit, syn::Lit::Bool(b) if b.value == self.want)
                )
            {
                self.count += 1;
            }
            syn::visit::visit_expr_method_call(self, call);
        }
    }
    let mut visitor = Defaults { want, count: 0 };
    syn::visit::Visit::visit_file(&mut visitor, file);
    visitor.count
}

#[test]
fn conservative_true_defaults_are_registered() {
    let mut found = Vec::new();
    for (relative, file) in production_ast_sources() {
        if bool_unwrap_calls(&file, true) > 0 {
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
    for (relative, file) in production_ast_sources() {
        if bool_unwrap_calls(&file, false) > 0 {
            offenders.push(relative);
        }
    }
    assert!(offenders.is_empty(), "缺证据不得折成“不是”：{offenders:?}");
}

#[test]
fn ast_gates_ignore_literals_comments_and_test_items_but_catch_spacing() {
    let source = concat!(
        "fn f(x: Option<bool>) -> bool { x.unwrap_or(\n true\n) }\n",
        "fn g(p: &std::path::Path) { std::fs /*c*/ :: write(p, b\"\"); let _ = p.set_len(\n 1 \n); }\n",
        "fn h() { unsafe { std::mem :: transmute::<u8, i8>(0) } }\n",
    );
    let ast = support::production_ast::production_ast(source);
    assert_eq!(
        bool_unwrap_calls(&ast, true),
        1,
        "跨行 unwrap_or(true) 必须按 AST 命中"
    );
    assert_eq!(
        write_primitive_calls(&ast),
        2,
        "fs::write 带注释与跨行 set_len 都应命中"
    );
    assert!(
        has_transmute_call(&ast),
        "带空白的 std::mem :: transmute 必须命中"
    );

    let decoy = concat!(
        "fn clean(x: Option<bool>) -> bool {\n",
        "    // x.unwrap_or(true) 与注释里的 transmute 不算代码\n",
        "    let _s = \"fs::write(\";\n",
        "    x.unwrap_or(\n false \n)\n",
        "}\n",
        "#[cfg(test)]\n",
        "mod tests {\n",
        "    fn t(p: &std::path::Path) { std::fs::write(p, b\"\"); }\n",
        "}\n",
    );
    let clean_ast = support::production_ast::production_ast(decoy);
    assert_eq!(bool_unwrap_calls(&clean_ast, false), 1);
    assert_eq!(bool_unwrap_calls(&clean_ast, true), 0);
    assert_eq!(
        write_primitive_calls(&clean_ast),
        0,
        "测试模块内写原语不算生产代码"
    );
    assert!(!has_transmute_call(&clean_ast));
}

#[test]
fn production_ast_test_cfg_polarity_keeps_production_items() {
    let source = concat!(
        "#[cfg(not(test))]\n",
        "fn prod_write(p: &std::path::Path) { std::fs::write(p, b\"a\"); }\n",
        "#[cfg(any(test, feature = \"x\"))]\n",
        "fn mixed_transmute() { let _ = unsafe { std::mem::transmute::<u8, i8>(0) }; }\n",
        "#[cfg(all(test, feature = \"x\"))]\n",
        "fn test_all_write(p: &std::path::Path) { std::fs::write(p, b\"b\"); }\n",
        "#[cfg(any(test, test))]\n",
        "fn test_any_write(p: &std::path::Path) { std::fs::write(p, b\"c\"); }\n",
        "#[cfg_attr(test, allow(dead_code))]\n",
        "fn cfg_attr_kept() {}\n",
    );
    let ast = support::production_ast::production_ast(source);
    assert_eq!(
        write_primitive_calls(&ast),
        1,
        "cfg(not(test)) 生产写原语必须被门抓到，纯测试分支才剔除"
    );
    assert!(
        has_transmute_call(&ast),
        "cfg(any(test, feature)) 内 transmute 在特性开启的生产构建可编译，必须保留扫描"
    );
    assert!(
        ast.items.iter().any(|item| matches!(
            item,
            syn::Item::Fn(f) if f.sig.ident == "cfg_attr_kept"
        )),
        "cfg_attr 不使 item 成为仅测试 item"
    );

    for (attr, expected) in [
        ("cfg(test)", true),
        ("test", true),
        ("cfg(all(test, feature = \"x\"))", true),
        ("cfg(all(feature = \"x\", test))", true),
        ("cfg(any(test, test))", true),
        ("cfg(not(test))", false),
        ("cfg(any(test, feature = \"x\"))", false),
        ("cfg(all(feature = \"x\", feature = \"y\"))", false),
        ("cfg_attr(test, allow(dead_code))", false),
    ] {
        let item: syn::ItemFn =
            syn::parse_str(&format!("#[{attr}] fn f() {{}}")).expect("解析属性");
        assert_eq!(
            support::production_ast::is_test_only(&item.attrs),
            expected,
            "属性 {attr} 的 test-only 极性判定"
        );
    }
}

/// 返回（`join("partition")` 锚点函数数，这些函数内针对 `u32` 的 `as` 强转次数）。
///
/// 只统计非测试 AST 中直接读取 `partition` 属性的函数，嵌套函数体各自独立判定，
/// 按 AST 节点计数。
fn partition_attr_cast_counts(file: &syn::File) -> (usize, usize) {
    fn block_counts(block: &syn::Block) -> (usize, usize) {
        struct Counters {
            anchor: usize,
            casts: usize,
        }
        impl<'ast> syn::visit::Visit<'ast> for Counters {
            fn visit_item_fn(&mut self, _: &'ast syn::ItemFn) {}
            fn visit_impl_item_fn(&mut self, _: &'ast syn::ImplItemFn) {}

            fn visit_expr_method_call(&mut self, call: &'ast syn::ExprMethodCall) {
                if call.method == "join"
                    && call.args.first().is_some_and(|arg| matches!(
                        arg,
                        syn::Expr::Lit(lit) if matches!(&lit.lit, syn::Lit::Str(s) if s.value() == "partition")
                    ))
                {
                    self.anchor += 1;
                }
                syn::visit::visit_expr_method_call(self, call);
            }

            fn visit_expr_cast(&mut self, cast: &'ast syn::ExprCast) {
                if let syn::Type::Path(ty) = &*cast.ty
                    && ty.path.segments.len() == 1
                    && ty.path.segments[0].ident == "u32"
                {
                    self.casts += 1;
                }
                syn::visit::visit_expr_cast(self, cast);
            }
        }
        let mut counters = Counters {
            anchor: 0,
            casts: 0,
        };
        counters.visit_block(block);
        (counters.anchor, counters.casts)
    }

    fn collect_from_items(items: &[syn::Item], anchors: &mut usize, casts: &mut usize) {
        for item in items {
            if let syn::Item::Fn(f) = item {
                let (a, c) = block_counts(&f.block);
                if a > 0 {
                    *anchors += 1;
                    *casts += c;
                }
            } else if let syn::Item::Impl(imp) = item {
                for member in &imp.items {
                    if let syn::ImplItem::Fn(f) = member {
                        let (a, c) = block_counts(&f.block);
                        if a > 0 {
                            *anchors += 1;
                            *casts += c;
                        }
                    }
                }
            } else if let syn::Item::Mod(m) = item
                && let Some((_, children)) = &m.content
            {
                collect_from_items(children, anchors, casts);
            }
        }
    }

    let mut anchors = 0;
    let mut casts = 0;
    collect_from_items(&file.items, &mut anchors, &mut casts);
    (anchors, casts)
}

#[test]
fn the_sysfs_partition_attribute_is_parsed_losslessly() {
    let mut anchors = 0usize;
    let mut offenders = Vec::new();
    for (relative, file) in production_ast_sources() {
        let (a, c) = partition_attr_cast_counts(&file);
        anchors += a;
        if c > 0 {
            offenders.push(format!("{relative}: {c} 处 as u32"));
        }
    }
    assert!(
        anchors >= 2,
        "读取 sysfs partition 属性的生产函数扫描锚点不得为 0 或意外减少：{anchors}"
    );
    assert!(
        offenders.is_empty(),
        "sysfs 分区号不得用 as u32 截断：{offenders:?}"
    );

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
    assert_eq!(
        partition_attr_cast_counts(&support::production_ast::production_ast(cast)),
        (1, 1)
    );
}

#[test]
fn the_sysfs_guard_catches_a_synthetic_cast_but_not_parse() {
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
    assert_eq!(
        partition_attr_cast_counts(&support::production_ast::production_ast(parsed)),
        (1, 0),
        "显式 parse 并处理失败不是 as 截断"
    );

    let no_anchor = r#"
fn other(path: &Path) -> u32 {
    let value: u64 = read_other(path);
    value as u32
}
"#;
    assert_eq!(
        partition_attr_cast_counts(&support::production_ast::production_ast(no_anchor)),
        (0, 0),
        "没有 partition 读取锚点的 as u32 不触发本闸（由锚点下限防空转）"
    );

    let only_test = r#"
fn real(node: &Path) -> u32 {
    let t = std::fs::read_to_string(node.join("partition"));
    1
}
#[cfg(test)]
mod tests {
    fn t(node: &Path) -> u32 {
        let x: u64 = std::fs::read_to_string(node.join("partition")).unwrap().parse().unwrap();
        x as u32
    }
}
"#;
    assert_eq!(
        partition_attr_cast_counts(&support::production_ast::production_ast(only_test)),
        (1, 0),
        "测试模块内的 as u32 被纯 AST 过滤掉，生产函数仍保留"
    );
}

// `non_test_code` 的控制用例：三份闸共用这一生产视图切法。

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

/// 唯一允许出现的 sysfs 属性名字面量：只用于读取原始字节判断是否 0 字节未绑定。
fn backing_file_literal_budget(relative: &str) -> usize {
    if relative == "src/platform/linux/occupancy.rs" {
        1
    } else {
        0
    }
}

/// 生产代码不得把 sysfs `backing_file` 路径文本当绑定身份，也不得用 `libc::access` 猜目录可写。
fn forbidden_backing_and_access_problems(relative: &str, source: &str) -> Vec<String> {
    let mut problems = Vec::new();
    match backing_file_literal_occurrences(source) {
        Ok(occurrences) => {
            let budget = backing_file_literal_budget(relative);
            if occurrences > budget {
                problems.push(format!(
                    "{relative}: backing_file literal appears {occurrences} time(s), budget is {budget}; loop binding identity must come from LOOP_GET_STATUS64 and only the zero-byte unbound probe may read the raw attribute"
                ));
            }
        }
        Err(error) => problems.push(format!("{relative}: {error}")),
    }
    match access_probe_problem(source) {
        Ok(Some(problem)) => problems.push(format!("{relative}: {problem}")),
        Ok(None) => {}
        Err(error) => problems.push(format!("{relative}: {error}")),
    }
    problems
}

/// 统计生产代码字符串里出现的 `backing_file`，同时识别 `concat!` 拆字面量拼接。
fn backing_file_literal_occurrences(source: &str) -> Result<usize, String> {
    let production = non_test_code(source);
    let (literals, _) = literal_text(&production);
    let mut count = literals.matches("backing_file").count();
    let parsed = syn::parse_file(&production)
        .map_err(|error| format!("cannot parse production source: {error}"))?;
    struct ConcatAudit {
        count: usize,
    }
    impl<'ast> syn::visit::Visit<'ast> for ConcatAudit {
        fn visit_macro(&mut self, mac: &'ast syn::Macro) {
            if mac.path.is_ident("concat") {
                let parser =
                    syn::punctuated::Punctuated::<syn::LitStr, syn::Token![,]>::parse_terminated;
                if let Ok(parts) = mac.parse_body_with(parser) {
                    let joined: String = parts.iter().map(syn::LitStr::value).collect();
                    if joined.contains("backing_file") {
                        self.count += 1;
                    }
                }
            }
            syn::visit::visit_macro(self, mac);
        }
    }
    let mut audit = ConcatAudit { count: 0 };
    syn::visit::Visit::visit_file(&mut audit, &parsed);
    count += audit.count;
    Ok(count)
}

/// 禁止任何 `access` / `faccessat` / `faccessat2` 导入或调用，包括别名导入。
fn access_probe_problem(source: &str) -> Result<Option<String>, String> {
    let production = non_test_code(source);
    let parsed = syn::parse_file(&production)
        .map_err(|error| format!("cannot parse production source: {error}"))?;
    const FORBIDDEN: [&str; 3] = ["access", "faccessat", "faccessat2"];
    struct AccessAudit {
        aliases: BTreeSet<String>,
        libc_aliases: BTreeSet<String>,
        glob_imported: bool,
        found: Vec<String>,
    }
    impl AccessAudit {
        fn is_forbidden(&self, name: &str) -> bool {
            FORBIDDEN.contains(&name)
        }
        fn record_use_tree(&mut self, tree: &syn::UseTree, under_libc: bool) {
            match tree {
                syn::UseTree::Path(path) => {
                    let next_libc = under_libc || path.ident == "libc";
                    self.record_use_tree(&path.tree, next_libc);
                }
                syn::UseTree::Name(name) => {
                    let ident = name.ident.to_string();
                    if under_libc {
                        if self.is_forbidden(&ident) {
                            self.found.push(format!("imports {ident}"));
                            self.aliases.insert(ident);
                        } else if ident == "self" {
                            self.libc_aliases.insert("libc".to_owned());
                        }
                    } else if ident == "libc" {
                        self.libc_aliases.insert(ident);
                    }
                }
                syn::UseTree::Rename(rename) => {
                    let ident = rename.ident.to_string();
                    if under_libc {
                        if self.is_forbidden(&ident) {
                            self.found
                                .push(format!("imports {ident} as {}", rename.rename));
                            self.aliases.insert(rename.rename.to_string());
                        } else if ident == "self" {
                            self.libc_aliases.insert(rename.rename.to_string());
                        }
                    } else if ident == "libc" {
                        self.libc_aliases.insert(rename.rename.to_string());
                    }
                }
                syn::UseTree::Group(group) => {
                    for item in &group.items {
                        self.record_use_tree(item, under_libc);
                    }
                }
                syn::UseTree::Glob(_) => {
                    if under_libc {
                        self.glob_imported = true;
                    }
                }
            }
        }
        fn path_is_forbidden(&self, path: &syn::Path) -> Option<String> {
            let last = path.segments.last()?;
            let ident = last.ident.to_string();
            if path.segments.len() > 1 {
                let first = path.segments.first()?.ident.to_string();
                if self.libc_aliases.contains(&first) && self.is_forbidden(&ident) {
                    return Some(ident);
                }
            } else if self.aliases.contains(&ident)
                || (self.glob_imported && self.is_forbidden(&ident))
            {
                return Some(ident);
            }
            None
        }
    }
    impl<'ast> syn::visit::Visit<'ast> for AccessAudit {
        fn visit_item_use(&mut self, item: &'ast syn::ItemUse) {
            self.record_use_tree(&item.tree, false);
            syn::visit::visit_item_use(self, item);
        }
        fn visit_expr_call(&mut self, call: &'ast syn::ExprCall) {
            if let syn::Expr::Path(path) = call.func.as_ref()
                && let Some(ident) = self.path_is_forbidden(&path.path)
            {
                self.found.push(format!("calls {ident}"));
            }
            syn::visit::visit_expr_call(self, call);
        }
        fn visit_expr_path(&mut self, path: &'ast syn::ExprPath) {
            if let Some(ident) = self.path_is_forbidden(&path.path) {
                self.found.push(format!("references {ident}"));
            }
            syn::visit::visit_expr_path(self, path);
        }
    }
    let mut audit = AccessAudit {
        aliases: BTreeSet::new(),
        libc_aliases: ["libc".to_owned()].into_iter().collect(),
        glob_imported: false,
        found: Vec::new(),
    };
    syn::visit::Visit::visit_file(&mut audit, &parsed);
    Ok(audit
        .found
        .first()
        .map(|why| format!("checks directory writability through access( ({why})")))
}

#[test]
fn production_code_never_reads_sysfs_backing_file_or_guesses_permissions() {
    let injected_literal = r#"fn f() { let _ = "/sys/block/loop0/loop/backing_file"; }"#;
    let injected_access = "fn f() { unsafe { libc::access(p, libc::W_OK); } }";
    let injected_accessat = "fn f() { unsafe { libc::faccessat(0, p, 2, 0); } }";
    let commented_out = "// backing_file and libc::access( in a comment\nfn f() {}\n";
    let cfg_test_only = "#[cfg(test)]\nfn f() { let _ = \"backing_file\"; unsafe { libc::access(p, 0); } }\nfn g() {}\n";
    assert_eq!(
        forbidden_backing_and_access_problems("injected.rs", injected_literal).len(),
        1,
        "string literal probe must be rejected"
    );
    assert_eq!(
        forbidden_backing_and_access_problems("injected.rs", injected_access).len(),
        1,
        "access probe must be rejected"
    );
    assert_eq!(
        forbidden_backing_and_access_problems("injected.rs", injected_accessat).len(),
        1,
        "accessat probe must be rejected"
    );
    for source in [
        "use libc::access as can; fn f(p: *const i8) { unsafe { can(p, libc::W_OK); } }",
        "use libc::{faccessat as can}; fn f() { unsafe { can(0, p, 2, 0); } }",
        "use libc::{self as c}; fn f(p: *const i8) { unsafe { c::access(p, libc::W_OK); } }",
        "fn f() { unsafe { libc::faccessat2(0, p, 2, 0); } }",
    ] {
        assert!(
            !forbidden_backing_and_access_problems("injected.rs", source).is_empty(),
            "aliased or faccessat2 access probe must be rejected: {source}"
        );
    }
    let split_literal =
        r#"fn f() { let _ = concat!("/sys/block/loop0/loop/", "backing_", "file"); }"#;
    assert!(
        !forbidden_backing_and_access_problems("injected.rs", split_literal).is_empty(),
        "concatenated backing_file literal must be rejected"
    );
    assert!(
        forbidden_backing_and_access_problems("commented.rs", commented_out).is_empty(),
        "comments must not trigger the gate"
    );
    assert!(
        forbidden_backing_and_access_problems("test_only.rs", cfg_test_only).is_empty(),
        "cfg(test) items must not trigger the production gate"
    );
    let single_probe =
        r#"fn probe() { let _ = std::fs::read(sysfs.join("blocking").join("backing_file")); }"#;
    let duplicated_probe = r#"fn probe() { let _ = "backing_file"; let _ = "backing_file"; }"#;
    assert!(
        forbidden_backing_and_access_problems("src/platform/linux/occupancy.rs", single_probe)
            .is_empty(),
        "the single zero-byte attribute probe in occupancy is allowed"
    );
    assert_eq!(
        forbidden_backing_and_access_problems("src/platform/linux/occupancy.rs", duplicated_probe)
            .len(),
        1,
        "a second backing_file literal in occupancy must be rejected"
    );
    let base = base();
    let sources: Vec<(String, String)> = production_sources()
        .into_iter()
        .filter(|(relative, _)| !support::is_cfg_test_module(&base.join(relative)))
        .collect();
    assert!(
        sources.len() >= 145,
        "production source traversal shrank unexpectedly: {}",
        sources.len()
    );
    let hits: Vec<String> = sources
        .iter()
        .flat_map(|(relative, source)| forbidden_backing_and_access_problems(relative, source))
        .collect();
    assert!(
        hits.is_empty(),
        "production code must not read sysfs backing_file or call libc::access:\n{}",
        hits.join("\n")
    );
}

/// 解析 `LoopFallback` 的变体集合并要求恰好只有 `Unbound` 与 `Unknown`。
fn loop_fallback_variant_problem(source: &str) -> Option<String> {
    let parsed = match syn::parse_file(source) {
        Ok(parsed) => parsed,
        Err(error) => return Some(format!("LoopFallback source does not parse: {error}")),
    };
    for item in parsed.items {
        let syn::Item::Enum(enumeration) = item else {
            continue;
        };
        if enumeration.ident != "LoopFallback" {
            continue;
        }
        let variants: Vec<String> = enumeration
            .variants
            .iter()
            .map(|variant| variant.ident.to_string())
            .collect();
        let mut sorted = variants.clone();
        sorted.sort();
        if sorted == ["Unbound", "Unknown"] {
            return None;
        }
        return Some(format!(
            "LoopFallback variants must be exactly Unbound and Unknown, found {variants:?}"
        ));
    }
    Some("LoopFallback enum not found".to_owned())
}

#[test]
fn loop_fallback_type_only_provides_unbound_or_unknown() {
    let acceptable = "enum LoopFallback { Unbound, Unknown(LoopUnknownReason) }";
    let rejected = "enum LoopFallback { Unbound, Identity(u64, u64), Unknown(LoopUnknownReason) }";
    assert!(loop_fallback_variant_problem(acceptable).is_none());
    assert!(
        loop_fallback_variant_problem(rejected).is_some(),
        "a synthetic Identity variant must be rejected"
    );
    assert!(
        loop_fallback_variant_problem("not valid rust").is_some(),
        "a parse failure must be reported instead of passing"
    );
    let path = base().join("crates/core/src/policy/loop_backing.rs");
    let source = std::fs::read_to_string(&path)
        .unwrap_or_else(|error| panic!("cannot read {}: {error}", path.display()));
    let production = non_test_code(&source);
    if let Some(problem) = loop_fallback_variant_problem(&production) {
        panic!("{problem}");
    }
}

/// 取生产代码中指定函数签名的整段花括号体。
fn function_body<'a>(code: &'a str, signature: &str) -> Option<&'a str> {
    let start = code.find(signature)?;
    let bytes = code.as_bytes();
    let mut depth = 0i32;
    let mut opened = false;
    for (offset, byte) in bytes[start..].iter().enumerate() {
        match byte {
            b'{' => {
                depth += 1;
                opened = true;
            }
            b'}' => {
                depth -= 1;
                if opened && depth == 0 {
                    return Some(&code[start..=start + offset]);
                }
            }
            _ => {}
        }
    }
    None
}

/// `observe_backing` 只能在内核 `NodeUnopenable` 分支调用一次；其它分支不得咨询 sysfs。
fn observe_backing_call_problem(source: &str) -> Option<String> {
    let production = non_test_code(source);
    let code = code_only(&production);
    let Some(body) = function_body(&code, "fn image_occupancy_source") else {
        return Some("image_occupancy_source was not found".to_owned());
    };
    let calls = body.match_indices("observe_backing(").count();
    if calls != 1 {
        return Some(format!(
            "observe_backing must be called exactly once inside image_occupancy_source, found {calls}"
        ));
    }
    let call_at = body.find("observe_backing(").expect("count checked");
    let Some(arm_at) = body.find("LoopBackingError::NodeUnopenable") else {
        return Some("NodeUnopenable arm was not found".to_owned());
    };
    let Some(open_rel) = body[arm_at..].find('{') else {
        return Some("NodeUnopenable arm has no block body".to_owned());
    };
    let arm_open = arm_at + open_rel;
    let mut depth = 0i32;
    let mut arm_end = None;
    for (offset, byte) in body.as_bytes()[arm_open..].iter().enumerate() {
        match byte {
            b'{' => depth += 1,
            b'}' => {
                depth -= 1;
                if depth == 0 {
                    arm_end = Some(arm_open + offset);
                    break;
                }
            }
            _ => {}
        }
    }
    match arm_end {
        Some(end) if arm_open < call_at && call_at < end => None,
        _ => Some(format!(
            "observe_backing must be called inside the NodeUnopenable arm block; Status, Unbound and Identity arms must not consult sysfs (arm_open={arm_open}, call_at={call_at}, arm_end={arm_end:?})"
        )),
    }
}

/// 原始 sysfs 观测只能作为传给 `image_occupancy_source` 的闭包参数出现，生产代码里
/// 任何分支都不得直接调用 `observe_sysfs_backing`，也不能通过别名导入绕过。
#[derive(Debug)]
struct RawObserverAudit {
    definition: usize,
    allowed: usize,
    bad: Vec<String>,
}

fn raw_sysfs_observer_audit(source: &str) -> Result<RawObserverAudit, String> {
    let production = non_test_code(source);
    let parsed = syn::parse_file(&production)
        .map_err(|error| format!("cannot parse production source: {error}"))?;
    struct Audit {
        definition: usize,
        allowed: usize,
        inside_observer_argument: bool,
        current_fn: Option<String>,
        bad: Vec<String>,
    }
    fn use_tree_mentions_raw(tree: &syn::UseTree) -> bool {
        match tree {
            syn::UseTree::Path(path) => use_tree_mentions_raw(&path.tree),
            syn::UseTree::Name(name) => name.ident == "observe_sysfs_backing",
            syn::UseTree::Rename(rename) => rename.ident == "observe_sysfs_backing",
            syn::UseTree::Group(group) => group.items.iter().any(use_tree_mentions_raw),
            syn::UseTree::Glob(_) => false,
        }
    }
    fn path_ends_with_raw(path: &syn::Path) -> bool {
        path.segments
            .last()
            .is_some_and(|segment| segment.ident == "observe_sysfs_backing")
    }
    const ADAPTER_METHODS: [&str; 3] = ["occupancy", "occupancy_for_lvm", "occupancy_attached_to"];
    impl Audit {
        fn in_adapter_method(&self) -> bool {
            self.current_fn
                .as_deref()
                .is_some_and(|name| ADAPTER_METHODS.contains(&name))
        }
    }
    impl<'ast> syn::visit::Visit<'ast> for Audit {
        fn visit_item_fn(&mut self, item: &'ast syn::ItemFn) {
            let is_raw = item.sig.ident == "observe_sysfs_backing";
            if is_raw {
                self.definition += 1;
                if !matches!(item.vis, syn::Visibility::Inherited) {
                    self.bad
                        .push("observe_sysfs_backing must stay private to occupancy.rs".to_owned());
                }
            }
            let previous = self.current_fn.replace(item.sig.ident.to_string());
            syn::visit::visit_item_fn(self, item);
            self.current_fn = previous;
        }
        fn visit_impl_item_fn(&mut self, item: &'ast syn::ImplItemFn) {
            let previous = self.current_fn.replace(item.sig.ident.to_string());
            syn::visit::visit_impl_item_fn(self, item);
            self.current_fn = previous;
        }
        fn visit_item_use(&mut self, item: &'ast syn::ItemUse) {
            if use_tree_mentions_raw(&item.tree) {
                self.bad
                    .push("imports observe_sysfs_backing instead of using it only as the observer closure".to_owned());
            }
            syn::visit::visit_item_use(self, item);
        }
        fn visit_expr_call(&mut self, call: &'ast syn::ExprCall) {
            let occupancy_call = if let syn::Expr::Path(path) = call.func.as_ref() {
                path.path
                    .segments
                    .last()
                    .is_some_and(|segment| segment.ident == "image_occupancy_source")
            } else {
                false
            };
            let allowed_adapter = occupancy_call && self.in_adapter_method();
            for argument in &call.args {
                let allow = allowed_adapter && matches!(argument, syn::Expr::Closure(_));
                let previous = self.inside_observer_argument;
                self.inside_observer_argument = allow;
                self.visit_expr(argument);
                self.inside_observer_argument = previous;
            }
            self.visit_expr(&call.func);
        }
        fn visit_expr_path(&mut self, path: &'ast syn::ExprPath) {
            if path_ends_with_raw(&path.path) {
                if self.inside_observer_argument {
                    self.allowed += 1;
                } else {
                    self.bad.push(
                        "calls or references observe_sysfs_backing outside an adapter-method image_occupancy_source observer closure"
                            .to_owned(),
                    );
                }
            }
            syn::visit::visit_expr_path(self, path);
        }
        fn visit_macro(&mut self, mac: &'ast syn::Macro) {
            if mac.tokens.to_string().contains("observe_sysfs_backing") {
                self.bad.push(
                    "macro tokens reference observe_sysfs_backing outside the audited observer closure"
                        .to_owned(),
                );
            }
            syn::visit::visit_macro(self, mac);
        }
    }
    let mut audit = Audit {
        definition: 0,
        allowed: 0,
        inside_observer_argument: false,
        current_fn: None,
        bad: Vec::new(),
    };
    syn::visit::Visit::visit_file(&mut audit, &parsed);
    Ok(RawObserverAudit {
        definition: audit.definition,
        allowed: audit.allowed,
        bad: audit.bad,
    })
}

#[test]
fn observe_backing_is_only_consulted_inside_the_unopenable_loop_arm() {
    let accepted = "fn image_occupancy_source() { match x { Ok(Unbound) => {}, Err(LoopBackingError::NodeUnopenable(e)) => { let _ = observe_backing(&name); } } }";
    let status_only = "fn image_occupancy_source() { match x { Err(LoopBackingError::Status(e)) => { let _ = observe_backing(&name); } } }";
    let duplicated = "fn image_occupancy_source() { match x { Err(LoopBackingError::Status(e)) => { let _ = observe_backing(&name); return Unknown; }, Err(LoopBackingError::NodeUnopenable(e)) => { let _ = observe_backing(&name); } } }";
    let after_arm = "fn image_occupancy_source() { let x = match y { Err(LoopBackingError::NodeUnopenable(e)) => {} }; let _ = observe_backing(&name); }";
    assert!(observe_backing_call_problem(accepted).is_none());
    assert!(
        observe_backing_call_problem(status_only).is_some(),
        "an observe_backing call only in the Status arm must be rejected by the branch boundary"
    );
    assert!(
        observe_backing_call_problem(duplicated).is_some(),
        "an extra observe_backing call in the Status arm must be rejected"
    );
    assert!(
        observe_backing_call_problem(after_arm).is_some(),
        "an observe_backing call after the NodeUnopenable arm must be rejected"
    );
    let source = std::fs::read_to_string(base().join("src/platform/linux/occupancy.rs"))
        .expect("occupancy source readable");
    if let Some(problem) = observe_backing_call_problem(&source) {
        panic!("{problem}");
    }
}

#[test]
fn raw_sysfs_probe_is_only_passed_as_the_unopenable_observer_closure() {
    let accepted = "fn observe_sysfs_backing() {}\nfn image_occupancy_source(f: impl Fn()) { f(); }\nfn occupancy() { image_occupancy_source(|name| observe_sysfs_backing(name)); }";
    let direct_status_call = "fn observe_sysfs_backing() {}\nfn image_occupancy_source(x: u8) { match x { 1 => { observe_sysfs_backing(); } _ => {} } }";
    let direct_after_arm =
        "fn observe_sysfs_backing() {}\nfn image_occupancy_source() { observe_sysfs_backing(); }";
    let aliased = "use self::observe_sysfs_backing as raw;\nfn observe_sysfs_backing() {}\nfn occupancy(x: u8) { if x == 1 { raw(); } }";
    let recursive_adapter = "fn observe_sysfs_backing() {}\nfn image_occupancy_source(f: impl Fn()) { match 1 { 1 => { image_occupancy_source(|name| observe_sysfs_backing(name)); } _ => {} } }";
    let public_raw = "pub(super) fn observe_sysfs_backing() {}\nfn occupancy() { image_occupancy_source(|name| observe_sysfs_backing(name)); }";
    let macro_raw = "fn observe_sysfs_backing() {}\nmacro_rules! probe { ($n:expr) => { observe_sysfs_backing($n) }; }\nfn occupancy(name: &str) { probe!(name); }";
    for (label, source, bad) in [
        ("Status arm direct call", direct_status_call, true),
        ("call outside observer closure", direct_after_arm, true),
        ("aliased raw probe", aliased, true),
        (
            "recursive adapter call inside source",
            recursive_adapter,
            true,
        ),
        ("public raw observer", public_raw, true),
        ("macro raw probe", macro_raw, true),
        ("observer closure only", accepted, false),
    ] {
        let audit =
            raw_sysfs_observer_audit(source).unwrap_or_else(|error| panic!("{label}: {error}"));
        assert_eq!(!audit.bad.is_empty(), bad, "{label}: {audit:?}");
    }
    let source = std::fs::read_to_string(base().join("src/platform/linux/occupancy.rs"))
        .expect("occupancy source readable");
    let audit = raw_sysfs_observer_audit(&source).expect("occupancy production source parses");
    assert_eq!(audit.definition, 1, "{audit:?}");
    assert_eq!(
        audit.allowed, 3,
        "expected three observer closure adapters in OccupancyProbe: {audit:?}"
    );
    assert!(audit.bad.is_empty(), "{audit:?}");
    for (relative, text) in production_sources() {
        if relative == "src/platform/linux/occupancy.rs" {
            continue;
        }
        let production = code_only(&non_test_code(&text));
        assert!(
            !production.contains("observe_sysfs_backing"),
            "{relative} must not reference the private raw sysfs observer"
        );
    }
}

#[test]
fn ci_and_docs_align_with_the_loop_authority_contract() {
    let workflow = std::fs::read_to_string(base().join(".github/workflows/tests.yml"))
        .expect("tests workflow readable");
    let mut in_cargo_test = false;
    let mut cargo_test_job = String::new();
    for line in workflow.lines() {
        if line == "  cargo-test:" {
            in_cargo_test = true;
            continue;
        }
        if in_cargo_test {
            if line.starts_with("  ") && !line.starts_with("   ") && line.ends_with(':') {
                break;
            }
            cargo_test_job.push_str(line);
            cargo_test_job.push('\n');
        }
    }
    assert!(
        cargo_test_job.contains("chmod o+r /dev/loop*"),
        "the non-root cargo-test job must grant read access to /dev/loop* so LOOP_GET_STATUS64 is reachable"
    );
    for required in [
        "DISKEDIT_LOOP_RUNTIME_NODE",
        "DISKEDIT_REQUIRE_LOOP_RUNTIME",
        "exit 1",
    ] {
        assert!(
            cargo_test_job.contains(required),
            "the non-root cargo-test job must fail closed and pass a readable loop node to runtime tests: missing {required}"
        );
    }
    let blkdev = std::fs::read_to_string(base().join("src/platform/linux/blkdev.rs"))
        .expect("blkdev source readable");
    let runtime_test = "fn non_root_loop_status_queries_a_real_loop_node_when_ci_configures_it";
    let position = blkdev.find(runtime_test).unwrap_or_else(|| {
        panic!("the non-root loop runtime test must exist under {runtime_test}")
    });
    let attributes: String = blkdev[..position]
        .rsplit('\n')
        .take(6)
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        !attributes.contains("#[ignore") && !attributes.contains("ignore)"),
        "the non-root loop runtime test must not be ignored"
    );
    for required in [
        "DISKEDIT_LOOP_RUNTIME_NODE",
        "DISKEDIT_REQUIRE_LOOP_RUNTIME",
    ] {
        assert!(
            blkdev.contains(required),
            "the non-root loop runtime test must read {required}"
        );
    }
    let english = std::fs::read_to_string(base().join("docs/en/internals.md"))
        .expect("English internals readable");
    let chinese = std::fs::read_to_string(base().join("docs/zh/internals.md"))
        .expect("Chinese internals readable");
    assert!(
        english.contains("zero-byte `backing_file`"),
        "English internals must state that only a zero-byte backing_file proves an unbound loop"
    );
    assert!(
        chinese.contains("0 字节的 `backing_file`"),
        "Chinese internals must state that only a zero-byte backing_file proves an unbound loop"
    );
    for (language, text) in [("English", &english), ("Chinese", &chinese)] {
        for required in [
            "BLKGETSIZE64",
            "LOOP_GET_STATUS64",
            "DISKEDIT_REQUIRE_LOOP_RUNTIME=1",
        ] {
            assert!(
                text.contains(required),
                "{language} internals must state the block/loop identity capacity contract: missing {required}"
            );
        }
    }
    for (language, text) in [("English", &english), ("Chinese", &chinese)] {
        for legacy in [
            "user-unmanipulable directory chain",
            "PathReplaceability",
            "replaceable",
            "用户不可操纵",
        ] {
            assert!(
                !text.contains(legacy),
                "{language} internals still describe a path-identity fallback: {legacy}"
            );
        }
    }
}
