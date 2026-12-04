//! 消费侧角色边界：收 `&dyn Platform` 的函数必须真的用上多个角色。
//!
//! 组合 trait 把六个角色重新交给调用方，收窄过的叶子函数一旦被改回 `&dyn Platform`，
//! 边界就在类型上消失。这里用语法树核对：函数体只直接调用一个角色的方法、又不把
//! 端口继续传给别的函数时，参数就必须收窄到那个角色。
//!
//! 不覆盖的形态（`macro_rules!` 生成的代码、trait 默认方法体、闭包形参、
//! `Box<dyn Platform>` 与类型别名、`impl Platform` 形参）；命中拒侧样例前先补这里。
//!
//! 判定规则：
//! - 直接调用某个角色的方法，包括 UFCS `TargetIo::identity(platform, ..)`，计为该
//!   角色的使用；
//! - 把端口作为方法实参交给别的对象（例如 `x.attach(platform)`）不构成向另一个
//!   函数转发，仍按使用计；
//! - 只有把端口作为参数继续传给另一个自由函数，才算转发并豁免收窄。

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use syn::visit::{self, Visit};
use syn::{Expr, FnArg, Item, ItemFn, Pat, TraitItem, Type, TypeParamBound};

mod support;

/// `角色 -> 方法名` 的反向表，直接从 `platform/mod.rs` 的 trait 定义枚举。
fn role_methods() -> BTreeMap<String, String> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/platform/mod.rs");
    let source = std::fs::read_to_string(&path).expect("读取 platform/mod.rs");
    let file = syn::parse_file(&source).expect("platform/mod.rs 应可解析");
    let mut methods = BTreeMap::new();
    for item in &file.items {
        let Item::Trait(trait_item) = item else {
            continue;
        };
        let name = trait_item.ident.to_string();
        if name == "Platform" {
            continue;
        }
        if !trait_item.supertraits.iter().any(
            |bound| matches!(bound, TypeParamBound::Trait(bound) if bound.path.is_ident("PlatformRole")),
        ) {
            continue;
        }
        for item in &trait_item.items {
            if let TraitItem::Fn(method) = item {
                methods.insert(method.sig.ident.to_string(), name.clone());
            }
        }
    }
    methods
}

#[test]
fn functions_taking_the_composite_port_use_more_than_one_role() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let files = support::collect_text(&[root.join("src/app")], &support::WalkOptions::rust_text())
        .expect("遍历 app 源码失败");
    let methods = role_methods();
    let mut violations = Vec::new();
    for (path, text) in files {
        let syntax = syn::parse_file(&text)
            .unwrap_or_else(|error| panic!("{} 不是合法 Rust：{error}", path.display()));
        let relative = path.strip_prefix(root).expect("源码位于仓库根下");
        violations.extend(violations_in(
            &syntax,
            &methods,
            &relative.to_string_lossy(),
        ));
    }
    assert!(
        violations.is_empty(),
        "以下函数收了组合端口却只用一个角色，应把参数收窄到该角色：\n{}",
        violations.join("\n")
    );
}

#[test]
fn the_detector_separates_narrow_use_from_orchestration() {
    let methods: BTreeMap<String, String> = [
        ("identity".to_owned(), "TargetIo".to_owned()),
        ("occupancy".to_owned(), "OccupancyProbe".to_owned()),
    ]
    .into_iter()
    .collect();
    let single = syn::parse_file(
        "fn probe(platform: &dyn crate::platform::Platform, path: &std::path::Path) -> bool { \
             platform.identity(path).is_ok() }",
    )
    .expect("样例应可解析");
    assert_eq!(violations_in(&single, &methods, "sample.rs").len(), 1);

    let two_roles = syn::parse_file(
        "fn probe(platform: &dyn crate::platform::Platform, path: &std::path::Path) { \
             let _ = platform.identity(path); let _ = platform.occupancy(path); }",
    )
    .expect("样例应可解析");
    assert!(violations_in(&two_roles, &methods, "sample.rs").is_empty());

    let forwards = syn::parse_file(
        "fn probe(platform: &dyn crate::platform::Platform, path: &std::path::Path) { \
             let _ = platform.identity(path); delegate(platform, path); } \
         fn delegate(_p: &dyn crate::platform::Platform, _path: &std::path::Path) {}",
    )
    .expect("样例应可解析");
    assert!(violations_in(&forwards, &methods, "sample.rs").is_empty());

    // UFCS 是角色使用，不能被当作“转发”豁免。
    let ufcs = syn::parse_file(
        "fn probe(platform: &dyn crate::platform::Platform, path: &std::path::Path) { \
             let _ = crate::platform::TargetIo::identity(platform, path); }",
    )
    .expect("样例应可解析");
    assert_eq!(violations_in(&ufcs, &methods, "sample.rs").len(), 1);

    // 把端口当方法实参交给别的对象，不构成向另一个函数转发。
    let method_argument = syn::parse_file(
        "fn probe(platform: &dyn crate::platform::Platform, path: &std::path::Path) { \
             let _ = platform.identity(path); sink.attach(platform); }",
    )
    .expect("样例应可解析");
    assert_eq!(
        violations_in(&method_argument, &methods, "sample.rs").len(),
        1
    );

    // 解引用接收者与本地别名都要计入角色。
    let deref_and_alias = syn::parse_file(
        "fn probe(platform: &dyn crate::platform::Platform, path: &std::path::Path) { \
             (*platform).identity(path); let p = platform; p.occupancy(path); }",
    )
    .expect("样例应可解析");
    assert!(violations_in(&deref_and_alias, &methods, "sample.rs").is_empty());
}

