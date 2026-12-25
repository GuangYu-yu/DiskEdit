//! 目标写入只能经过写通道。
//!
//! 写通道负责声明区间、长度一致、目标上界与写后回读；执行器直接调用 `write_at`
//! 就绕开了这些校验。这条守卫扫描整棵源码树：原始写只允许出现在写通道自身与
//! `platform` 子树（写原语的唯一实现地）。

use std::path::{Path, PathBuf};

mod support;

fn raw_write_call(file: &syn::File) -> bool {
    struct Calls {
        found: bool,
    }
    impl<'ast> syn::visit::Visit<'ast> for Calls {
        fn visit_expr_method_call(&mut self, call: &'ast syn::ExprMethodCall) {
            if call.method == "write_at" {
                self.found = true;
            }
            syn::visit::visit_expr_method_call(self, call);
        }
        fn visit_expr_call(&mut self, call: &'ast syn::ExprCall) {
            if let syn::Expr::Path(path) = call.func.as_ref()
                && path
                    .path
                    .segments
                    .last()
                    .is_some_and(|last| last.ident == "write_at")
            {
                self.found = true;
            }
            syn::visit::visit_expr_call(self, call);
        }
        fn visit_expr_path(&mut self, path: &'ast syn::ExprPath) {
            if path
                .path
                .segments
                .last()
                .is_some_and(|last| last.ident == "write_at")
            {
                self.found = true;
            }
            syn::visit::visit_expr_path(self, path);
        }
        fn visit_macro(&mut self, mac: &'ast syn::Macro) {
            if mac.tokens.to_string().contains("write_at") {
                self.found = true;
            }
            syn::visit::visit_macro(self, mac);
        }
    }
    let mut calls = Calls { found: false };
    syn::visit::Visit::visit_file(&mut calls, file);
    calls.found
}

/// 允许出现原始写入的位置：写通道自身。
const CHANNEL: &str = "src/app/execute/write.rs";

/// 参与扫描的源码根。
const ROOTS: [&str; 2] = ["src", "crates"];
/// 扫描至少应覆盖的 Rust 文件数；目录或遍历失效导致空扫时直接失败。
const MIN_GUARDED_FILES: usize = 100;
/// 豁免区至少应命中的真实原始写调用文件数。
const MIN_EXEMPT_HITS: usize = 2;

/// 扫描结果：越界文件、确实看过的文件与豁免区命中数。
#[derive(Default)]
struct Scan {
    offenders: Vec<String>,
    visited: Vec<String>,
    exempt_hits: usize,
}

fn coverage_problem(scan: &Scan) -> Option<String> {
    if scan.visited.len() < MIN_GUARDED_FILES {
        return Some(format!(
            "守卫只扫描到 {} 个文件，至少应有 {MIN_GUARDED_FILES} 个",
            scan.visited.len()
        ));
    }
    if scan.exempt_hits < MIN_EXEMPT_HITS {
        return Some(format!(
            "豁免区只命中 {} 个原始写文件，至少应有 {MIN_EXEMPT_HITS} 个",
            scan.exempt_hits
        ));
    }
    None
}

#[test]
fn coverage_gate_checks_both_file_count_and_exempt_hits() {
    let enough_files = vec!["x.rs".to_owned(); MIN_GUARDED_FILES];
    let too_few = vec!["x.rs".to_owned(); MIN_GUARDED_FILES - 1];
    let low_hits = Scan {
        offenders: Vec::new(),
        visited: enough_files.clone(),
        exempt_hits: MIN_EXEMPT_HITS - 1,
    };
    let ok = Scan {
        offenders: Vec::new(),
        visited: enough_files,
        exempt_hits: MIN_EXEMPT_HITS,
    };
    let short = Scan {
        offenders: Vec::new(),
        visited: too_few,
        exempt_hits: MIN_EXEMPT_HITS,
    };
    assert!(
        coverage_problem(&low_hits).is_some(),
        "豁免区命中不足必须失败"
    );
    assert!(coverage_problem(&short).is_some(), "扫描文件数不足必须失败");
    assert!(coverage_problem(&ok).is_none(), "达到两项下限应通过");
}

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn is_exempt(relative: &str) -> bool {
    relative == CHANNEL || relative.starts_with("src/platform/")
}

fn scan(root: &Path) -> Scan {
    let roots = ROOTS.map(|directory| root.join(directory));
    let files =
        support::collect_paths(&roots, &support::WalkOptions::rust_paths()).expect("源码遍历失败");
    let mut scan = Scan::default();
    for path in files {
        let relative = path
            .strip_prefix(root)
            .expect("源文件在仓库内")
            .to_string_lossy()
            .replace('\\', "/");
        scan.visited.push(relative.clone());
        let text = std::fs::read_to_string(&path).expect("源文件可读");
        let parsed = syn::parse_file(&text);
        let bypass = match parsed {
            Ok(file) => raw_write_call(&file),
            Err(_) => true,
        };
        if is_exempt(&relative) {
            if bypass {
                scan.exempt_hits += 1;
            }
            continue;
        }
        if bypass {
            scan.offenders.push(relative);
        }
    }
    scan
}

