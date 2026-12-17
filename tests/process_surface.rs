//! 进程面静态核对：来宾生命周期回收与外部命令的结构化 argv。
//!
//! 这些行为属于操作系统进程语义：父进程死亡信号何时送达、先 kill 还是先 wait、
//! 参数是否经过 shell 分词，Rust 类型表达不了，其余类型化测试也覆盖不到；因此这里
//! 按源码位置做最小 census。类型能表达的部分（令牌、声明区间、能力判定）由各自
//! 测试钉住，本文件不重复。

use std::path::Path;

use syn::visit::Visit;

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
            let mut visitor = CallNames::default();
            visitor.visit_block(&function.block);
            names.extend(visitor.names);
        }
    }
    names
}

fn free_function_calls(file: &syn::File, function: &str) -> Vec<String> {
    let mut names = Vec::new();
    for item in &file.items {
        let syn::Item::Fn(item) = item else {
            continue;
        };
        if item.sig.ident != function {
            continue;
        }
        let mut visitor = CallNames::default();
        visitor.visit_block(&item.block);
        names.extend(visitor.names);
    }
    names
}

/// 来宾随父进程死亡被信号带走；句柄销毁时先终止再回收，不留下孤儿进程。
#[test]
fn guest_is_reaped_on_drop_and_bound_to_parent_death() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/platform/linux/carrier");
    let qemu = root.join("qemu.rs");
    let text = read(&qemu);

    // 父进程退出时内核给来宾发 SIGKILL：prctl 的两项参数缺一不可。
    assert!(
        text.contains("PR_SET_PDEATHSIG"),
        "来宾必须绑定父进程死亡信号"
    );
    assert!(text.contains("SIGKILL"), "死亡信号必须是 SIGKILL");

    // terminate 委托进程组终止 helper，然后才 wait；不能只找已经不存在的
    // `self.child.kill()` 字面量，也不能把等待提前。
    let syntax = syn::parse_file(&text).expect("qemu.rs 应可解析");
    let terminate = method_calls(&syntax, "Guest", "terminate");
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

    let helper = free_function_calls(&syntax, "kill_process_group");
    let group_kill = helper
        .iter()
        .position(|call| call == "kill")
        .expect("helper 必须向进程组发 SIGKILL");
    assert!(
        helper[group_kill..]
            .iter()
            .filter(|call| *call == "kill")
            .count()
            >= 2,
        "helper 还必须对直接子进程 kill 兜底：{helper:?}"
    );
    let compact: String = text.split_whitespace().collect();
    assert!(
        compact.contains("libc::kill(-pid,libc::SIGKILL)"),
        "必须向本次 spawn 子进程所在进程组发 SIGKILL，而不是只终止直接子进程"
    );

    // Drop 委托 terminate：句柄离开作用域即回收，不依赖调用方记得收尾。
    let drop_impl = text
        .find("impl Drop for Guest")
        .expect("Guest 必须实现 Drop");
    let drop_body = &text[drop_impl..];
    assert!(
        drop_body.contains("self.terminate()"),
        "Drop 必须调用 terminate"
    );
}

/// 载体启动参数不接网络：`-nodefaults` 关掉默认设备，且不出现任何网卡参数。
/// 来宾回收必须有界：SIGKILL 之后也不能无限 wait 挂住宿主或留下孤儿进程。
#[test]
fn guest_termination_reaps_within_a_deadline() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/platform/linux/carrier");
    let text = read(&root.join("qemu.rs"));
    assert!(
        !text.contains("child.wait()"),
        "终止来宾不得调用无界 wait()"
    );
    assert!(
        text.contains("try_wait"),
        "回收来宾必须用有界 try_wait 轮询并设截止时间"
    );
    assert!(
        text.contains("REAP_GRACE") || text.contains("KILL_GRACE"),
        "回收来宾必须有明确的宽限常量"
    );
}

#[test]
fn the_carrier_never_attaches_a_network_device() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/platform/linux/carrier");
    let text = read(&root.join("qemu.rs"));
    let start = text
        .find("fn arguments(")
        .expect("qemu.rs 必须保留参数构造函数");
    let end = text[start..]
        .find("\n}\n")
        .map(|at| start + at)
        .expect("参数函数有结尾");
    let args = &text[start..end];
    assert!(
        args.contains("\"-nodefaults\""),
        "载体必须关闭默认设备，避免默认网卡被带回"
    );
    for forbidden in ["-netdev", "-nic", "virtio-net", "e1000", "-net "] {
        assert!(
            !args.contains(forbidden),
            "载体参数不得包含网络设备 {forbidden}"
        );
    }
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

/// 外部命令一律结构化 argv：不经过 shell，参数不拼进一条命令串。
#[test]
fn platform_commands_never_go_through_a_shell() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/platform");
    const FORBIDDEN: &[&str] = &[
        "/bin/sh",
        "/bin/bash",
        "cmd.exe",
        ".shell(",
        "\"bash\"",
        "\"sh\"",
    ];
    let files =
        support::collect_paths(&[root], &support::WalkOptions::rust_paths()).expect("源码遍历失败");
    for file in files {
        let text = read(&file);
        for needle in FORBIDDEN {
            assert!(
                !text.contains(needle),
                "{} 出现了 shell 入口 `{needle}`；外部命令必须用结构化 argv",
                file.display()
            );
        }
    }
}
