//! 表写入准入门禁：每个构造 `WriteTable` 步骤或调用表步骤构造辅助的代码点都必须被共享准入支配。
//!
//! 扫描 `src/app/decide/command/` 生产代码，按模块限定的函数身份与 `use` 解析函数调用，
//! 以语句顺序做流敏感 `admitted` 抽象求值：`if let Some(_) = <已验证准入守卫>` 且 `then`
//! 分支发散时不进入后续路径，后继隐式 `else` 路径的 `admitted` 为真；条件守卫体内的调用、
//! 短路右操作数、循环/match 臂与闭包内部调用不使外层 `admitted` 变为真。准入辅助函数按各自
//! 的函数身份独立满足 `Option<Refusal>` 契约并经不动点收敛成为守卫。`new::decide` 的条件
//! 分歧守卫对应 `docs/policy.md` 的分歧拒绝策略，作为唯一登记的豁免经 AST 形状与使用次数核验，
//! 且只豁免已核验守卫语句之后、同一顶层语句内的单个非准入构造点。
//! 函数项收集覆盖自由函数、方法、内联模块与 trait 默认方法体；`vec!` 等宏参数与不可解析宏
//! token 标识符按当前准入上下文一并检查，含表构造体的 `macro_rules!` 宏调用按构造点登记。
//! 构造辅助函数只能被直接调用：函数值位置的引用与非测试 `const`/`static` 初始化中的引用也按
//! 构造站点检查，模块级初始化中的此类引用直接拒绝。
//! 扫描范围内按跨文件宏定义与宏重导出别名做不动点跟踪，`trait` 默认关联常量一并纳入初始化检查，
//! `use` 重导出别名链在分析前解析到终点。本门禁基于 `syn` AST 不执行宏展开：外部 `proc-macro` 在
//! 展开体内部生成且调用 token 不含构造标识符的表构造不在静态可见范围内（新增此类宏依赖会改 manifest）。

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use syn::parse::Parser;

mod support;

/// 允许在函数体内承载共享表写准入的辅助函数名。每个模块限定定义都独立验证
/// `Option<Refusal>` 准入辅助契约后才成为守卫，同名其它模块函数不互相顶替。
const ADMISSION_HELPERS: &[&str] = &["admission", "precheck", "table_admission"];

/// 共享表写准入自由函数的唯一模块限定身份。
const SHARED_GUARD: &str = "crate::app::decide::admission::table::admit_table_write";

/// 共享构造 `StepKind::WriteTable` 步骤的纯叶辅助函数名。
/// 它们不决定可写性；所有调用点必须已被准入支配。
const CONSTRUCTION_HELPERS: &[&str] = &["table_step", "table_plan"];

/// 条件分歧守卫（`divergence_blocker` 与表写准入合并条件）的登记豁免：
/// `(模块末段名, 函数名)`，仅允许 `new::decide` 按已核验形状使用一次。
const POLICY_EXEMPTIONS: &[(&str, &str)] = &[("new", "decide")];

#[derive(Debug, Default, PartialEq, Eq)]
struct Stats {
    table_paths: usize,
    admissions: usize,
    helpers: usize,
    exemptions_used: usize,
}

const MIN_TABLE_PATHS: usize = 5;
const MIN_ADMISSIONS: usize = 5;
const MIN_HELPERS: usize = 3;

type ModulePath = Vec<String>;
type FuncId = String;
type UseAliases = BTreeMap<String, ModulePath>;

#[derive(Default, Clone)]
struct UseTable {
    aliases: UseAliases,
    globs: Vec<ModulePath>,
}

impl UseTable {
    fn from_items(items: &[syn::Item], module_path: &ModulePath) -> Self {
        let mut table = Self::default();
        for item in items {
            if let syn::Item::Use(item_use) = item {
                collect_use_tree(None, &item_use.tree, module_path, &mut table);
            }
        }
        table
    }

    fn from_stmts(stmts: &[syn::Stmt], module_path: &ModulePath) -> Self {
        let mut table = Self::default();
        for stmt in stmts {
            if let syn::Stmt::Item(syn::Item::Use(item_use)) = stmt {
                collect_use_tree(None, &item_use.tree, module_path, &mut table);
            }
        }
        table
    }

    fn resolved_aliases(&self, module_tables: &BTreeMap<String, UseTable>) -> Self {
        let mut out = self.clone();
        for (alias, target) in &self.aliases {
            out.aliases.insert(
                alias.clone(),
                chase_alias_chain(target, &self.aliases, module_tables, &mut BTreeSet::new()),
            );
        }
        out
    }
}

fn chase_alias_chain(
    cur: &ModulePath,
    own_aliases: &BTreeMap<String, ModulePath>,
    module_tables: &BTreeMap<String, UseTable>,
    visited: &mut BTreeSet<String>,
) -> ModulePath {
    if cur.len() == 1 {
        let name = cur[0].clone();
        if visited.insert(format!("self::{name}"))
            && let Some(next) = own_aliases.get(&name)
            && next != cur
        {
            return chase_alias_chain(next, own_aliases, module_tables, visited);
        }
        return cur.clone();
    }
    let last = cur.last().cloned().unwrap_or_default();
    let parent_key = join_segments(&cur[..cur.len() - 1]);
    let edge_key = format!("{parent_key}::{last}");
    if visited.insert(edge_key)
        && let Some(next) = module_tables
            .get(&parent_key)
            .and_then(|ut| ut.aliases.get(&last))
            .or_else(|| own_aliases.get(&last))
    {
        return chase_alias_chain(next, own_aliases, module_tables, visited);
    }
    cur.clone()
}

fn resolve_use_head(module_path: &ModulePath, ident: &str) -> ModulePath {
    match ident {
        "crate" => vec!["crate".to_owned()],
        "self" => module_path.clone(),
        "super" => {
            let mut base = module_path.clone();
            if base.len() > 1 {
                base.truncate(base.len() - 1);
            }
            base
        }
        other => {
            let mut base = module_path.clone();
            base.push(other.to_owned());
            base
        }
    }
}

fn collect_use_tree(
    base: Option<ModulePath>,
    tree: &syn::UseTree,
    module_path: &ModulePath,
    out: &mut UseTable,
) {
    match tree {
        syn::UseTree::Path(use_path) => {
            let ident = use_path.ident.to_string();
            let next_base = match base {
                Some(mut prefix) => {
                    prefix.push(ident);
                    prefix
                }
                None => resolve_use_head(module_path, &ident),
            };
            collect_use_tree(Some(next_base), &use_path.tree, module_path, out);
        }
        syn::UseTree::Name(name) => {
            let ident = name.ident.to_string();
            let mut target = base.unwrap_or_else(|| module_path.clone());
            target.push(ident.clone());
            out.aliases.insert(ident, target);
        }
        syn::UseTree::Rename(rename) => {
            let ident = rename.ident.to_string();
            let mut target = base.unwrap_or_else(|| module_path.clone());
            target.push(ident);
            out.aliases.insert(rename.rename.to_string(), target);
        }
        syn::UseTree::Group(group) => {
            for item in &group.items {
                collect_use_tree(base.clone(), item, module_path, out);
            }
        }
        syn::UseTree::Glob(_) => {
            out.globs.push(base.unwrap_or_else(|| module_path.clone()));
        }
    }
}

#[derive(Default)]
struct ScopeFrame {
    locals: BTreeSet<String>,
    uses: UseTable,
}

struct ScopeStack {
    frames: Vec<ScopeFrame>,
}

fn collect_pat_idents(pat: &syn::Pat, out: &mut BTreeSet<String>) {
    if let syn::Pat::Ident(ident) = pat {
        out.insert(ident.ident.to_string());
    } else if let syn::Pat::Tuple(tuple) = pat {
        for elem in &tuple.elems {
            collect_pat_idents(elem, out);
        }
    } else if let syn::Pat::TupleStruct(tuple) = pat {
        for elem in &tuple.elems {
            collect_pat_idents(elem, out);
        }
    } else if let syn::Pat::Slice(slice) = pat {
        for elem in &slice.elems {
            collect_pat_idents(elem, out);
        }
    } else if let syn::Pat::Struct(strukt) = pat {
        for field in &strukt.fields {
            collect_pat_idents(&field.pat, out);
        }
    } else if let syn::Pat::Reference(reference) = pat {
        collect_pat_idents(&reference.pat, out);
    } else if let syn::Pat::Type(typed) = pat {
        collect_pat_idents(&typed.pat, out);
    } else if let syn::Pat::Paren(paren) = pat {
        collect_pat_idents(&paren.pat, out);
    } else if let syn::Pat::Or(or) = pat {
        for case in &or.cases {
            collect_pat_idents(case, out);
        }
    }
}

impl ScopeStack {
    fn new(module_uses: UseTable, params: &[syn::Pat]) -> Self {
        let mut param_locals = BTreeSet::new();
        for pat in params {
            collect_pat_idents(pat, &mut param_locals);
        }
        Self {
            frames: vec![
                ScopeFrame {
                    locals: BTreeSet::new(),
                    uses: module_uses,
                },
                ScopeFrame {
                    locals: param_locals,
                    uses: UseTable::default(),
                },
            ],
        }
    }

    fn push_frame(&mut self, uses: UseTable) {
        self.frames.push(ScopeFrame {
            locals: BTreeSet::new(),
            uses,
        });
    }

    fn pop_frame(&mut self) {
        drop(self.frames.pop());
    }

    fn bind_pat(&mut self, pat: &syn::Pat) {
        if let Some(frame) = self.frames.last_mut() {
            collect_pat_idents(pat, &mut frame.locals);
        }
    }

    fn is_local(&self, name: &str) -> bool {
        self.frames
            .iter()
            .rev()
            .any(|frame| frame.locals.contains(name))
    }

    fn lookup_alias(&self, name: &str) -> Option<&ModulePath> {
        for frame in self.frames.iter().rev() {
            if let Some(target) = frame.uses.aliases.get(name) {
                return Some(target);
            }
        }
        None
    }

    fn glob_candidates(&self, segs: &[String]) -> Vec<ModulePath> {
        let mut out = Vec::new();
        for frame in self.frames.iter().rev() {
            for prefix in &frame.uses.globs {
                let mut candidate = prefix.clone();
                candidate.extend(segs.iter().cloned());
                out.push(candidate);
            }
        }
        out
    }
}

struct ResolveEnv<'a> {
    module_path: &'a ModulePath,
    known_funcs: &'a BTreeSet<FuncId>,
    guards: &'a BTreeSet<FuncId>,
    module_tables: Option<&'a BTreeMap<String, UseTable>>,
}

impl ResolveEnv<'_> {
    fn block_uses(&self, stmts: &[syn::Stmt]) -> UseTable {
        let raw = UseTable::from_stmts(stmts, self.module_path);
        match self.module_tables {
            Some(tables) => raw.resolved_aliases(tables),
            None => raw,
        }
    }
}

fn peel_parens(mut expr: &syn::Expr) -> &syn::Expr {
    loop {
        if let syn::Expr::Paren(paren) = expr {
            expr = &paren.expr;
        } else if let syn::Expr::Group(group) = expr {
            expr = &group.expr;
        } else {
            return expr;
        }
    }
}

fn join_segments(segs: &[String]) -> String {
    segs.join("::")
}

fn resolve_func_path(
    env: &ResolveEnv<'_>,
    scopes: &ScopeStack,
    path: &syn::Path,
) -> Option<FuncId> {
    let segs: Vec<String> = path
        .segments
        .iter()
        .map(|segment| segment.ident.to_string())
        .collect();
    if segs.is_empty() {
        return None;
    }
    if path.leading_colon.is_some() {
        return Some(join_segments(&segs));
    }
    match segs[0].as_str() {
        "crate" => Some(join_segments(&segs)),
        "self" => {
            let mut full = env.module_path.clone();
            full.extend(segs[1..].iter().cloned());
            Some(join_segments(&full))
        }
        "super" => {
            let mut base = env.module_path.clone();
            let mut rest = segs.as_slice();
            while rest.first().is_some_and(|s| s == "super") {
                if base.len() > 1 {
                    base.truncate(base.len() - 1);
                }
                rest = &rest[1..];
            }
            base.extend(rest.iter().cloned());
            Some(join_segments(&base))
        }
        first => {
            if segs.len() == 1 && scopes.is_local(first) {
                return None;
            }
            if let Some(target) = scopes.lookup_alias(first) {
                let mut full = target.clone();
                full.extend(segs[1..].iter().cloned());
                return Some(join_segments(&full));
            }
            for candidate in scopes.glob_candidates(&segs) {
                let joined = join_segments(&candidate);
                if env.known_funcs.contains(&joined) {
                    return Some(joined);
                }
            }
            let mut full = env.module_path.clone();
            full.extend(segs.iter().cloned());
            Some(join_segments(&full))
        }
    }
}

fn is_guard_call_expr(env: &ResolveEnv<'_>, scopes: &ScopeStack, expr: &syn::Expr) -> bool {
    let expr = peel_parens(expr);
    if let syn::Expr::Call(call) = expr
        && let syn::Expr::Path(path) = peel_parens(&call.func)
        && path.qself.is_none()
        && let Some(target) = resolve_func_path(env, scopes, &path.path)
    {
        return env.guards.contains(&target);
    }
    false
}

fn is_some_call(expr: &syn::Expr) -> bool {
    if let syn::Expr::Call(call) = peel_parens(expr)
        && let syn::Expr::Path(path) = peel_parens(&call.func)
        && let Some(segment) = path.path.segments.last()
    {
        return segment.ident == "Some";
    }
    false
}

fn is_some_let_pat(pat: &syn::Pat) -> bool {
    if let syn::Pat::TupleStruct(tuple) = pat {
        return tuple.elems.len() == 1
            && tuple
                .path
                .segments
                .last()
                .is_some_and(|segment| segment.ident == "Some");
    }
    false
}

fn guard_let_pat<'a>(
    env: &ResolveEnv<'_>,
    scopes: &ScopeStack,
    cond: &'a syn::Expr,
) -> Option<&'a syn::Pat> {
    let syn::Expr::Let(expr_let) = peel_parens(cond) else {
        return None;
    };
    if is_some_let_pat(&expr_let.pat) && is_guard_call_expr(env, scopes, &expr_let.expr) {
        Some(expr_let.pat.as_ref())
    } else {
        None
    }
}

