//! 表写入准入门禁：每个构造 `WriteTable` 步骤的判定入口都必须经过共享准入。
//!
//! 扫描 `src/app/decide/command/` 生产代码，逐个函数检查直接构造 `WriteTable`
//! 或调用表步骤构造辅助函数的路径；该函数自身必须调用 `admit_table_write`，
//! 或调用一个其全部定义都经过该准入的辅助函数。构造辅助函数本身不决定是否
//! 可写，调用它的路径必须已过准入。合成绕过文件必须让审计变红。

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

mod support;

/// 允许在函数体内承载共享表写准入的辅助函数名。每个同名定义都必须直接调用
/// `admit_table_write` 或经由另一个已验证的辅助函数到达它。
const ADMISSION_HELPERS: &[&str] = &["admission", "precheck", "table_admission"];

/// 只返回 `Step::new(StepKind::WriteTable { .. })` 的共享构造辅助函数名。
/// 它们不决定可写性；仍要求调用它们的所有路径经过准入。
const CONSTRUCTION_HELPERS: &[&str] = &["table_step", "table_plan"];

#[derive(Debug, Default, PartialEq, Eq)]
struct Stats {
    table_paths: usize,
    admissions: usize,
    helpers: usize,
}

const MIN_TABLE_PATHS: usize = 5;
const MIN_ADMISSIONS: usize = 5;
const MIN_HELPERS: usize = 3;

#[derive(Default)]
struct FunctionInfo {
    name: String,
    calls: BTreeSet<String>,
    constructs_table: bool,
}

impl FunctionInfo {
    fn direct_admit(&self) -> bool {
        self.calls.contains("admit_table_write")
    }
}

struct BodyScan<'a> {
    calls: &'a mut BTreeSet<String>,
    constructs_table: &'a mut bool,
}

impl<'ast> syn::visit::Visit<'ast> for BodyScan<'_> {
    fn visit_expr_call(&mut self, call: &'ast syn::ExprCall) {
        if let syn::Expr::Path(path) = &*call.func
            && let Some(segment) = path.path.segments.last()
        {
            self.calls.insert(segment.ident.to_string());
        }
        syn::visit::visit_expr_call(self, call);
    }

    fn visit_expr_struct(&mut self, expr: &'ast syn::ExprStruct) {
        if let Some(segment) = expr.path.segments.last()
            && segment.ident == "WriteTable"
        {
            *self.constructs_table = true;
        }
        syn::visit::visit_expr_struct(self, expr);
    }
}

fn scan_function(name: String, block: &syn::Block) -> FunctionInfo {
    let mut info = FunctionInfo {
        name,
        ..FunctionInfo::default()
    };
    let mut visitor = BodyScan {
        calls: &mut info.calls,
        constructs_table: &mut info.constructs_table,
    };
    syn::visit::Visit::visit_block(&mut visitor, block);
    info
}

fn collect_functions(items: &[syn::Item], functions: &mut Vec<FunctionInfo>) {
    for item in items {
        match item {
            syn::Item::Fn(function) => {
                functions.push(scan_function(
                    function.sig.ident.to_string(),
                    &function.block,
                ));
            }
            syn::Item::Impl(implementation) => {
                for member in &implementation.items {
                    if let syn::ImplItem::Fn(function) = member {
                        functions.push(scan_function(
                            function.sig.ident.to_string(),
                            &function.block,
                        ));
                    }
                }
            }
            syn::Item::Mod(module) => {
                if let Some((_, items)) = &module.content {
                    collect_functions(items, functions);
                }
            }
            syn::Item::Const(_)
            | syn::Item::Enum(_)
            | syn::Item::ExternCrate(_)
            | syn::Item::ForeignMod(_)
            | syn::Item::Macro(_)
            | syn::Item::Static(_)
            | syn::Item::Struct(_)
            | syn::Item::Trait(_)
            | syn::Item::TraitAlias(_)
            | syn::Item::Type(_)
            | syn::Item::Union(_)
            | syn::Item::Use(_)
            | syn::Item::Verbatim(_) => {}
            _ => {}
        }
    }
}

