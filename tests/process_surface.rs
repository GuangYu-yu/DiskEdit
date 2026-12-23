//! 进程面静态核对：唯一外部进程启动入口、来宾生命周期回收与结构化 argv。
//!
//! 这些行为属于操作系统进程语义：谁可以创建/启动外部子进程、父进程死亡信号何时
//! 送达、先 kill 还是先 wait、参数是否经过 shell 分词，Rust 类型表达不了，其余类型化
//! 测试也覆盖不到；这里按 `syn` AST（纯 AST 剔除测试项）做核对并带合成负例自测。

use std::collections::BTreeMap;
use std::path::Path;

use syn::visit::Visit;

use support::process_command::{Binding, CommandNewVisitor, scope_bindings};
use support::production_ast::production_ast;

mod support;

fn read(path: &Path) -> String {
    std::fs::read_to_string(path)
        .unwrap_or_else(|error| panic!("读 {} 失败: {error}", path.display()))
}

#[derive(Default)]
struct CallNames {
    names: Vec<String>,
}

impl<'ast> Visit<'ast> for CallNames {
    fn visit_expr_call(&mut self, call: &'ast syn::ExprCall) {
        if let syn::Expr::Path(path) = &*call.func
            && let Some(last) = path.path.segments.last()
        {
            self.names.push(last.ident.to_string());
        }
        syn::visit::visit_expr_call(self, call);
    }

    fn visit_expr_method_call(&mut self, call: &'ast syn::ExprMethodCall) {
        self.names.push(call.method.to_string());
        syn::visit::visit_expr_method_call(self, call);
    }
}

fn block_call_names(block: &syn::Block) -> Vec<String> {
    let mut visitor = CallNames::default();
    visitor.visit_block(block);
    visitor.names
}

fn method_calls(file: &syn::File, ty: &str, method: &str) -> Vec<String> {
    let mut names = Vec::new();
    for item in &file.items {
        let syn::Item::Impl(item) = item else {
            continue;
        };
        let syn::Type::Path(self_ty) = &*item.self_ty else {
            continue;
        };
        if !self_ty
            .path
            .segments
            .last()
            .is_some_and(|segment| segment.ident == ty)
        {
            continue;
        }
        for member in &item.items {
            let syn::ImplItem::Fn(function) = member else {
                continue;
            };
            if function.sig.ident != method {
                continue;
            }
            names.extend(block_call_names(&function.block));
        }
    }
    names
}

/// `Guest` 的 `Drop` 实现个数与 `drop` 方法体调用的名字。
fn guest_drop_calls(file: &syn::File) -> (usize, Vec<String>) {
    let mut count = 0usize;
    let mut calls = Vec::new();
    for item in &file.items {
        let syn::Item::Impl(item) = item else {
            continue;
        };
        let Some((_, trait_path, _)) = &item.trait_ else {
            continue;
        };
        if !trait_path
            .segments
            .last()
            .is_some_and(|segment| segment.ident == "Drop")
        {
            continue;
        }
        let is_guest = if let syn::Type::Path(ty) = &*item.self_ty {
            ty.path
                .segments
                .last()
                .is_some_and(|segment| segment.ident == "Guest")
        } else {
            false
        };
        if !is_guest {
            continue;
        }
        count += 1;
        for member in &item.items {
            if let syn::ImplItem::Fn(function) = member
                && function.sig.ident == "drop"
            {
                calls.extend(block_call_names(&function.block));
            }
        }
    }
    (count, calls)
}

