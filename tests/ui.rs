//! 编译失败用例：类型约束无法在运行期检查的部分由编译器拒绝。
//!
//! `tests/ui/confirmed_plan_cannot_be_forged.rs` 与
//! `tests/ui/cleanup_permit_cannot_be_forged.rs` 分别是 T0009、T0039 的
//! 可执行 oracle；对应 stderr 固定私有字段/构造不可见的诊断。

#[test]
fn compile_failures() {
    let cases = trybuild::TestCases::new();
    cases.compile_fail("tests/ui/*.rs");
}
