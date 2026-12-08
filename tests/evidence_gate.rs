//! CI 证据闸：校验本档产出的证据绑定当前提交、工作树干净且行为达标。
//!
//! 期望的锚点由 `DISKEDIT_EXPECT` 以逗号分隔给出；未设置时本闸不适用——它不是
//! 产品行为的一部分，只在流水线里执行。

use std::path::PathBuf;

mod support;

#[test]
fn the_expected_evidence_is_valid() {
    let Some(expected) = std::env::var_os("DISKEDIT_EXPECT") else {
        eprintln!("NotApplicable: DISKEDIT_EXPECT is not set");
        return;
    };
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let head = support::evidence::head(&root).expect("读取当前提交失败");
    // 设置 DISKEDIT_EXPECT 即视为流水线闸：只接受本次运行写出的证据。
    let run = support::evidence::run_id();
    let expected = expected.to_string_lossy();
    let mut checked = 0;
    let mut problems = Vec::new();
    for anchor in expected
        .split(',')
        .map(str::trim)
        .filter(|anchor| !anchor.is_empty())
    {
        checked += 1;
        if let Err(why) = support::evidence::find_valid(&root, anchor, &head, Some(run)) {
            problems.push(format!("{anchor}: {why}"));
        }
    }
    assert!(checked > 0, "DISKEDIT_EXPECT 为空");
    assert!(problems.is_empty(), "证据未通过：{problems:#?}");
}
