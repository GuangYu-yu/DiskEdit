//! 类级守卫：显式例外必须登记、写原语与转换不得越界、扫描原语只有一份。
//!
//! 这些规则针对“同一形态再出现一次”的风险，而不是某个具体文件；新增违规会
//! 直接让对应的类级用例变红，不需要再补一条实例测试。

use std::collections::BTreeMap;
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

fn is_std_process(prefix: &[String]) -> bool {
    prefix.len() == 2 && prefix[0] == "std" && prefix[1] == "process"
}

/// `use` 树是否从 `std::process` 导入 `Command`，包括分组、嵌套、`as` 别名与通配导入。
///
/// `prefix` 是 `use` 根到当前节点的段序列；前导 `::` 不改变标准库路径的段序列。
fn use_tree_takes_process_command(prefix: &[String], tree: &syn::UseTree) -> bool {
    match tree {
        syn::UseTree::Path(path) => {
            let mut next = prefix.to_vec();
            next.push(path.ident.to_string());
            use_tree_takes_process_command(&next, &path.tree)
        }
        syn::UseTree::Group(group) => group
            .items
            .iter()
            .any(|item| use_tree_takes_process_command(prefix, item)),
        syn::UseTree::Name(name) => is_std_process(prefix) && name.ident == "Command",
        syn::UseTree::Rename(rename) => is_std_process(prefix) && rename.ident == "Command",
        syn::UseTree::Glob(_) => is_std_process(prefix),
    }
}

/// 源码里从 `std::process` 导入 `Command` 的 `use` 条目数。
fn process_command_imports(source: &str) -> usize {
    struct Imports {
        count: usize,
    }

    impl<'ast> syn::visit::Visit<'ast> for Imports {
        fn visit_item_use(&mut self, item: &'ast syn::ItemUse) {
            if use_tree_takes_process_command(&[], &item.tree) {
                self.count += 1;
            }
            syn::visit::visit_item_use(self, item);
        }
    }

    let syntax = syn::parse_file(source).expect("测试源码应可解析");
    let mut visitor = Imports { count: 0 };
    syn::visit::Visit::visit_file(&mut visitor, &syntax);
    visitor.count
}

/// 导入绑定指向的名字类别：`std::process::Command`、`std::process` 模块或其他。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Binding {
    Command,
    Process,
    Other,
}

fn classify_use_target(target: &[String]) -> Binding {
    if is_std_process(target) {
        Binding::Process
    } else if target.len() == 3
        && target[0] == "std"
        && target[1] == "process"
        && target[2] == "Command"
    {
        Binding::Command
    } else {
        Binding::Other
    }
}

/// 把一段 `use` 树登记到当前作用域；非目标路径也登记为 `Other`，用于遮蔽外层同名绑定。
fn collect_use_bindings(
    prefix: &[String],
    tree: &syn::UseTree,
    bindings: &mut BTreeMap<String, Binding>,
) {
    match tree {
        syn::UseTree::Path(path) => {
            let mut next = prefix.to_vec();
            next.push(path.ident.to_string());
            collect_use_bindings(&next, &path.tree, bindings);
        }
        syn::UseTree::Group(group) => {
            for item in &group.items {
                collect_use_bindings(prefix, item, bindings);
            }
        }
        syn::UseTree::Name(name) => {
            let ident = name.ident.to_string();
            let (bound, target) = if ident == "self" {
                match prefix.last() {
                    Some(last) => (last.clone(), prefix.to_vec()),
                    None => return,
                }
            } else {
                let mut target = prefix.to_vec();
                target.push(ident.clone());
                (ident, target)
            };
            bindings.insert(bound, classify_use_target(&target));
        }
        syn::UseTree::Rename(rename) => {
            let ident = rename.ident.to_string();
            let target = if ident == "self" {
                prefix.to_vec()
            } else {
                let mut target = prefix.to_vec();
                target.push(ident);
                target
            };
            bindings.insert(rename.rename.to_string(), classify_use_target(&target));
        }
        syn::UseTree::Glob(_) => {
            if is_std_process(prefix) {
                bindings.insert("Command".to_owned(), Binding::Command);
            }
        }
    }
}

/// 路径在给定作用域里指向的绑定类别。
fn resolve_type_path(
    segments: &[&syn::PathSegment],
    bindings: &BTreeMap<String, Binding>,
) -> Binding {
    match segments {
        [only] => {
            let name = only.ident.to_string();
            if name == "Command" {
                Binding::Command
            } else {
                bindings.get(&name).copied().unwrap_or(Binding::Other)
            }
        }
        [first, second] => {
            let head = first.ident.to_string();
            let tail = second.ident.to_string();
            if tail == "Command" && bindings.get(&head) == Some(&Binding::Process) {
                Binding::Command
            } else if head == "std" && tail == "process" {
                Binding::Process
            } else {
                Binding::Other
            }
        }
        [first, second, third] => {
            if first.ident == "std" && second.ident == "process" && third.ident == "Command" {
                Binding::Command
            } else {
                Binding::Other
            }
        }
        _ => Binding::Other,
    }
}