/// `kill_process_group` 内的 `(libc::kill 次数, 是否含 libc::kill(-pid, libc::SIGKILL), 是否含 .kill())`。
fn kill_group_facts(file: &syn::File) -> (usize, bool, bool) {
    #[derive(Default)]
    struct Facts {
        libc_kills: usize,
        sigkill_group: bool,
        direct_kill: bool,
    }
    impl<'ast> Visit<'ast> for Facts {
        fn visit_expr_call(&mut self, call: &'ast syn::ExprCall) {
            if let syn::Expr::Path(path) = &*call.func {
                let segments: Vec<String> = path
                    .path
                    .segments
                    .iter()
                    .map(|seg| seg.ident.to_string())
                    .collect();
                if segments.len() >= 2
                    && segments[segments.len() - 2] == "libc"
                    && segments.last().is_some_and(|s| s == "kill")
                {
                    self.libc_kills += 1;
                    if call.args.len() == 2 {
                        let neg_pid = matches!(
                            call.args.first(),
                            Some(syn::Expr::Unary(unary))
                                if matches!(unary.op, syn::UnOp::Neg(_))
                                    && matches!(
                                        &*unary.expr,
                                        syn::Expr::Path(p)
                                            if p.path.segments.len() == 1
                                                && p.path.segments[0].ident == "pid"
                                    )
                        );
                        let sigkill = matches!(
                            call.args.get(1),
                            Some(syn::Expr::Path(p))
                                if p.path.segments.len() >= 2
                                    && p.path.segments[p.path.segments.len() - 2].ident == "libc"
                                    && p.path.segments.last().is_some_and(|s| s.ident == "SIGKILL")
                        );
                        if neg_pid && sigkill {
                            self.sigkill_group = true;
                        }
                    }
                }
            }
            syn::visit::visit_expr_call(self, call);
        }

        fn visit_expr_method_call(&mut self, call: &'ast syn::ExprMethodCall) {
            if call.method == "kill" {
                self.direct_kill = true;
            }
            syn::visit::visit_expr_method_call(self, call);
        }
    }

    let mut facts = Facts::default();
    for item in &file.items {
        if let syn::Item::Fn(function) = item
            && function.sig.ident == "kill_process_group"
        {
            facts.visit_block(&function.block);
        }
    }
    (facts.libc_kills, facts.sigkill_group, facts.direct_kill)
}

/// 非测试 AST 里的 `(try_wait 方法数, 无界 .wait() 方法数, 宽限常量引用数)`。
fn guest_reap_facts(file: &syn::File) -> (usize, usize, usize) {
    #[derive(Default)]
    struct Facts {
        try_wait: usize,
        wait: usize,
        grace: usize,
    }
    impl<'ast> Visit<'ast> for Facts {
        fn visit_expr_method_call(&mut self, call: &'ast syn::ExprMethodCall) {
            if call.method == "try_wait" {
                self.try_wait += 1;
            } else if call.method == "wait" {
                self.wait += 1;
            }
            syn::visit::visit_expr_method_call(self, call);
        }

        fn visit_expr_path(&mut self, expr: &'ast syn::ExprPath) {
            if let Some(last) = expr.path.segments.last()
                && (last.ident == "KILL_GRACE" || last.ident == "REAP_GRACE")
            {
                self.grace += 1;
            }
            syn::visit::visit_expr_path(self, expr);
        }
    }
    let mut facts = Facts::default();
    facts.visit_file(file);
    (facts.try_wait, facts.wait, facts.grace)
}

