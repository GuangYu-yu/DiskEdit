//! 拒绝成因退出码穷尽：每个 [`Refusal`] 变体都映射到非 SUCCESS 的退出码。
//!
//! 变体名从 `src/app/decide/refusal.rs` 源码文本枚举（与 `refusal_surface` 同款做法），
//! 登记表逐条用最小构造值实例化并交给 `exit_of_refusal` 映射。源码里新增变体而登记表
//! 未跟上，或某个变体被映射成 SUCCESS，闸即报红；不许因为构造成本高而漏登变体。

use std::collections::BTreeSet;
use std::path::Path;

use diskedit::app::decide::Refusal;
use diskedit::app::report::exit;
use diskedit_core::fs::Program;

mod support;

/// 登记表条目：变体名与其最小构造值。
type RegistryEntry = (&'static str, fn() -> Refusal);

/// 登记表：变体名与其最小构造值。携带字段的变体一律用零值/空串构造。
const REGISTRY: &[RegistryEntry] = &[
    ("ConfirmationRequired", || Refusal::ConfirmationRequired),
    ("IdentityUnprovable", || Refusal::IdentityUnprovable {
        why: String::new(),
    }),
    ("IdentityChanged", || Refusal::IdentityChanged),
    ("PlanDigestMismatch", || Refusal::PlanDigestMismatch),
    ("OccupancyUnknown", || Refusal::OccupancyUnknown {
        why: String::new(),
    }),
    ("Occupied", || Refusal::Occupied {
        evidence: String::new(),
    }),
    ("FactUnknown", || Refusal::FactUnknown {
        what: String::new(),
    }),
    ("GeometryUnknown", || Refusal::GeometryUnknown {
        why: String::new(),
    }),
    ("TableMissing", || Refusal::TableMissing),
    ("OnlineShrink", || Refusal::OnlineShrink {
        why: String::new(),
    }),
    ("MountRequired", || Refusal::MountRequired),
    ("TableDamaged", || Refusal::TableDamaged {
        why: String::new(),
    }),
    ("GptRequired", || Refusal::GptRequired {
        what: String::new(),
    }),
    ("RecordNotFound", || Refusal::RecordNotFound {
        token: String::new(),
    }),
    ("RecordStoreMissing", || Refusal::RecordStoreMissing {
        path: String::new(),
    }),
    ("RecordDirectoryUnresolved", || {
        Refusal::RecordDirectoryUnresolved {
            target: String::new(),
        }
    }),
    ("PartitionMissing", || Refusal::PartitionMissing {
        number: 0,
    }),
    ("PartitionOverlap", || Refusal::PartitionOverlap {
        number: 0,
    }),
    ("CapacityInsufficient", || Refusal::CapacityInsufficient {
        needed: 0,
        available: 0,
    }),
    ("FilesystemUnknown", || Refusal::FilesystemUnknown {
        number: 0,
    }),
    ("NoFilesystem", || Refusal::NoFilesystem {
        number: 0,
        what: String::new(),
    }),
    ("ContentUnsupported", || Refusal::ContentUnsupported {
        what: String::new(),
        why: String::new(),
    }),
    ("PropertyRefused", || Refusal::PropertyRefused {
        why: String::new(),
    }),
    ("MinimumSizeUnknown", || Refusal::MinimumSizeUnknown {
        number: 0,
        why: String::new(),
    }),
    ("BelowMinimumSize", || Refusal::BelowMinimumSize {
        number: 0,
        minimum: 0,
        requested: 0,
    }),
    ("ToolMissing", || Refusal::ToolMissing {
        program: Program::E2fsck,
    }),
    ("PlatformCannotRunTools", || {
        Refusal::PlatformCannotRunTools { why: String::new() }
    }),
    ("ArgumentOutOfRange", || Refusal::ArgumentOutOfRange {
        what: String::new(),
    }),
    ("PartitionNodeTarget", || Refusal::PartitionNodeTarget {
        command: String::new(),
        target: String::new(),
    }),
    ("TargetTooSmall", || Refusal::TargetTooSmall {
        why: String::new(),
    }),
    ("TableOccupied", || Refusal::TableOccupied {
        probe: String::new(),
        regions: String::new(),
    }),
    ("PmbrInconsistent", || Refusal::PmbrInconsistent {
        why: String::new(),
    }),
    ("RecordUnreadable", || Refusal::RecordUnreadable {
        path: String::new(),
    }),
    ("RecordDamaged", || Refusal::RecordDamaged {
        why: String::new(),
    }),
    ("RecordForeign", || Refusal::RecordForeign {
        why: String::new(),
    }),
    ("RecordConflict", || Refusal::RecordConflict {
        path: String::new(),
    }),
    ("RecoveryRefused", || Refusal::RecoveryRefused {
        why: String::new(),
    }),
    ("TableEdit", || Refusal::TableEdit { why: String::new() }),
    ("LvmFailed", || Refusal::LvmFailed { why: String::new() }),
];

#[test]
fn every_refusal_variant_is_registered_and_maps_to_a_non_success_code() {
    let base = Path::new(env!("CARGO_MANIFEST_DIR"));
    let source = std::fs::read_to_string(base.join("src/app/decide/refusal.rs"))
        .unwrap_or_else(|error| panic!("读 refusal.rs 失败: {error}"));
    let enumerated = support::enum_variants(&support::code_only(&source), "Refusal");
    assert!(!enumerated.is_empty(), "未能从 refusal.rs 解析出任何变体");

    let registered: BTreeSet<String> = REGISTRY.iter().map(|(name, _)| name.to_string()).collect();

    let missing: Vec<&String> = enumerated.difference(&registered).collect();
    let stale: Vec<&String> = registered.difference(&enumerated).collect();
    assert!(
        missing.is_empty(),
        "这些 Refusal 变体未登记构造值（新增变体必须补进登记表）：{missing:?}"
    );
    assert!(
        stale.is_empty(),
        "登记表里的变体已不存在于 refusal.rs：{stale:?}"
    );

    let mut errors = Vec::new();
    for (name, construct) in REGISTRY {
        let code = exit::exit_of_refusal(&construct());
        if code == exit::SUCCESS {
            errors.push(format!(
                "Refusal::{name} 映射到退出码 {code}（SUCCESS）；拒绝成因不得报成功"
            ));
        }
    }
    assert!(errors.is_empty(), "退出码映射回潮：{errors:?}");
}

/// 非 SUCCESS 判据本身：合成一条 SUCCESS 编码必须被判据拦下。
#[test]
fn the_non_success_check_rejects_the_success_code() {
    let mut errors = Vec::new();
    record_non_success_violation(exit::SUCCESS, "Synthetic", &mut errors);
    assert!(
        !errors.is_empty(),
        "SUCCESS 必须被非 SUCCESS 判据拦下：{errors:?}"
    );
}

fn record_non_success_violation(code: u8, name: &str, errors: &mut Vec<String>) {
    if code == exit::SUCCESS {
        errors.push(format!("Refusal::{name} 映射到退出码 {code}（SUCCESS）"));
    }
}