fn file_functions(relative: &str, source: &str) -> Result<Vec<FunctionInfo>, String> {
    let syntax =
        syn::parse_file(source).map_err(|error| format!("{relative} 生产视图无法解析：{error}"))?;
    let mut functions = Vec::new();
    collect_functions(&syntax.items, &mut functions);
    Ok(functions)
}

fn audit(sources: &[(PathBuf, String)], base: &Path) -> Result<Stats, Vec<String>> {
    let mut errors = Vec::new();
    let mut stats = Stats::default();
    let mut scanned: Vec<(String, FunctionInfo)> = Vec::new();
    for (path, source) in sources {
        let relative = support::relative_path(base, path);
        if !relative.starts_with("src/app/decide/command/") {
            continue;
        }
        let production = support::production_source(path, source);
        match file_functions(&relative, &production) {
            Ok(functions) => {
                for function in functions {
                    scanned.push((relative.clone(), function));
                }
            }
            Err(error) => errors.push(error),
        }
    }

    let mut covered: Vec<bool> = scanned
        .iter()
        .map(|(_, function)| function.direct_admit())
        .collect();
    loop {
        let mut valid_helpers: BTreeSet<&str> = BTreeSet::new();
        for name in ADMISSION_HELPERS {
            let definitions: Vec<usize> = scanned
                .iter()
                .enumerate()
                .filter(|(_, (_, function))| function.name == *name)
                .map(|(index, _)| index)
                .collect();
            if !definitions.is_empty() && definitions.iter().all(|index| covered[*index]) {
                valid_helpers.insert(name);
            }
        }
        let mut changed = false;
        for (index, (_, function)) in scanned.iter().enumerate() {
            if !covered[index]
                && function
                    .calls
                    .iter()
                    .any(|called| valid_helpers.contains(called.as_str()))
            {
                covered[index] = true;
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }

    for (index, (relative, function)) in scanned.iter().enumerate() {
        if ADMISSION_HELPERS.contains(&function.name.as_str()) && !covered[index] {
            errors.push(format!(
                "{relative}: fn {} 是准入辅助函数却没有调用共享表写准入 admit_table_write",
                function.name
            ));
        }
        let calls_constructor =
            function.calls.contains("table_step") || function.calls.contains("table_plan");
        if !function.constructs_table && !calls_constructor {
            continue;
        }
        let is_constructor_helper =
            function.constructs_table && CONSTRUCTION_HELPERS.contains(&function.name.as_str());
        if is_constructor_helper {
            stats.helpers += 1;
            continue;
        }
        stats.table_paths += 1;
        if covered[index] {
            stats.admissions += 1;
        } else {
            errors.push(format!(
                "{relative}: fn {} 构造或安排 WriteTable，但没有调用共享表写准入 admit_table_write（也不经由已批准的准入辅助函数）",
                function.name
            ));
        }
    }
    if errors.is_empty() {
        Ok(stats)
    } else {
        Err(errors)
    }
}

fn table_write_source() -> &'static str {
    "let _ = StepKind::WriteTable { format: todo!(), intent: todo!(), segment_size: 0, stamp: [0; 32], segments: Vec::new() };"
}

#[test]
fn every_table_write_entry_uses_the_shared_admission() {
    let base = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut errors = Vec::new();
    let sources = support::rust_sources(base, false, &mut errors)
        .unwrap_or_else(|errors| panic!("{}", errors.join("\n")));
    let stats = audit(&sources, base).unwrap_or_else(|errors| panic!("{}", errors.join("\n")));
    assert!(
        stats.table_paths >= MIN_TABLE_PATHS,
        "表写入口普查命中不足（{} < {MIN_TABLE_PATHS}），门禁可能空转",
        stats.table_paths
    );
    assert!(
        stats.admissions >= MIN_ADMISSIONS,
        "共享表写准入调用命中不足（{} < {MIN_ADMISSIONS}），入口可能已漂移",
        stats.admissions
    );
    assert!(
        stats.helpers >= MIN_HELPERS,
        "表步骤构造辅助函数命中不足（{} < {MIN_HELPERS}），门禁可能空转",
        stats.helpers
    );
}

#[test]
fn a_synthetic_bypassing_table_writer_turns_the_gate_red() {
    let base = Path::new(env!("CARGO_MANIFEST_DIR"));
    let bypass = vec![(
        base.join("src/app/decide/command/synthetic_bypass.rs"),
        format!("fn decide() {{ {} }}\n", table_write_source()),
    )];
    let errors = audit(&bypass, base).expect_err("绕过共享准入的合成表写必须报红");
    assert!(
        errors
            .iter()
            .any(|error| error.contains("admit_table_write")),
        "{errors:?}"
    );

    let helper_bypass = vec![(
        base.join("src/app/decide/command/synthetic_helper_bypass.rs"),
        "fn decide() { table_step(); }\n".to_owned(),
    )];
    let errors = audit(&helper_bypass, base).expect_err("未准入就调用表步骤构造辅助必须报红");
    assert!(
        errors
            .iter()
            .any(|error| error.contains("admit_table_write")),
        "{errors:?}"
    );

    let fixed = vec![(
        base.join("src/app/decide/command/synthetic_fixed.rs"),
        format!(
            "fn precheck() {{ admit_table_write(); }}\nfn decide() {{ precheck(); {} }}\n",
            table_write_source()
        ),
    )];
    let stats = audit(&fixed, base).expect("补齐共享准入后应通过");
    assert_eq!(stats.table_paths, 1);
    assert_eq!(stats.admissions, 1);
    assert_eq!(stats.helpers, 0);

    let helper_fixed = vec![(
        base.join("src/app/decide/command/synthetic_helper_fixed.rs"),
        format!(
            "fn precheck() {{ admit_table_write(); }}\n\
             fn table_plan() {{ {} }}\n\
             fn decide() {{ precheck(); table_plan(); }}\n",
            table_write_source()
        ),
    )];
    let stats = audit(&helper_fixed, base).expect("构造辅助的已准入调用路径应通过");
    assert_eq!(stats.table_paths, 1);
    assert_eq!(stats.admissions, 1);
    assert_eq!(stats.helpers, 1);

    let resize_bypass = vec![
        (
            base.join("src/app/decide/command/resize/mod.rs"),
            "fn decide() { consume(); }\n".to_owned(),
        ),
        (
            base.join("src/app/decide/command/resize/pv.rs"),
            "fn plan() { table_step(); }\n".to_owned(),
        ),
    ];
    let errors = audit(&resize_bypass, base).expect_err("resize 子模块未准入时必须报红");
    assert!(
        errors
            .iter()
            .any(|error| error.contains("resize/pv.rs") && error.contains("admit_table_write")),
        "{errors:?}"
    );

    let bad_helper = vec![
        (
            base.join("src/app/decide/command/synthetic_bad_helper.rs"),
            "fn precheck() { consume(); }\n".to_owned(),
        ),
        (
            base.join("src/app/decide/command/synthetic_bad_helper_caller.rs"),
            "fn decide() { precheck(); table_step(); }\n".to_owned(),
        ),
    ];
    let errors = audit(&bad_helper, base).expect_err("同名辅助函数没有准入时不得被当作豁免");
    assert!(
        errors.iter().any(|error| error.contains("precheck")),
        "{errors:?}"
    );
}

#[test]
fn an_inline_module_with_an_unadmitted_table_writer_turns_the_gate_red() {
    let base = Path::new(env!("CARGO_MANIFEST_DIR"));
    let bypass = vec![(
        base.join("src/app/decide/command/synthetic_inline.rs"),
        format!(
            "mod inner {{\n    fn decide() {{ {} }}\n}}\n",
            table_write_source()
        ),
    )];
    let errors = audit(&bypass, base).expect_err("内联模块里的绕过表写必须报红");
    assert!(
        errors
            .iter()
            .any(|error| error.contains("synthetic_inline.rs")
                && error.contains("admit_table_write")),
        "{errors:?}"
    );

    let admitted = vec![(
        base.join("src/app/decide/command/synthetic_inline_fixed.rs"),
        format!(
            "mod inner {{\n    mod deeper {{\n        fn precheck() {{ admit_table_write(); }}\n        fn decide() {{ precheck(); {} }}\n    }}\n}}\n",
            table_write_source()
        ),
    )];
    let stats = audit(&admitted, base).expect("内联模块里已准入的表写应通过");
    assert_eq!(stats.table_paths, 1);
    assert_eq!(stats.admissions, 1);
}
