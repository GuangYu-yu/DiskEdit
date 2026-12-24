//! 拒绝成因退出码穷尽：每个 [`Refusal`] 变体都映射到非 SUCCESS 的退出码。
//!
//! 变体名从 `src/app/decide/plan/refusal.rs` 源码文本枚举（与 `refusal_surface` 同款做法），
//! 登记表逐条用最小构造值实例化并交给 `exit_of_refusal` 映射。源码里新增变体而登记表
//! 未跟上，或某个变体被映射成 SUCCESS，闸即报红；不许因为构造成本高而漏登变体。

use std::collections::BTreeSet;
use std::path::Path;

use diskedit::app::decide::Refusal;
use diskedit::app::report::exit;
use diskedit_core::fs::{Program, ProgramKind};

mod support;

// contract-sample: Refusal — REGISTRY 为每个 Refusal 变体登记最小构造值并交给退出码映射；
// 测试内已做双向差集核对（enumerated−registered 与反向差集都断言为空），属「每个变体 → 最小构造值 → 退出码」的构造契约样本，不是纯转述。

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
    ("PlanEmpty", || Refusal::PlanEmpty),
    ("PlanMultipleLvmSteps", || Refusal::PlanMultipleLvmSteps),
    ("PlanDuplicateStep", || Refusal::PlanDuplicateStep),
    ("PlanWriteStepWithoutRegion", || {
        Refusal::PlanWriteStepWithoutRegion
    }),
    ("PlanStepOrder", || Refusal::PlanStepOrder {
        before: "WriteTable",
        after: "GrowFilesystem",
    }),
    ("PlanInvalidTableSegments", || {
        Refusal::PlanInvalidTableSegments { why: String::new() }
    }),
    ("PlanMultipleDataSteps", || Refusal::PlanMultipleDataSteps),
    ("PlanMultipleTableSteps", || Refusal::PlanMultipleTableSteps),
    ("PlanMultipleKernelSteps", || {
        Refusal::PlanMultipleKernelSteps
    }),
    ("PlanMultipleFilesystemSteps", || {
        Refusal::PlanMultipleFilesystemSteps
    }),
    ("PlanMultipleRecoverySteps", || {
        Refusal::PlanMultipleRecoverySteps
    }),
    ("PlanDataTargetOverlap", || Refusal::PlanDataTargetOverlap {
        first: String::new(),
        second: String::new(),
    }),
    ("PlanRelocationWithShrink", || {
        Refusal::PlanRelocationWithShrink
    }),
    ("PlanIncompatibleSteps", || Refusal::PlanIncompatibleSteps {
        why: String::new(),
    }),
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
        program: Program::from_kind(ProgramKind::E2fsck),
    }),
    ("PlatformCannotRunTools", || {
        Refusal::PlatformCannotRunTools { why: String::new() }
    }),
    ("ArgumentOutOfRange", || Refusal::ArgumentOutOfRange {
        what: String::new(),
    }),
    ("PartitionTypeRequired", || Refusal::PartitionTypeRequired {
        command: "add",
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
        why: String::new(),
    }),
    ("RecordUnavailable", || Refusal::RecordUnavailable {
        why: String::new(),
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
    ("WithRecordContext", || Refusal::WithRecordContext {
        primary: Box::new(Refusal::FilesystemUnknown { number: 1 }),
        path: String::new(),
        resume_hint: String::new(),
    }),
];

#[test]
fn every_refusal_variant_is_registered_and_maps_to_a_non_success_code() {
    let base = Path::new(env!("CARGO_MANIFEST_DIR"));
    let source = std::fs::read_to_string(base.join("src/app/decide/plan/refusal.rs"))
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

/// 计划成形期的自洽拒绝必须各说各的，不能共用一条"计划不一致"的文案。
#[test]
fn the_plan_shape_refusals_are_distinguishable() {
    let cases = [
        (Refusal::PlanEmpty, "empty"),
        (Refusal::PlanMultipleLvmSteps, "more than one LVM step"),
        (Refusal::PlanDuplicateStep, "repeats a step"),
        (Refusal::PlanWriteStepWithoutRegion, "declares no region"),
        (
            Refusal::PlanStepOrder {
                before: "ShrinkFilesystem",
                after: "WriteTable",
            },
            "must precede",
        ),
        (
            Refusal::PlanInvalidTableSegments {
                why: "overlap".to_owned(),
            },
            "segments are invalid",
        ),
        (Refusal::PlanMultipleDataSteps, "more than one move/copy"),
        (Refusal::PlanMultipleTableSteps, "more than one table write"),
        (
            Refusal::PlanMultipleKernelSteps,
            "more than one kernel view",
        ),
        (
            Refusal::PlanMultipleFilesystemSteps,
            "more than one filesystem/content",
        ),
        (
            Refusal::PlanMultipleRecoverySteps,
            "more than one record recovery",
        ),
        (
            Refusal::PlanDataTargetOverlap {
                first: "a".to_owned(),
                second: "b".to_owned(),
            },
            "destinations overlap",
        ),
        (Refusal::PlanRelocationWithShrink, "both relocates data"),
        (
            Refusal::PlanIncompatibleSteps {
                why: "recovery".to_owned(),
            },
            "one execution path",
        ),
    ];
    let mut texts = BTreeSet::new();
    for (refusal, marker) in cases {
        let text = refusal.describe();
        assert!(text.contains(marker), "文案应点名成因 {marker:?}：{text}");
        assert!(texts.insert(text), "计划成因的文案不得重复");
        assert_eq!(
            exit::exit_of_refusal(&refusal),
            exit::INTERNAL,
            "计划自洽检查发生在写盘前，按内部错误退出"
        );
    }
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

#[test]
fn resize_direction_and_flag_refusals_keep_their_contract_codes() {
    let shrink = Refusal::TableEdit {
        why: "the requested shrink to 0 bytes rounds to zero sectors".to_owned(),
    };
    assert_eq!(exit::exit_of_refusal(&shrink), exit::REFUSED);
    assert_ne!(exit::exit_of_refusal(&shrink), exit::SUCCESS);

    let flag = Refusal::TableEdit {
        why: "--allow-move cannot be honoured for this resize".to_owned(),
    };
    assert_eq!(exit::exit_of_refusal(&flag), exit::REFUSED);

    let unverified = Refusal::RecoveryRefused {
        why: "content completion cannot be proven; action pending unverified".to_owned(),
    };
    assert_eq!(exit::exit_of_refusal(&unverified), exit::REFUSED);
    assert_ne!(exit::exit_of_refusal(&unverified), exit::SUCCESS);
}

#[test]
fn with_record_context_delegates_exit_code_and_keeps_both_guidances() {
    for (primary, expected_code) in [
        (Refusal::FilesystemUnknown { number: 1 }, exit::REFUSED),
        (
            Refusal::ToolMissing {
                program: Program::from_kind(ProgramKind::Mke2fs),
            },
            exit::UNSUPPORTED,
        ),
        (Refusal::ConfirmationRequired, exit::USAGE),
    ] {
        let primary_text = primary.describe();
        let primary_next = primary.next_step();
        let resume_hint = "run `diskedit records show` first and follow the record recovery guidance before retrying";
        let wrapped = Refusal::WithRecordContext {
            primary: Box::new(primary),
            path: "/state/images/k/record".to_owned(),
            resume_hint: resume_hint.to_owned(),
        };
        assert_eq!(exit::exit_of_refusal(&wrapped), expected_code);
        assert!(wrapped.describe().contains(&primary_text), "{wrapped:?}");
        assert!(wrapped.describe().contains("/state/images/k/record"));
        assert!(wrapped.next_step().contains("diskedit records show"));
        assert!(!wrapped.next_step().is_empty());
        assert!(
            !wrapped.describe().contains(resume_hint),
            "describe 不得重复整段恢复 hint：{}",
            wrapped.describe()
        );
        assert!(
            wrapped.next_step().contains(resume_hint)
                && wrapped.next_step().contains(&primary_next),
            "next_step 须同时给出记录恢复动作与处理记录后的主动作：{}",
            wrapped.next_step()
        );
    }
}

fn record_non_success_violation(code: u8, name: &str, errors: &mut Vec<String>) {
    if code == exit::SUCCESS {
        errors.push(format!("Refusal::{name} 映射到退出码 {code}（SUCCESS）"));
    }
}