fn collect_macro_strings(
    input: syn::parse::ParseStream<'_>,
    out: &mut Vec<String>,
) -> syn::Result<()> {
    while !input.is_empty() {
        if input.peek(syn::LitStr) {
            let lit: syn::LitStr = input.parse()?;
            out.push(lit.value());
        } else if input.peek(syn::token::Paren) {
            let content;
            syn::parenthesized!(content in input);
            collect_macro_strings(&content, out)?;
        } else if input.peek(syn::token::Bracket) {
            let content;
            syn::bracketed!(content in input);
            collect_macro_strings(&content, out)?;
        } else if input.peek(syn::token::Brace) {
            let content;
            syn::braced!(content in input);
            collect_macro_strings(&content, out)?;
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

/// 顶层自由函数 `arguments` 的个数与其函数体里的字符串字面量值。
fn qemu_argument_strings(file: &syn::File) -> (usize, Vec<String>) {
    #[derive(Default)]
    struct Literals {
        values: Vec<String>,
    }
    impl<'ast> Visit<'ast> for Literals {
        fn visit_lit_str(&mut self, lit: &'ast syn::LitStr) {
            self.values.push(lit.value());
            syn::visit::visit_lit_str(self, lit);
        }

        fn visit_expr_macro(&mut self, expr: &'ast syn::ExprMacro) {
            // vec![...] / format!(...) 宏体内的参数不在外层 AST 节点里，但 token 流
            // 已无注释；按 ParseStream 递归 token 组取出字符串字面量（注释无法混入）。
            let tokens = expr.mac.tokens.clone();
            let collected: syn::Result<Vec<String>> = syn::parse::Parser::parse2(
                |input: syn::parse::ParseStream<'_>| {
                    let mut out = Vec::new();
                    collect_macro_strings(input, &mut out)?;
                    Ok(out)
                },
                tokens,
            );
            match collected {
                Ok(mut found) => self.values.append(&mut found),
                Err(error) => panic!("宏参数 token 遍历失败：{error}"),
            }
            syn::visit::visit_expr_macro(self, expr);
        }
    }
    let mut count = 0usize;
    let mut strings = Vec::new();
    for item in &file.items {
        if let syn::Item::Fn(function) = item
            && function.sig.ident == "arguments"
        {
            count += 1;
            let mut literals = Literals::default();
            literals.visit_block(&function.block);
            strings.extend(literals.values);
        }
    }
    (count, strings)
}

fn argument_issues(strings: &[String]) -> Vec<String> {
    let mut issues = Vec::new();
    if !strings.iter().any(|s| s == "-nodefaults") {
        issues.push("arguments 缺少 -nodefaults".to_owned());
    }
    for forbidden in ["-netdev", "-nic", "virtio-net", "e1000", "-net "] {
        if strings.iter().any(|s| s.starts_with(forbidden)) {
            issues.push(format!("arguments 含网络参数 {forbidden}"));
        }
    }
    issues
}

/// 来宾随父进程死亡被信号带走；句柄销毁时先终止再回收，不留下孤儿进程。
#[test]
fn guest_is_reaped_on_drop_and_bound_to_parent_death() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/platform/linux/carrier");
    let text = read(&root.join("qemu.rs"));
    let ast = production_ast(&text);

    // 父进程退出时内核给来宾发 SIGKILL：prctl 的两项参数必须在 AST 常量里。
    struct ConstNames {
        pdeathsig: bool,
        sigkill: bool,
    }
    impl<'ast> Visit<'ast> for ConstNames {
        fn visit_expr_path(&mut self, expr: &'ast syn::ExprPath) {
            for seg in &expr.path.segments {
                if seg.ident == "PR_SET_PDEATHSIG" {
                    self.pdeathsig = true;
                }
                if seg.ident == "SIGKILL" {
                    self.sigkill = true;
                }
            }
            syn::visit::visit_expr_path(self, expr);
        }
    }
    let mut cn = ConstNames {
        pdeathsig: false,
        sigkill: false,
    };
    cn.visit_file(&ast);
    let has_pdeathsig = cn.pdeathsig;
    let has_sigkill_const = cn.sigkill;
    assert!(has_pdeathsig, "来宾必须绑定父进程死亡信号");
    assert!(has_sigkill_const, "死亡信号必须是 SIGKILL");

    // terminate 委托进程组终止 helper，然后才 wait；顺序按 AST 调用顺序比较。
    let terminate = method_calls(&ast, "Guest", "terminate");
    assert!(
        !terminate.is_empty(),
        "Guest::terminate 在生产 AST 中应存在"
    );
    let kill = terminate
        .iter()
        .position(|call| call == "kill_process_group")
        .unwrap_or_else(|| panic!("terminate 必须调用进程组终止 helper：{terminate:?}"));
    let wait = terminate
        .iter()
        .position(|call| call == "wait_bounded")
        .unwrap_or_else(|| panic!("terminate 必须有界回收子进程：{terminate:?}"));
    assert!(kill < wait, "必须先终止再回收，不能先 wait 挂起");
    assert!(
        !terminate.iter().any(|call| call == "wait"),
        "terminate 不得退化为无界 wait：{terminate:?}"
    );

    let (libc_kills, sigkill_group, direct_kill) = kill_group_facts(&ast);
    assert!(
        libc_kills >= 2,
        "helper 必须多次 libc::kill（组信号 + 兜底）：{libc_kills}"
    );
    assert!(
        sigkill_group,
        "必须向本次 spawn 子进程所在进程组发 SIGKILL（-pid）"
    );
    assert!(direct_kill, "helper 还必须在后段对直接子进程 kill 兜底");

    let (drop_count, drop_calls) = guest_drop_calls(&ast);
    assert_eq!(drop_count, 1, "Guest 必须恰好有一个 Drop 实现");
    assert!(
        drop_calls.iter().any(|call| call == "terminate"),
        "Drop::drop 必须调用 terminate：{drop_calls:?}"
    );
}

/// 来宾回收必须有界：SIGKILL 之后也不能无限 wait 挂住宿主或留下孤儿进程。
#[test]
fn guest_termination_reaps_within_a_deadline() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/platform/linux/carrier");
    let text = read(&root.join("qemu.rs"));
    let ast = production_ast(&text);
    let (try_wait, unbounded_wait, grace_refs) = guest_reap_facts(&ast);
    assert_eq!(unbounded_wait, 0, "终止来宾不得调用无界 .wait()");
    assert!(try_wait >= 1, "回收来宾必须用 try_wait 轮询并设截止时间");
    assert!(grace_refs >= 1, "回收来宾必须引用明确的宽限常量");

    // 在真实源码上做代码调用变异：把一处 .try_wait() 改成 .wait() 必须被同一检查判出。
    let mutated = text.replacen(".try_wait()", ".wait()", 1);
    let (m_try, m_wait, _) = guest_reap_facts(&production_ast(&mutated));
    assert_eq!(m_try, try_wait - 1, "变异减少一次 try_wait");
    assert_eq!(m_wait, unbounded_wait + 1, "变异多一次无界 wait 必须被捕获");
}

