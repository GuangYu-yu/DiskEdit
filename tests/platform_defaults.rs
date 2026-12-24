//! 组合端口的默认体必须登记为纯便利方法，角色归属直接从 trait 定义枚举。
//!
//! 宿主事实与能力探测由各后端显式实现；后端 impl 中的 `NotSupported`、`Unknown`
//! 等显式结论不属于这里检查的 trait 默认体。

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use syn::{Item, ItemTrait, TraitItem};

mod support;

/// `(角色, 方法)`：允许保留默认体的完整白名单。
const PURE_CONVENIENCE: &[(&str, &str)] = &[
    ("TargetIo", "supports_writes"),
    ("TargetIo", "partition_node_probe_handle"),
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
            "HostEnvironment",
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
        .filter_map(|bound| {
            let syn::TypeParamBound::Trait(trait_bound) = bound else {
                return None;
            };
            trait_bound
                .path
                .segments
                .last()
                .map(|segment| segment.ident.to_string())
        })
        .collect();
    assert_eq!(inherited, roles, "Platform 必须恰好继承全部角色");
}

/// `Platform` 之外的六个平台角色：以共同 marker supertrait `PlatformRole` 为
/// 识别条件。`Carrier` 是外部工具边界，不继承该 marker，因此不需要名字排除；
/// 新增非角色 trait 也不会被误认。
fn role_names(file: &syn::File) -> BTreeSet<String> {
    file.items
        .iter()
        .filter_map(|item| {
            let Item::Trait(trait_item) = item else {
                return None;
            };
            (trait_item.ident != "Platform"
                && trait_item.supertraits.iter().any(|bound| {
                    matches!(bound, syn::TypeParamBound::Trait(path) if path.path.is_ident("PlatformRole"))
                }))
            .then(|| trait_item.ident.to_string())
        })
        .collect()
}

fn role_trait<'a>(file: &'a syn::File, name: &str) -> &'a ItemTrait {
    file.items
        .iter()
        .find_map(|item| {
            let Item::Trait(trait_item) = item else {
                return None;
            };
            (trait_item.ident == name).then_some(trait_item)
        })
        .unwrap_or_else(|| panic!("缺少角色 trait {name}"))
}