fn returns_option_refusal(output: &syn::ReturnType) -> bool {
    let syn::ReturnType::Type(_, ty) = output else {
        return false;
    };
    let syn::Type::Path(type_path) = ty.as_ref() else {
        return false;
    };
    let Some(segment) = type_path.path.segments.last() else {
        return false;
    };
    if segment.ident != "Option" {
        return false;
    }
    let syn::PathArguments::AngleBracketed(args) = &segment.arguments else {
        return false;
    };
    if args.args.len() != 1 {
        return false;
    }
    if let Some(syn::GenericArgument::Type(syn::Type::Path(inner))) = args.args.first() {
        inner
            .path
            .segments
            .last()
            .is_some_and(|seg| seg.ident == "Refusal")
    } else {
        false
    }
}

fn terminates_block(stmts: &[syn::Stmt]) -> bool {
    if let Some(syn::Stmt::Expr(expr, _)) = stmts.last() {
        expr_terminates(expr)
    } else {
        false
    }
}

fn expr_terminates(expr: &syn::Expr) -> bool {
    if matches!(
        expr,
        syn::Expr::Return(_) | syn::Expr::Break(_) | syn::Expr::Continue(_)
    ) {
        return true;
    }
    if let syn::Expr::Block(block) = expr {
        return terminates_block(&block.block.stmts);
    }
    if let syn::Expr::Unsafe(unsafe_block) = expr {
        return terminates_block(&unsafe_block.block.stmts);
    }
    if let syn::Expr::If(if_expr) = expr {
        return terminates_block(&if_expr.then_branch.stmts)
            && if let Some((_, else_expr)) = &if_expr.else_branch {
                expr_terminates(else_expr)
            } else {
                false
            };
    }
    if let syn::Expr::Match(match_expr) = expr {
        return !match_expr.arms.is_empty()
            && match_expr.arms.iter().all(|arm| expr_terminates(&arm.body));
    }
    false
}

fn expr_falls_through(expr: &syn::Expr) -> bool {
    !expr_terminates(expr)
}

struct FunctionEntry {
    id: FuncId,
    fn_name: String,
    is_method: bool,
    rel_file: String,
    module_path: ModulePath,
    block: syn::Block,
    output: syn::ReturnType,
    params: Vec<syn::Pat>,
    module_uses: UseTable,
    macro_defs: BTreeSet<String>,
}

fn fn_arg_pats(inputs: &syn::punctuated::Punctuated<syn::FnArg, syn::Token![,]>) -> Vec<syn::Pat> {
    inputs
        .iter()
        .filter_map(|arg| match arg {
            syn::FnArg::Typed(typed) => Some(typed.pat.as_ref().clone()),
            syn::FnArg::Receiver(_) => None,
        })
        .collect()
}

fn collect_functions_from_items(
    items: &[syn::Item],
    module_path: &ModulePath,
    rel_file: &str,
    out: &mut Vec<FunctionEntry>,
    counter: &mut usize,
    file_macros: &BTreeSet<String>,
) {
    let module_uses = UseTable::from_items(items, module_path);
    for item in items {
        if let syn::Item::Fn(function) = item {
            let fn_name = function.sig.ident.to_string();
            let id = format!("{}::{fn_name}", join_segments(module_path));
            out.push(FunctionEntry {
                id,
                fn_name,
                is_method: false,
                rel_file: rel_file.to_owned(),
                module_path: module_path.clone(),
                block: function.block.as_ref().clone(),
                output: function.sig.output.clone(),
                params: fn_arg_pats(&function.sig.inputs),
                module_uses: module_uses.clone(),
                macro_defs: file_macros.clone(),
            });
            collect_block_nested_items(
                &function.block.stmts,
                module_path,
                rel_file,
                out,
                counter,
                file_macros,
            );
        } else if let syn::Item::Mod(module) = item
            && let Some((_, inner)) = &module.content
        {
            let mut nested_path = module_path.clone();
            nested_path.push(module.ident.to_string());
            collect_functions_from_items(inner, &nested_path, rel_file, out, counter, file_macros);
        } else if let syn::Item::Impl(implementation) = item {
            for (impl_index, member) in implementation.items.iter().enumerate() {
                if let syn::ImplItem::Fn(method) = member {
                    let fn_name = method.sig.ident.to_string();
                    *counter += 1;
                    let id = format!(
                        "{}::__impl{}_{}::{fn_name}",
                        join_segments(module_path),
                        impl_index,
                        *counter
                    );
                    out.push(FunctionEntry {
                        id,
                        fn_name,
                        is_method: true,
                        rel_file: rel_file.to_owned(),
                        module_path: module_path.clone(),
                        block: method.block.clone(),
                        output: method.sig.output.clone(),
                        params: fn_arg_pats(&method.sig.inputs),
                        module_uses: module_uses.clone(),
                        macro_defs: file_macros.clone(),
                    });
                    collect_block_nested_items(
                        &method.block.stmts,
                        module_path,
                        rel_file,
                        out,
                        counter,
                        file_macros,
                    );
                }
            }
        } else if let syn::Item::Trait(item_trait) = item {
            for trait_item in &item_trait.items {
                if let syn::TraitItem::Fn(method) = trait_item
                    && let Some(default_block) = &method.default
                {
                    let fn_name = method.sig.ident.to_string();
                    *counter += 1;
                    let id = format!(
                        "{}::__trait_{}_{}::{fn_name}",
                        join_segments(module_path),
                        item_trait.ident,
                        *counter
                    );
                    out.push(FunctionEntry {
                        id,
                        fn_name,
                        is_method: true,
                        rel_file: rel_file.to_owned(),
                        module_path: module_path.clone(),
                        block: default_block.clone(),
                        output: method.sig.output.clone(),
                        params: fn_arg_pats(&method.sig.inputs),
                        module_uses: module_uses.clone(),
                        macro_defs: file_macros.clone(),
                    });
                    collect_block_nested_items(
                        &default_block.stmts,
                        module_path,
                        rel_file,
                        out,
                        counter,
                        file_macros,
                    );
                }
            }
        }
    }
}

fn collect_block_nested_items(
    stmts: &[syn::Stmt],
    module_path: &ModulePath,
    rel_file: &str,
    out: &mut Vec<FunctionEntry>,
    counter: &mut usize,
    file_macros: &BTreeSet<String>,
) {
    for stmt in stmts {
        let syn::Stmt::Item(item) = stmt else {
            continue;
        };
        if let syn::Item::Fn(function) = item {
            *counter += 1;
            let mut nested_module = module_path.clone();
            nested_module.push(format!("__block{}", *counter));
            let module_uses = UseTable::from_items(std::slice::from_ref(item), module_path);
            let fn_name = function.sig.ident.to_string();
            let id = format!("{}::{fn_name}", join_segments(&nested_module));
            out.push(FunctionEntry {
                id,
                fn_name,
                is_method: false,
                rel_file: rel_file.to_owned(),
                module_path: nested_module,
                block: function.block.as_ref().clone(),
                output: function.sig.output.clone(),
                params: fn_arg_pats(&function.sig.inputs),
                module_uses,
                macro_defs: file_macros.clone(),
            });
            collect_block_nested_items(
                &function.block.stmts,
                module_path,
                rel_file,
                out,
                counter,
                file_macros,
            );
        } else if let syn::Item::Mod(module) = item
            && let Some((_, inner)) = &module.content
        {
            *counter += 1;
            let mut nested_path = module_path.clone();
            nested_path.push(module.ident.to_string());
            nested_path.push(format!("__block{}", *counter));
            collect_functions_from_items(inner, &nested_path, rel_file, out, counter, file_macros);
        } else if let syn::Item::Trait(_) = item {
            *counter += 1;
            let mut nested_module = module_path.clone();
            nested_module.push(format!("__block{}", *counter));
            collect_functions_from_items(
                std::slice::from_ref(item),
                &nested_module,
                rel_file,
                out,
                counter,
                file_macros,
            );
        }
    }
}

struct SiteFinding {
    admitted: bool,
    in_closure: bool,
    what: String,
    top_level_stmt_index: Option<usize>,
}

#[derive(Default)]
struct Findings {
    sites: Vec<SiteFinding>,
    return_helpers_ok: Vec<bool>,
    root_write_table_literal: bool,
}

struct FlowOut {
    continues: bool,
    admitted: bool,
    tail_helper_ok: bool,
}

struct FlowAnalyzer<'a> {
    env: ResolveEnv<'a>,
    findings: Findings,
    in_closure: bool,
    construction_macros: BTreeSet<String>,
    top_stmt_index: Option<usize>,
}

struct ExprWalker<'a, 'b> {
    flow: &'a mut FlowAnalyzer<'b>,
    admitted: bool,
    scopes: &'a mut ScopeStack,
    direct_callee: bool,
}

impl FlowAnalyzer<'_> {
    fn visit_expr_with(&mut self, expr: &syn::Expr, admitted: bool, scopes: &mut ScopeStack) {
        let mut walker = ExprWalker {
            flow: self,
            admitted,
            scopes,
            direct_callee: false,
        };
        syn::visit::visit_expr(&mut walker, expr);
    }

    fn analyze_function_body(&mut self, block: &syn::Block, scopes: &mut ScopeStack) -> FlowOut {
        let block_uses = self.env.block_uses(&block.stmts);
        scopes.push_frame(block_uses);
        let mut continues = true;
        let mut admitted = false;
        let mut tail_helper_ok = false;
        for (index, stmt) in block.stmts.iter().enumerate() {
            let previous_top = self.top_stmt_index;
            self.top_stmt_index = Some(index);
            if !continues {
                self.eval_stmt(stmt, false, false, scopes);
                self.top_stmt_index = previous_top;
                continue;
            }
            let is_last = index + 1 == block.stmts.len();
            let flow = self.eval_stmt(stmt, is_last, admitted, scopes);
            self.top_stmt_index = previous_top;
            admitted = flow.admitted;
            continues = flow.continues;
            if is_last {
                tail_helper_ok = flow.tail_helper_ok;
            }
        }
        scopes.pop_frame();
        FlowOut {
            continues,
            admitted,
            tail_helper_ok,
        }
    }

    fn analyze_block(
        &mut self,
        block: &syn::Block,
        admitted: bool,
        scopes: &mut ScopeStack,
    ) -> FlowOut {
        self.analyze_block_pat(block, None, admitted, scopes)
    }

    fn analyze_block_pat(
        &mut self,
        block: &syn::Block,
        extra_pat: Option<&syn::Pat>,
        admitted: bool,
        scopes: &mut ScopeStack,
    ) -> FlowOut {
        let block_uses = self.env.block_uses(&block.stmts);
        scopes.push_frame(block_uses);
        if let Some(pat) = extra_pat {
            scopes.bind_pat(pat);
        }
        let out = self.eval_stmts(&block.stmts, admitted, scopes);
        scopes.pop_frame();
        out
    }

    fn eval_stmts(
        &mut self,
        stmts: &[syn::Stmt],
        initial_admitted: bool,
        scopes: &mut ScopeStack,
    ) -> FlowOut {
        let mut continues = true;
        let mut admitted = initial_admitted;
        let mut tail_helper_ok = false;
        for (index, stmt) in stmts.iter().enumerate() {
            let previous_top = self.top_stmt_index;
            self.top_stmt_index = None;
            if !continues {
                self.eval_stmt(stmt, false, false, scopes);
                self.top_stmt_index = previous_top;
                continue;
            }
            let is_last = index + 1 == stmts.len();
            let flow = self.eval_stmt(stmt, is_last, admitted, scopes);
            self.top_stmt_index = previous_top;
            admitted = flow.admitted;
            continues = flow.continues;
            if is_last {
                tail_helper_ok = flow.tail_helper_ok;
            }
        }
        FlowOut {
            continues,
            admitted,
            tail_helper_ok,
        }
    }

    fn eval_if_statement(
        &mut self,
        if_expr: &syn::ExprIf,
        admitted: bool,
        scopes: &mut ScopeStack,
    ) -> FlowOut {
        self.visit_expr_with(&if_expr.cond, admitted, scopes);
        let guard_pat = guard_let_pat(&self.env, scopes, &if_expr.cond).cloned();
        let is_guard = guard_pat.is_some();
        let then_out =
            self.analyze_block_pat(&if_expr.then_branch, guard_pat.as_ref(), admitted, scopes);
        let else_start_admitted = if is_guard { true } else { admitted };
        let (else_continues, else_admitted) = if let Some((_, else_expr)) = &if_expr.else_branch {
            if let syn::Expr::Block(block) = peel_parens(else_expr) {
                let flow = self.analyze_block(&block.block, else_start_admitted, scopes);
                (flow.continues, flow.admitted)
            } else if let syn::Expr::If(nested) = peel_parens(else_expr) {
                let flow = self.eval_if_statement(nested, else_start_admitted, scopes);
                (flow.continues, flow.admitted)
            } else {
                let previous_top = self.top_stmt_index;
                self.top_stmt_index = None;
                self.visit_expr_with(else_expr, else_start_admitted, scopes);
                self.top_stmt_index = previous_top;
                (true, else_start_admitted)
            }
        } else {
            (true, else_start_admitted)
        };
        let then_continues = then_out.continues;
        let then_admitted = then_out.admitted;
        let continues = then_continues || else_continues;
        let merged_admitted = match (then_continues, else_continues) {
            (true, true) => then_admitted && else_admitted,
            (true, false) => then_admitted,
            (false, true) => else_admitted,
            (false, false) => admitted,
        };
        FlowOut {
            continues,
            admitted: merged_admitted,
            tail_helper_ok: false,
        }
    }

    fn eval_loop_body(
        &mut self,
        body: &syn::Block,
        extra_pat: Option<&syn::Pat>,
        admitted: bool,
        scopes: &mut ScopeStack,
    ) {
        self.analyze_block_pat(body, extra_pat, admitted, scopes);
    }

    fn eval_stmt(
        &mut self,
        stmt: &syn::Stmt,
        is_last: bool,
        admitted: bool,
        scopes: &mut ScopeStack,
    ) -> FlowOut {
        if let syn::Stmt::Local(local) = stmt {
            if let Some(init) = &local.init {
                self.visit_expr_with(&init.expr, admitted, scopes);
                if let Some((_, else_expr)) = &init.diverge {
                    if let syn::Expr::Block(block) = peel_parens(else_expr) {
                        self.analyze_block(&block.block, admitted, scopes);
                    } else {
                        self.visit_expr_with(else_expr, admitted, scopes);
                    }
                }
            }
            scopes.bind_pat(&local.pat);
            return FlowOut {
                continues: true,
                admitted,
                tail_helper_ok: false,
            };
        }
        if let syn::Stmt::Macro(stmt_mac) = stmt {
            self.inspect_macro(&stmt_mac.mac, admitted, scopes);
            return FlowOut {
                continues: true,
                admitted,
                tail_helper_ok: false,
            };
        }
        if let syn::Stmt::Item(item) = stmt {
            if let syn::Item::Macro(item_macro) = item {
                if item_macro
                    .mac
                    .path
                    .segments
                    .last()
                    .is_some_and(|seg| seg.ident == "macro_rules")
                {
                    if let Some(ident) = &item_macro.ident
                        && macro_def_is_construction(&item_macro.mac)
                    {
                        self.construction_macros.insert(ident.to_string());
                    }
                } else if item_macro.ident.is_none() {
                    self.inspect_macro(&item_macro.mac, admitted, scopes);
                }
            } else if let syn::Item::Const(item_const) = item {
                self.visit_expr_with(&item_const.expr, false, scopes);
            } else if let syn::Item::Static(item_static) = item {
                self.visit_expr_with(&item_static.expr, false, scopes);
            }
            return FlowOut {
                continues: true,
                admitted,
                tail_helper_ok: false,
            };
        }
        let syn::Stmt::Expr(expr, semi) = stmt else {
            return FlowOut {
                continues: true,
                admitted,
                tail_helper_ok: false,
            };
        };
        if is_last && semi.is_none() {
            let tail_helper_ok =
                admitted || is_some_call(expr) || is_guard_call_expr(&self.env, scopes, expr);
            self.visit_expr_with(expr, admitted, scopes);
            return FlowOut {
                continues: expr_falls_through(expr),
                admitted,
                tail_helper_ok,
            };
        }
        if let syn::Expr::If(if_expr) = expr {
            return self.eval_if_statement(if_expr, admitted, scopes);
        }
        if let syn::Expr::Return(ret) = expr {
            if let Some(value) = &ret.expr {
                self.visit_expr_with(value, admitted, scopes);
            }
            if !self.in_closure {
                let ok = admitted
                    || ret.expr.as_ref().is_some_and(|value| is_some_call(value))
                    || ret
                        .expr
                        .as_ref()
                        .is_some_and(|value| is_guard_call_expr(&self.env, scopes, value));
                self.findings.return_helpers_ok.push(ok);
            }
            return FlowOut {
                continues: false,
                admitted,
                tail_helper_ok: false,
            };
        }
        if matches!(expr, syn::Expr::Break(_) | syn::Expr::Continue(_)) {
            self.visit_expr_with(expr, admitted, scopes);
            return FlowOut {
                continues: false,
                admitted,
                tail_helper_ok: false,
            };
        }
        if let syn::Expr::Loop(loop_expr) = expr {
            self.eval_loop_body(&loop_expr.body, None, admitted, scopes);
        } else if let syn::Expr::While(while_expr) = expr {
            self.visit_expr_with(&while_expr.cond, admitted, scopes);
            self.eval_loop_body(&while_expr.body, None, admitted, scopes);
        } else if let syn::Expr::ForLoop(for_loop) = expr {
            self.visit_expr_with(&for_loop.expr, admitted, scopes);
            self.eval_loop_body(
                &for_loop.body,
                Some(for_loop.pat.as_ref()),
                admitted,
                scopes,
            );
        } else {
            self.visit_expr_with(expr, admitted, scopes);
        }
        FlowOut {
            continues: expr_falls_through(expr),
            admitted,
            tail_helper_ok: false,
        }
    }
}

