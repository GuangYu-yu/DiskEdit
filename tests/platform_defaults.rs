//! 平台 trait 的默认体只允许纯便利方法。
//!
//! 宿主事实与能力探测必须由每个后端显式实现：新增后端时，编译器会强制逐项表态，
//! 而不是继承一个 `Ok(None)`/`Ok(Idle)` 之类的肯定值。这里扫描 trait 声明块，
//! 把仍带函数体的方法与白名单对账；impl 块中的显式返回值不受此限。

use std::path::Path;

mod support;

/// 只允许这两个方法保留默认体：它们只从本 trait 的其他方法派生，不回答宿主事实。
const PURE_CONVENIENCE: &[&str] = &["supports_writes", "occupancy_for_lvm"];

#[test]
fn platform_trait_has_no_positive_host_defaults() {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/platform/mod.rs");
    let source = std::fs::read_to_string(&path).expect("读取 platform/mod.rs");
    let code = support::code_only(&source);
    let start = code
        .find("pub trait Platform: RecordStore {")
        .expect("Platform trait 应存在");
    let body = support::block_body(&code[start..]);

    let mut with_body = Vec::new();
    for (name, body_after_name) in method_signatures(body) {
        let has_body = signature_has_body(body_after_name);
        assert!(
            PURE_CONVENIENCE.contains(&name) || !has_body,
            "`{name}` 是宿主事实/能力方法，不得在 trait 上保留默认体；\
             请在每个后端与测试替身中显式实现，或用 platform_probe_methods! 逐项生成"
        );
        if has_body {
            with_body.push(name);
        }
    }
    let mut allowed: Vec<&str> = PURE_CONVENIENCE.to_vec();
    with_body.sort();
    allowed.sort();
    assert_eq!(with_body, allowed, "纯便利方法白名单与实际默认体不一致");
}

/// 取 trait 块内的 `fn 名称` 与其后的完整文本。
fn method_signatures(body: &str) -> Vec<(&str, &str)> {
    let mut found = Vec::new();
    let mut from = 0;
    while let Some(offset) = body[from..].find("fn ") {
        let start = from + offset;
        let after = &body[start + 3..];
        let name_len = after
            .find(|ch: char| !(ch.is_ascii_alphanumeric() || ch == '_'))
            .unwrap_or(after.len());
        let name = &after[..name_len];
        found.push((name, &after[name_len..]));
        from = start + 3;
    }
    found
}

/// 声明在第一个分号结束；带体方法在签名后先遇到左花括号。
fn signature_has_body(after_name: &str) -> bool {
    let semicolon = after_name.find(';');
    let brace = after_name.find('{');
    match (semicolon, brace) {
        (Some(declaration_end), Some(body_start)) => body_start < declaration_end,
        (None, Some(_)) => true,
        _ => false,
    }
}

#[test]
fn the_scanner_detects_a_new_default_body() {
    let sample = "pub trait Platform: RecordStore { fn occupancy(&self) -> u8 { 1 } }";
    let start = sample.find("pub trait Platform").expect("样例 trait");
    let body = support::block_body(&sample[start..]);
    let methods = method_signatures(body);
    assert_eq!(methods.len(), 1);
    assert!(signature_has_body(methods[0].1), "扫描器应识别带体方法");
}

#[test]
fn every_record_store_method_is_registered_once() {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/platform/mod.rs");
    let source = std::fs::read_to_string(&path).expect("读取 platform/mod.rs");
    let code = support::code_only(&source);
    let start = code
        .find("pub trait RecordStore: Send + Sync {")
        .expect("RecordStore");
    let body = support::block_body(&code[start..]);
    let mut methods: Vec<&str> = method_signatures(body)
        .into_iter()
        .map(|(name, _)| name)
        .collect();
    methods.sort();
    let registered: Vec<&str> = diskedit::platform::PLATFORM_ROLES
        .iter()
        .find(|(role, _)| *role == "RecordStore")
        .expect("角色表应登记 RecordStore")
        .1
        .iter()
        .copied()
        .collect();
    let mut registered = registered;
    registered.sort();
    assert_eq!(methods, registered, "RecordStore 方法与归属表必须一一对应");
}
