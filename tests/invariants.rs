//! 跨 crate 的不变量证据：从公开 API 再断言一次。
//!
//! 各模块自身已有单位用例；这里从内核 crate 之外复核一次，让这些不变量也
//! 出现在 `tests/` 下，而不是只贴在 core 内部。

use std::path::Path;

use diskedit_core::evidence::Evidence;
use diskedit_core::fingerprint::Fingerprint;
use diskedit_core::fs::{ContentKind, FsKind, profile};
use diskedit_core::record::{
    Disposition, Frame, FrameKind, RecordBody, RecoveryExpectation, encode, recover,
};

mod support;

#[test]
fn every_content_kind_has_exactly_one_catalog_row() {
    // 目录表按内容类别逐行给出能力档案：每个类别恰好一行。
    let rows: Vec<&str> = ContentKind::ALL.iter().map(|kind| kind.as_str()).collect();
    let mut unique = rows.clone();
    unique.sort_unstable();
    unique.dedup();
    assert_eq!(
        unique.len(),
        rows.len(),
        "a content kind has more than one catalogue row"
    );

    // 行的全集必须恰好是各文件系统族加上非文件系统类别，既不缺也不多。
    let mut expected: Vec<&str> = FsKind::ALL
        .iter()
        .map(|kind| ContentKind::Filesystem(*kind).as_str())
        .chain(
            [
                ContentKind::Swap,
                ContentKind::Lvm2Pv,
                ContentKind::Luks,
                ContentKind::BitLocker,
                ContentKind::Unknown,
            ]
            .into_iter()
            .map(|kind| kind.as_str()),
        )
        .collect();
    expected.sort_unstable();
    expected.dedup();
    let mut rows = rows;
    rows.sort_unstable();
    assert_eq!(
        rows, expected,
        "the catalogue rows do not cover every content kind exactly once"
    );

    for kind in ContentKind::ALL {
        assert_eq!(ContentKind::from_name(kind.as_str()), Some(kind));
        // 每行都给出五列能力。
        let row = profile(kind);
        let _ = (row.grow, row.shrink, row.attrs, row.check, row.mkfs);
    }
}

#[test]
fn unknown_format_is_not_the_same_as_absence() {
    let unknown: Evidence<()> = Evidence::UnknownFormat {
        why: "content matches no known signature".to_owned(),
    };
    assert!(!unknown.is_absent());
    assert!(unknown.is_unknown_format());
    let absent: Evidence<()> = Evidence::Absent;
    assert!(absent.is_absent());
    assert!(!absent.is_unknown_format());
}

/// 占用三态到"放行/拒绝"的判据只允许有一个来源。
///
/// 生产代码里任何 `Occupancy::` 变体字样——包括 `Idle`——都只能出现在判据
/// （`decide/admission/usage.rs`）或人读渲染（`report/text.rs`）里；在别处出现
/// 就等于又写了一份准入逻辑。按变体字样而非 `match` 形状召回，是因为准入判据
/// 可以写成只提 `Idle` 的形态（`Idle => 放行, _ => 拒绝`），按"提了几个拒绝态"
/// 计数会把它整个放过。经 glob 引入变体后用裸名匹配的写法这里看不见，属于
/// 已知形态之外。
///
/// 扫描范围是整个 `src` 与 `crates`。另有一条针对复发形态的规则：在 `Occupancy`
/// 上写固有 `impl`（`matches!(self, Self::Used { .. })` 这类折叠）同样算第二份
/// 判据——`Self::` 前缀绕得过 `Occupancy::` 的字面量召回，但绕不过"只许有数据
/// 定义"这条。
#[test]
fn occupancy_admission_is_decided_in_one_place() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let sources = support::collect_text(
        &[root.join("src"), root.join("crates")],
        &support::WalkOptions::rust_text(),
    )
    .expect("读取源码失败");
    let decision = "src/app/decide/admission/usage.rs";
    // 只构造占用事实、不做放行/拒绝的文件；渲染层只把事实写成人读文本。
    let producers = [
        "src/platform/linux/occupancy.rs",
        "src/platform/windows/mod.rs",
        "src/platform/testing.rs",
        "src/app/report/text.rs",
    ];
    let mut offenders = Vec::new();
    for (path, text) in sources {
        let relative = path
            .strip_prefix(root)
            .expect("源码位于仓库内")
            .to_string_lossy()
            .replace('\\', "/");
        if relative == decision || producers.contains(&relative.as_str()) {
            continue;
        }
        let code = support::code_only(&production_code(&text));
        if code.contains("Occupancy::") {
            offenders.push(format!("{relative} 又展开了一份额外三态匹配"));
        }
        if code.contains("impl Occupancy") {
            offenders.push(format!(
                "{relative} 在 Occupancy 上写了固有实现——三态折叠只许留在 {decision}"
            ));
        }
    }
    assert!(
        offenders.is_empty(),
        "占用准入必须只由 {decision} 判定：{offenders:#?}"
    );
}

/// 裁掉测试夹具，只留生产代码；`mod tests` 与 `pub mod tests` 都算夹具起点。
///
/// 一旦遇到夹具起点就截到文件尾：写在测试模块之后的代码不会被扫描，生产代码
/// 必须放在测试模块之前（本仓所有文件都如此）。收起顺序上的这个前提，而不是
/// 假装扫了全文。
fn production_code(source: &str) -> String {
    let mut kept = String::new();
    let mut in_tests = false;
    for line in source.lines() {
        if !in_tests {
            let declared = line.trim_start();
            let declared = declared.strip_prefix("pub ").unwrap_or(declared);
            in_tests = declared.starts_with("mod tests");
        }
        if !in_tests {
            kept.push_str(line);
            kept.push('\n');
        }
    }
    kept
}

#[test]
fn every_record_prefix_has_one_deterministic_recovery_plan() {
    let target = Fingerprint::strong([0x42; 32]);
    let total_bytes = 4 * 1024 * 1024;
    let body = RecordBody {
        target,
        length_generation: diskedit_core::record::length_generation(total_bytes),
        plan_digest: [0x11; 32],
    };
    let frames = [
        Frame {
            seq: 0,
            kind: FrameKind::Preimage,
            completed: false,
            irreversible: false,
            intent: b"step".to_vec(),
            regions: Vec::new(),
        },
        Frame {
            seq: 1,
            kind: FrameKind::Committed,
            completed: true,
            irreversible: false,
            intent: b"step".to_vec(),
            regions: Vec::new(),
        },
    ];
    let bytes = encode(&body, &frames).expect("记录编码应成立");
    let expectation = RecoveryExpectation::new(target, total_bytes);
    for cut in 0..=bytes.len() {
        let first = recover(&bytes[..cut], expectation);
        let second = recover(&bytes[..cut], expectation);
        assert_eq!(first, second, "前缀 {cut} 的结论必须确定");
    }
    assert!(matches!(
        recover(&bytes, expectation),
        Disposition::Discard { .. }
    ));
}