fn write_table_path_matches(
    scopes: &ScopeStack,
    module_path: &ModulePath,
    path: &syn::Path,
) -> bool {
    if path
        .segments
        .last()
        .is_some_and(|segment| segment.ident == "WriteTable")
    {
        return true;
    }
    let segs: Vec<String> = path
        .segments
        .iter()
        .map(|segment| segment.ident.to_string())
        .collect();
    let Some(first) = segs.first() else {
        return false;
    };
    let resolved: Option<ModulePath> = match first.as_str() {
        "crate" => Some(segs.clone()),
        "self" => {
            let mut base = module_path.clone();
            base.extend(segs[1..].iter().cloned());
            Some(base)
        }
        "super" => {
            let mut base = module_path.clone();
            let mut rest = segs.as_slice();
            while rest.first().is_some_and(|s| s == "super") {
                if base.len() > 1 {
                    base.truncate(base.len() - 1);
                }
                rest = &rest[1..];
            }
            base.extend(rest.iter().cloned());
            Some(base)
        }
        other => scopes.lookup_alias(other).map(|target| {
            let mut full = target.clone();
            full.extend(segs[1..].iter().cloned());
            full
        }),
    };
    resolved.is_some_and(|full| full.last().is_some_and(|last| last == "WriteTable"))
}

impl<'ast> syn::visit::Visit<'ast> for ExprWalker<'_, '_> {
    fn visit_item(&mut self, _item: &'ast syn::Item) {}

    fn visit_block(&mut self, block: &'ast syn::Block) {
        self.flow.analyze_block(block, self.admitted, self.scopes);
    }

    fn visit_expr_struct(&mut self, strukt: &'ast syn::ExprStruct) {
        if write_table_path_matches(self.scopes, self.flow.env.module_path, &strukt.path) {
            self.flow.findings.sites.push(SiteFinding {
                admitted: self.admitted,
                in_closure: self.flow.in_closure,
                what: "WriteTable 字面量".to_owned(),
                top_level_stmt_index: self.flow.top_stmt_index,
            });
            if !self.flow.in_closure {
                self.flow.findings.root_write_table_literal = true;
            }
        }
        syn::visit::visit_expr_struct(self, strukt);
    }

    fn visit_expr_call(&mut self, call: &'ast syn::ExprCall) {
        for attr in &call.attrs {
            self.visit_attribute(attr);
        }
        if let syn::Expr::Path(path) = peel_parens(&call.func)
            && path.qself.is_none()
            && let Some(target) = resolve_func_path(&self.flow.env, self.scopes, &path.path)
            && let Some(last) = target.rsplit("::").next()
            && CONSTRUCTION_HELPERS.contains(&last)
        {
            self.flow.findings.sites.push(SiteFinding {
                admitted: self.admitted,
                in_closure: self.flow.in_closure,
                what: format!("调用表步骤构造函数 {target}"),
                top_level_stmt_index: self.flow.top_stmt_index,
            });
        }
        let previous_callee = self.direct_callee;
        self.direct_callee = true;
        syn::visit::visit_expr(self, &call.func);
        self.direct_callee = previous_callee;
        for arg in &call.args {
            syn::visit::visit_expr(self, arg);
        }
    }

    fn visit_expr_path(&mut self, expr_path: &'ast syn::ExprPath) {
        if !self.direct_callee
            && expr_path.qself.is_none()
            && let Some(target) = resolve_func_path(&self.flow.env, self.scopes, &expr_path.path)
            && let Some(last) = target.rsplit("::").next()
            && CONSTRUCTION_HELPERS.contains(&last)
        {
            self.flow.findings.sites.push(SiteFinding {
                admitted: self.admitted,
                in_closure: self.flow.in_closure,
                what: format!(
                    "表步骤构造辅助只能直接调用且受准入支配，不能作为函数值间接传递（引用 {target}）"
                ),
                top_level_stmt_index: self.flow.top_stmt_index,
            });
        }
        syn::visit::visit_expr_path(self, expr_path);
    }

    fn visit_expr_macro(&mut self, expr_macro: &'ast syn::ExprMacro) {
        self.flow
            .inspect_macro(&expr_macro.mac, self.admitted, self.scopes);
    }

    fn visit_expr_return(&mut self, ret: &'ast syn::ExprReturn) {
        if !self.flow.in_closure {
            let ok = self.admitted
                || ret.expr.as_ref().is_some_and(|value| is_some_call(value))
                || ret
                    .expr
                    .as_ref()
                    .is_some_and(|value| is_guard_call_expr(&self.flow.env, self.scopes, value));
            self.flow.findings.return_helpers_ok.push(ok);
        }
        syn::visit::visit_expr_return(self, ret);
    }

    fn visit_expr_closure(&mut self, closure: &'ast syn::ExprClosure) {
        self.scopes.push_frame(UseTable::default());
        for input in &closure.inputs {
            self.scopes.bind_pat(input);
        }
        let previous = self.flow.in_closure;
        let previous_top = self.flow.top_stmt_index;
        self.flow.in_closure = true;
        self.flow.top_stmt_index = None;
        if let syn::Expr::Block(block) = peel_parens(&closure.body) {
            self.flow.analyze_block(&block.block, false, self.scopes);
        } else {
            self.flow.visit_expr_with(&closure.body, false, self.scopes);
        }
        self.flow.in_closure = previous;
        self.flow.top_stmt_index = previous_top;
        self.scopes.pop_frame();
    }

    fn visit_expr_if(&mut self, if_expr: &'ast syn::ExprIf) {
        syn::visit::visit_expr(self, &if_expr.cond);
        let extra_pat = if let syn::Expr::Let(expr_let) = peel_parens(&if_expr.cond) {
            Some(expr_let.pat.as_ref())
        } else {
            None
        };
        self.flow
            .analyze_block_pat(&if_expr.then_branch, extra_pat, self.admitted, self.scopes);
        if let Some((_, else_expr)) = &if_expr.else_branch {
            syn::visit::visit_expr(self, else_expr);
        }
    }

    fn visit_expr_match(&mut self, match_expr: &'ast syn::ExprMatch) {
        syn::visit::visit_expr(self, &match_expr.expr);
        for arm in &match_expr.arms {
            self.scopes.push_frame(UseTable::default());
            self.scopes.bind_pat(&arm.pat);
            let previous_top = self.flow.top_stmt_index;
            self.flow.top_stmt_index = None;
            if let Some((_, guard)) = &arm.guard {
                syn::visit::visit_expr(self, guard);
            }
            if let syn::Expr::Block(block) = peel_parens(&arm.body) {
                self.flow
                    .analyze_block(&block.block, self.admitted, self.scopes);
            } else {
                self.flow
                    .visit_expr_with(&arm.body, self.admitted, self.scopes);
            }
            self.flow.top_stmt_index = previous_top;
            self.scopes.pop_frame();
        }
    }

    fn visit_expr_block(&mut self, block: &'ast syn::ExprBlock) {
        self.flow
            .analyze_block(&block.block, self.admitted, self.scopes);
    }

    fn visit_expr_unsafe(&mut self, unsafe_block: &'ast syn::ExprUnsafe) {
        self.flow
            .analyze_block(&unsafe_block.block, self.admitted, self.scopes);
    }

    fn visit_expr_loop(&mut self, loop_expr: &'ast syn::ExprLoop) {
        self.flow
            .analyze_block(&loop_expr.body, self.admitted, self.scopes);
    }

    fn visit_expr_while(&mut self, while_expr: &'ast syn::ExprWhile) {
        syn::visit::visit_expr(self, &while_expr.cond);
        self.flow
            .analyze_block(&while_expr.body, self.admitted, self.scopes);
    }

    fn visit_expr_for_loop(&mut self, for_loop: &'ast syn::ExprForLoop) {
        syn::visit::visit_expr(self, &for_loop.expr);
        self.scopes.push_frame(UseTable::default());
        self.scopes.bind_pat(&for_loop.pat);
        self.flow
            .analyze_block(&for_loop.body, self.admitted, self.scopes);
        self.scopes.pop_frame();
    }
}

fn collect_macro_idents(
    input: syn::parse::ParseStream<'_>,
    out: &mut Vec<syn::Ident>,
) -> syn::Result<()> {
    while !input.is_empty() {
        if input.peek(syn::token::Paren) {
            let content;
            syn::parenthesized!(content in input);
            collect_macro_idents(&content, out)?;
        } else if input.peek(syn::token::Bracket) {
            let content;
            syn::bracketed!(content in input);
            collect_macro_idents(&content, out)?;
        } else if input.peek(syn::token::Brace) {
            let content;
            syn::braced!(content in input);
            collect_macro_idents(&content, out)?;
        } else if input.peek(syn::Ident) {
            out.push(input.parse::<syn::Ident>()?);
        } else {
            input.step(|cursor| {
                cursor
                    .token_tree()
                    .map(|(_, next)| ((), next))
                    .ok_or_else(|| syn::Error::new(cursor.span(), "expected token"))
            })?;
        }
    }
    Ok(())
}

fn macro_idents(mac: &syn::Macro) -> syn::Result<Vec<syn::Ident>> {
    syn::parse::Parser::parse2(
        |input: syn::parse::ParseStream<'_>| {
            let mut out = Vec::new();
            collect_macro_idents(input, &mut out)?;
            Ok(out)
        },
        mac.tokens.clone(),
    )
}

fn macro_def_is_construction(mac: &syn::Macro) -> bool {
    match macro_idents(mac) {
        Ok(idents) => idents.iter().any(|ident| {
            ident == "WriteTable" || CONSTRUCTION_HELPERS.iter().any(|helper| ident == *helper)
        }),
        Err(_) => true,
    }
}

fn parse_matches_macro(mac: &syn::Macro) -> Option<(syn::Expr, Option<syn::Expr>)> {
    let full = syn::parse::Parser::parse2(
        |input: syn::parse::ParseStream<'_>| -> syn::Result<(syn::Expr, Option<syn::Expr>)> {
            let scrutinee: syn::Expr = input.parse()?;
            input.parse::<syn::Token![,]>()?;
            let _pat = syn::Pat::parse_multi_with_leading_vert(input)?;
            let guard = if input.peek(syn::Token![if]) {
                input.parse::<syn::Token![if]>()?;
                Some(input.parse::<syn::Expr>()?)
            } else {
                None
            };
            if input.peek(syn::Token![,]) {
                input.parse::<syn::Token![,]>()?;
            }
            Ok((scrutinee, guard))
        },
        mac.tokens.clone(),
    );
    if let Ok(parsed) = full {
        return Some(parsed);
    }
    syn::parse::Parser::parse2(
        |input: syn::parse::ParseStream<'_>| -> syn::Result<(syn::Expr, Option<syn::Expr>)> {
            let scrutinee: syn::Expr = input.parse()?;
            input.parse::<syn::Token![,]>()?;
            while !input.is_empty() {
                input.step(|cursor| {
                    cursor
                        .token_tree()
                        .map(|(_, next)| ((), next))
                        .ok_or_else(|| syn::Error::new(cursor.span(), "expected token"))
                })?;
            }
            Ok((scrutinee, None))
        },
        mac.tokens.clone(),
    )
    .ok()
}

fn parse_macro_repeat(mac: &syn::Macro) -> Option<(syn::Expr, syn::Expr)> {
    syn::parse::Parser::parse2(
        |input: syn::parse::ParseStream<'_>| -> syn::Result<(syn::Expr, syn::Expr)> {
            let elem: syn::Expr = input.parse()?;
            input.parse::<syn::Token![;]>()?;
            let count: syn::Expr = input.parse()?;
            Ok((elem, count))
        },
        mac.tokens.clone(),
    )
    .ok()
}

