//! 声明单源普查（I1）：每个选项、取值域、形态白名单、位置参数、约束、确认例外与
//! 示例都只从 `src/app/cli/declare.rs` 读取；解析器、帮助与生成文档不另存第二份表。
//!
//! 本闸的判据函数都接受可构造的输入，并用合成负例证明自己在错误形状上会变红。

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use diskedit::app::cli::declare::{
    self, Arity, COMMANDS, CommandDef, Domain, OPTIONS, OptionDef, Variant,
};

mod support;

fn base() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

/// 声明级判据：选项注册、形态白名单、取值域、位置参数、约束与示例。
fn declaration_errors(options: &[OptionDef], commands: &[CommandDef]) -> Vec<String> {
    let mut errors = Vec::new();
    let known: BTreeMap<&str, &OptionDef> = options
        .iter()
        .map(|definition| (definition.name, definition))
        .collect();
    if known.len() != options.len() {
        errors.push("选项声明存在重复名字".to_owned());
    }
    for definition in options {
        if !definition.name.starts_with("--") || definition.name.len() <= 2 {
            errors.push(format!("选项名不合法: {}", definition.name));
        }
        if definition.description.trim().is_empty() {
            errors.push(format!("选项 {} 缺少说明", definition.name));
        }
        match definition.domain.arity() {
            Arity::Switch => {
                if !definition.domain.display().is_empty() {
                    errors.push(format!("开关 {} 不应声明取值显示", definition.name));
                }
            }
            Arity::Value => {
                if definition.domain.display().trim().is_empty() {
                    errors.push(format!("取值选项 {} 缺少取值域显示", definition.name));
                }
            }
        }
    }

    let mut used: BTreeSet<&str> = BTreeSet::new();
    for command in commands {
        if command.variants.is_empty() {
            errors.push(format!("{} 没有形态", command.name));
        }
        if command.effect.is_write() && !command.accepts("--yes") {
            errors.push(format!("写命令 {} 没有声明 --yes", command.name));
        }
        for option in command.common_options {
            used.insert(option);
            if !known.contains_key(option) {
                errors.push(format!(
                    "{} 的公共选项 {option} 未在 OPTIONS 登记",
                    command.name
                ));
            }
        }
        for variant in command.variants {
            if variant.positionals.min > variant.positionals.max {
                errors.push(format!(
                    "{} 的形态 {} 位置参数范围倒置",
                    command.name, variant.syntax
                ));
            }
            if variant.effect.trim().is_empty() {
                errors.push(format!(
                    "{} 的形态 {} 缺少效果说明",
                    command.name, variant.syntax
                ));
            }
            if variant.examples.is_empty() {
                errors.push(format!(
                    "{} 的形态 {} 缺少示例",
                    command.name, variant.syntax
                ));
            }
            for option in variant.options {
                used.insert(option);
                if !known.contains_key(option) {
                    errors.push(format!(
                        "{} 的形态 {} 声明了未登记选项 {option}",
                        command.name, variant.syntax
                    ));
                }
            }
            for (option, _) in variant.domains {
                if !command.accepts_in(variant, option) {
                    errors.push(format!(
                        "{} 的形态 {} 覆盖了不属于该形态的选项 {option}",
                        command.name, variant.syntax
                    ));
                }
            }
            for selector in variant.selects {
                if let declare::Selector::Flag(flag) = selector
                    && !command.accepts_in(variant, flag)
                {
                    errors.push(format!(
                        "{} 的形态 {} 的判别项 {flag} 不在形态白名单里",
                        command.name, variant.syntax
                    ));
                }
            }
            let mut accepted: Vec<&str> = command
                .options()
                .into_iter()
                .filter(|option| command.accepts_in(variant, option))
                .collect();
            accepted.sort_unstable();
            for option in &accepted {
                match command.option_domain(variant, option) {
                    Some(domain) if !matches!(domain.arity(), Arity::Switch) => {
                        if domain.display().trim().is_empty() {
                            errors.push(format!(
                                "{} 的形态 {} 的选项 {option} 缺少取值域",
                                command.name, variant.syntax
                            ));
                        }
                    }
                    Some(_) => {}
                    None => errors.push(format!(
                        "{} 的形态 {} 的选项 {option} 没有声明取值域",
                        command.name, variant.syntax
                    )),
                }
            }
            for example in variant.examples {
                let tokens: Vec<&str> = example.split_whitespace().collect();
                if tokens.first().copied() != Some(command.name.split(' ').next().unwrap_or("")) {
                    errors.push(format!("{} 的示例没有以命令开头: {example}", command.name));
                }
                for token in &tokens {
                    if token.starts_with("--") && *token != "--" {
                        if !known.contains_key(token) {
                            errors.push(format!(
                                "{} 的示例引用未声明选项 {token}: {example}",
                                command.name
                            ));
                        } else if !command.accepts_in(variant, token) {
                            errors.push(format!(
                                "{} 的形态 {} 的示例用了形态外选项 {token}: {example}",
                                command.name, variant.syntax
                            ));
                        }
                    }
                }
                for selector in variant.selects {
                    match selector {
                        declare::Selector::Flag(flag) if !tokens.contains(flag) => {
                            errors.push(format!(
                                "{} 的形态 {} 的示例缺少判别旗标 {flag}: {example}",
                                command.name, variant.syntax
                            ));
                        }
                        declare::Selector::Positional { literal, .. }
                            if !tokens.contains(literal) =>
                        {
                            errors.push(format!(
                                "{} 的形态 {} 的示例缺少判别字面量 {literal}: {example}",
                                command.name, variant.syntax
                            ));
                        }
                        declare::Selector::Flag(_)
                        | declare::Selector::Positional { .. }
                        | declare::Selector::Target(_) => {}
                    }
                }
                for option in declared_syntax_options(variant.syntax) {
                    if !command.accepts_in(variant, &option) {
                        errors.push(format!(
                            "{} 的语法串 {} 提到形态外选项 {option}",
                            command.name, variant.syntax
                        ));
                    }
                }
            }
        }
        for constraint in command.constraints {
            let names: Vec<&str> = match constraint {
                declare::Constraint::Exclusive(first, second)
                | declare::Constraint::Implies(first, second)
                | declare::Constraint::Equivalent(first, second) => vec![first, second],
                declare::Constraint::Requires(option)
                | declare::Constraint::NeedsPositional(option, _)
                | declare::Constraint::ForbidsPositional(option, _, _) => vec![option],
            };
            for name in names {
                if !command.accepts(name) {
                    errors.push(format!("{} 的约束引用了未声明选项 {name}", command.name));
                }
            }
        }
        if command.effect.is_write() && command.accepts("--dry-run") {
            let dry_variants = command
                .variants
                .iter()
                .filter(|variant| command.variant_accepts_dry_run(variant))
                .count();
            if dry_variants == 0 {
                errors.push(format!(
                    "{} 接受 --dry-run 却没有任何形态声明它",
                    command.name
                ));
            }
        }
    }
    for definition in options {
        if !used.contains(definition.name) {
            errors.push(format!("选项 {} 未被任何命令使用", definition.name));
        }
    }
    errors
}