#[test]
fn the_carrier_never_attaches_a_network_device() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/platform/linux/carrier");
    let text = read(&root.join("qemu.rs"));
    let ast = production_ast(&text);
    let (fn_count, strings) = qemu_argument_strings(&ast);
    assert_eq!(fn_count, 1, "qemu.rs 必须恰好有一个顶层 arguments 函数");
    assert!(
        strings.len() >= 15,
        "arguments 字符串字面量扫描命中下限：{}",
        strings.len()
    );
    let issues = argument_issues(&strings);
    assert!(issues.is_empty(), "{issues:?}: {strings:?}");

    // 变异：把 -nodefaults 换成 -netdev，或把网络字符串放进 #[cfg(test)] 模块验证 AST 过滤。
    let mutated = text.replacen("\"-nodefaults\"", "\"-netdev\"", 1);
    let (_, m_strings) = qemu_argument_strings(&production_ast(&mutated));
    assert!(
        !argument_issues(&m_strings).is_empty(),
        "去掉 -nodefaults 并加 -netdev 的变异必须被拒绝"
    );
    let with_test_network = format!(
        "{text}\n#[cfg(test)]\nmod extra_test_flags {{ fn flags() -> &'static str {{ \"-netdev\" }} }}\n"
    );
    let (_, t_strings) = qemu_argument_strings(&production_ast(&with_test_network));
    assert!(
        argument_issues(&t_strings).is_empty(),
        "测试模块里的字符串不得混入生产 arguments"
    );

    support::evidence::record(&support::evidence::Run {
        gate: "ci",
        anchors: &["tests/process_surface.rs::the_carrier_never_attaches_a_network_device"],
        executor: "cargo-test",
        acceleration: "none",
        passed: 1,
        failed: 0,
        skipped: 0,
        not_applicable: None,
        no_network: true,
    });
}