impl FlowAnalyzer<'_> {
    fn inspect_macro(&mut self, mac: &syn::Macro, admitted: bool, scopes: &mut ScopeStack) {
        let mac_name = mac
            .path
            .segments
            .last()
            .map(|seg| seg.ident.to_string())
            .unwrap_or_default();

        let alias_resolves_to_construction_macro = || {
            let mut cur = mac_name.clone();
            for _ in 0..16 {
                let Some(target) = scopes.lookup_alias(&cur) else {
                    return false;
                };
                let Some(last) = target.last() else {
                    return false;
                };
                if self.construction_macros.contains(last) {
                    return true;
                }
                if last == &cur {
                    return false;
                }
                cur = last.clone();
            }
            false
        };
        if self.construction_macros.contains(&mac_name) || alias_resolves_to_construction_macro() {
            self.findings.sites.push(SiteFinding {
                admitted,
                in_closure: self.in_closure,
                what: format!("宏 {mac_name}! 定义体含 WriteTable 表构造"),
                top_level_stmt_index: self.top_stmt_index,
            });
            if let Ok(exprs) =
                syn::punctuated::Punctuated::<syn::Expr, syn::Token![,]>::parse_terminated
                    .parse2(mac.tokens.clone())
            {
                for expr in &exprs {
                    self.visit_expr_with(expr, admitted, scopes);
                }
            }
            return;
        }

        if mac_name == "matches"
            && let Some((scrutinee, guard)) = parse_matches_macro(mac)
        {
            self.visit_expr_with(&scrutinee, admitted, scopes);
            if let Some(guard) = &guard {
                self.visit_expr_with(guard, admitted, scopes);
            }
            return;
        }

        if let Ok(exprs) =
            syn::punctuated::Punctuated::<syn::Expr, syn::Token![,]>::parse_terminated
                .parse2(mac.tokens.clone())
        {
            let before = self.findings.sites.len();
            for expr in &exprs {
                self.visit_expr_with(expr, admitted, scopes);
            }
            if self.findings.sites.len() == before {
                self.check_macro_token_idents(mac, &mac_name, admitted, scopes);
            }
            return;
        }

        if let Some((elem, count)) = parse_macro_repeat(mac) {
            let before = self.findings.sites.len();
            self.visit_expr_with(&elem, admitted, scopes);
            self.visit_expr_with(&count, admitted, scopes);
            if self.findings.sites.len() == before {
                self.check_macro_token_idents(mac, &mac_name, admitted, scopes);
            }
            return;
        }

        self.check_macro_token_idents(mac, &mac_name, admitted, scopes);
    }

    fn check_macro_token_idents(
        &mut self,
        mac: &syn::Macro,
        mac_name: &str,
        admitted: bool,
        scopes: &mut ScopeStack,
    ) {
        match macro_idents(mac) {
            Ok(idents) => {
                let mut hit = false;
                for ident in &idents {
                    if ident == "WriteTable" {
                        hit = true;
                        break;
                    }
                    let name = ident.to_string();
                    let plain = name.strip_prefix("r#").unwrap_or(&name);
                    if let Some(target) = scopes.lookup_alias(plain) {
                        if target
                            .last()
                            .is_some_and(|seg| CONSTRUCTION_HELPERS.contains(&seg.as_str()))
                        {
                            hit = true;
                            break;
                        }
                    } else if !scopes.is_local(plain) && CONSTRUCTION_HELPERS.contains(&plain) {
                        hit = true;
                        break;
                    }
                }
                if hit {
                    self.findings.sites.push(SiteFinding {
                        admitted,
                        in_closure: self.in_closure,
                        what: format!("宏 {mac_name}! 的不可解析 token 流含表写构造标识符"),
                        top_level_stmt_index: self.top_stmt_index,
                    });
                }
            }
            Err(_) => {
                self.findings.sites.push(SiteFinding {
                    admitted: false,
                    in_closure: self.in_closure,
                    what: format!("宏 {mac_name}! token 流无法遍历，保守按未准入处理"),
                    top_level_stmt_index: self.top_stmt_index,
                });
            }
        }
    }
}

fn collect_macro_definitions(items: &[syn::Item], out: &mut Vec<(String, Vec<String>, bool)>) {
    for item in items {
        if let syn::Item::Macro(item_macro) = item
            && item_macro
                .mac
                .path
                .segments
                .last()
                .is_some_and(|seg| seg.ident == "macro_rules")
            && let Some(ident) = &item_macro.ident
        {
            let name = ident.to_string();
            let idents: Vec<String> = macro_idents(&item_macro.mac)
                .map(|ids| ids.into_iter().map(|id| id.to_string()).collect())
                .unwrap_or_default();
            out.push((name, idents, macro_def_is_construction(&item_macro.mac)));
        } else if let syn::Item::Mod(module) = item
            && let Some((_, inner)) = &module.content
        {
            collect_macro_definitions(inner, out);
        }
    }
}

fn collect_module_use_tables(
    items: &[syn::Item],
    module_path: &ModulePath,
    out: &mut BTreeMap<String, UseTable>,
) {
    out.insert(
        join_segments(module_path),
        UseTable::from_items(items, module_path),
    );
    for item in items {
        if let syn::Item::Mod(module) = item
            && let Some((_, inner)) = &module.content
        {
            let mut nested = module_path.clone();
            nested.push(module.ident.to_string());
            collect_module_use_tables(inner, &nested, out);
        }
    }
}

struct ConstConstructionItem {
    rel_file: String,
    module_path: ModulePath,
    module_uses: UseTable,
    name: String,
    expr: syn::Expr,
}

fn collect_const_construction_items(
    items: &[syn::Item],
    module_path: &ModulePath,
    rel_file: &str,
    out: &mut Vec<ConstConstructionItem>,
) {
    let module_uses = UseTable::from_items(items, module_path);
    for item in items {
        match_item_const_candidate(item, module_path, rel_file, &module_uses, out);
        if let syn::Item::Mod(module) = item
            && let Some((_, inner)) = &module.content
        {
            let mut nested_path = module_path.clone();
            nested_path.push(module.ident.to_string());
            collect_const_construction_items(inner, &nested_path, rel_file, out);
        } else if let syn::Item::Impl(implementation) = item {
            for member in &implementation.items {
                if let syn::ImplItem::Const(item_const) = member {
                    out.push(ConstConstructionItem {
                        rel_file: rel_file.to_owned(),
                        module_path: module_path.clone(),
                        module_uses: module_uses.clone(),
                        name: item_const.ident.to_string(),
                        expr: item_const.expr.clone(),
                    });
                }
            }
        } else if let syn::Item::Trait(item_trait) = item {
            for member in &item_trait.items {
                if let syn::TraitItem::Const(item_const) = member
                    && let Some((_, expr)) = &item_const.default
                {
                    out.push(ConstConstructionItem {
                        rel_file: rel_file.to_owned(),
                        module_path: module_path.clone(),
                        module_uses: module_uses.clone(),
                        name: item_const.ident.to_string(),
                        expr: expr.clone(),
                    });
                }
            }
        }
    }
}

fn match_item_const_candidate(
    item: &syn::Item,
    module_path: &ModulePath,
    rel_file: &str,
    module_uses: &UseTable,
    out: &mut Vec<ConstConstructionItem>,
) {
    let candidate: Option<(String, syn::Expr)> = if let syn::Item::Const(item_const) = item {
        Some((
            item_const.ident.to_string(),
            item_const.expr.as_ref().clone(),
        ))
    } else if let syn::Item::Static(item_static) = item {
        Some((
            item_static.ident.to_string(),
            item_static.expr.as_ref().clone(),
        ))
    } else {
        None
    };
    if let Some((name, expr)) = candidate {
        out.push(ConstConstructionItem {
            rel_file: rel_file.to_owned(),
            module_path: module_path.to_vec(),
            module_uses: module_uses.clone(),
            name,
            expr,
        });
    }
}

struct ConstExprScan<'a, 'b> {
    env: &'a ResolveEnv<'b>,
    scopes: ScopeStack,
    found: bool,
}

impl<'ast> syn::visit::Visit<'ast> for ConstExprScan<'_, '_> {
    fn visit_expr_path(&mut self, path: &'ast syn::ExprPath) {
        if path.qself.is_none()
            && let Some(target) = resolve_func_path(self.env, &self.scopes, &path.path)
            && let Some(last) = target.rsplit("::").next()
            && CONSTRUCTION_HELPERS.contains(&last)
        {
            self.found = true;
        }
        syn::visit::visit_expr_path(self, path);
    }

    fn visit_expr_struct(&mut self, strukt: &'ast syn::ExprStruct) {
        if write_table_path_matches(&self.scopes, self.env.module_path, &strukt.path) {
            self.found = true;
        }
        syn::visit::visit_expr_struct(self, strukt);
    }
}

fn check_helper_contract(
    entry: &FunctionEntry,
    guards: &BTreeSet<FuncId>,
    known_funcs: &BTreeSet<FuncId>,
    module_tables: &BTreeMap<String, UseTable>,
) -> Result<(), &'static str> {
    if !returns_option_refusal(&entry.output) {
        return Err("返回类型不是 Option<Refusal>");
    }
    let mut analyzer = FlowAnalyzer {
        env: ResolveEnv {
            module_path: &entry.module_path,
            known_funcs,
            guards,
            module_tables: Some(module_tables),
        },
        findings: Findings::default(),
        in_closure: false,
        construction_macros: entry.macro_defs.clone(),
        top_stmt_index: None,
    };
    let mut scopes = ScopeStack::new(entry.module_uses.clone(), &entry.params);
    let flow = analyzer.analyze_block(&entry.block, false, &mut scopes);
    if !flow.tail_helper_ok {
        return Err("尾表达式不在已准入状态，也不是 Some(...) 或准入守卫直传");
    }
    if !analyzer.findings.return_helpers_ok.iter().all(|ok| *ok) {
        return Err("存在未过准入就返回非拒绝值的 return");
    }
    Ok(())
}

struct ExemptionCondScan {
    module_path: ModulePath,
    module_uses: UseTable,
    divergence_blocker: bool,
    shared_guard: bool,
}

impl<'ast> syn::visit::Visit<'ast> for ExemptionCondScan {
    fn visit_expr_method_call(&mut self, call: &'ast syn::ExprMethodCall) {
        if call.method == "divergence_blocker" {
            self.divergence_blocker = true;
        }
        syn::visit::visit_expr_method_call(self, call);
    }

    fn visit_expr_call(&mut self, call: &'ast syn::ExprCall) {
        if let syn::Expr::Path(path) = peel_parens(&call.func)
            && path
                .path
                .segments
                .last()
                .is_some_and(|s| s.ident == "admit_table_write")
        {
            let env = ResolveEnv {
                module_path: &self.module_path,
                known_funcs: &BTreeSet::new(),
                guards: &BTreeSet::new(),
                module_tables: None,
            };
            let scopes = ScopeStack::new(self.module_uses.clone(), &[]);
            if resolve_func_path(&env, &scopes, &path.path).as_deref() == Some(SHARED_GUARD) {
                self.shared_guard = true;
            }
        }
        syn::visit::visit_expr_call(self, call);
    }
}

struct ThenRefusalScan {
    refuse: bool,
}