fn violations_in(
    file: &syn::File,
    methods: &BTreeMap<String, String>,
    origin: &str,
) -> Vec<String> {
    struct Scan<'a> {
        methods: &'a BTreeMap<String, String>,
        origin: &'a str,
        violations: Vec<String>,
    }

    impl<'ast> Visit<'ast> for Scan<'_> {
        fn visit_item_mod(&mut self, module: &'ast syn::ItemMod) {
            if module.ident == "tests" {
                return;
            }
            visit::visit_item_mod(self, module);
        }

        fn visit_item_fn(&mut self, function: &'ast ItemFn) {
            if let Some(violation) = self.check(&function.sig, &function.block, self.origin) {
                self.violations.push(violation);
            }
            visit::visit_item_fn(self, function);
        }

        fn visit_impl_item_fn(&mut self, function: &'ast syn::ImplItemFn) {
            if let Some(violation) = self.check(&function.sig, &function.block, self.origin) {
                self.violations.push(violation);
            }
            visit::visit_impl_item_fn(self, function);
        }
    }

    impl Scan<'_> {
        fn check(
            &self,
            signature: &syn::Signature,
            body: &syn::Block,
            origin: &str,
        ) -> Option<String> {
            for argument in &signature.inputs {
                let FnArg::Typed(typed) = argument else {
                    continue;
                };
                let Pat::Ident(ident) = &*typed.pat else {
                    continue;
                };
                // `_port` 是"此处不读取端口"的惯例拼写，不构成消费边界主张。
                if ident.ident.to_string().starts_with('_') || !is_composite_port(&typed.ty) {
                    continue;
                }
                let mut usage = Usage {
                    aliases: BTreeSet::from([ident.ident.to_string()]),
                    methods: self.methods,
                    roles: BTreeSet::new(),
                    forwarded: false,
                };
                usage.visit_block(body);
                if usage.forwarded || usage.roles.len() > 1 {
                    continue;
                }
                let roles = if usage.roles.is_empty() {
                    "没有直接使用任何角色方法".to_owned()
                } else {
                    format!(
                        "只用到 {}",
                        usage.roles.iter().cloned().collect::<Vec<_>>().join("、")
                    )
                };
                return Some(format!(
                    "{origin}: fn {} 收了 &dyn Platform，{roles}；应把参数收窄到该角色",
                    signature.ident
                ));
            }
            None
        }
    }

    let mut scan = Scan {
        methods,
        origin,
        violations: Vec::new(),
    };
    scan.visit_file(file);
    scan.violations
}

/// 参数类型是不是 `&dyn Platform`（含完整路径与组合声明）。
fn is_composite_port(ty: &Type) -> bool {
    let Type::Reference(reference) = ty else {
        return false;
    };
    let Type::TraitObject(object) = &*reference.elem else {
        return false;
    };
    object.bounds.iter().any(|bound| {
        matches!(bound, TypeParamBound::Trait(bound) if bound.path.segments.last().is_some_and(|segment| segment.ident == "Platform"))
    })
}

struct Usage<'a> {
    /// 端口在函数体内的本地别名（含参数名本身）。
    aliases: BTreeSet<String>,
    methods: &'a BTreeMap<String, String>,
    roles: BTreeSet<String>,
    forwarded: bool,
}

impl<'ast> Visit<'ast> for Usage<'_> {
    fn visit_local(&mut self, local: &'ast syn::Local) {
        if let Pat::Ident(ident) = &local.pat
            && let Some(init) = &local.init
            && self.is_port_value(&init.expr)
        {
            self.aliases.insert(ident.ident.to_string());
        }
        visit::visit_local(self, local);
    }

    fn visit_expr_method_call(&mut self, call: &'ast syn::ExprMethodCall) {
        if self.is_port_value(&call.receiver)
            && let Some(role) = self.methods.get(&call.method.to_string())
        {
            self.roles.insert(role.clone());
        }
        visit::visit_expr_method_call(self, call);
    }

    fn visit_expr_call(&mut self, call: &'ast syn::ExprCall) {
        // UFCS `TargetIo::identity(platform, ..)` 是角色使用，不是转发。
        if let Expr::Path(function) = &*call.func
            && let Some(role) = function
                .path
                .segments
                .iter()
                .find_map(|segment| self.methods.values().find(|role| segment.ident == **role))
            && call
                .args
                .iter()
                .any(|argument| self.is_port_value(argument))
        {
            self.roles.insert(role.clone());
            visit::visit_expr_call(self, call);
            return;
        }
        if call
            .args
            .iter()
            .any(|argument| self.is_port_value(argument))
        {
            self.forwarded = true;
        }
        visit::visit_expr_call(self, call);
    }
}

impl Usage<'_> {
    fn is_port_value(&self, expression: &Expr) -> bool {
        if let Expr::Path(path) = expression {
            return path
                .path
                .get_ident()
                .is_some_and(|ident| self.aliases.contains(&ident.to_string()));
        }
        if let Expr::Reference(reference) = expression {
            return self.is_port_value(&reference.expr);
        }
        if let Expr::Paren(paren) = expression {
            return self.is_port_value(&paren.expr);
        }
        if let Expr::Unary(unary) = expression
            && matches!(unary.op, syn::UnOp::Deref(_))
        {
            return self.is_port_value(&unary.expr);
        }
        false
    }
}