#[test]
fn only_the_write_channel_calls_the_raw_write() {
    let scan = scan(&repo_root());
    assert!(
        scan.offenders.is_empty(),
        "这些源码绕过写通道直接写目标：{:?}",
        scan.offenders
    );
}

#[test]
fn the_guard_covers_every_source_tree_not_just_the_executor() {
    let scan = scan(&repo_root());
    assert!(
        coverage_problem(&scan).is_none(),
        "{:?}",
        coverage_problem(&scan)
    );
    for prefix in [
        "src/app/decide/",
        "src/app/observe/",
        "src/app/cli/",
        "src/app/execute/",
        "crates/core/src/",
    ] {
        assert!(
            scan.visited.iter().any(|path| path.starts_with(prefix)),
            "守卫没有扫描 {prefix}：共扫描 {} 个文件",
            scan.visited.len()
        );
    }
}

#[test]
fn the_guard_flags_a_synthetic_bypass_outside_the_platform() {
    let root = PathBuf::from("target/fixtures/write-path-guard");
    drop(std::fs::remove_dir_all(&root));
    let bypass = root.join("src/app/decide/bypass.rs");
    let ufcs = root.join("src/app/decide/ufcs_bypass.rs");
    std::fs::create_dir_all(bypass.parent().expect("有父目录")).expect("夹具目录可建");
    std::fs::write(
        &bypass,
        "fn f(handle: &mut H) { handle.write_at(0, &[]); }\n",
    )
    .expect("夹具可写");
    std::fs::write(
        &ufcs,
        "fn f(handle: &mut H) { H::write_at(handle, 0, &[]); }\n",
    )
    .expect("夹具可写");
    let mut offenders = scan(&root).offenders;
    offenders.sort();
    assert_eq!(
        offenders,
        vec![
            "src/app/decide/bypass.rs".to_owned(),
            "src/app/decide/ufcs_bypass.rs".to_owned()
        ],
        "守卫必须把 platform 之外的方法调用与 UFCS 形式 write_at 都报红"
    );
    assert!(
        coverage_problem(&scan(&root)).is_some(),
        "扫描范围缩水时覆盖门禁必须失败，不能按少量文件通过"
    );
    let macro_file = syn::parse_file(
        "macro_rules! raw { ($h:expr) => { $h.write_at(0, &[]) }; }\nfn f(h: &mut H) { raw!(h); }\n",
    )
    .expect("macro fixture parses");
    assert!(raw_write_call(&macro_file), "宏体里的 write_at 也必须报红");
}

#[cfg(target_os = "linux")]
#[test]
fn the_platform_refuses_a_write_past_the_target_length() {
    use diskedit::platform::{TargetIo, host};

    let directory = PathBuf::from("target/fixtures/write-bounds");
    std::fs::create_dir_all(&directory).expect("夹具目录可建");
    let path = directory.join("four-bytes.img");
    std::fs::write(&path, b"abcd").expect("目标可写");

    let mut handle = host().open_target(&path).expect("目标可打开");
    assert_eq!(handle.len(), 4);
    handle
        .write_at(2, &[0xde, 0xad, 0xbe])
        .expect_err("越过目标末尾的写必须被平台层拒绝");
    drop(handle);
    assert_eq!(
        std::fs::read(&path).expect("目标可读"),
        b"abcd",
        "被拒绝的写不能扩展或改动目标"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn the_platform_reads_the_current_length_before_writing() {
    use diskedit::platform::{TargetIo, host};

    let directory = PathBuf::from("target/fixtures/write-current-length");
    std::fs::create_dir_all(&directory).expect("夹具目录可建");
    let path = directory.join("grow-before-write.img");
    std::fs::write(&path, b"abcd").expect("目标可写");

    let mut handle = host().open_target(&path).expect("目标可打开");
    assert_eq!(handle.len(), 4);
    // 打开之后、写入之前目标被外部截断：缓存长度是 4，此刻长度是 2。
    std::fs::write(&path, b"ab").expect("目标可截断");
    handle
        .write_at(2, &[0xde, 0xad])
        .expect_err("平台必须按此刻长度拒绝越界写");
    drop(handle);
    assert_eq!(
        std::fs::read(&path).expect("目标可读"),
        b"ab",
        "被拒绝的写不能扩展或改动目标"
    );
}