#[test]
fn unsupported_platform_stubs_fail_closed_instead_of_defaulting_to_success() {
    use diskedit::platform::{
        HostEnvironment, MountControl, Occupancy, OccupancyProbe, OccupancyRequest, PlatformError,
        RecordEntry, RecordStore, TargetIo, TargetKind, ToolOutcome, ToolRunner,
        UnsupportedPlatform,
    };

    let platform = UnsupportedPlatform;
    assert!(platform.occupancy(Path::new("x")).is_err());
    assert!(platform.occupancy_for_lvm(Path::new("x")).is_err());
    assert!(
        platform
            .occupancy_attached_to(Path::new("x"), &StubHandle, OccupancyRequest::Target)
            .is_err()
    );
    assert!(platform.minimum_content_bytes(Path::new("x")).is_err());
    assert!(platform.content_occupancy_at(Path::new("x"), 0).is_err());
    assert!(platform.mount_facts(Path::new("x")).is_err());
    assert!(
        platform
            .verify_online_mount_device(
                &diskedit::platform::MountedFacts::new(
                    PathBuf::from("/mnt"),
                    PathBuf::from("/dev/sda1"),
                    PathBuf::from("/dev/sda"),
                    1,
                ),
                Some(1)
            )
            .is_err()
    );
    assert!(platform.partition_mount(Path::new("x"), 1).is_err());
    assert!(platform.swap_active(Path::new("x"), 1).is_err());
    assert!(
        platform
            .resize_partition_live(
                Path::new("x"),
                1,
                0,
                0,
                diskedit_core::fingerprint::Fingerprint::strong([0; 32])
            )
            .is_err()
    );
    assert!(platform.kernel_partition(Path::new("x"), 1).is_err());
    assert!(platform.kernel_partitions(Path::new("x")).is_err());
    assert!(matches!(
        platform.bind_loop(Path::new("x"), 0, 0),
        diskedit::platform::Launched::Unstarted(_)
    ));
    assert!(
        platform
            .verify_loop_binding(
                &diskedit::platform::LoopBinding::new(PathBuf::from("/dev/loop0")),
                Path::new("x"),
                diskedit_core::fingerprint::Fingerprint::strong([0; 32]),
                0,
                0
            )
            .is_err()
    );
    assert!(
        platform
            .open_verified_partition(Path::new("x"), Some(1), 1, 0, 0)
            .is_err()
    );
    assert!(platform.partition_device(Path::new("x"), 1).is_err());
    assert!(
        !platform.tool_available(diskedit_core::fs::Program::from_kind(
            diskedit_core::fs::ProgramKind::E2fsck
        ))
    );
    assert!(matches!(
        platform.run(
            diskedit_core::fs::Program::from_kind(diskedit_core::fs::ProgramKind::E2fsck),
            &[],
            std::time::Duration::from_secs(1)
        ),
        diskedit::platform::Launched::Unstarted(_)
    ));
    assert!(platform.entropy(1).is_err());
    assert!(platform.open_target(Path::new("x")).is_err());
    assert!(platform.open_target_read_only(Path::new("x")).is_err());
    assert!(platform.open_target_direct(Path::new("x")).is_err());
    assert_eq!(platform.path_kind(Path::new("x")), TargetKind::Other);
    assert!(platform.partition_node_probe(Path::new("x")).is_err());
    assert!(platform.identity(Path::new("x")).is_err());
    assert!(matches!(
        platform.compare_devices(Path::new("x"), Path::new("y")),
        diskedit::platform::DeviceMatch::Unknown(_)
    ));
    assert_eq!(platform.state_root(), None);
    assert!(!platform.is_directory(Path::new("x")));
    assert!(platform.list_record_entries(Path::new("x"), "r").is_err());
    assert!(matches!(
        platform.read_record(Path::new("x")),
        Err(PlatformError::NotSupported(_))
    ));
    assert!(platform.write_record(Path::new("x"), b"x").is_err());
    assert!(platform.remove_record(Path::new("x")).is_err());
    assert!(
        platform
            .rename_record(Path::new("x"), Path::new("y"))
            .is_err()
    );
    assert!(platform.lock_state(Path::new("x")).is_err());
    assert!(!platform.filesystem_ready(Path::new("x")));
    assert!(platform.create_directory_all(Path::new("x")).is_err());
    assert!(platform.remove_directory(Path::new("x")).is_err());
    assert!(platform.remove_directory_tree(Path::new("x")).is_err());
    assert!(platform.temporary_directory("tag").is_err());
    assert!(platform.carrier().expect("载体可选").is_none());
    let _ = (
        RecordEntry::Absent,
        Occupancy::Idle,
        ToolOutcome::Succeeded,
        TargetKind::File,
    );
}

struct StubHandle;

impl diskedit::platform::TargetHandle for StubHandle {
    fn path(&self) -> &Path {
        Path::new("x")
    }
    fn len(&self) -> u64 {
        0
    }
    fn kind(&self) -> diskedit::platform::TargetKind {
        diskedit::platform::TargetKind::Other
    }
    fn sector_size(&self) -> Option<u64> {
        None
    }
    fn raw_fd(&self) -> Option<i32> {
        None
    }
    fn read_at(&self, _offset: u64, _buf: &mut [u8]) -> diskedit::platform::PlatformResult<usize> {
        Err(diskedit::platform::PlatformError::not_supported(
            "no handle",
        ))
    }
    fn write_at(&mut self, _offset: u64, _buf: &[u8]) -> diskedit::platform::PlatformResult<usize> {
        Err(diskedit::platform::PlatformError::not_supported(
            "no handle",
        ))
    }
    fn barrier(&mut self) -> diskedit::platform::PlatformResult<()> {
        Err(diskedit::platform::PlatformError::not_supported(
            "no handle",
        ))
    }
    fn refresh_partitions(&mut self) -> diskedit::platform::PlatformResult<()> {
        Err(diskedit::platform::PlatformError::not_supported(
            "no handle",
        ))
    }
}

