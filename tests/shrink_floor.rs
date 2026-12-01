//! 收缩下限覆盖：每个可离线收缩的族，写前都有最小尺寸探针，或在残留文档留有负向声明。
//!
//! 档案里 `shrink` 为 [`Support::Tools`] 的族才参与收缩；`mount` 标注
//! `GrowAndShrink` 的族离线收缩由挂载闸拒绝，不要求收缩探针。探针证据是判定/观察层
//! 可定位的标识符；残留文档里的声明编号用于"本族不做探针"的残留项。

use std::collections::BTreeSet;
use std::path::Path;

use diskedit_core::fs::{ContentKind, MountNeed, Support, catalog};

mod support;

/// 一族的收缩下限证据。
struct Floor {
    kind: &'static str,
    /// 观察/判定层探针的可定位标识符；`None` 表示以负向声明为准。
    probe: Option<&'static str>,
    /// 对应的负向声明编号（见 docs/en/internals.md 的 Accepted residuals 节）；`None` 表示必须有探针。
    declaration: Option<&'static str>,
}

const FLOORS: &[Floor] = &[
    Floor {
        kind: "ext",
        probe: Some("probe_min_bytes"),
        declaration: None,
    },
    Floor {
        kind: "ntfs",
        probe: Some("probe_ntfs_min_bytes"),
        declaration: None,
    },
    Floor {
        kind: "lvm2_pv",
        probe: Some("pv_allocated_end_bytes"),
        declaration: None,
    },
];

#[test]
fn every_offline_shrink_family_has_a_probe_or_a_declaration() {
    let base = Path::new(env!("CARGO_MANIFEST_DIR"));
    let sources =
        support::collect_text(&support::root_src(base), &support::WalkOptions::rust_text())
            .expect("源码读取失败");
    let code = sources
        .iter()
        .map(|(_, text)| support::code_only(text))
        .collect::<Vec<_>>()
        .join("\n");
    let internals = std::fs::read_to_string(base.join("docs/en/internals.md"))
        .unwrap_or_else(|error| panic!("读 internals.md 失败: {error}"));
    let declared = support::documented_residual_ids(&internals);

    let mut audited = Vec::new();
    for kind in ContentKind::ALL {
        let row = catalog::profile(kind);
        if !matches!(row.shrink, Support::Tools(_)) {
            continue;
        }
        if matches!(row.mount, MountNeed::GrowAndShrink) {
            continue;
        }
        audited.push(kind.as_str().to_owned());
    }

    let mut errors = Vec::new();
    for name in &audited {
        let Some(floor) = FLOORS.iter().find(|floor| floor.kind == name.as_str()) else {
            errors.push(format!("族 {name} 可收缩但未登记探针或负向声明"));
            continue;
        };
        let has_probe = floor.probe.is_some_and(|probe| {
            code.match_indices(probe).any(|(index, _)| {
                let rest = &code[index + probe.len()..];
                rest.chars()
                    .next()
                    .is_none_or(|next| !next.is_alphanumeric() && next != '_')
            })
        });
        let has_declaration = floor.declaration.is_some_and(|id| declared.contains(id));
        if !has_probe && !has_declaration {
            errors.push(format!("族 {name} 没有最小尺寸探针，也没有负向声明"));
        }
    }

    let registered: BTreeSet<&str> = FLOORS.iter().map(|floor| floor.kind).collect();
    for name in &audited {
        if !registered.contains(name.as_str()) {
            errors.push(format!("族 {name} 的探针/声明未登记到 FLOORS"));
        }
    }
    assert!(errors.is_empty(), "收缩下限覆盖缺项：{errors:?}");
}
