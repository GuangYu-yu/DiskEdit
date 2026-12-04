//! 组合端口的默认体必须登记为纯便利方法，角色归属直接从 trait 定义枚举。
//!
//! 宿主事实与能力探测由各后端显式实现；后端 impl 中的 `NotSupported`、`Unknown`
//! 等显式结论不属于这里检查的 trait 默认体。

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use syn::{Item, ItemTrait, TraitItem};

mod support;

/// `(角色, 方法)`：允许保留默认体的完整白名单。
const PURE_CONVENIENCE: &[(&str, &str)] = &[
    ("TargetIo", "supports_writes"),
    ("OccupancyProbe", "occupancy_for_lvm"),
];

#[test]
fn every_port_default_body_is_a_registered_convenience() {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/platform/mod.rs");
    let source = std::fs::read_to_string(&path).expect("读取 platform/mod.rs");
    let file = syn::parse_file(&source).expect("platform/mod.rs 应可解析");

    let roles = role_names(&file);
    assert_eq!(
        roles,
        [
            "CarrierHost",
            "MountControl",
            "OccupancyProbe",
            "RecordStore",
            "TargetIo",
            "ToolRunner",
        ]
        .into_iter()
        .map(str::to_owned)
        .collect::<BTreeSet<_>>(),
        "六个平台角色不得悄悄增减；新增角色必须同时接入 Platform 与消费侧"
    );

    let allowed: BTreeSet<(&str, &str)> = PURE_CONVENIENCE.iter().copied().collect();
    assert_eq!(
        allowed.len(),
        PURE_CONVENIENCE.len(),
        "默认体白名单有重复项"
    );

    let mut owners: BTreeMap<String, String> = BTreeMap::new();
    let mut actual = BTreeSet::new();
    for role in &roles {
        let trait_item = role_trait(&file, role);
        for item in &trait_item.items {
            let TraitItem::Fn(method) = item else {
                panic!("{role} 只允许方法项");
            };
            let name = method.sig.ident.to_string();
            if let Some(previous) = owners.insert(name.clone(), role.clone()) {
                panic!("`{name}` 同时归属 {previous} 与 {role}");
            }
            if method.default.is_some() {
                assert!(
                    allowed.contains(&(role, name.as_str())),
                    "`{role}::{name}` 不得保留默认体；请在每个后端与测试替身中显式实现，\
                     只有从本角色其他方法派生的纯便利方法才能登记到 PURE_CONVENIENCE"
                );
                actual.insert((role.as_str(), name));
            }
        }
    }

    for (role, method) in &allowed {
        assert_eq!(
            owners.get(*method).map(String::as_str),
            Some(*role),
            "白名单中的 `{role}::{method}` 不在角色定义中"
        );
    }
    let actual: BTreeSet<(&str, &str)> = actual
        .iter()
        .map(|(role, method)| (*role, method.as_str()))
        .collect();
    assert_eq!(actual, allowed, "白名单与实际默认体不一致");

    let platform = role_trait(&file, "Platform");
    assert!(platform.items.is_empty(), "组合 trait 不得重复声明角色方法");
    let inherited: BTreeSet<String> = platform
        .supertraits
        .iter()
        .filter_map(|bound| match bound {
            syn::TypeParamBound::Trait(trait_bound) => trait_bound
                .path
                .segments
                .last()
                .map(|segment| segment.ident.to_string()),
            _ => None,
        })
        .collect();
    assert_eq!(inherited, roles, "Platform 必须恰好继承全部角色");
}

/// `Platform` 之外的六个 `*Host`/`*Store`/探针角色；直接以继承 `Send + Sync`
/// 的端口 trait 为识别条件，避免再维护一份角色名单。`Carrier` 也继承 `Send +
/// Sync`，但它是外部工具边界而非从 `Platform` 继承的角色，因此按名字排除；
/// 将来新增非角色的 `Send + Sync` trait 时，同样要加进这里的排除名单。
fn role_names(file: &syn::File) -> BTreeSet<String> {
    file.items
        .iter()
        .filter_map(|item| match item {
            Item::Trait(trait_item)
                if trait_item.ident != "Platform"
                    && trait_item.ident != "Carrier"
                    && trait_item.supertraits.iter().any(|bound| {
                        matches!(bound, syn::TypeParamBound::Trait(path) if path.path.is_ident("Send"))
                    }) =>
            {
                Some(trait_item.ident.to_string())
            }
            _ => None,
        })
        .collect()
}

fn role_trait<'a>(file: &'a syn::File, name: &str) -> &'a ItemTrait {
    file.items
        .iter()
        .find_map(|item| match item {
            Item::Trait(trait_item) if trait_item.ident == name => Some(trait_item),
            _ => None,
        })
        .unwrap_or_else(|| panic!("缺少角色 trait {name}"))
}

#[test]
fn the_trait_parser_distinguishes_declarations_from_defaults() {
    let file = syn::parse_file("trait Probe { fn required(&self); fn convenience(&self) {} }")
        .expect("样例应可解析");
    let trait_item = role_trait(&file, "Probe");
    let methods: Vec<&syn::TraitItemFn> = trait_item
        .items
        .iter()
        .filter_map(|item| match item {
            TraitItem::Fn(method) => Some(method),
            _ => None,
        })
        .collect();
    assert!(methods[0].default.is_none());
    assert!(methods[1].default.is_some());
}

#[test]
fn residual_ids_have_one_canonical_spelling() {
    assert_eq!(
        support::residual_ids_in_text("// accepted-residual: D-4 — reason")
            .into_iter()
            .collect::<Vec<_>>(),
        vec!["D-4".to_owned()]
    );
    for malformed in [
        "// accepted-residual: D4 — reason",
        "// accepted-residual: D — reason",
    ] {
        assert!(
            support::residual_ids_in_text(malformed).is_empty(),
            "非规范编号必须被识别为无效，而不是静默忽略"
        );
    }
}