fn declared_syntax_options(syntax: &str) -> Vec<String> {
    declare::options_in_syntax(syntax)
}

/// 字符串值是否呈旗标形状：以 `--` 开头且随后是字母数字。
fn flag_shaped(value: &str) -> bool {
    value
        .strip_prefix("--")
        .is_some_and(|rest| rest.starts_with(|c: char| c.is_ascii_alphanumeric()))
}

/// 收集表达式里的全部字符串字面量；宏参数按数组形态解析后继续收集。
struct LiteralCollector {
    values: Vec<String>,
}

impl LiteralCollector {
    fn from_expr(expr: &syn::Expr) -> Self {
        let mut collector = Self { values: Vec::new() };
        syn::visit::Visit::visit_expr(&mut collector, expr);
        collector
    }

    fn from_array(array: &syn::ExprArray) -> Self {
        let mut collector = Self { values: Vec::new() };
        syn::visit::visit_expr_array(&mut collector, array);
        collector
    }
}

impl<'ast> syn::visit::Visit<'ast> for LiteralCollector {
    fn visit_lit_str(&mut self, literal: &'ast syn::LitStr) {
        self.values.push(literal.value());
    }

    fn visit_expr_macro(&mut self, node: &'ast syn::ExprMacro) {
        let inner = format!("[{}]", node.mac.tokens);
        if let Ok(expr) = syn::parse_str::<syn::Expr>(&inner) {
            syn::visit::Visit::visit_expr(self, &expr);
            return;
        }
        syn::visit::visit_expr_macro(self, node);
    }
}