fn shell_invocation_hits(file: &syn::File) -> Vec<String> {
    #[derive(Default)]
    struct Hits {
        items: Vec<String>,
    }
    impl<'ast> Visit<'ast> for Hits {
        fn visit_lit_str(&mut self, lit: &'ast syn::LitStr) {
            let value = lit.value();
            if matches!(
                value.as_str(),
                "/bin/sh" | "/bin/bash" | "cmd.exe" | "bash" | "sh"
            ) {
                self.items.push(format!("shell 字符串字面量 {value}"));
            }
            syn::visit::visit_lit_str(self, lit);
        }

        fn visit_expr_method_call(&mut self, call: &'ast syn::ExprMethodCall) {
            if call.method == "shell" {
                self.items.push(".shell(...) 方法调用".to_owned());
            }
            syn::visit::visit_expr_method_call(self, call);
        }
    }
    let mut hits = Hits::default();
    hits.visit_file(file);
    hits.items
}

/// 外部命令一律结构化 argv：不经过 shell，参数不拼进一条命令串。
#[test]
fn platform_commands_never_go_through_a_shell() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/platform");
    let files =
        support::collect_paths(&[root], &support::WalkOptions::rust_paths()).expect("源码遍历失败");
    assert!(files.len() >= 25, "平台源码扫描文件数下限：{}", files.len());
    let mut scanned = 0usize;
    for file in files {
        if support::is_cfg_test_module(&file) {
            continue;
        }
        scanned += 1;
        let text = read(&file);
        let hits = shell_invocation_hits(&production_ast(&text));
        assert!(
            hits.is_empty(),
            "{} 出现了 shell 入口 {hits:?}；外部命令必须用结构化 argv",
            file.display()
        );
    }
    assert!(scanned >= 25, "平台生产源码 AST 文件数下限：{scanned}");

    let synthetic = concat!(
        "fn bad(c: &mut std::process::Command) { let _ = c.shell ( \"-c\" ); let _ = \"/bin/sh\"; }\n",
        "#[cfg(test)]\n",
        "mod t { fn t(c: &mut std::process::Command) { c.shell(\"x\"); } }\n",
    );
    assert_eq!(shell_invocation_hits(&production_ast(synthetic)).len(), 2);
    let comment_only = "// c.shell(\"x\"); let s = \"/bin/sh\";\nfn ok() {}\n";
    assert!(shell_invocation_hits(&production_ast(comment_only)).is_empty());
}

#[test]
fn qemu_ast_lifecycle_checks_reject_synthetic_mutations() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/platform/linux/carrier");
    let text = read(&root.join("qemu.rs"));
    let mutated_sigkill = text.replacen(
        "libc::kill(-pid, libc::SIGKILL)",
        "libc::kill(pid, libc::SIGKILL)",
        1,
    );
    let (_, sigkill_group, _) = kill_group_facts(&production_ast(&mutated_sigkill));
    assert!(
        !sigkill_group,
        "去掉 -pid 的变异必须被识别为未向进程组发信号"
    );

    let bad_drop = "impl Drop for Guest { fn drop(&mut self) {} }";
    let bad_ast = production_ast(bad_drop);
    let (count, calls) = guest_drop_calls(&bad_ast);
    assert_eq!(count, 1);
    assert!(!calls.iter().any(|c| c == "terminate"));
}

/// 允许包含 `Command::new` 与 `.spawn(` 的精确文件 + 函数标签清单；不做整文件豁免。
const ALLOWED_LAUNCHERS: &[(&str, &str, &str)] = &[
    (
        "src/platform/linux/tools.rs",
        "ProcessLauncher::spawn_guest",
        "载体来宾子进程的唯一启动点：统一设置进程组、父死亡信号、继承描述符并 spawn。",
    ),
    (
        "src/platform/linux/tools.rs",
        "ProcessLauncher::run",
        "外部工具子进程的唯一启动点：统一带超时、杀进程组、管道读取与有界回收收尾地 spawn。",
    ),
];

#[derive(Debug)]
struct LauncherScan {
    files_scanned: usize,
    total_hits: usize,
    violations: Vec<String>,
    exemption_hits: Vec<usize>,
}

#[derive(Default)]
struct SpawnCounter {
    count: usize,
}

impl<'ast> Visit<'ast> for SpawnCounter {
    fn visit_expr_method_call(&mut self, call: &'ast syn::ExprMethodCall) {
        if call.method == "spawn" {
            self.count += 1;
        }
        syn::visit::visit_expr_method_call(self, call);
    }
}