impl<'ast> syn::visit::Visit<'ast> for ThenRefusalScan {
    fn visit_expr_closure(&mut self, _closure: &'ast syn::ExprClosure) {}

    fn visit_expr_call(&mut self, call: &'ast syn::ExprCall) {
        if let syn::Expr::Path(path) = peel_parens(&call.func)
            && path
                .path
                .segments
                .last()
                .is_some_and(|s| s.ident == "Refuse")
        {
            self.refuse = true;
        }
        syn::visit::visit_expr_call(self, call);
    }
}

fn policy_exemption_stmt_index(entry: &FunctionEntry) -> Option<usize> {
    let mut found: Option<usize> = None;
    for (index, stmt) in entry.block.stmts.iter().enumerate() {
        let syn::Stmt::Expr(syn::Expr::If(if_expr), _) = stmt else {
            continue;
        };
        let mut cond_scan = ExemptionCondScan {
            module_path: entry.module_path.clone(),
            module_uses: entry.module_uses.clone(),
            divergence_blocker: false,
            shared_guard: false,
        };
        syn::visit::visit_expr(&mut cond_scan, &if_expr.cond);
        if !cond_scan.divergence_blocker || !cond_scan.shared_guard {
            continue;
        }
        if !terminates_block(&if_expr.then_branch.stmts) {
            continue;
        }
        let mut refuse_scan = ThenRefusalScan { refuse: false };
        syn::visit::visit_block(&mut refuse_scan, &if_expr.then_branch);
        if refuse_scan.refuse {
            if found.is_some() {
                return None;
            }
            found = Some(index);
        }
    }
    found
}

fn command_module_path(relative: &str) -> ModulePath {
    let mut out = vec![
        "crate".to_owned(),
        "app".to_owned(),
        "decide".to_owned(),
        "command".to_owned(),
    ];
    let rest = relative
        .strip_prefix("src/app/decide/command/")
        .unwrap_or(relative);
    let without_ext = rest.strip_suffix(".rs").unwrap_or(rest);
    if without_ext != "mod" {
        for part in without_ext.split('/') {
            if part != "mod" {
                out.push(part.to_owned());
            }
        }
    }
    out
}

fn audit(sources: &[(PathBuf, String)], base: &Path) -> Result<Stats, Vec<String>> {
    let mut errors = Vec::new();
    let mut stats = Stats::default();
    let mut functions: Vec<FunctionEntry> = Vec::new();
    let mut const_items: Vec<ConstConstructionItem> = Vec::new();
    let mut counter = 0usize;

    let mut parsed_files: Vec<(String, ModulePath, syn::File)> = Vec::new();
    let mut module_use_tables: BTreeMap<String, UseTable> = BTreeMap::new();
    let mut all_macros: Vec<(String, Vec<String>, bool)> = Vec::new();

    for (path, source) in sources {
        let relative = support::relative_path(base, path);
        if !relative.starts_with("src/app/decide/command/") {
            continue;
        }
        let production = support::production_source(path, source);
        match syn::parse_file(&production) {
            Ok(syntax) => {
                let module_path = command_module_path(&relative);
                collect_module_use_tables(&syntax.items, &module_path, &mut module_use_tables);
                collect_macro_definitions(&syntax.items, &mut all_macros);
                parsed_files.push((relative, module_path, syntax));
            }
            Err(error) => errors.push(format!("{relative} 生产视图无法解析：{error}")),
        }
    }

    let mut macro_aliases: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for ut in module_use_tables.values() {
        for (alias, target) in &ut.aliases {
            if let Some(last) = target.last() {
                macro_aliases
                    .entry(alias.clone())
                    .or_default()
                    .insert(last.clone());
            }
        }
    }

    let mut shared_construction_macros: BTreeSet<String> = all_macros
        .iter()
        .filter(|(_, _, initial)| *initial)
        .map(|(n, _, _)| n.clone())
        .collect();
    loop {
        let mut changed = false;
        for (name, idents, _) in &all_macros {
            if shared_construction_macros.contains(name) {
                continue;
            }
            let references_construction = idents.iter().any(|raw| {
                let ident = raw.strip_prefix("r#").unwrap_or(raw);
                shared_construction_macros.contains(ident)
                    || macro_aliases.get(ident).is_some_and(|targets| {
                        targets
                            .iter()
                            .any(|t| shared_construction_macros.contains(t))
                    })
            });
            if references_construction {
                shared_construction_macros.insert(name.clone());
                changed = true;
            }
        }
        for (alias, targets) in &macro_aliases {
            if !shared_construction_macros.contains(alias)
                && targets
                    .iter()
                    .any(|t| shared_construction_macros.contains(t))
            {
                shared_construction_macros.insert(alias.clone());
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }

    let resolved_module_uses: BTreeMap<String, UseTable> = module_use_tables
        .iter()
        .map(|(key, ut)| (key.clone(), ut.resolved_aliases(&module_use_tables)))
        .collect();

    for (relative, module_path, syntax) in &parsed_files {
        collect_functions_from_items(
            &syntax.items,
            module_path,
            relative,
            &mut functions,
            &mut counter,
            &shared_construction_macros,
        );
        collect_const_construction_items(&syntax.items, module_path, relative, &mut const_items);
    }
    for entry in &mut functions {
        if let Some(ut) = resolved_module_uses.get(&join_segments(&entry.module_path)) {
            entry.module_uses = ut.clone();
        }
    }

    let mut func_counts: BTreeMap<FuncId, usize> = BTreeMap::new();
    for entry in functions.iter().filter(|entry| !entry.is_method) {
        *func_counts.entry(entry.id.clone()).or_insert(0) += 1;
    }
    for (id, count) in &func_counts {
        if *count > 1 {
            errors.push(format!("函数 {id} 在同一模块重复定义（{count} 次）"));
        }
    }
    let known_funcs: BTreeSet<FuncId> = func_counts.into_keys().collect();

    let mut guards: BTreeSet<FuncId> = BTreeSet::new();
    guards.insert(SHARED_GUARD.to_owned());
    loop {
        let mut changed = false;
        for entry in &functions {
            if entry.is_method
                || !ADMISSION_HELPERS.contains(&entry.fn_name.as_str())
                || guards.contains(&entry.id)
            {
                continue;
            }
            if check_helper_contract(entry, &guards, &known_funcs, &resolved_module_uses).is_ok() {
                guards.insert(entry.id.clone());
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }

    for entry in &functions {
        if entry.is_method || !ADMISSION_HELPERS.contains(&entry.fn_name.as_str()) {
            continue;
        }
        if let Err(reason) =
            check_helper_contract(entry, &guards, &known_funcs, &resolved_module_uses)
        {
            errors.push(format!(
                "{}: fn {} 的准入辅助函数契约未通过（{reason}；函数须返回 Option<Refusal> 且仅在经过 admit_table_write 支配后才返回 None）",
                entry.rel_file, entry.fn_name
            ));
        }
    }

    for item in &const_items {
        let env = ResolveEnv {
            module_path: &item.module_path,
            known_funcs: &known_funcs,
            guards: &guards,
            module_tables: Some(&resolved_module_uses),
        };
        let mut scan = ConstExprScan {
            env: &env,
            scopes: ScopeStack::new(item.module_uses.clone(), &[]),
            found: false,
        };
        syn::visit::visit_expr(&mut scan, &item.expr);
        if scan.found {
            errors.push(format!(
                "{}: {} 的模块级初始化值含表写构造或表步骤构造辅助引用；表步骤构造辅助只能直接调用且受准入支配，不能作为函数值间接传递",
                item.rel_file, item.name
            ));
        }
    }

    let registered_keys: BTreeSet<(&str, &str)> = POLICY_EXEMPTIONS.iter().copied().collect();
    if registered_keys.len() != POLICY_EXEMPTIONS.len() {
        errors.push("POLICY_EXEMPTIONS 登记表中存在重复键".to_owned());
    }

    let mut exemption_key_matches: BTreeMap<(&str, &str), usize> = BTreeMap::new();

    for entry in &functions {
        let mut analyzer = FlowAnalyzer {
            env: ResolveEnv {
                module_path: &entry.module_path,
                known_funcs: &known_funcs,
                guards: &guards,
                module_tables: Some(&resolved_module_uses),
            },
            findings: Findings::default(),
            in_closure: false,
            construction_macros: entry.macro_defs.clone(),
            top_stmt_index: None,
        };
        let mut scopes = ScopeStack::new(entry.module_uses.clone(), &entry.params);
        analyzer.analyze_function_body(&entry.block, &mut scopes);

        let is_construction_helper =
            !entry.is_method && CONSTRUCTION_HELPERS.contains(&entry.fn_name.as_str());
        if is_construction_helper {
            if analyzer.findings.root_write_table_literal {
                stats.helpers += 1;
                continue;
            }
            errors.push(format!(
                "{}: fn {} 使用表构造辅助名但函数体未构造 WriteTable 字面量，不予纯叶豁免",
                entry.rel_file, entry.fn_name
            ));
        }

        let module_last = entry.module_path.last().map(String::as_str).unwrap_or("");
        let key = (module_last, entry.fn_name.as_str());
        let is_exempt_registered = !entry.is_method && registered_keys.contains(&key);
        let exemption_guard_index = if is_exempt_registered {
            policy_exemption_stmt_index(entry)
        } else {
            None
        };
        let exemption_shape_ok = exemption_guard_index.is_some();
        let mut used_exemption = false;

        if is_exempt_registered {
            *exemption_key_matches.entry(key).or_insert(0) += 1;
            if !exemption_shape_ok {
                errors.push(format!(
                    "{}: fn {} 命中登记豁免 {key:?} 但 AST 形状不符（须唯一一个顶层语句 if 条件同时含 divergence_blocker 与共享 admit_table_write 调用，且 then 发散构造 Decision::Refuse）",
                    entry.rel_file, entry.fn_name
                ));
            }
        }

        if analyzer.findings.sites.is_empty() {
            if is_exempt_registered {
                errors.push(format!(
                    "{}: fn {} 命中登记豁免 {key:?} 但没有表写构造点使用该豁免（豁免未使用）",
                    entry.rel_file, entry.fn_name
                ));
            }
            continue;
        }

        let exempt_target: Option<usize> = exemption_guard_index.and_then(|guard_idx| {
            analyzer
                .findings
                .sites
                .iter()
                .enumerate()
                .filter(|(_, site)| {
                    !site.in_closure
                        && !site.admitted
                        && site
                            .top_level_stmt_index
                            .is_some_and(|index| index > guard_idx)
                })
                .min_by_key(|(_, site)| site.top_level_stmt_index)
                .map(|(index, _)| index)
        });

        let mut all_ok = true;
        let mut failing: Vec<String> = Vec::new();
        for (site_index, site) in analyzer.findings.sites.iter().enumerate() {
            let use_exemption = exempt_target == Some(site_index);
            if use_exemption {
                used_exemption = true;
                continue;
            }
            if !site.admitted {
                all_ok = false;
                failing.push(format!(
                    "{}（admitted=false, 闭包内={}）",
                    site.what, site.in_closure
                ));
            }
        }

        if is_exempt_registered && !used_exemption {
            errors.push(format!(
                "{}: fn {} 的登记豁免 {key:?} 未被实际使用（所有构造点已由流分析支配或不可豁免）",
                entry.rel_file, entry.fn_name
            ));
        }

        stats.table_paths += 1;
        if all_ok {
            stats.admissions += 1;
        } else {
            errors.push(format!(
                "{}: fn {} 构造或安排 WriteTable 的位置未被共享表写准入 admit_table_write 支配：{}",
                entry.rel_file,
                entry.fn_name,
                failing.join(", ")
            ));
        }
        if is_exempt_registered && used_exemption {
            stats.exemptions_used += 1;
        }
    }

    for key in &registered_keys {
        let count = exemption_key_matches.get(key).copied().unwrap_or(0);
        if count > 1 {
            errors.push(format!(
                "登记豁免 {key:?} 被 {count} 个函数命中（多处定义套用，必须恰好一个）"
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
            "fn precheck() -> Option<Refusal> {{ crate::app::decide::admission::table::admit_table_write() }}\n\
             fn decide() {{ if let Some(r) = precheck() {{ return Decision::Refuse(r); }} {} }}\n",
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
            "fn precheck() -> Option<Refusal> {{ crate::app::decide::admission::table::admit_table_write() }}\n\
             fn table_plan() {{ {} }}\n\
             fn decide() {{ if let Some(r) = precheck() {{ return Decision::Refuse(r); }} table_plan(); }}\n",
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
            "mod inner {{\n    mod deeper {{\n        fn precheck() -> Option<Refusal> {{ crate::app::decide::admission::table::admit_table_write() }}\n        fn decide() {{ if let Some(r) = precheck() {{ return Decision::Refuse(r); }} {} }}\n    }}\n}}\n",
            table_write_source()
        ),
    )];
    let stats = audit(&admitted, base).expect("内联模块里已准入的表写应通过");
    assert_eq!(stats.table_paths, 1);
    assert_eq!(stats.admissions, 1);
}

fn run_gate_check(src: &str) -> Result<(), String> {
    let base = Path::new(env!("CARGO_MANIFEST_DIR"));
    let sources = vec![(
        base.join("src/app/decide/command/synthetic.rs"),
        src.to_owned(),
    )];
    audit(&sources, base)
        .map(|_| ())
        .map_err(|errors| errors.join("\n"))
}

fn assert_cases_rejected(cases: &[(&str, &str)]) {
    let mut accepted = Vec::new();
    for (label, src) in cases {
        if run_gate_check(src).is_ok() {
            accepted.push(*label);
        }
    }
    assert!(
        accepted.is_empty(),
        "以下合成绕过形态未被门禁拒绝：{accepted:?}"
    );
}

fn assert_cases_accepted(cases: &[(&str, &str)]) {
    for (label, src) in cases {
        if let Err(errors) = run_gate_check(src) {
            panic!("阳性用例 {label} 应通过门禁，却报错：\n{errors}");
        }
    }
}

#[test]
fn short_circuit_false_guard_does_not_dominate_writes() {
    let short_false = format!(
        "fn decide() {{ if false && let Some(r) = admit_table_write() {{ return Decision::Refuse(r); }} {} }}",
        table_write_source()
    );
    let short_black_box = format!(
        "fn decide() {{ if std::hint::black_box(false) && let Some(r) = admit_table_write() {{ return Decision::Refuse(r); }} {} }}",
        table_write_source()
    );
    let dead_block = format!(
        "fn decide() {{ if std::hint::black_box(false) {{ if let Some(r) = admit_table_write() {{ return Decision::Refuse(r); }} }} {} }}",
        table_write_source()
    );
    assert_cases_rejected(&[
        ("false && let guard", &short_false),
        ("black_box(false) && let guard", &short_black_box),
        ("black_box(false) dead block", &dead_block),
    ]);
}

#[test]
fn helper_dead_branch_guard_does_not_verify_helper() {
    let dead_if = format!(
        "fn precheck() -> Option<Refusal> {{ if std::hint::black_box(false) {{ if let Some(r) = admit_table_write() {{ return Some(r); }} }} None }}\n\
         fn decide() {{ if let Some(r) = precheck() {{ return Decision::Refuse(r); }} {} }}",
        table_write_source()
    );
    let dead_match_arm = format!(
        "fn table_admission() -> Option<Refusal> {{ match std::hint::black_box(false) {{ true => {{ if let Some(r) = admit_table_write() {{ return Some(r); }} }} false => {{}} }} None }}\n\
         fn decide() {{ if let Some(r) = table_admission() {{ return Decision::Refuse(r); }} {} }}",
        table_write_source()
    );
    let admission_helper_dead = format!(
        "fn admission() -> Option<Refusal> {{ if false {{ return admit_table_write(); }} None }}\n\
         fn decide() {{ if let Some(r) = admission() {{ return Decision::Refuse(r); }} {} }}",
        table_write_source()
    );
    assert_cases_rejected(&[
        ("helper if black_box(false)", &dead_if),
        ("helper match dead arm", &dead_match_arm),
        ("admission helper early dead return", &admission_helper_dead),
    ]);
}

#[test]
fn discarded_guard_return_value_does_not_admit_writes() {
    let bare_call = format!(
        "fn decide() {{ admit_table_write(); {} }}",
        table_write_source()
    );
    let let_underscore = format!(
        "fn decide() {{ let _ = admit_table_write(); {} }}",
        table_write_source()
    );
    let helper_discarded = format!(
        "fn precheck() -> Option<Refusal> {{ crate::app::decide::admission::table::admit_table_write() }}\n\
         fn decide(s: u32) {{ precheck(); {} }}",
        table_write_source()
    );
    let helper_let_underscore = format!(
        "fn precheck() -> Option<Refusal> {{ crate::app::decide::admission::table::admit_table_write() }}\n\
         fn decide(s: u32) {{ let _ = precheck(); {} }}",
        table_write_source()
    );
    assert_cases_rejected(&[
        ("bare guard expression statement", &bare_call),
        ("let _ = guard()", &let_underscore),
        ("helper result discarded", &helper_discarded),
        ("let _ = helper()", &helper_let_underscore),
    ]);
}

#[test]
fn swallowed_refusal_without_diverging_then_does_not_admit() {
    let swallowed = format!(
        "fn decide() {{ if let Some(r) = admit_table_write() {{ let _ = r; }} {} }}",
        table_write_source()
    );
    let partial_return = format!(
        "fn decide(flag: bool) {{ if let Some(r) = admit_table_write() {{ if flag {{ return Decision::Refuse(r); }} }} {} }}",
        table_write_source()
    );
    let helper_swallowed = "fn precheck() -> Option<Refusal> { if let Some(r) = admit_table_write() { consume(r); } None }"
        .to_owned();
    assert_cases_rejected(&[
        ("then binds and drops refusal", &swallowed),
        ("then returns only on a sub-branch", &partial_return),
        ("helper swallows refusal", &helper_swallowed),
    ]);
}

#[test]
fn early_table_construction_before_guard_is_rejected() {
    let early_literal = format!(
        "fn decide(flag: bool) {{ if flag {{ {} return; }} if let Some(r) = admit_table_write() {{ return Decision::Refuse(r); }} {} }}",
        table_write_source(),
        table_write_source()
    );
    let early_constructor_call =
        "fn decide(flag: bool) -> Decision { if flag { return finish(table_step(a, b)); } if let Some(r) = admit_table_write(a, b) { return Decision::Refuse(r); } finish(table_step(a, b)) }"
            .to_owned();
    assert_cases_rejected(&[
        ("early return with WriteTable literal", &early_literal),
        ("early return with table_step call", &early_constructor_call),
    ]);
}

#[test]
fn table_construction_before_guard_is_rejected() {
    let before_step =
        "fn decide(s: u32) { let step = table_step(a, b); if let Some(r) = admit_table_write(a, b) { return Decision::Refuse(r); } consume(step); }"
            .to_owned();
    let before_literal =
        "fn decide() { let kind = StepKind::WriteTable { format: todo!(), intent: todo!(), segment_size: 0, stamp: [0; 32], segments: Vec::new() }; if let Some(r) = admit_table_write() { return Decision::Refuse(r); } consume(kind); }".to_owned();
    assert_cases_rejected(&[
        ("table_step before guard", &before_step),
        ("WriteTable literal before guard", &before_literal),
    ]);
}

#[test]
fn closures_cannot_hide_guards_or_bypass_outer_admission() {
    let uncalled_hides_guard = format!(
        "fn decide() {{ let check = || admit_table_write(); consume(check); {} }}",
        table_write_source()
    );
    let immediate_hides_guard = format!(
        "fn decide() {{ let r = (|| -> Option<Refusal> {{ if let Some(r) = admit_table_write() {{ return Some(r); }} None }})(); consume(r); {} }}",
        table_write_source()
    );
    let uncalled_constructs = format!(
        "fn decide() {{ if let Some(r) = admit_table_write() {{ return Decision::Refuse(r); }} let make = || {{ {} }}; consume(make); }}",
        "StepKind::WriteTable { format: todo!(), intent: todo!(), segment_size: 0, stamp: [0; 32], segments: Vec::new() }"
    );
    let immediate_constructs = format!(
        "fn decide() {{ if let Some(r) = admit_table_write() {{ return Decision::Refuse(r); }} (|| {{ {} }})(); }}",
        table_write_source()
    );
    assert_cases_rejected(&[
        ("uncalled closure hides guard", &uncalled_hides_guard),
        (
            "immediately called closure hides guard",
            &immediate_hides_guard,
        ),
        (
            "uncalled closure constructs WriteTable",
            &uncalled_constructs,
        ),
        (
            "immediate closure constructs WriteTable",
            &immediate_constructs,
        ),
    ]);
}

#[test]
fn loop_and_match_arm_guards_do_not_dominate_writes_after_them() {
    let for_loop = format!(
        "fn decide(items: &[u32]) {{ for item in items {{ if let Some(r) = admit_table_write() {{ return Decision::Refuse(r); }} }} {} }}",
        table_write_source()
    );
    let while_loop = format!(
        "fn decide(flag: bool) {{ while flag {{ if let Some(r) = admit_table_write() {{ return Decision::Refuse(r); }} break; }} {} }}",
        table_write_source()
    );
    let loop_with_break = format!(
        "fn decide() {{ loop {{ if std::hint::black_box(true) {{ break; }} if let Some(r) = admit_table_write() {{ return Decision::Refuse(r); }} }} {} }}",
        table_write_source()
    );
    let match_arm = format!(
        "fn decide(x: u32) {{ match x {{ 0 => {{ if let Some(r) = admit_table_write() {{ return Decision::Refuse(r); }} }} _ => {{}} }} {} }}",
        table_write_source()
    );
    assert_cases_rejected(&[
        ("guard in for body", &for_loop),
        ("guard in while body", &while_loop),
        ("guard in loop body with break", &loop_with_break),
        ("guard in one match arm", &match_arm),
    ]);
}

#[test]
fn shadowed_guard_names_are_not_treated_as_guard_calls() {
    let param_shadows_helper =
        "fn precheck(s: u32) -> Option<Refusal> { crate::app::decide::admission::table::admit_table_write() }\n\
         fn decide(precheck: fn() -> Option<Refusal>) { if let Some(r) = precheck() { return Decision::Refuse(r); } let _ = StepKind::WriteTable { format: todo!(), intent: todo!(), segment_size: 0, stamp: [0; 32], segments: Vec::new() }; }"
            .to_owned();
    let local_shadows_shared_guard =
        "fn decide(f: fn() -> Option<Refusal>) { let admit_table_write = f; if let Some(r) = admit_table_write() { return Decision::Refuse(r); } let _ = StepKind::WriteTable { format: todo!(), intent: todo!(), segment_size: 0, stamp: [0; 32], segments: Vec::new() }; }"
            .to_owned();
    assert_cases_rejected(&[
        ("parameter shadows helper function", &param_shadows_helper),
        (
            "local binding shadows shared guard",
            &local_shadows_shared_guard,
        ),
    ]);
}

#[test]
fn external_same_named_functions_cannot_impersonate_guards() {
    let external_helper =
        "fn precheck(s: u32) -> Option<Refusal> { admit_table_write(s) }\n\
         fn decide(s: u32) { if let Some(r) = crate::other::precheck(s) { return Decision::Refuse(r); } let _ = StepKind::WriteTable { format: todo!(), intent: todo!(), segment_size: 0, stamp: [0; 32], segments: Vec::new() }; }"
            .to_owned();
    let fake_import = format!(
        "use crate::other::admit_table_write;\n\
         fn decide(s: u32) {{ if let Some(r) = admit_table_write(s) {{ return Decision::Refuse(r); }} {} }}",
        table_write_source()
    );
    let fake_nested_path = format!(
        "fn decide(s: u32) {{ if let Some(r) = crate::app::decide::admission::other::admit_table_write(s) {{ return Decision::Refuse(r); }} {} }}",
        table_write_source()
    );
    assert_cases_rejected(&[
        ("crate::other::precheck impersonation", &external_helper),
        ("use crate::other::admit_table_write", &fake_import),
        (
            "sibling submodule admit_table_write path",
            &fake_nested_path,
        ),
    ]);
}

#[test]
fn construction_helper_alias_calls_are_checked_at_call_site() {
    let before_guard =
        "use crate::app::decide::command::resize::table::table_step as build_step;\n\
         fn decide() { let s = build_step(); if let Some(r) = crate::app::decide::admission::table::admit_table_write(a(), b()) { return Decision::Refuse(r); } consume(s); }"
            .to_owned();
    assert_cases_rejected(&[("aliased table_step before guard", &before_guard)]);
}

#[test]
fn policy_divergence_condition_outside_registered_exemption_is_rejected() {
    let cond_if = |module_open: &str, module_close: &str| {
        format!(
            "{module_open} fn decide(snapshot: &NewSnapshot) {{ if snapshot.table.divergence_blocker().is_some() && let Some(refusal) = crate::app::decide::admission::table::admit_table_write(&snapshot.table, &snapshot.partition_usage) {{ return Decision::Refuse(refusal); }} {} }} {module_close}",
            table_write_source()
        )
    };
    let top_level = cond_if("", "");
    let other_module = cond_if("mod other {", "}");
    assert_cases_rejected(&[
        ("top-level decide in non-new module", &top_level),
        ("decide inside mod other", &other_module),
    ]);
}

#[test]
fn duplicate_unused_or_non_dominating_policy_exemptions_are_rejected() {
    let unused = "mod new { pub fn decide(snapshot: &NewSnapshot) -> Decision { if snapshot.table.divergence_blocker().is_some() && let Some(refusal) = crate::app::decide::admission::table::admit_table_write(&snapshot.table, &snapshot.partition_usage) { return Decision::Refuse(refusal); } Decision::Unchanged { note: String::new() } } }"
        .to_owned();
    let non_dominating = format!(
        "mod new {{ pub fn decide(snapshot: &NewSnapshot) {{ if snapshot.table.divergence_blocker().is_some() && let Some(refusal) = crate::app::decide::admission::table::admit_table_write(&snapshot.table, &snapshot.partition_usage) {{ let _ = refusal; }} {} }} }}",
        table_write_source()
    );
    let wrong_refusal_value = format!(
        "mod new {{ pub fn decide(snapshot: &NewSnapshot) {{ if snapshot.table.divergence_blocker().is_some() && let Some(refusal) = crate::app::decide::admission::table::admit_table_write(&snapshot.table, &snapshot.partition_usage) {{ return Decision::Unchanged {{ note: String::new() }}; }} {} }} }}",
        table_write_source()
    );
    let inner = format!(
        "pub mod new {{ pub fn decide(snapshot: &NewSnapshot) {{ if snapshot.table.divergence_blocker().is_some() && let Some(refusal) = crate::app::decide::admission::table::admit_table_write(&snapshot.table, &snapshot.partition_usage) {{ return Decision::Refuse(refusal); }} {} }} }}",
        table_write_source()
    );
    let duplicate = format!("mod a {{ {inner} }} mod b {{ {inner} }}");
    assert_cases_rejected(&[
        ("registered exemption unused", &unused),
        ("then does not diverge", &non_dominating),
        ("then returns non-refusal Decision", &wrong_refusal_value),
        ("exemption shape duplicated in two new modules", &duplicate),
    ]);
}

#[test]
fn standard_if_let_guard_dominates_table_writes() {
    let direct = format!(
        "fn decide(s: &S) -> Decision {{ if let Some(refusal) = crate::app::decide::admission::table::admit_table_write(&s.table, &s.usage) {{ return Decision::Refuse(refusal); }} {} Decision::Refuse(todo!()) }}",
        table_write_source()
    );
    let via_helper = format!(
        "fn precheck(s: &S) -> Option<Refusal> {{ if s.partition_node {{ return Some(Refusal::PartitionNode); }} if let Some(r) = crate::app::decide::admission::table::admit_table_write(&s.table, &s.usage) {{ return Some(r); }} None }}\n\
         fn decide(s: &S) -> Decision {{ if let Some(r) = precheck(s) {{ return Decision::Refuse(r); }} {} Decision::Refuse(todo!()) }}",
        table_write_source()
    );
    assert_cases_accepted(&[
        ("direct shared guard", &direct),
        ("verified local precheck helper", &via_helper),
    ]);
}

#[test]
fn import_alias_of_shared_guard_is_recognized() {
    let aliased = format!(
        "use crate::app::decide::admission::table::admit_table_write as table_guard;\n\
         fn decide(s: &S) -> Decision {{ if let Some(r) = table_guard(&s.table, &s.usage) {{ return Decision::Refuse(r); }} {} Decision::Refuse(todo!()) }}",
        table_write_source()
    );
    assert_cases_accepted(&[("use alias for shared guard", &aliased)]);
}

#[test]
fn non_table_occupancy_condition_after_guard_keeps_admission() {
    let code = format!(
        "fn precheck(s: &S, table_write: bool) -> Option<Refusal> {{\n\
             if s.is_partition_node {{ return Some(Refusal::PartitionNode); }}\n\
             if let Some(r) = table_admission(s) {{ return Some(r); }}\n\
             if table_write && let Err(block) = admit_partition_usage_set(&s.usage) {{\n\
                 return Some(Refusal::Usage);\n\
             }}\n\
             None\n\
         }}\n\
         fn table_admission(s: &S) -> Option<Refusal> {{\n\
             crate::app::decide::admission::table::admit_table_write(&s.table, &s.usage)\n\
         }}\n\
         fn decide(s: &S, table_write: bool) -> Decision {{\n\
             if let Some(r) = precheck(s, table_write) {{ return Decision::Refuse(r); }}\n\
             if table_write && let Err(block) = check_extra(&s.usage) {{ return Decision::Refuse(Refusal::Usage); }}\n\
             {} Decision::Refuse(todo!())\n\
         }}",
        table_write_source()
    );
    assert_cases_accepted(&[("occupancy if after guard", &code)]);
}

#[test]
fn early_refusal_returns_without_table_construction_before_guard_are_allowed() {
    let code = format!(
        "fn decide(s: &S, bad: bool) -> Decision {{\n\
             if bad {{ return Decision::Refuse(Refusal::Argument); }}\n\
             if s.missing {{ return Decision::Refuse(Refusal::TableMissing); }}\n\
             if let Some(r) = crate::app::decide::admission::table::admit_table_write(&s.table, &s.usage) {{ return Decision::Refuse(r); }}\n\
             {} Decision::Refuse(todo!())\n\
         }}",
        table_write_source()
    );
    assert_cases_accepted(&[("non-table early refusals", &code)]);
}

#[test]
fn policy_exemption_shape_for_registered_new_decide_is_accepted() {
    let code = format!(
        "mod new {{ pub fn decide(snapshot: &NewSnapshot) {{ if snapshot.table.divergence_blocker().is_some() && let Some(refusal) = crate::app::decide::admission::table::admit_table_write(&snapshot.table, &snapshot.partition_usage) {{ return Decision::Refuse(refusal); }} {} }} }}",
        table_write_source()
    );
    assert_cases_accepted(&[("registered new decide exemption shape", &code)]);
}

#[test]
fn production_policy_exemptions_are_used_exactly_as_registered() {
    let base = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut errors = Vec::new();
    let sources = support::rust_sources(base, false, &mut errors)
        .unwrap_or_else(|errors| panic!("{}", errors.join("\n")));
    let stats = audit(&sources, base).unwrap_or_else(|errors| panic!("{}", errors.join("\n")));
    assert_eq!(POLICY_EXEMPTIONS, &[("new", "decide")]);
    assert_eq!(stats.exemptions_used, 1);
    assert_eq!(stats.exemptions_used, POLICY_EXEMPTIONS.len());
}

fn write_table_literal_expr() -> &'static str {
    "StepKind::WriteTable { format: todo!(), intent: todo!(), segment_size: 0, stamp: [0; 32], segments: Vec::new() }"
}

fn divergence_guard_stmt() -> &'static str {
    "if snapshot.table.divergence_blocker().is_some() && let Some(refusal) = crate::app::decide::admission::table::admit_table_write(&snapshot.table, &snapshot.partition_usage) { return Decision::Refuse(refusal); }"
}

fn admitted_prefix() -> &'static str {
    "if let Some(r) = crate::app::decide::admission::table::admit_table_write(a(), b()) { return Decision::Refuse(r); }"
}

fn audit_snippet(src: &str) -> Result<Stats, Vec<String>> {
    let base = Path::new(env!("CARGO_MANIFEST_DIR"));
    let sources = vec![(
        base.join("src/app/decide/command/synthetic.rs"),
        src.to_owned(),
    )];
    audit(&sources, base)
}

#[test]
fn vec_macro_elements_are_analyzed_as_table_constructions() {
    let vec_step =
        "fn build(format: TableFormat) -> Vec<Step> { vec![table_step(format, 512, Vec::new(), [0x33; 32])] }"
            .to_owned();
    let vec_literal = "fn build(format: TableFormat) -> Vec<StepKind> { vec![StepKind::WriteTable { format, intent: TableWriteIntent::Edit, segment_size: 512, stamp: [0x34; 32], segments: Vec::new() }] }"
        .to_owned();
    let vec_plan = "fn build() -> Vec<Plan> { vec![table_plan(a(), b())] }".to_owned();
    let vec_nested = "fn build() -> Vec<Vec<Step>> { vec![vec![table_step(a(), b())]] }".to_owned();
    let vec_repeat = "fn build() -> Vec<Step> { vec![table_step(a(), b()); 2] }".to_owned();
    let vec_in_let =
        "fn build() { let steps = vec![table_step(a(), b())]; consume(steps); }".to_owned();
    let vec_in_closure =
        "fn build() { let make = || vec![table_step(a(), b())]; consume(make); }".to_owned();
    let vec_aliased_helper =
        "use crate::app::decide::command::resize::table::table_step as build_step;\n\
         fn build() -> Vec<Step> { vec![build_step(a(), b())] }"
            .to_owned();
    assert_cases_rejected(&[
        ("vec![table_step(...)] unadmitted", &vec_step),
        ("vec![WriteTable literal] unadmitted", &vec_literal),
        ("vec![table_plan(...)] unadmitted", &vec_plan),
        ("nested vec! with table_step", &vec_nested),
        ("vec![table_step(...); n] repeat syntax", &vec_repeat),
        ("let steps = vec![table_step(...)] unadmitted", &vec_in_let),
        ("closure returning vec![table_step(...)]", &vec_in_closure),
        ("vec![aliased table_step(...)]", &vec_aliased_helper),
    ]);

    let admitted_vec = format!(
        "fn decide(s: &S) -> Decision {{ {} let steps = vec![table_step(s.format, 512, Vec::new(), [0x33; 32]), StepKind::WriteTable {{ format: s.format, intent: TableWriteIntent::Create, segment_size: 512, stamp: s.stamp, segments: Vec::new() }}]; Plan::write(steps, todo!(), todo!()) }}",
        admitted_prefix()
    );
    assert_cases_accepted(&[
        ("admitted vec! with helper call and literal", &admitted_vec),
        (
            "string literal containing WriteTable is not an ident",
            "fn build() -> Vec<&'static str> { vec![\"WriteTable\"] }",
        ),
    ]);
}

#[test]
fn vec_macro_of_local_values_is_not_a_table_construction() {
    assert_cases_accepted(&[
        (
            "vec![step] with local parameter",
            "fn build(step: Step) -> Vec<Step> { vec![step] }",
        ),
        (
            "vec![step, other] with local bindings",
            "fn build(a: Step, b: Step) -> Vec<Step> { let step = a; let other = b; vec![step, other] }",
        ),
        (
            "local binding named table_step holds a value",
            "fn build(seed: Step) -> Vec<Step> { let table_step = seed; vec![table_step, table_step] }",
        ),
    ]);

    let shadowed_after_call = format!(
        "fn decide() -> Vec<Step> {{ {} let table_step = table_step(a(), b()); vec![table_step, table_step] }}",
        admitted_prefix()
    );
    assert_cases_accepted(&[(
        "local table_step shadow after admitted call",
        &shadowed_after_call,
    )]);
}

#[test]
fn macro_statement_and_unparsed_macro_tokens_are_checked_conservatively() {
    let stmt_macro_call = format!(
        "fn build() {{ wrap_step! {{ {} }} }}",
        write_table_literal_expr()
    );
    let stmt_macro_helper = "fn build() { wrap_step! { table_step(a(), b()) } }".to_owned();
    let stmt_macro_paren_call = "fn build() { emit_kind!(table_step(a(), b())); }".to_owned();
    let unparsed_literal =
        "fn build() { emit_tokens!(=> StepKind::WriteTable { .. } =>); }".to_owned();
    let unparsed_helper = "fn build() { emit_tokens!(=> table_step(a(), b()) =>); }".to_owned();
    let unparsed_aliased_helper =
        "use crate::app::decide::command::resize::table::table_step as build_helper;\n\
         fn build() { emit_tokens!(=> build_helper(a(), b()) =>); }"
            .to_owned();
    assert_cases_rejected(&[
        ("brace macro statement with literal", &stmt_macro_call),
        ("brace macro statement with table_step", &stmt_macro_helper),
        (
            "paren macro statement with table_step",
            &stmt_macro_paren_call,
        ),
        (
            "unparsable macro tokens with WriteTable ident",
            &unparsed_literal,
        ),
        (
            "unparsable macro tokens with table_step ident",
            &unparsed_helper,
        ),
        (
            "unparsable macro tokens with aliased helper",
            &unparsed_aliased_helper,
        ),
    ]);

    assert_cases_accepted(&[(
        "string content inside unparsable macro tokens is not an ident",
        "fn build() { emit_tokens!(=> \"WriteTable\" =>); }",
    )]);
}

#[test]
fn metavar_constructing_macro_arguments_are_treated_as_construction_sites() {
    let metavar_macro = "macro_rules! build_variant { ($v:ident, $f:expr) => { StepKind::$v { format: $f, intent: TableWriteIntent::Edit, segment_size: 512, stamp: [0; 32], segments: Vec::new() } } }\n";
    let bare = format!(
        "{metavar_macro}fn build(format: TableFormat) -> StepKind {{ build_variant!(WriteTable, format) }}"
    );
    let admitted_call = format!(
        "{metavar_macro}fn decide(s: &S) -> StepKind {{ {} build_variant!(WriteTable, s.format) }}",
        admitted_prefix()
    );
    assert_cases_rejected(&[("metavar macro with WriteTable token argument", &bare)]);
    assert_cases_accepted(&[
        ("admitted call to metavar macro", &admitted_call),
        (
            "matches pattern mentioning WriteTable is not a table construction",
            "fn check(s: &S) -> bool { matches!(s.kind, StepKind::WriteTable { .. }) }",
        ),
    ]);
}

#[test]
fn macro_rules_construction_bodies_are_tracked_at_call_sites() {
    let local_tail = "macro_rules! build_kind { ($f:expr) => { StepKind::WriteTable { format: $f, intent: TableWriteIntent::Edit, segment_size: 512, stamp: [0x34; 32], segments: Vec::new() } } }\n\
         fn build(format: TableFormat) -> StepKind { build_kind!(format) }"
        .to_owned();
    let local_stmt = "macro_rules! build_step_macro { ($f:expr) => { table_step($f, 512, Vec::new(), [0x34; 32]) } }\n\
         fn build(format: TableFormat) { build_step_macro!(format); }"
        .to_owned();
    let local_brace_stmt = "macro_rules! build_kind { ($f:expr) => { StepKind::WriteTable { format: $f, intent: TableWriteIntent::Edit, segment_size: 512, stamp: [0; 32], segments: Vec::new() } } }\n\
         fn build(format: TableFormat) { build_kind! { format } }"
        .to_owned();
    let module_level = "macro_rules! module_kind { ($f:expr) => { StepKind::WriteTable { format: $f, intent: TableWriteIntent::Edit, segment_size: 512, stamp: [0; 32], segments: Vec::new() } } }\n\
         fn helper() {}\n\
         fn build(format: TableFormat) -> StepKind { module_kind!(format) }"
        .to_owned();
    let inner_block_macro = "fn build(format: TableFormat) -> StepKind {\n\
             macro_rules! inner_kind { ($f:expr) => { StepKind::WriteTable { format: $f, intent: TableWriteIntent::Edit, segment_size: 512, stamp: [0; 32], segments: Vec::new() } } }\n\
             inner_kind!(format)\n\
         }";
    assert_cases_rejected(&[
        ("function-local macro_rules tail call", &local_tail),
        ("function-local macro_rules stmt call", &local_stmt),
        ("function-local macro_rules brace stmt", &local_brace_stmt),
        (
            "module-level macro_rules called in sibling fn",
            &module_level,
        ),
        ("inner block macro_rules tail call", inner_block_macro),
    ]);

    let admitted_macro = format!(
        "macro_rules! build_kind {{ ($f:expr) => {{ StepKind::WriteTable {{ format: $f, intent: TableWriteIntent::Create, segment_size: 512, stamp: [0; 32], segments: Vec::new() }} }} }}\n\
         fn decide(s: &S) -> StepKind {{ {} build_kind!(s.format) }}",
        admitted_prefix()
    );
    assert_cases_accepted(&[
        (
            "admitted call to macro_rules with WriteTable",
            &admitted_macro,
        ),
        (
            "macro_rules without WriteTable is not a construction macro",
            "macro_rules! note_text { ($x:expr) => { format!(\"note {}\", $x) } }\n\
             fn label(x: u32) -> String { note_text!(x) }",
        ),
    ]);
}

#[test]
fn write_table_variant_use_rename_requires_admission() {
    let module_alias = "use crate::app::decide::StepKind::WriteTable as RenamedTable;\n\
         fn build(format: TableFormat) -> StepKind { RenamedTable { format, intent: TableWriteIntent::Edit, segment_size: 512, stamp: [0x11; 32], segments: Vec::new() } }"
        .to_owned();
    let local_use_alias = "fn build(format: TableFormat) -> StepKind { use crate::app::decide::StepKind::WriteTable as RenamedTable; RenamedTable { format, intent: TableWriteIntent::Edit, segment_size: 512, stamp: [0x11; 32], segments: Vec::new() } }"
        .to_owned();
    let alias_in_vec = "use crate::app::decide::StepKind::WriteTable as RenamedTable;\n\
         fn build(format: TableFormat) -> Vec<StepKind> { vec![RenamedTable { format, intent: TableWriteIntent::Edit, segment_size: 512, stamp: [0x11; 32], segments: Vec::new() }] }"
        .to_owned();
    assert_cases_rejected(&[
        ("module use rename of WriteTable", &module_alias),
        ("block-local use rename of WriteTable", &local_use_alias),
        ("renamed WriteTable inside vec!", &alias_in_vec),
    ]);

    let admitted_alias = "use crate::app::decide::StepKind::WriteTable as RenamedTable;\n\
         fn decide(s: &S) -> StepKind { if let Some(r) = crate::app::decide::admission::table::admit_table_write(&s.table, &s.usage) { return Decision::Refuse(r); } RenamedTable { format: s.format, intent: TableWriteIntent::Create, segment_size: 512, stamp: s.stamp, segments: Vec::new() } }"
        .to_owned();
    assert_cases_accepted(&[("admitted renamed WriteTable literal", &admitted_alias)]);
}

#[test]
fn table_step_and_table_plan_function_values_are_rejected_outside_direct_calls() {
    let let_binding = "fn build(format: TableFormat) -> Step { let f = table_step; f(format, 512, Vec::new(), [0x45; 32]) }".to_owned();
    let let_plan_binding =
        "fn build(s: &S) -> Plan { let f = table_plan; f(s, a(), b()) }".to_owned();
    let aliased_value =
        "use crate::app::decide::command::resize::table::table_step as build_step;\n\
         fn build() { let f = build_step; consume(f); }"
            .to_owned();
    let field_value = "type StepFn = fn(u32, u32) -> Step;\n\
         struct Ops { build: StepFn }\n\
         fn build_ops() -> Ops { Ops { build: table_step } }"
        .to_owned();

    for (label, src) in [
        ("let f = table_step", &let_binding),
        ("let f = table_plan", &let_plan_binding),
        ("aliased table_step value", &aliased_value),
        ("struct field holds table_step", &field_value),
    ] {
        let err = run_gate_check(src).expect_err(label);
        assert!(
            err.contains("表步骤构造辅助只能直接调用且受准入支配，不能作为函数值间接传递"),
            "{label} 错误信息未说明函数值传递禁令：{err}"
        );
    }

    let direct_err =
        run_gate_check("fn build() { table_step(a(), b()); }").expect_err("未准入直调必须被拒绝");
    assert!(direct_err.contains("admit_table_write"), "{direct_err}");
    assert!(
        !direct_err.contains("不能作为函数值间接传递"),
        "直接 callee 不应被重复登记为函数值引用：{direct_err}"
    );

    let admitted_direct = format!(
        "fn decide() -> Step {{ {} table_step(a(), b()) }}",
        admitted_prefix()
    );
    assert_cases_accepted(&[
        (
            "direct helper call after guard is not a value ref",
            &admitted_direct,
        ),
        (
            "local variable named like helper is not a value ref",
            "fn build(existing: fn(u32, u32) -> Step) -> Step { let table_step = existing; table_step(a(), b()) }",
        ),
    ]);
}

#[test]
fn const_initializers_cannot_reference_table_step_constructors() {
    let module_const = "type StepFn = fn(TableFormat, u64) -> Step;\n\
         const TABLE_BUILDER: StepFn = table_step;\n\
         fn build(format: TableFormat) -> Step { TABLE_BUILDER(format, 512) }"
        .to_owned();
    let module_const_alias =
        "use crate::app::decide::command::resize::table::table_step as build_step;\n\
         const TABLE_BUILDER: fn(TableFormat, u64) -> Step = build_step;"
            .to_owned();
    let module_const_plan =
        "const TABLE_PLAN: fn() -> Plan = crate::app::decide::command::edit::table_plan;"
            .to_owned();
    let fn_local_const =
        "fn build() { const TABLE_BUILDER: fn() -> Step = table_step; consume(TABLE_BUILDER); }"
            .to_owned();

    for (label, src) in [
        ("module const = table_step", &module_const),
        ("module const = aliased table_step", &module_const_alias),
        ("module const = path table_plan", &module_const_plan),
        ("function-local const = table_step", &fn_local_const),
    ] {
        let base = Path::new(env!("CARGO_MANIFEST_DIR"));
        let sources = vec![(
            base.join("src/app/decide/command/synthetic_const.rs"),
            src.clone(),
        )];
        let err = audit(&sources, base).expect_err(label);
        let joined = err.join("\n");
        assert!(
            joined.contains("表步骤构造辅助只能直接调用且受准入支配，不能作为函数值间接传递"),
            "{label} 错误信息未说明函数值传递禁令：{joined}"
        );
    }

    let ordinary_const = format!(
        "const LIMIT: u64 = 4096;\n\
         const OTHER_FN: fn() -> u64 = compute_limit;\n\
         fn decide() -> Decision {{ {} let _ = LIMIT; {} Decision::Refuse(todo!()) }}",
        admitted_prefix(),
        table_write_source()
    );
    assert_cases_accepted(&[("ordinary module consts do not trip gate", &ordinary_const)]);
}

#[test]
fn new_decide_policy_exemption_only_covers_the_single_post_guard_construction() {
    let decide_with = |body: String| {
        format!(
            "mod new {{ pub fn decide(snapshot: &NewSnapshot) {{ {} {} }} }}",
            divergence_guard_stmt(),
            body
        )
    };
    let legit = decide_with(format!(
        "let step = Step::new({}, regions); consume(step);",
        write_table_literal_expr()
    ));
    let stats = audit_snippet(&legit).expect("单个后置顶层合法构造应使用豁免通过");
    assert_eq!(stats.exemptions_used, 1);

    let before_guard = format!(
        "mod new {{ pub fn decide(snapshot: &NewSnapshot) {{ let early = table_step(a(), b()); consume(early); {} let step = Step::new({}, regions); consume(step); }} }}",
        divergence_guard_stmt(),
        write_table_literal_expr()
    );
    let unrelated_if = decide_with(format!(
        "if other {{ let extra_kind = {}; consume(extra_kind); }} let step = Step::new({}, regions); consume(step);",
        write_table_literal_expr(),
        write_table_literal_expr()
    ));
    let second_top_level_before = decide_with(format!(
        "let extra = table_step(a(), b()); let step = Step::new({}, regions); consume(extra, step);",
        write_table_literal_expr()
    ));
    let second_top_level_after = decide_with(format!(
        "let step = Step::new({}, regions); let extra = table_step(a(), b()); consume(step, extra);",
        write_table_literal_expr()
    ));
    let match_arm_extra = decide_with(format!(
        "match other {{ _ => {{ let extra = table_step(a(), b()); consume(extra); }} }} let step = Step::new({}, regions); consume(step);",
        write_table_literal_expr()
    ));
    let in_closure_extra = decide_with(format!(
        "let make = || {}; consume(make); let step = Step::new({}, regions); consume(step);",
        write_table_literal_expr(),
        write_table_literal_expr()
    ));

    assert!(
        audit_snippet(&before_guard).is_err(),
        "分歧 if 之前的额外未准入 table_step 不得豁免"
    );
    assert!(
        audit_snippet(&unrelated_if).is_err(),
        "分歧 if 之后无关 if 分支里的 WriteTable 不得豁免"
    );
    assert!(
        audit_snippet(&second_top_level_before).is_err(),
        "豁免 if 之后合法构造点之前的额外顶层构造不得豁免"
    );
    assert!(
        audit_snippet(&second_top_level_after).is_err(),
        "豁免 if 之后合法构造点之后的额外顶层构造不得豁免"
    );
    assert!(
        audit_snippet(&match_arm_extra).is_err(),
        "match 臂内的额外构造不得豁免"
    );
    assert!(
        audit_snippet(&in_closure_extra).is_err(),
        "闭包内的额外构造不得豁免"
    );
}

#[test]
fn production_new_decide_mutations_with_extra_constructions_are_rejected() {
    let base = Path::new(env!("CARGO_MANIFEST_DIR"));
    let path = base.join("src/app/decide/command/new.rs");
    let source = std::fs::read_to_string(&path).expect("读取真实 new.rs");
    let rel_path = base.join("src/app/decide/command/new.rs");
    let clean = vec![(rel_path.clone(), source.clone())];
    let stats = audit(&clean, base).expect("真实 new.rs 原样应通过门禁");
    assert_eq!(stats.exemptions_used, 1);

    let guard_anchor = "    if snapshot.table.divergence_blocker().is_some()\n";
    let after_guard_anchor = "    let recognized = matches!(\n";
    assert!(
        source.contains(guard_anchor),
        "真实 new.rs 分歧守卫锚点漂移"
    );
    assert!(
        source.contains(after_guard_anchor),
        "真实 new.rs 后续语句锚点漂移"
    );

    let early_injection = format!(
        "    if snapshot.target.bytes == 1 {{ let extra = table_step(format, 512, Vec::new(), snapshot.stamp); let _ = extra; }}\n{guard_anchor}"
    );
    let mutated_early = source.replacen(guard_anchor, &early_injection, 1);
    assert!(
        audit(&[(rel_path.clone(), mutated_early)], base).is_err(),
        "真实 new.rs 在分歧 if 前注入额外 table_step 必须报红"
    );

    let branch_injection = format!(
        "    if snapshot.target.bytes == 2 {{ let extra_kind = StepKind::WriteTable {{ format, intent: crate::app::decide::TableWriteIntent::Create, segment_size: 512, stamp: snapshot.stamp, segments: Vec::new() }}; let _ = extra_kind; }}\n{after_guard_anchor}"
    );
    let mutated_branch = source.replacen(after_guard_anchor, &branch_injection, 1);
    assert!(
        audit(&[(rel_path, mutated_branch)], base).is_err(),
        "真实 new.rs 在无关 if 分支注入 WriteTable 必须报红"
    );
}

#[test]
fn trait_default_method_bodies_are_collected_and_checked() {
    let trait_literal = "pub(crate) trait TableBuild {\n\
             fn build_from_trait(&self, format: TableFormat) -> StepKind {\n\
                 StepKind::WriteTable { format, intent: TableWriteIntent::Edit, segment_size: 512, stamp: [0x22; 32], segments: Vec::new() }\n\
             }\n\
         }\n\
         pub(crate) struct PlainBuilder;\n\
         impl TableBuild for PlainBuilder {}\n\
         pub(crate) fn call_trait_build() -> StepKind { PlainBuilder.build_from_trait(TableFormat::Gpt) }"
        .to_owned();
    let trait_helper =
        "trait BuildStep { fn step(&self) -> Step { table_step(a(), b()) } }".to_owned();
    let trait_vec_macro =
        "trait BuildStep { fn steps(&self) -> Vec<Step> { vec![table_step(a(), b())] } }"
            .to_owned();
    let trait_value_ref = "trait BuildStep { fn ctor(&self) -> StepFn { table_step } }".to_owned();
    let trait_named_table_step = "trait BuildStep { fn table_step(&self, format: TableFormat) -> StepKind { StepKind::WriteTable { format, intent: TableWriteIntent::Edit, segment_size: 512, stamp: [0; 32], segments: Vec::new() } } }".to_owned();
    let nested_trait = "mod inner { pub trait Build { fn make(&self) -> StepKind { StepKind::WriteTable { format: todo!(), intent: todo!(), segment_size: 512, stamp: [0; 32], segments: Vec::new() } } } }".to_owned();

    assert_cases_rejected(&[
        ("trait default method WriteTable literal", &trait_literal),
        ("trait default method table_step call", &trait_helper),
        ("trait default method vec![table_step]", &trait_vec_macro),
        ("trait default method function value ref", &trait_value_ref),
        (
            "trait method named table_step is not a pure leaf helper",
            &trait_named_table_step,
        ),
        ("trait nested in inline module", &nested_trait),
    ]);

    let guarded_trait_method_named_precheck = format!(
        "trait Build {{ fn precheck(&self, s: &S) -> Decision {{ if let Some(r) = crate::app::decide::admission::table::admit_table_write(&s.table, &s.usage) {{ return Decision::Refuse(r); }} {} }} }}",
        table_write_source()
    );
    assert_cases_accepted(&[
        (
            "guarded trait default method named precheck is not a free helper",
            &guarded_trait_method_named_precheck,
        ),
        (
            "trait signature without default body has nothing to audit",
            "trait Build { fn build(&self, format: TableFormat) -> StepKind; }",
        ),
    ]);
}

#[test]
fn cross_file_and_forwarding_macro_definitions_are_tracked() {
    let base = Path::new("/audit-base");
    let def_rel = "src/app/decide/command/zz_macro_def.rs";
    let use_rel = "src/app/decide/command/zz_macro_use.rs";
    let def_src = "macro_rules! make_table_kind { ($f:expr) => { crate::app::decide::StepKind::WriteTable { format: $f, intent: crate::app::decide::TableWriteIntent::Edit, segment_size: 512, stamp: [0; 32], segments: Vec::new() } } }\npub(crate) use make_table_kind;\n";

    let cross_call = "use super::zz_macro_def::make_table_kind;\nfn build(format: TableFormat) -> StepKind { make_table_kind!(format) }".to_owned();
    let renamed_cross = "use super::zz_macro_def::make_table_kind as renamed_mk;\nfn build(format: TableFormat) -> StepKind { renamed_mk!(format) }".to_owned();
    for (name, caller_src) in [
        ("cross file macro call", cross_call),
        ("cross file renamed macro use", renamed_cross),
    ] {
        let sources = vec![
            (base.join(def_rel), def_src.to_owned()),
            (base.join(use_rel), caller_src),
        ];
        assert!(audit(&sources, base).is_err(), "{name} 必须被门禁拒绝");
    }

    assert_cases_rejected(&[
        (
            "pub(crate) use macro rename alias",
            "macro_rules! make_wt { ($f:expr) => { StepKind::WriteTable { format: $f, intent: TableWriteIntent::Edit, segment_size: 512, stamp: [0; 32], segments: Vec::new() } } }\npub(crate) use make_wt as renamed_mk;\nfn build(f: TableFormat) -> StepKind { renamed_mk!(f) }",
        ),
        (
            "two hop macro forwarding",
            "macro_rules! inner_mk { ($f:expr) => { StepKind::WriteTable { format: $f, intent: TableWriteIntent::Edit, segment_size: 512, stamp: [0; 32], segments: Vec::new() } } }\nmacro_rules! outer_mk { ($f:expr) => { inner_mk!($f) } }\nfn build(f: TableFormat) -> StepKind { outer_mk!(f) }",
        ),
        (
            "empty token two hop macro forwarding",
            "macro_rules! inner0 { () => { StepKind::WriteTable { format: TableFormat::Gpt, intent: TableWriteIntent::Edit, segment_size: 512, stamp: [0; 32], segments: Vec::new() } } }\nmacro_rules! outer0 { () => { inner0!() } }\nfn build() -> StepKind { outer0!() }",
        ),
    ]);

    assert_cases_accepted(&[(
        "two hop forwarding macro inside admitted guard",
        &format!(
            "macro_rules! inner_mk {{ ($f:expr) => {{ StepKind::WriteTable {{ format: $f, intent: TableWriteIntent::Create, segment_size: 512, stamp: [0; 32], segments: Vec::new() }} }} }}\nmacro_rules! outer_mk {{ ($f:expr) => {{ inner_mk!($f) }} }}\nfn decide(s: &S) -> StepKind {{ {} outer_mk!(s.format) }}",
            admitted_prefix()
        ),
    )]);
}

#[test]
fn trait_default_associated_const_cannot_construct_table_step() {
    assert_cases_rejected(&[(
        "trait default associated const with WriteTable literal",
        "trait Holder { const DEFAULT_KIND: StepKind = StepKind::WriteTable { format: TableFormat::Gpt, intent: TableWriteIntent::Edit, segment_size: 512, stamp: [0; 32], segments: Vec::new() }; }",
    )]);
    assert_cases_accepted(&[(
        "ordinary non-table trait associated const",
        "trait Holder { const SECTOR: u64 = 512; }",
    )]);
}

#[test]
fn two_hop_module_use_alias_chain_resolves_to_write_table() {
    let snippet = "mod inner_src { pub(crate) use crate::app::decide::StepKind::WriteTable as FirstStageAlias; }\nuse self::inner_src::FirstStageAlias as SecondStageAlias;\nfn build(f: TableFormat) -> StepKind { SecondStageAlias { format: f, intent: TableWriteIntent::Edit, segment_size: 512, stamp: [0; 32], segments: Vec::new() } }";
    assert_cases_rejected(&[("two hop use rename chain", snippet)]);

    let direct_two_hop_super = "mod inner_src { pub(crate) use super::StepKind::WriteTable as FirstStageAlias; }\nuse self::inner_src::FirstStageAlias as SecondStageAlias;\nfn build(f: TableFormat) -> StepKind { SecondStageAlias { format: f, intent: TableWriteIntent::Edit, segment_size: 512, stamp: [0; 32], segments: Vec::new() } }";
    assert_cases_rejected(&[("super relative two hop use chain", direct_two_hop_super)]);
}

#[test]
fn macro_alias_of_macro_alias_chain_is_tracked() {
    assert_cases_rejected(&[(
        "pub(crate) use alias to alias",
        "macro_rules! m0 { ($f:expr) => { StepKind::WriteTable { format: $f, intent: TableWriteIntent::Edit, segment_size: 512, stamp: [0; 32], segments: Vec::new() } } }\npub(crate) use m0 as a1;\npub(crate) use a1 as a2;\nfn build(f: TableFormat) -> StepKind { a2!(f) }",
    )]);
}

#[test]
fn function_block_macro_use_alias_is_resolved() {
    let snippet = "macro_rules! make_table_kind { ($f:expr) => { crate::app::decide::StepKind::WriteTable { format: $f, intent: crate::app::decide::TableWriteIntent::Edit, segment_size: 512, stamp: [0; 32], segments: Vec::new() } } }\npub(crate) use make_table_kind;\nfn build(format: TableFormat) -> StepKind { use self::make_table_kind as local_mk; local_mk!(format) }";
    assert_cases_rejected(&[("block local macro use alias", snippet)]);
}

#[test]
fn block_local_second_hop_write_table_alias_is_chased() {
    let snippet = "mod inner_src { pub(crate) use crate::app::decide::StepKind::WriteTable as FirstStageAlias; }\nfn build_two_hop(f: TableFormat) -> StepKind { use self::inner_src::FirstStageAlias as SecondStageAlias; SecondStageAlias { format: f, intent: TableWriteIntent::Edit, segment_size: 512, stamp: [0; 32], segments: Vec::new() } }";
    assert_cases_rejected(&[("block local second hop WriteTable alias", snippet)]);
}

#[test]
fn block_local_second_hop_step_helper_alias_is_chased() {
    let snippet = "mod inner_src { pub(crate) use super::table_plan as InnerStepPlan; }\nfn build_step(s: &S) -> Step { use self::inner_src::InnerStepPlan as OuterStepPlan; OuterStepPlan(s) }";
    assert_cases_rejected(&[("block local second hop table_plan alias", snippet)]);
}

#[test]
fn bare_use_rebind_chain_in_same_block_is_chased() {
    let snippet = "fn build_bare_pair(f: TableFormat) -> StepKind { use crate::app::decide::StepKind::WriteTable as A; use A as B; B { format: f, intent: TableWriteIntent::Edit, segment_size: 512, stamp: [0; 32], segments: Vec::new() } }";
    assert_cases_rejected(&[("bare same-block A then B alias chain", snippet)]);
}