/// 非声明源码（解析器、帮助、文档生成器）不得另存选项表：常量/静态块里不许
/// 出现任何旗标形状字面量，函数内的数组、返回的数组与 `vec![...]` 不许出现
/// 已声明选项名。
fn option_table_errors(files: &[(String, String)]) -> Vec<String> {
    struct Scan<'a> {
        relative: &'a str,
        errors: Vec<String>,
    }

    impl Scan<'_> {
        fn report_const(&mut self, kind: &str, name: &str, values: &[String]) {
            let flags: Vec<&str> = values
                .iter()
                .filter(|value| flag_shaped(value))
                .map(String::as_str)
                .collect();
            if !flags.is_empty() {
                self.errors.push(format!(
                    "{}: {kind} {name} 的常量块含选项字面量 {:?}，解析/帮助/文档不得另存选项表",
                    self.relative, flags
                ));
            }
        }

        fn report_array(&mut self, values: &[String]) {
            let flags: Vec<&str> = values
                .iter()
                .filter(|value| declare::option(value).is_some())
                .map(String::as_str)
                .collect();
            if !flags.is_empty() {
                self.errors.push(format!(
                    "{}: 函数内表字面量含选项 {:?}，解析/帮助/文档不得另存选项表",
                    self.relative, flags
                ));
            }
        }
    }

    impl<'ast> syn::visit::Visit<'ast> for Scan<'_> {
        fn visit_item_const(&mut self, item: &'ast syn::ItemConst) {
            let literals = LiteralCollector::from_expr(&item.expr).values;
            self.report_const("常量", &item.ident.to_string(), &literals);
        }

        fn visit_item_static(&mut self, item: &'ast syn::ItemStatic) {
            let literals = LiteralCollector::from_expr(&item.expr).values;
            self.report_const("静态量", &item.ident.to_string(), &literals);
        }

        fn visit_expr_array(&mut self, node: &'ast syn::ExprArray) {
            let values = LiteralCollector::from_array(node).values;
            self.report_array(&values);
            syn::visit::visit_expr_array(self, node);
        }

        fn visit_expr_macro(&mut self, node: &'ast syn::ExprMacro) {
            let is_vec = node
                .mac
                .path
                .segments
                .last()
                .is_some_and(|segment| segment.ident == "vec");
            if is_vec {
                let inner = format!("[{}]", node.mac.tokens);
                if let Ok(array) = syn::parse_str::<syn::ExprArray>(&inner) {
                    let values = LiteralCollector::from_array(&array).values;
                    self.report_array(&values);
                } else if let Ok(expr) = syn::parse_str::<syn::Expr>(&inner) {
                    let values = LiteralCollector::from_expr(&expr).values;
                    self.report_array(&values);
                }
            } else if let Ok(array) = syn::parse2::<syn::ExprArray>(node.mac.tokens.clone()) {
                let values = LiteralCollector::from_array(&array).values;
                self.report_array(&values);
            }
            syn::visit::visit_expr_macro(self, node);
        }
    }

    let mut errors = Vec::new();
    for (relative, source) in files {
        let production = support::non_test_code(source);
        let syntax = match syn::parse_file(&production) {
            Ok(syntax) => syntax,
            Err(error) => {
                errors.push(format!("{relative}: 生产视图无法解析：{error}"));
                continue;
            }
        };
        let mut scan = Scan {
            relative,
            errors: Vec::new(),
        };
        syn::visit::Visit::visit_file(&mut scan, &syntax);
        errors.extend(scan.errors);
    }
    errors
}