fn impl_type_name(ty: &syn::Type) -> String {
    if let syn::Type::Path(path) = ty
        && let Some(last) = path.path.segments.last()
    {
        return last.ident.to_string();
    }
    "anonymous".to_owned()
}

fn check_launcher_block(
    block: &syn::Block,
    label: &str,
    module_bindings: &BTreeMap<String, Binding>,
    relative: &str,
    scan: &mut LauncherScan,
) {
    let mut ctor = CommandNewVisitor::new(module_bindings.clone());
    ctor.visit_block(block);
    let mut spawns = SpawnCounter::default();
    spawns.visit_block(block);
    if ctor.count > 0 || spawns.count > 0 {
        scan.total_hits += ctor.count + spawns.count;
        let exempt = ALLOWED_LAUNCHERS
            .iter()
            .position(|(file, function, _)| *file == relative && *function == label);
        match exempt {
            Some(index) => {
                scan.exemption_hits[index] += 1;
                if ctor.count != 1 || spawns.count != 1 {
                    scan.violations.push(format!(
                        "{relative}: 豁免函数 {label} 预期各 1 处 Command::new / .spawn()，实际 {} / {}",
                        ctor.count, spawns.count
                    ));
                }
            }
            None => {
                scan.violations.push(format!(
                    "{relative}: 非豁免函数 {label} 调用 Command::new {} 处、.spawn() {} 处",
                    ctor.count, spawns.count
                ));
            }
        }
    }

    // 嵌套 item（含 fn 内部再声明的 fn）作为独立函数再查一遍，标签带父前缀。
    let nested: Vec<&syn::Item> = block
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
    walk_launcher_items(
        &nested,
        &format!("{label}::"),
        module_bindings,
        relative,
        scan,
    );
}

fn walk_launcher_items(
    items: &[&syn::Item],
    free_prefix: &str,
    parent_bindings: &BTreeMap<String, Binding>,
    relative: &str,
    scan: &mut LauncherScan,
) {
    let module_bindings = scope_bindings(parent_bindings, items);
    for item in items {
        if let syn::Item::Fn(function) = item {
            let label = format!("{free_prefix}{}", function.sig.ident);
            check_launcher_block(&function.block, &label, &module_bindings, relative, scan);
        } else if let syn::Item::Impl(implementation) = item {
            let ty = impl_type_name(&implementation.self_ty);
            for member in &implementation.items {
                if let syn::ImplItem::Fn(function) = member {
                    let label = format!("{ty}::{}", function.sig.ident);
                    check_launcher_block(&function.block, &label, &module_bindings, relative, scan);
                }
            }
        } else if let syn::Item::Trait(tr) = item {
            for member in &tr.items {
                if let syn::TraitItem::Fn(function) = member
                    && let Some(default) = &function.default
                {
                    let label = format!("{}::{}", tr.ident, function.sig.ident);
                    check_launcher_block(default, &label, &module_bindings, relative, scan);
                }
            }
        } else if let syn::Item::Mod(module) = item
            && let Some((_, children)) = &module.content
        {
            let refs: Vec<&syn::Item> = children.iter().collect();
            walk_launcher_items(&refs, "", &module_bindings, relative, scan);
        }
    }
}

/// 扫描 `(仓库相对路径, 源码)` 列表里的外部进程启动点。
fn scan_process_launchers(files: &[(String, String)]) -> LauncherScan {
    let mut scan = LauncherScan {
        files_scanned: 0,
        total_hits: 0,
        violations: Vec::new(),
        exemption_hits: vec![0; ALLOWED_LAUNCHERS.len()],
    };
    for (relative, source) in files {
        let normalized = relative.replace('\\', "/");
        if Path::new(&normalized)
            .components()
            .any(|component| component.as_os_str() == "tests")
        {
            continue;
        }
        let manifest = Path::new(env!("CARGO_MANIFEST_DIR"));
        if support::is_cfg_test_module(&manifest.join(&normalized)) {
            continue;
        }
        // production_ast 对整文件 syn::parse_file 后按 AST 剔除 #[cfg(test)] 项/模块/方法；
        // 绝不使用 split("#[cfg(test)]") 截断文件，因此测试项之后的生产函数仍被扫描。
        let ast = production_ast(source);
        scan.files_scanned += 1;
        let refs: Vec<&syn::Item> = ast.items.iter().collect();
        walk_launcher_items(&refs, "", &BTreeMap::new(), &normalized, &mut scan);
    }
    scan
}

