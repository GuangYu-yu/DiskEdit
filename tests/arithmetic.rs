//! 决策层算术守卫：`src/app/decide` 只允许显式检查过的算术。
//!
//! `saturating_*` 会把溢出折成一个"看起来合法"的数继续走决策，`unwrap_or_default`
//! 会把缺失折成零值；两者在判定层都会把错误变成静默的默认值。逐点替换防不住下一次
//! 新增，所以这里把规则做成扫描：判定层再出现同类写法即红。观察层只做只读展示，
//! 饱和截断在那里是"窗口截到可用范围"的明确语义，不在此守卫内。

use std::path::{Path, PathBuf};

use diskedit::app::decide::{Plan, PropertyValue, Step, StepKind};
use diskedit::app::observe::{ContentProperty, RecoverMode, TableFormat};
use diskedit_core::fingerprint::Fingerprint;
use diskedit_core::fs::{ContentKind, FsKind, MkfsKind};
use diskedit_core::geometry::{SectorSize, units};
use diskedit_core::table::Guid;

mod support;

use support::code_only;

/// 受守卫的判定层：判定与它直接消费的 LVM 决策代码。
const LAYERS: [&str; 2] = ["src/app/decide", "src/app/lvm.rs"];

/// 判定层禁止的写法。
const BANNED: [&str; 6] = [
    "saturating_add(",
    "saturating_sub(",
    "saturating_mul(",
    "saturating_div(",
    "saturating_pow(",
    "unwrap_or_default()",
];

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn rust_files(directory: &Path, out: &mut Vec<PathBuf>) {
    if directory.is_file() {
        out.push(directory.to_path_buf());
        return;
    }
    if !directory.is_dir() {
        return;
    }
    for entry in std::fs::read_dir(directory).expect("判定层目录可读") {
        let path = entry.expect("目录项可读").path();
        if path.is_dir() {
            rust_files(&path, out);
        } else if path.extension().and_then(|extension| extension.to_str()) == Some("rs") {
            out.push(path);
        }
    }
}

fn offences(root: &Path) -> Vec<String> {
    let mut found = Vec::new();
    for layer in LAYERS {
        let mut files = Vec::new();
        rust_files(&root.join(layer), &mut files);
        for file in files {
            let text = std::fs::read_to_string(&file).expect("逻辑层源文件可读");
            let code = code_only(&text);
            for needle in BANNED {
                if code.contains(needle) {
                    found.push(format!("{}: {needle}", file.display()));
                }
            }
        }
    }
    found
}

#[test]
fn the_decision_layer_uses_explicit_checked_arithmetic() {
    let found = offences(&repo_root());
    assert!(
        found.is_empty(),
        "判定层出现了静默截断算术，改为显式检查并给出拒绝：{found:#?}"
    );
}

#[test]
fn the_guard_flags_a_synthetic_saturating_expression() {
    let root = PathBuf::from("target/fixtures/arithmetic-guard");
    drop(std::fs::remove_dir_all(&root));
    let file = root.join("src/app/decide/bypass.rs");
    std::fs::create_dir_all(file.parent().expect("有父目录")).expect("夹具目录可建");
    std::fs::write(
        &file,
        "fn f(total: u64) -> u64 { total.saturating_sub(1) }\nfn g() -> Vec<u8> { Vec::new() }\n",
    )
    .expect("夹具可写");
    let found = offences(&root);
    assert_eq!(found.len(), 1, "没有折默认值的写法不应被报红：{found:#?}");
    assert!(
        found[0].ends_with("bypass.rs: saturating_sub("),
        "{found:#?}"
    );
}

/// 判定层的薄包装与 core 的换算必须逐点一致：0、未对齐、整除与 `u64` 边界。
#[test]
fn app_sector_helpers_delegate_to_the_core_implementation() {
    let sector = SectorSize::new(512).expect("512 在几何允许集合内");
    for bytes in [0u64, 1, 511, 512, 513, 1023, 1024, u64::MAX - 1, u64::MAX] {
        assert_eq!(
            diskedit::app::decide::step::sectors_floor(bytes, 512),
            Some(units::sectors_floor(bytes, sector)),
            "sectors_floor 在 {bytes} 上偏离 core"
        );
        assert_eq!(
            diskedit::app::decide::step::sectors_ceil(bytes, 512),
            units::sectors_ceil(bytes, sector),
            "sectors_ceil 在 {bytes} 上偏离 core"
        );
    }
    // 扇区尺寸非法时两处都必须拒绝，不能一边收下一边跪下取整。
    assert_eq!(diskedit::app::decide::step::sectors_floor(1000, 3), None);
    assert_eq!(diskedit::app::decide::step::sectors_ceil(1000, 3), None);
}