/// 生成参考文档的覆盖判据：每个形态一行、允许选项带取值域、命令说明与示例齐全。
fn reference_errors(raw: &str, commands: &[CommandDef], options: &[OptionDef]) -> Vec<String> {
    let text = raw.replace("\\|", "|");
    let mut errors = Vec::new();
    if !text.contains("| form | target suffix | confirmation | allowed options | effect |") {
        errors.push("参考文档缺少逐形态属性表头".to_owned());
    }
    for command in commands {
        let marker = format!("### `{}`", command.name);
        let Some(start) = text.find(&marker) else {
            errors.push(format!("参考文档缺少命令 {}", command.name));
            continue;
        };
        let rest = &text[start + marker.len()..];
        let end = rest.find("\n### ").unwrap_or(rest.len());
        let section = &rest[..end];
        for variant in command.variants {
            let prefix = format!("| `DiskEdit {} {}` |", command.name, variant.syntax);
            let Some(row) = section.lines().find(|line| line.starts_with(&prefix)) else {
                errors.push(format!(
                    "{} 的形态 {} 没有独立表格行",
                    command.name, variant.syntax
                ));
                continue;
            };
            if !row.contains(command.confirmation(variant).describe()) {
                errors.push(format!(
                    "{} 的形态 {} 的确认列与声明不符",
                    command.name, variant.syntax
                ));
            }
            for option in command
                .options()
                .into_iter()
                .filter(|option| command.accepts_in(variant, option))
            {
                let expected = match command.option_domain(variant, option) {
                    Some(domain) if domain.arity() == Arity::Value => {
                        format!("`{option} {}`", domain.display())
                    }
                    _ => format!("`{option}`"),
                };
                if !row.contains(&expected) {
                    errors.push(format!(
                        "{} 的形态 {} 的属性行缺少 {expected}",
                        command.name, variant.syntax
                    ));
                }
            }
            for example in variant.examples {
                let line = format!("DiskEdit {example}");
                if !section.contains(&line) {
                    errors.push(format!(
                        "{} 的形态 {} 的示例未出现在参考：{example}",
                        command.name, variant.syntax
                    ));
                }
            }
        }
    }
    for definition in options {
        let prefix = format!("| `{}` |", definition.name);
        let Some(row) = text.lines().find(|line| line.starts_with(&prefix)) else {
            errors.push(format!("参考选项表缺少 {}", definition.name));
            continue;
        };
        match definition.domain.arity() {
            Arity::Switch => {
                if !row.contains("| — |") {
                    errors.push(format!("开关 {} 的取值列应为 —", definition.name));
                }
            }
            Arity::Value => {
                let domain = format!("| `{}` |", definition.domain.display());
                if !row.contains(&domain) {
                    errors.push(format!(
                        "选项 {} 的取值列应为 {}",
                        definition.name,
                        definition.domain.display()
                    ));
                }
            }
        }
    }
    errors
}

fn sample_value(option: &str, domain: Domain) -> Option<Vec<String>> {
    match domain {
        Domain::Switch => None,
        Domain::TableFormat | Domain::Alignment => {
            Some(vec![format!("{option}=not-a-listed-value")])
        }
        Domain::Integer { .. } => Some(vec![format!("{option}=not-a-number")]),
        Domain::Start(words) => {
            let invalid = if !words.contains(&"align") {
                "align"
            } else if !words.contains(&"end") {
                "end"
            } else {
                "not-an-lba"
            };
            Some(vec![option.to_owned(), invalid.to_owned()])
        }
        Domain::Parsed(placeholder) => match placeholder {
            "S" => Some(vec![option.to_owned()]),
            "N" => Some(vec![format!("{option}=not-a-number")]),
            "GUID|0xNN" => Some(vec![format!("{option}=not-a-guid")]),
            _ => Some(vec![format!("{option}=")]),
        },
    }
}

fn argv_without_option(argv: &[String], option: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut skip_value = false;
    for token in argv {
        if skip_value {
            skip_value = false;
            continue;
        }
        if token == option {
            skip_value = true;
            continue;
        }
        if token.starts_with(&format!("{option}=")) {
            continue;
        }
        out.push(token.clone());
    }
    out
}

fn declaration_examples(variant: &Variant) -> Vec<String> {
    variant
        .examples
        .first()
        .expect("每个形态至少声明一个示例")
        .split_whitespace()
        .map(str::to_owned)
        .collect()
}

fn parse_argv(argv: &[String]) -> Result<(), String> {
    diskedit::app::cli::parse::parse(argv)
        .map(|_| ())
        .map_err(|error| error.message)
}