#[test]
fn platform_stub_sources_have_no_success_or_idle_defaults() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/platform");
    let unsupported = std::fs::read_to_string(root.join("mod.rs")).expect("读取 platform/mod.rs");
    let windows =
        std::fs::read_to_string(root.join("windows/mod.rs")).expect("读取 windows/mod.rs");
    for (name, source) in [("unsupported macro", &unsupported), ("windows", &windows)] {
        for method in [
            "fn occupancy(",
            "fn occupancy_attached_to(",
            "fn minimum_content_bytes(",
            "fn content_occupancy_at(",
            "fn verify_online_mount_device(",
            "fn mount_facts(",
            "fn device_mount_point(",
            "fn partition_mount(",
            "fn swap_active(",
            "fn resize_partition_live(",
            "fn kernel_partition(",
            "fn kernel_partitions(",
            "fn bind_loop(",
            "fn release_loop(",
            "fn verify_loop_binding(",
            "fn open_verified_partition(",
            "fn partition_device(",
            "fn open_target(",
            "fn open_target_read_only(",
            "fn identity(",
            "fn list_record_entries(",
            "fn read_record(",
            "fn write_record(",
            "fn remove_record(",
            "fn rename_record(",
            "fn lock_state(",
        ] {
            let bodies = method_bodies(source, method);

            assert!(
                !bodies.is_empty(),
                "{name} 的 {method} 必须存在，扫描器不能匹配零项"
            );
            for body in bodies {
                for forbidden in ["Ok(())", "Ok(None)", "Ok(true)", "Occupancy::Idle"] {
                    assert!(
                        !body.contains(forbidden),
                        "{name} 的 {method} 不得以 {forbidden} 作为默认成功/空闲结论"
                    );
                }
            }
        }
    }
    // 合成反例必须被同一判据发现，防止扫描器只匹配零项。
    let synthetic = "            fn verify_online_mount_device(\n                &self,\n            ) -> PlatformResult<()> {\n                Ok(())\n            }\n";
    let bodies = method_bodies(synthetic, "fn verify_online_mount_device(");
    assert_eq!(bodies.len(), 1);
    assert!(bodies[0].contains("Ok(())"));
}

fn method_bodies<'a>(source: &'a str, method: &str) -> Vec<&'a str> {
    let mut bodies = Vec::new();
    let mut cursor = source;
    while let Some(position) = cursor.find(method) {
        let line_start = cursor[..position].rfind('\n').map_or(0, |index| index + 1);
        let indent = &cursor[line_start..position];
        let rest = &cursor[position..];
        let closing = format!("\n{indent}}}");
        let end = rest
            .find(&closing)
            .unwrap_or_else(|| panic!("{method} 缺少同级闭合花括号"));
        bodies.push(&rest[..end]);
        cursor = &rest[method.len()..];
    }
    bodies
}

#[test]
fn windows_record_operations_reject_reparse_points_before_acting() {
    let source = std::fs::read_to_string(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("src/platform/windows/record.rs"),
    )
    .expect("读取 windows/record.rs");
    for (method, guard) in [
        ("pub fn read(", "is_plain_file"),
        ("pub fn write(", "is_plain_file"),
        ("pub fn remove(", "reject_reparse_point"),
        ("pub fn rename(", "reject_reparse_point"),
        ("pub fn lock(", "reject_reparse_point"),
    ] {
        let bodies = method_bodies(&source, method);
        assert!(!bodies.is_empty(), "{method} 必须存在");
        assert!(
            bodies.iter().all(|body| body.contains(guard)),
            "{method} 必须在操作前拒绝重解析点"
        );
    }
    let lock_bodies = method_bodies(&source, "pub fn lock(");
    assert!(lock_bodies[0].contains("OPEN_REPARSE_POINT_ITSELF"));
    assert!(source.contains("FILE_ATTRIBUTE_REPARSE_POINT"));
    let walk_bodies = method_bodies(&source, "fn walk(");
    assert!(walk_bodies[0].contains("is_reparse_point"));
    // 合成反例：缺少检查的函数体不能被扫描器接受为通过。
    let synthetic = "    pub fn lock(\n        path: &Path,\n    ) -> PlatformResult<File> {\n        OpenOptions::new().open(path)\n    }\n";
    let bodies = method_bodies(synthetic, "pub fn lock(");
    assert_eq!(bodies.len(), 1);
    assert!(!bodies[0].contains("reject_reparse_point"));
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
