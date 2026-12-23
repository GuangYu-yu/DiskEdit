//! `std::process::Command::new` 的作用域感知 AST 判定，供进程导入门与唯一启动器门共用。

use std::collections::BTreeMap;

pub fn is_std_process(prefix: &[String]) -> bool {
    prefix.len() == 2 && prefix[0] == "std" && prefix[1] == "process"
}

/// `use` 树是否从 `std::process` 导入 `Command`，包括分组、嵌套、`as` 别名与通配导入。
pub fn use_tree_takes_process_command(prefix: &[String], tree: &syn::UseTree) -> bool {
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
pub fn process_command_imports(source: &str) -> usize {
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
pub enum Binding {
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
pub fn collect_use_bindings(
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
pub fn scope_bindings(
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
pub fn segments_name_process_command(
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

pub fn type_names_process_command(ty: &syn::Type, bindings: &BTreeMap<String, Binding>) -> bool {
    let syn::Type::Path(type_path) = ty else {
        return false;
    };
    if type_path.qself.is_some() {
        return false;
    }
    let segments: Vec<&syn::PathSegment> = type_path.path.segments.iter().collect();
    segments_name_process_command(&segments, bindings)
}

/// 在给定作用域绑定下统计 `Command::new` 构造调用的访问器（调用方也可只调 `visit_block`）。
pub struct CommandNewVisitor {
    pub bindings: BTreeMap<String, Binding>,
    pub count: usize,
}

impl CommandNewVisitor {
    pub fn new(bindings: BTreeMap<String, Binding>) -> Self {
        Self { bindings, count: 0 }
    }

    fn enter_scope(&mut self, items: &[&syn::Item]) -> BTreeMap<String, Binding> {
        let parent = std::mem::take(&mut self.bindings);
        self.bindings = scope_bindings(&parent, items);
        parent
    }

    fn leave_scope(&mut self, parent: BTreeMap<String, Binding>) {
        self.bindings = parent;
    }
}

impl<'ast> syn::visit::Visit<'ast> for CommandNewVisitor {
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

/// 返回 `Command::new`、其完整路径或当前作用域别名/类型别名下的调用数。
pub fn command_new_calls(source: &str) -> usize {
    let syntax = syn::parse_file(source).expect("测试源码应可解析");
    let mut visitor = CommandNewVisitor::new(BTreeMap::new());
    syn::visit::Visit::visit_file(&mut visitor, &syntax);
    visitor.count
}