fn run_cli(argv: &[String]) -> (i32, String, String) {
    let mut command = support::process::diskedit("declaration-census");
    let root = command.root().to_path_buf();
    let cwd = root.join("tmp");
    let missing = cwd.join("missing-target");
    command.current_dir(&cwd);
    let safe: Vec<String> = argv
        .iter()
        .map(|token| {
            if token.starts_with('/') {
                missing.to_string_lossy().into_owned()
            } else {
                token.clone()
            }
        })
        .collect();
    let output = command
        .args(&safe)
        .output()
        .unwrap_or_else(|error| panic!("运行 {safe:?} 失败: {error}"));
    let code = output.status.code().expect("子进程应正常退出");
    assert!(
        !cwd.join("disk.img").exists(),
        "命令行样本不得创建目标文件：{safe:?}"
    );
    (
        code,
        String::from_utf8_lossy(&output.stdout).into_owned(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )
}

#[test]
fn declaration_census_covers_every_option_and_variant() {
    let errors = declaration_errors(OPTIONS, COMMANDS);
    assert!(
        errors.is_empty(),
        "命令面声明不自洽：\n{}",
        errors.join("\n")
    );

    assert!(
        OPTIONS.len() >= 20,
        "选项命中数不得为零或过少：{}",
        OPTIONS.len()
    );
    assert_eq!(COMMANDS.len(), 16, "入口数应与命令面一致");
    let variants: usize = COMMANDS.iter().map(|command| command.variants.len()).sum();
    assert!(variants >= 20, "形态命中数过低：{variants}");
    let examples: usize = COMMANDS
        .iter()
        .flat_map(|command| command.variants.iter())
        .map(|variant| variant.examples.len())
        .sum();
    assert!(
        examples >= variants,
        "每个形态至少一个示例：{examples}/{variants}"
    );
}

#[test]
fn declaration_census_rejects_synthetic_wrong_shapes() {
    // 形态引用未登记选项、缺少示例、取值选项没有取值域，都必须判红。
    let mut bad_variant = COMMANDS[0].variants[0];
    bad_variant.options = &["--not-declared"];
    bad_variant.examples = &[];
    let bad_variants: &'static [Variant] = Box::leak(Box::new([bad_variant]));
    let bad_command = CommandDef {
        name: "bad",
        variants: bad_variants,
        ..COMMANDS[0]
    };
    let bad_option = OptionDef {
        name: "--no-domain",
        domain: Domain::Parsed(""),
        description: "",
    };
    let errors = declaration_errors(&[bad_option], &[bad_command]);
    assert!(
        errors.iter().any(|error| error.contains("--not-declared")),
        "未登记选项必须判红：{errors:?}"
    );
    assert!(
        errors.iter().any(|error| error.contains("缺少示例")),
        "缺失示例必须判红：{errors:?}"
    );
    assert!(
        errors.iter().any(|error| error.contains("--no-domain")),
        "缺少取值域必须判红：{errors:?}"
    );
}

#[test]
fn parser_help_and_docsgen_read_only_declarations() {
    let base = base();
    let roots = support::root_src(&base);
    let sources = support::collect_text(&roots, &support::WalkOptions::rust_text_track_errors())
        .unwrap_or_else(|errors| panic!("源码遍历失败：{}", errors.join("\n")));
    let mut scanned: Vec<(String, String)> = Vec::new();
    let mut traversed: BTreeSet<String> = BTreeSet::new();
    for (path, text) in sources {
        let relative = support::relative_path(&base, &path);
        if relative.starts_with("src/app/cli/") {
            traversed.insert(relative.clone());
        }
        if relative.starts_with("src/app/cli/") && relative != "src/app/cli/declare.rs" {
            scanned.push((relative.clone(), text.clone()));
        }
        if relative == "src/bin/docsgen.rs" {
            traversed.insert(relative.clone());
            scanned.push((relative, text));
        }
    }
    let paths: BTreeSet<&str> = scanned.iter().map(|(path, _)| path.as_str()).collect();
    assert!(
        traversed.len() >= 4,
        "扫描面过小，命中下限失败：{traversed:?}"
    );
    assert!(
        traversed.contains("src/app/cli/declare.rs"),
        "目录遍历应覆盖声明文件：{traversed:?}"
    );
    for required in [
        "src/app/cli/parse.rs",
        "src/app/cli/mod.rs",
        "src/bin/docsgen.rs",
    ] {
        assert!(paths.contains(required), "扫描面漏了 {required}: {paths:?}");
    }
    let errors = option_table_errors(&scanned);
    assert!(
        errors.is_empty(),
        "解析/帮助/文档生成器另存了选项表：\n{}",
        errors.join("\n")
    );

    // 合成负例：把手工选项表塞回解析器源码，判据必须变红。
    let synthetic = vec![(
        "src/app/cli/parse.rs".to_owned(),
        "const FS_ONLY_REJECTED: &[&str] = &[\"--align\", \"--dry-run\"];\n".to_owned(),
    )];
    let rejected = option_table_errors(&synthetic);
    assert!(
        rejected
            .iter()
            .any(|error| error.contains("FS_ONLY_REJECTED") || error.contains("--align")),
        "合成手工选项表必须判红：{rejected:?}"
    );

    let synthetic_ghost = vec![(
        "src/app/cli/parse.rs".to_owned(),
        "const EXTRA: &[&str] = &[\"--ghost\"];\n".to_owned(),
    )];
    let rejected = option_table_errors(&synthetic_ghost);
    assert!(
        rejected
            .iter()
            .any(|error| error.contains("EXTRA") && error.contains("--ghost")),
        "常量块里的未声明旗标字面量必须判红：{rejected:?}"
    );

    let synthetic_local = vec![(
        "src/app/cli/parse.rs".to_owned(),
        "fn parse() {\n    let rejected = [\"--align\", \"--dry-run\"];\n    consume(rejected);\n}\n"
            .to_owned(),
    )];
    let rejected = option_table_errors(&synthetic_local);
    assert!(
        rejected
            .iter()
            .any(|error| error.contains("--align") && error.contains("函数内表字面量")),
        "合成函数内选项数组必须判红：{rejected:?}"
    );

    let synthetic_vec = vec![(
        "src/bin/docsgen.rs".to_owned(),
        "fn render() {\n    let flags = vec![\"--align\", \"--sector-size\"];\n    consume(flags);\n}\n"
            .to_owned(),
    )];
    let rejected = option_table_errors(&synthetic_vec);
    assert!(
        rejected
            .iter()
            .any(|error| error.contains("--sector-size") && error.contains("函数内表字面量")),
        "合成 vec! 选项表必须判红：{rejected:?}"
    );

    let synthetic_let_flags = vec![(
        "src/bin/docsgen.rs".to_owned(),
        "fn render() {\n    let flags = vec![\"--align\", \"--dry-run\"];\n    consume(flags);\n}\n"
            .to_owned(),
    )];
    let rejected = option_table_errors(&synthetic_let_flags);
    assert!(
        rejected
            .iter()
            .any(|error| error.contains("--align") && error.contains("函数内表字面量")),
        "函数内 let vec! 选项表必须判红：{rejected:?}"
    );

    let synthetic_returned = vec![(
        "src/app/cli/parse.rs".to_owned(),
        "fn rejected() -> &'static [&'static str] { &[\"--align\", \"--dry-run\"] }\n".to_owned(),
    )];
    let rejected = option_table_errors(&synthetic_returned);
    assert!(
        rejected
            .iter()
            .any(|error| error.contains("--align") && error.contains("函数内表字面量")),
        "函数返回的选项数组必须判红：{rejected:?}"
    );

    let clean = vec![(
        "src/app/cli/parse.rs".to_owned(),
        "fn parse() {}\n".to_owned(),
    )];
    assert!(
        option_table_errors(&clean).is_empty(),
        "无选项表的源码不应判红"
    );
    let single_literal = vec![(
        "src/app/cli/parse.rs".to_owned(),
        "fn parse() {\n    let message = \"use --align mib|none\";\n    consume(message);\n}\n"
            .to_owned(),
    )];
    assert!(
        option_table_errors(&single_literal).is_empty(),
        "不含数组字面量的单条提示文本不应判红"
    );
}

#[test]
fn generated_reference_is_derived_from_declarations() {
    let base = base();
    let reference =
        std::fs::read_to_string(base.join("docs/en/reference.md")).expect("英文参考文档可读");
    let errors = reference_errors(&reference, COMMANDS, OPTIONS);
    assert!(
        errors.is_empty(),
        "生成参考与声明不一致：\n{}",
        errors.join("\n")
    );

    // 合成负例：抹掉一个形态行与一个选项行，判据必须变红。
    let mut mutated = reference.clone();
    let removed_row = mutated
        .lines()
        .find(|line| line.starts_with("| `--align` |"))
        .expect("参考应有 --align 选项行")
        .to_owned();
    mutated = mutated.replace(&removed_row, "");
    let row = mutated
        .lines()
        .find(|line| line.starts_with("| `DiskEdit layout "))
        .expect("参考应有 layout 形态行")
        .to_owned();
    mutated = mutated.replace(&row, "");
    let rejected = reference_errors(&mutated, COMMANDS, OPTIONS);
    assert!(
        rejected.iter().any(|error| error.contains("--align")),
        "缺少选项行必须判红：{rejected:?}"
    );
    assert!(
        rejected.iter().any(|error| error.contains("layout")),
        "缺少形态行必须判红：{rejected:?}"
    );
}

#[test]
fn every_variant_accepts_its_minimal_argv_and_rejects_bad_samples() {
    let mut parser_rejected_options = 0usize;
    let mut parser_rejected_values = 0usize;
    let mut cli_invalid_checks = 0usize;
    for command in COMMANDS {
        for variant in command.variants {
            let base_argv = declaration_examples(variant);
            parse_argv(&base_argv).unwrap_or_else(|error| {
                panic!(
                    "{} 的形态 {} 的最小 argv 应解析成功：{error}（{base_argv:?}）",
                    command.name, variant.syntax
                )
            });
            let (code, _stdout, stderr) = run_cli(&base_argv);
            assert_ne!(
                code, 2,
                "{} 的形态 {} 的最小 argv 不应是用法错误：{stderr}",
                command.name, variant.syntax
            );

            // 每个形态都要有至少一个形态外选项负例。
            let disallowed: Vec<&OptionDef> = OPTIONS
                .iter()
                .filter(|definition| !command.accepts_in(variant, definition.name))
                .collect();
            assert!(
                !disallowed.is_empty(),
                "{} 的形态 {} 没有形态外选项可测",
                command.name,
                variant.syntax
            );
            let mut cli_checked_option = false;
            for definition in &disallowed {
                let mut argv = argv_without_option(&base_argv, definition.name);
                argv.push(definition.name.to_owned());
                if let Domain::Integer { min, .. } = definition.domain {
                    argv.push(min.to_string());
                } else if definition.domain.arity() == Arity::Value {
                    argv.push("value".to_owned());
                }
                assert!(
                    parse_argv(&argv).is_err(),
                    "{} 的形态 {} 应拒绝形态外选项 {}: {argv:?}",
                    command.name,
                    variant.syntax,
                    definition.name
                );
                parser_rejected_options += 1;
                if !cli_checked_option {
                    let (code, _stdout, stderr) = run_cli(&argv);
                    assert_eq!(
                        code, 2,
                        "{} 的形态 {} 对形态外选项 {} 必须退出 2：{stderr}",
                        command.name, variant.syntax, definition.name
                    );
                    cli_checked_option = true;
                    cli_invalid_checks += 1;
                }
            }

            // 每个有值选项都要有非法取值（或缺失取值）负例。
            let mut cli_checked_value = false;
            for option in command
                .options()
                .into_iter()
                .filter(|option| command.accepts_in(variant, option))
            {
                let domain = command
                    .option_domain(variant, option)
                    .unwrap_or_else(|| panic!("{} 缺少取值域", option));
                let Some(sample) = sample_value(option, domain) else {
                    continue;
                };
                let mut argv = argv_without_option(&base_argv, option);
                argv.extend(sample.clone());
                assert!(
                    parse_argv(&argv).is_err(),
                    "{} 的形态 {} 应拒绝 {} 的非法取值 {:?}: {argv:?}",
                    command.name,
                    variant.syntax,
                    option,
                    sample
                );
                parser_rejected_values += 1;
                if !cli_checked_value {
                    let (code, _stdout, stderr) = run_cli(&argv);
                    assert_eq!(
                        code, 2,
                        "{} 的形态 {} 对 {} 非法取值必须退出 2：{stderr}",
                        command.name, variant.syntax, option
                    );
                    cli_checked_value = true;
                    cli_invalid_checks += 1;
                }
            }
        }
    }
    assert!(
        parser_rejected_options >= 20 && parser_rejected_values >= 20,
        "负例命中数过低：options={parser_rejected_options}, values={parser_rejected_values}"
    );
    assert!(
        cli_invalid_checks >= 30,
        "CLI 负例样本数过低：{cli_invalid_checks}"
    );
}

/// 夹具：目录遍历与判据输入都不依赖本仓库路径。
#[test]
fn entry_scope_derives_from_src_traversal() {
    let base = base();
    let files = support::collect_paths(&[base.join("src")], &support::WalkOptions::rust_text())
        .expect("源码路径可遍历");
    let relative: BTreeSet<String> = files
        .iter()
        .map(|path| support::relative_path(&base, path))
        .collect();
    assert!(relative.iter().any(|path| path == "src/app/cli/declare.rs"));
    assert!(relative.iter().any(|path| path == "src/bin/docsgen.rs"));
    assert!(
        relative.len() > 10,
        "源码遍历命中数过低：{}",
        relative.len()
    );
    let _ = Path::new("src");
}