/// 向上取整与向下取整在边界上只能相差 0 或 1 个扇区。
#[test]
fn sector_rounding_brackets_every_boundary() {
    let sector = SectorSize::new(512).expect("512 在几何允许集合内");
    for bytes in [0u64, 1, 511, 512, 513, 1023, 1024, u64::MAX - 1, u64::MAX] {
        let floor = units::sectors_floor(bytes, sector);
        let ceil = units::sectors_ceil(bytes, sector).expect("除以 512 的计数不会溢出");
        assert_eq!(floor, bytes / 512, "floor 必须等于整除结果");
        let step = if bytes.is_multiple_of(512) { 0 } else { 1 };
        assert_eq!(ceil - floor, step, "{bytes} 的 floor/ceil 间距不对");
    }
}

/// 每个步骤种类一份代表，供访问方式一致性闸门遍历。
fn every_step_kind() -> Vec<StepKind> {
    let path = PathBuf::from("disk");
    vec![
        StepKind::Inspect,
        StepKind::Check { partition: 1 },
        StepKind::ListRecords,
        StepKind::VerifyRecord {
            token: "0123".to_owned(),
        },
        StepKind::ScanRecords,
        StepKind::WriteTable {
            format: TableFormat::Gpt,
            segment_size: 512,
            stamp: [0; 32],
            segments: Vec::new(),
        },
        StepKind::AddPartition {
            format: TableFormat::Mbr,
            start_lba: 0,
            sectors: 1,
            type_guid: Guid([0; 16]),
            name: "p".to_owned(),
            part_number: None,
            unique: None,
        },
        StepKind::DeletePartition {
            format: TableFormat::Gpt,
            partition: 1,
        },
        StepKind::ResizePartition {
            format: TableFormat::Gpt,
            partition: 1,
            start_lba: 0,
            sectors: 1,
        },
        StepKind::SetProperty {
            partition: 1,
            property: ContentProperty::Label,
            value: PropertyValue::Text("p".to_owned()),
            content: ContentKind::Unknown,
        },
        StepKind::MakeFilesystem {
            partition: 1,
            filesystem: MkfsKind::Ext4,
            label: None,
        },
        StepKind::GrowFilesystem {
            partition: 1,
            filesystem: FsKind::Ext,
            bytes: 0,
        },
        StepKind::ShrinkFilesystem {
            partition: 1,
            filesystem: FsKind::Ext,
            bytes: 0,
        },
        StepKind::CopyPartition {
            source: 1,
            source_lba: 0,
            start_lba: 0,
            sectors: 1,
            chunk: 1,
        },
        StepKind::MovePartition {
            partition: 1,
            source_lba: 0,
            offset_sectors: 1,
            chunk: 1,
            ntfs_hidden: false,
        },
        StepKind::RefreshKernelView {
            disk: path.clone(),
            partition: 1,
            start_bytes: 0,
            bytes: 0,
        },
        StepKind::RecoverRecords {
            mode: RecoverMode::Undo,
        },
        StepKind::GrowFilesystemOnline {
            mount_point: path.clone(),
            device: path.clone(),
            disk: path.clone(),
            partition: 1,
            filesystem: FsKind::Ext,
            bytes: 0,
        },
        StepKind::ShrinkFilesystemOnline {
            mount_point: path.clone(),
            device: path.clone(),
            disk: path.clone(),
            partition: 1,
            filesystem: FsKind::Btrfs,
            bytes: 0,
        },
        StepKind::RebuildSwap {
            partition: 1,
            start_bytes: 0,
            bytes: 0,
        },
        StepKind::LvmPvShrink {
            partition: 1,
            start_bytes: 0,
            bytes: 0,
        },
        StepKind::LvmGrowChain {
            partition: 1,
            start_bytes: 0,
            old_bytes: 0,
            new_bytes: 0,
            grow_lv: false,
            lv: None,
        },
    ]
}

/// 计划是否要求声明区间必须与 `Access::writes_target_bytes` 完全一致。
///
/// 期望值取自 `Access`，实测值来自 `Plan::write`；plan.rs 若再长出第二份变体
/// 清单，两者就会在这里分叉。
#[test]
fn plan_region_requirement_follows_access_writes_target_bytes() {
    let identity = Fingerprint::strong([0x5a; 32]);
    for kind in every_step_kind() {
        let expects_regions = kind.access().writes_target_bytes();
        let accepted = Plan::write(vec![Step::new(kind.clone(), Vec::new())], identity).is_ok();
        assert_eq!(
            accepted, !expects_regions,
            "{kind:?} 的区间要求与 Access 判断不一致"
        );
    }
}
