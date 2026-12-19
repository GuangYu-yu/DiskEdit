//! 跨 crate 的不变量证据：从公开 API 再断言一次。
//!
//! 各模块自身已有单位用例；这里从内核 crate 之外复核一次，让这些不变量也
//! 出现在 `tests/` 下，而不是只贴在 core 内部。

use std::collections::BTreeSet;
use std::path::Path;

use diskedit_core::evidence::Evidence;
use diskedit_core::fingerprint::Fingerprint;
use diskedit_core::fs::{ContentKind, FsKind, profile};
use diskedit_core::record::{
    Disposition, Frame, FrameKind, Preimage, RecordBody, RecoveryExpectation, encode, recover, seal,
};

mod support;
// contract-sample: ContentKind — 档案全集断言的非文件系统补集五类（Swap/Lvm2Pv/Luks/BitLocker/Unknown）；
// 文件系统半边取自 FsKind::ALL。非文件系统半边已与 ContentKind::ALL 派生补集双向对账：
// 新增非文件系统类别漏进 NON_FILESYSTEM、或补集列出 ALL 之外的类别，闸即红。

/// 非文件系统内容类别：`ContentKind::ALL` 去掉 `Filesystem(_)` 半边后的固定补集。
const NON_FILESYSTEM: [ContentKind; 5] = [
    ContentKind::Swap,
    ContentKind::Lvm2Pv,
    ContentKind::Luks,
    ContentKind::BitLocker,
    ContentKind::Unknown,
];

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
        .chain(NON_FILESYSTEM.iter().map(|kind| kind.as_str()))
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

/// 补集双向对账：固定五类与 `ContentKind::ALL` 去掉文件系统半边后的补集必须一一对应；
/// 生产补集漏列（缺一个非文件系统类别）或固定清单多列（ALL 之外的类别）都必须红。
/// 文件系统半边同样与 `FsKind::ALL` 双向对账。
#[test]
fn non_filesystem_complement_matches_all_bidirectionally() {
    let all: Vec<ContentKind> = ContentKind::ALL.to_vec();
    let all_fs: BTreeSet<String> = all
        .iter()
        .filter_map(|kind| match kind {
            ContentKind::Filesystem(fs) => Some(fs.as_str().to_owned()),
            ContentKind::Swap
            | ContentKind::Lvm2Pv
            | ContentKind::Luks
            | ContentKind::BitLocker
            | ContentKind::Unknown => None,
        })
        .collect();
    let complement: BTreeSet<String> = all
        .iter()
        .filter_map(|kind| {
            // 通配是派生的一部分：新增变体由 other 收进 complement，再由 missing/stale
            // 断言点名，编译器穷尽匹配在这里不适用。
            #[allow(clippy::wildcard_enum_match_arm)]
            match kind {
                ContentKind::Filesystem(_) => None,
                other => Some(other.as_str().to_owned()),
            }
        })
        .collect();

    let expected_fs: BTreeSet<String> = FsKind::ALL
        .iter()
        .map(|fs| fs.as_str().to_owned())
        .collect();
    let sample_non_fs: BTreeSet<String> = NON_FILESYSTEM
        .iter()
        .map(|kind| kind.as_str().to_owned())
        .collect();

    let fs_missing: Vec<&String> = expected_fs.difference(&all_fs).collect();
    let fs_stale: Vec<&String> = all_fs.difference(&expected_fs).collect();
    assert!(
        fs_missing.is_empty(),
        "ALL 的文件系统半边缺了 FsKind 族：{fs_missing:?}"
    );
    assert!(
        fs_stale.is_empty(),
        "ALL 的文件系统半边有 FsKind::ALL 之外的族：{fs_stale:?}"
    );

    let missing: Vec<&String> = complement.difference(&sample_non_fs).collect();
    let stale: Vec<&String> = sample_non_fs.difference(&complement).collect();
    assert!(
        missing.is_empty(),
        "非文件系统补集漏了类别（新增非文件系统类别必须补进 NON_FILESYSTEM）：{missing:?}"
    );
    assert!(stale.is_empty(), "固定补集列出了 ALL 之外的类别：{stale:?}");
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
    let offenders = occupancy_violations(root, sources);
    assert!(
        offenders.is_empty(),
        "占用准入必须只由 src/app/decide/admission/usage.rs 判定：{offenders:#?}"
    );
}

fn occupancy_violations(root: &Path, sources: Vec<(std::path::PathBuf, String)>) -> Vec<String> {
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
        let code = support::code_only(&support::production_source(&path, &text));
        if code.contains("Occupancy::") {
            offenders.push(format!("{relative} 又展开了一份额外三态匹配"));
        }
        if code.contains("impl Occupancy") {
            offenders.push(format!(
                "{relative} 在 Occupancy 上写了固有实现——三态折叠只许留在 {decision}"
            ));
        }
    }
    offenders
}

#[test]
fn occupancy_guard_exempts_only_the_declared_external_test_module() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let external_test = root.join("src/app/execute/undo/tests.rs");
    let test_source = "fn fixture() { let _ = Occupancy::Idle; }\n".to_owned();
    assert!(
        support::is_cfg_test_module(&external_test),
        "undo/tests.rs 必须由 undo.rs 的 cfg(test) mod tests; 明确认定为测试模块"
    );
    assert!(
        occupancy_violations(root, vec![(external_test, test_source.clone())]).is_empty(),
        "父模块显式 cfg(test) 引入的外部测试文件不应计入生产准入"
    );

    let production = root.join("src/app/execute/undo/live.rs");
    let offenders = occupancy_violations(root, vec![(production, test_source)]);
    assert_eq!(
        offenders.len(),
        1,
        "生产文件中的 Occupancy::Idle 必须被抓到"
    );
    assert!(offenders[0].contains("undo/live.rs"), "{offenders:#?}");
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
            regions: vec![Preimage {
                offset: 0,
                len: 1,
                digest: seal::content_digest16(&[0xAA]),
                data: vec![0xAA],
                after: vec![0xBB],
            }],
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