#[test]
fn launcher_gate_catches_commands_under_non_test_cfg() {
    let synthetic = concat!(
        "use std::process::Command;\n",
        "#[cfg(not(test))]\n",
        "fn prod_a() { let _ = Command::new(\"a\").spawn(); }\n",
        "#[cfg(any(test, feature = \"x\"))]\n",
        "fn prod_b() { let _ = Command::new(\"b\"); }\n",
        "#[cfg(all(test, feature = \"x\"))]\n",
        "fn test_only_c() { let _ = Command::new(\"c\"); }\n",
    );
    let scan = scan_process_launchers(&[("src/lib.rs".to_owned(), synthetic.to_owned())]);
    assert_eq!(
        scan.total_hits, 3,
        "cfg(not(test)) 与 cfg(any(test, feature)) 的启动调用都必须计入：{scan:?}"
    );
    assert_eq!(
        scan.violations.len(),
        2,
        "两个非豁免函数都必须被判违规，all(test, feature) 纯测试函数剔除：{scan:?}"
    );
}

/// 生产外部进程只能经 ProcessLauncher 的唯一启动函数创建并 spawn。
#[test]
fn production_external_process_starts_only_in_registered_launcher_functions() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let paths = support::collect_paths(&[root.join("src")], &support::WalkOptions::rust_paths())
        .expect("src 源码遍历失败");
    let files: Vec<(String, String)> = paths
        .into_iter()
        .map(|path| {
            let relative = path
                .strip_prefix(root)
                .expect("src 文件位于仓库根下")
                .to_string_lossy()
                .replace('\\', "/");
            let text = read(&path);
            (relative, text)
        })
        .collect();
    assert!(files.len() >= 90, "src 下源码文件总数下限：{}", files.len());

    let scan = scan_process_launchers(&files);
    assert!(
        scan.violations.is_empty(),
        "外部进程启动点越出 ProcessLauncher 唯一入口：\n{}",
        scan.violations.join("\n")
    );
    assert!(
        scan.files_scanned >= 90,
        "实际扫描的生产文件数不得低于下限：{}",
        scan.files_scanned
    );
    assert_eq!(
        scan.exemption_hits,
        vec![1; ALLOWED_LAUNCHERS.len()],
        "每个精确豁免函数都必须恰好命中一次（改名或删除即变红）"
    );
    assert!(
        scan.total_hits >= 4,
        "生产 Command::new 与 .spawn() 总命中数下限：{}",
        scan.total_hits
    );
    for (_, function, reason) in ALLOWED_LAUNCHERS {
        assert!(
            !function.is_empty() && reason.trim().len() >= 10,
            "豁免项必须有明确理由"
        );
    }
}