/// 在当前作用域收集直接声明的 `use` 与 `type` 别名，内层起始于外层绑定。
///
/// 同一作用域内的条目与调用位置无关；类型别名迭代解析，直到不再指向新的绑定。
fn scope_bindings(
    parent: &BTreeMap<String, Binding>,
    items: &[&syn::Item],
) -> BTreeMap<String, Binding> {
    let mut bindings = parent.clone();
    for item in items {
        if let syn::Item::Use(item) = item {
            collect_use_bindings(&[], &item.tree, &mut bindings);
        }
    }
    let aliases: Vec<&syn::ItemType> = items
        .iter()
        .filter_map(|item| {
            if let syn::Item::Type(item) = item {
                Some(item)
            } else {
                None
            }
        })
        .collect();
    loop {
        let mut changed = false;
        for alias in &aliases {
            let resolved = if let syn::Type::Path(type_path) = &*alias.ty
                && alias.generics.params.is_empty()
                && alias.generics.where_clause.is_none()
                && type_path.qself.is_none()
            {
                let segments: Vec<&syn::PathSegment> = type_path.path.segments.iter().collect();
                resolve_type_path(&segments, &bindings)
            } else {
                Binding::Other
            };
            let name = alias.ident.to_string();
            if bindings.insert(name, resolved) != Some(resolved) {
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }
    bindings
}

/// 路径是否指向 `std::process::Command`、未限定名称 `Command` 或当前作用域的绑定。
fn segments_name_process_command(
    segments: &[&syn::PathSegment],
    bindings: &BTreeMap<String, Binding>,
) -> bool {
    match segments {
        [only] => {
            let name = only.ident.to_string();
            name == "Command" || bindings.get(&name) == Some(&Binding::Command)
        }
        [first, second] => {
            second.ident == "Command"
                && bindings.get(&first.ident.to_string()) == Some(&Binding::Process)
        }
        [first, second, third] => {
            first.ident == "std" && second.ident == "process" && third.ident == "Command"
        }
        _ => false,
    }
}

fn type_names_process_command(ty: &syn::Type, bindings: &BTreeMap<String, Binding>) -> bool {
    let syn::Type::Path(type_path) = ty else {
        return false;
    };
    if type_path.qself.is_some() {
        return false;
    }
    let segments: Vec<&syn::PathSegment> = type_path.path.segments.iter().collect();
    segments_name_process_command(&segments, bindings)
}

/// 返回 `Command::new`、其完整路径或当前作用域别名/类型别名下的调用数。
///
/// 文件、内联模块与块各自成作用域，收集直接声明的 `use` 与 `type` 后再检查调用；
/// 内层继承外层，兄弟作用域互不影响，同一作用域内声明位于调用之后也生效。
/// 只检查调用表达式，因此 `Command` 类型标注以及 `output`、`status`、`spawn`
/// 等方法不会误报。先把 `Scenario::binary()` 或 `PathBuf` 存起来也不能绕过。
fn command_new_calls(source: &str) -> usize {
    struct Constructors {
        bindings: BTreeMap<String, Binding>,
        count: usize,
    }

    impl Constructors {
        fn enter_scope(&mut self, items: &[&syn::Item]) -> BTreeMap<String, Binding> {
            let parent = std::mem::take(&mut self.bindings);
            self.bindings = scope_bindings(&parent, items);
            parent
        }

        fn leave_scope(&mut self, parent: BTreeMap<String, Binding>) {
            self.bindings = parent;
        }
    }

    impl<'ast> syn::visit::Visit<'ast> for Constructors {
        fn visit_file(&mut self, file: &'ast syn::File) {
            let items: Vec<&syn::Item> = file.items.iter().collect();
            let parent = self.enter_scope(&items);
            for item in &file.items {
                self.visit_item(item);
            }
            self.leave_scope(parent);
        }

        fn visit_item_mod(&mut self, item: &'ast syn::ItemMod) {
            let Some((_, items)) = &item.content else {
                return;
            };
            let refs: Vec<&syn::Item> = items.iter().collect();
            let parent = self.enter_scope(&refs);
            for child in items {
                self.visit_item(child);
            }
            self.leave_scope(parent);
        }

        fn visit_block(&mut self, block: &'ast syn::Block) {
            let items: Vec<&syn::Item> = block
                .stmts
                .iter()
                .filter_map(|stmt| {
                    if let syn::Stmt::Item(item) = stmt {
                        Some(item)
                    } else {
                        None
                    }
                })
                .collect();
            let parent = self.enter_scope(&items);
            for stmt in &block.stmts {
                self.visit_stmt(stmt);
            }
            self.leave_scope(parent);
        }

        fn visit_expr_call(&mut self, call: &'ast syn::ExprCall) {
            if let syn::Expr::Path(function) = &*call.func {
                let segments: Vec<&syn::PathSegment> = function.path.segments.iter().collect();
                let is_new = segments
                    .last()
                    .is_some_and(|segment| segment.ident == "new");
                let owner = &segments[..segments.len().saturating_sub(1)];
                let names_command = if !is_new {
                    false
                } else if let Some(qself) = &function.qself {
                    qself.as_token.is_none()
                        && owner.is_empty()
                        && type_names_process_command(&qself.ty, &self.bindings)
                } else {
                    segments_name_process_command(owner, &self.bindings)
                };
                if names_command {
                    self.count += 1;
                }
            }
            syn::visit::visit_expr_call(self, call);
        }
    }

    let syntax = syn::parse_file(source).expect("测试源码应可解析");
    let mut visitor = Constructors {
        bindings: BTreeMap::new(),
        count: 0,
    };
    syn::visit::Visit::visit_file(&mut visitor, &syntax);
    visitor.count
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