#[test]
fn process_launcher_gate_rejects_alias_whitespace_non_exempt_and_test_split_bypasses() {
    // 1. 别名导入 + .spawn 组合：非豁免函数同时被识别为构造与启动。
    let alias = [(
        "src/app/rogue.rs".to_owned(),
        concat!(
            "use std::process::Command as C;\n",
            "pub fn evil() { let mut c = C::new(\"x\"); c.spawn(); }\n"
        )
        .to_owned(),
    )];
    let scan = scan_process_launchers(&alias);
    assert_eq!(
        scan.total_hits, 2,
        "别名 Command::new 与 .spawn() 各算一处命中"
    );
    assert!(!scan.violations.is_empty());

    // 2. 注释与空白插入的别名/路径：字面子串门会漏，AST 门必抓。
    let spaced = [(
        "src/app/rogue2.rs".to_owned(),
        concat!(
            "use std::process::Command as Weird;\n",
            "pub fn evil() { Weird /*a*/ :: /*b*/ new(\"x\"); }\n",
            "pub fn evil2(c: &mut std::process::Command) { c\n.\nspawn (\n); }\n",
            "pub fn qself_evil() { let _ = <std::process::Command>::new(\"y\"); }\n"
        )
        .to_owned(),
    )];
    let scan = scan_process_launchers(&spaced);
    assert_eq!(
        scan.total_hits, 3,
        "带注释/换行/.spawn 换行的三种形态全部命中"
    );
    assert_eq!(scan.violations.len(), 3);

    // 3. 豁免文件里的非豁免函数不能借整文件豁免混进去；豁免函数多插一处启动也拒绝。
    let non_exempt_in_tools = [(
        "src/platform/linux/tools.rs".to_owned(),
        concat!(
            "use std::process::Command;\n",
            "impl ProcessLauncher {\n",
            "    fn helper(&self) { let _ = Command::new(\"rogue\"); }\n",
            "}\n"
        )
        .to_owned(),
    )];
    assert!(
        !scan_process_launchers(&non_exempt_in_tools)
            .violations
            .is_empty()
    );

    // 4. 非测试过滤不能用 split("#[cfg(test)]")：中间内联测试模块或 #[cfg(test)] 函数之后
    //    的生产函数必须仍被扫描，测试模块内部命中不计入。
    let test_in_middle = [(
        "src/app/procfs_like.rs".to_owned(),
        concat!(
            "pub fn before() {}\n",
            "#[cfg(test)]\n",
            "mod tests { use std::process::Command; fn t() { Command::new(\"test\"); } }\n",
            "pub fn after_tests() { let _ = std::process::Command::new(\"prod\"); }\n",
        )
        .to_owned(),
    )];
    let scan = scan_process_launchers(&test_in_middle);
    assert_eq!(
        scan.total_hits, 1,
        "只应统计测试项之后的 1 处生产 Command::new"
    );
    assert_eq!(scan.violations.len(), 1);
    assert!(
        scan.violations[0].contains("after_tests"),
        "{:?}",
        scan.violations
    );

    let test_fn_in_middle = [(
        "src/app/fn_between.rs".to_owned(),
        concat!(
            "#[cfg(test)]\n",
            "pub(crate) fn test_helper() { let _ = std::process::Command::new(\"t\"); }\n",
            "pub fn production_tail() { let _ = std::process::Command::new(\"p\"); }\n",
        )
        .to_owned(),
    )];
    let scan = scan_process_launchers(&test_fn_in_middle);
    assert_eq!(scan.total_hits, 1);
    assert_eq!(scan.violations.len(), 1);

    // 5. 完整合法豁免形状：两个精确函数各 1 构造 + 1 启动，全部放行且豁免命中各 1。
    let clean_tools = [(
        "src/platform/linux/tools.rs".to_owned(),
        concat!(
            "struct ProcessLauncher;\n",
            "impl ProcessLauncher {\n",
            "    fn spawn_guest(&self) { let mut c = std::process::Command::new(\"qemu\"); c.spawn(); }\n",
            "    fn run(&self) { let mut c = std::process::Command::new(\"ls\"); c.spawn(); }\n",
            "}\n"
        )
        .to_owned(),
    )];
    let clean_scan = scan_process_launchers(&clean_tools);
    assert!(
        clean_scan.violations.is_empty(),
        "{:?}",
        clean_scan.violations
    );
    assert_eq!(clean_scan.exemption_hits, vec![1, 1]);
    assert_eq!(clean_scan.total_hits, 4);

    // 6. 豁免函数内额外插入一次 Command::new 也不能借豁免绕过。
    let tainted_tools = [(
        "src/platform/linux/tools.rs".to_owned(),
        concat!(
            "struct ProcessLauncher;\n",
            "impl ProcessLauncher {\n",
            "    fn spawn_guest(&self) { let mut c = std::process::Command::new(\"qemu\"); c.spawn(); }\n",
            "    fn run(&self) { let mut a = std::process::Command::new(\"ls\"); a.spawn(); let _b = std::process::Command::new(\"sh\"); }\n",
            "}\n"
        )
        .to_owned(),
    )];
    assert!(!scan_process_launchers(&tainted_tools).violations.is_empty());
}
