//! 决策层算术守卫：`src/app/decide` 只允许显式检查过的算术。
//!
//! `saturating_*` 会把溢出折成一个"看起来合法"的数继续走决策，`unwrap_or_default`
//! 会把缺失折成零值；两者在判定层都会把错误变成静默的默认值。逐点替换防不住下一次
//! 新增，所以这里把规则做成扫描：判定层再出现同类写法即红。观察层只做只读展示，
//! 饱和截断在那里是"窗口截到可用范围"的明确语义，不在此守卫内。
//!
//! 裸 `+`/`-`/`*` 不在本扫描内：当前差值只在比较确定方向或区间包含后计算，
//! 计数与字节常量也有解析边界；对所有裸算术做文本扫描会把这些已证明安全的
//! 表达式与真正的溢出混为一谈。新增无法由前置不变量证明的区间运算时，应直接
//! 使用 checked_* 并补充边界行为测试，而不是扩张成噪音很大、把安全表达式也拦下的符号扫描。

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use diskedit::app::decide::{Plan, PropertyValue, Refusal, Step, StepKind};
use diskedit::app::observe::{ContentProperty, RecoverMode, TableFormat};
use diskedit_core::fingerprint::Fingerprint;
use diskedit_core::fs::{ContentKind, FsKind, MkfsKind};
use diskedit_core::geometry::{SectorSize, units};

mod support;

use support::code_only;
/// 受守卫的判定层：判定与它直接消费的 LVM 决策代码。
const LAYERS: [&str; 2] = ["src/app/decide", "src/app/lvm/mod.rs"];
/// 守卫至少应看到的 Rust 文件数；目录或路径失效导致空扫时直接失败。
const MIN_GUARDED_FILES: usize = 20;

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

fn offences(root: &Path) -> Vec<String> {
    let mut found = Vec::new();
    for layer in LAYERS {
        let path = root.join(layer);
        if !path.exists() {
            continue;
        }
        let files = support::collect_paths(&[path], &support::WalkOptions::rust_paths())
            .expect("源码遍历失败");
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

fn guarded_files(root: &Path) -> Result<Vec<PathBuf>, String> {
    let mut files = Vec::new();
    for layer in LAYERS {
        let path = root.join(layer);
        if !path.exists() {
            return Err(format!("受守卫目录或文件不存在：{}", path.display()));
        }
        let found = support::collect_paths(&[path], &support::WalkOptions::rust_paths())
            .map_err(|errors| format!("源码遍历失败：{}", errors.join("; ")))?;
        if found.is_empty() {
            return Err(format!("受守卫路径没有发现 Rust 文件：{layer}"));
        }
        files.extend(found);
    }
    if files.len() < MIN_GUARDED_FILES {
        return Err(format!(
            "受守卫文件数异常缩水：只扫描到 {} 个，至少应有 {MIN_GUARDED_FILES} 个",
            files.len()
        ));
    }
    Ok(files)
}

fn offences_in(files: &[PathBuf]) -> Vec<String> {
    let mut found = Vec::new();
    for file in files {
        let text = std::fs::read_to_string(file).expect("逻辑层源文件可读");
        let code = code_only(&text);
        for needle in BANNED {
            if code.contains(needle) {
                found.push(format!("{}: {needle}", file.display()));
            }
        }
    }
    found
}

#[test]
fn the_decision_layer_uses_explicit_checked_arithmetic() {
    let files = guarded_files(&repo_root()).unwrap_or_else(|error| panic!("{error}"));
    let found = offences_in(&files);
    assert!(
        found.is_empty(),
        "判定层出现了静默截断算术，改为显式检查并给出拒绝：{found:#?}"
    );
}

#[test]
fn the_arithmetic_guard_fails_when_a_guarded_layer_is_missing() {
    let root = PathBuf::from("target/fixtures/arithmetic-guard-missing");
    drop(std::fs::remove_dir_all(&root));
    std::fs::create_dir_all(root.join("src/app/decide")).expect("夹具目录可建");
    let error = guarded_files(&root).expect_err("缺失的受守卫层不得静默按空扫描通过");
    assert!(error.contains("受守卫"), "{error}");
}

#[test]
fn the_arithmetic_guard_fails_when_the_guarded_file_floor_is_not_met() {
    let root = PathBuf::from("target/fixtures/arithmetic-guard-short");
    drop(std::fs::remove_dir_all(&root));
    std::fs::create_dir_all(root.join("src/app/decide")).expect("夹具目录可建");
    std::fs::write(root.join("src/app/decide/one.rs"), "fn f() {}\n").expect("夹具文件可写");
    std::fs::create_dir_all(root.join("src/app/lvm")).expect("夹具目录可建");
    std::fs::write(root.join("src/app/lvm/mod.rs"), "fn g() {}\n").expect("夹具文件可写");
    let error = guarded_files(&root).expect_err("受守卫文件数低于下限必须失败");
    assert!(error.contains("缩水"), "{error}");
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

/// 夹具：`unwrap_or_default()` 折零值同样必须被守卫报红。
#[test]
fn the_guard_flags_other_banned_silent_default_forms() {
    let root = PathBuf::from("target/fixtures/arithmetic-guard-other");
    drop(std::fs::remove_dir_all(&root));
    let file = root.join("src/app/decide/bypass2.rs");
    std::fs::create_dir_all(file.parent().expect("有父目录")).expect("夹具目录可建");
    std::fs::write(
        &file,
        "fn h() -> Vec<u8> { Vec::new().unwrap_or_default() }\n",
    )
    .expect("夹具可写");
    let found = offences(&root);
    assert_eq!(found.len(), 1, "折默认值写法应被报红：{found:#?}");
    assert!(
        found[0].ends_with("bypass2.rs: unwrap_or_default()"),
        "{found:#?}"
    );
}

/// 判定层的薄包装与 core 的换算必须逐点一致：0、未对齐、整除与 `u64` 边界。
#[test]
fn app_sector_helpers_delegate_to_the_core_implementation() {
    let sector = SectorSize::new(512).expect("512 在几何允许集合内");
    for bytes in [0u64, 1, 511, 512, 513, 1023, 1024, u64::MAX - 1, u64::MAX] {
        assert_eq!(
            diskedit::app::decide::plan::step::sectors_floor(bytes, 512),
            Some(units::sectors_floor(bytes, sector)),
            "sectors_floor 在 {bytes} 上偏离 core"
        );
        assert_eq!(
            diskedit::app::decide::plan::step::sectors_ceil(bytes, 512),
            units::sectors_ceil(bytes, sector),
            "sectors_ceil 在 {bytes} 上偏离 core"
        );
    }
    // 扇区尺寸非法时两处都必须拒绝，不能一边收下一边跪下取整。
    assert_eq!(
        diskedit::app::decide::plan::step::sectors_floor(1000, 3),
        None
    );
    assert_eq!(
        diskedit::app::decide::plan::step::sectors_ceil(1000, 3),
        None
    );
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

// contract-sample: StepKind — every_step_kind() 为每个 StepKind 变体造一份代表构造值，供访问方式一致性遍历；
// 属构造契约样本。测试内已与 step.rs 源码抽取的生产全集做双向差集（生产−清单与清单−生产都断言为空）：
// 新增变体漏补代表值、或代表值改名失效，闸即红。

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
            intent: diskedit::app::decide::TableWriteIntent::Edit,
            format: TableFormat::Gpt,
            segment_size: 512,
            stamp: [0; 32],
            segments: Vec::new(),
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
            ntfs_hidden: false,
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
            lv_target: None,
        },
    ]
}

/// 取一个已构造 `StepKind` 的变体名：Debug 输出首段（`Check { .. }` / `Inspect` 的头部）。
fn step_variant_name(kind: &StepKind) -> String {
    let debug = format!("{kind:?}");
    debug
        .split(['{', '('])
        .next()
        .unwrap_or_default()
        .trim()
        .to_owned()
}

/// 代表清单与 `StepKind` 生产全集双向对账：生产有而清单漏一个、清单有而生产不存在
/// 多一个，都必须红。变体全集从 `step.rs` 源码文本抽取（`StepKind` 没有 `ALL` 常量）。
#[test]
fn every_step_kind_covers_the_enum_bidirectionally() {
    let base = Path::new(env!("CARGO_MANIFEST_DIR"));
    let source = std::fs::read_to_string(base.join("src/app/decide/plan/step.rs"))
        .unwrap_or_else(|error| panic!("读 step.rs 失败: {error}"));
    let enumerated = support::enum_variants(&support::code_only(&source), "StepKind");
    assert!(
        !enumerated.is_empty(),
        "未能从 step.rs 解析出任何 StepKind 变体"
    );

    let sample: BTreeSet<String> = every_step_kind().iter().map(step_variant_name).collect();

    let missing: Vec<&String> = enumerated.difference(&sample).collect();
    let stale: Vec<&String> = sample.difference(&enumerated).collect();
    assert!(
        missing.is_empty(),
        "every_step_kind() 漏了 StepKind 变体（新增变体必须补代表构造值）：{missing:?}"
    );
    assert!(
        stale.is_empty(),
        "every_step_kind() 引用了生产里不存在的 StepKind 变体：{stale:?}"
    );
    assert_eq!(
        sample.len(),
        every_step_kind().len(),
        "代表清单里有重复的 StepKind 变体"
    );
}

/// 计划是否要求声明区间必须与 `Access::writes_target_bytes` 完全一致。
///
/// 期望值取自 `Access`；写目标种类按 `Plan::write` 的精确拒绝结果断言，只读与外部
/// 状态种类走各自的合法构造口。plan.rs 若再长出第二份变体清单，两者会在这里分叉。
#[test]
fn plan_region_requirement_follows_access_writes_target_bytes() {
    let identity = Fingerprint::strong([0x5a; 32])
        .try_strong()
        .expect("强身份");
    let region = diskedit_core::region::Region::sized(0, 512).expect("表区间");
    let table = || {
        Step::new(
            StepKind::WriteTable {
                format: TableFormat::Gpt,
                intent: diskedit::app::decide::TableWriteIntent::Edit,
                segment_size: 512,
                stamp: [0; 32],
                segments: vec![diskedit::app::decide::plan::step::TableSegment {
                    region,
                    bytes: vec![0; 512],
                }],
            },
            vec![region],
        )
    };
    for kind in every_step_kind() {
        let expects_regions = kind.access().writes_target_bytes();
        let step = Step::new(kind.clone(), Vec::new());
        if !expects_regions {
            match kind.access() {
                diskedit::app::decide::Access::ReadOnly => {
                    assert_eq!(Plan::read_only(vec![step]).steps().len(), 1);
                }
                diskedit::app::decide::Access::WritesExternalState => {
                    let is_kernel_view = matches!(kind, StepKind::RefreshKernelView { .. });
                    let steps = if is_kernel_view {
                        vec![
                            table(),
                            step,
                            Step::new(
                                StepKind::LvmGrowChain {
                                    partition: 1,
                                    start_bytes: 0,
                                    old_bytes: 0,
                                    new_bytes: 512,
                                    lv_target: None,
                                },
                                vec![region],
                            ),
                        ]
                    } else {
                        vec![step]
                    };
                    let result = if matches!(kind, StepKind::RecoverRecords { .. }) {
                        Plan::recover_write(
                            steps,
                            identity,
                            diskedit::app::decide::RecordBinding::new(
                                identity.inner(),
                                b"record",
                                Vec::new(),
                            ),
                        )
                    } else {
                        Plan::write(steps, identity, support::write_context::for_stamp([0; 32]))
                    };
                    result.unwrap_or_else(|error| {
                        panic!("{kind:?} 的合法外部状态 shape 被拒绝：{error:?}")
                    });
                }
                diskedit::app::decide::Access::WritesTarget => unreachable!(),
            }
            continue;
        }

        // 每个写目标种类都先进入自身合法的最小 shape；只有受测步骤的 regions
        // 留空，避免 Move/Copy 先因缺表或别的 shape 错误而没有走到区间守卫。
        let mut steps = vec![step];
        if matches!(
            kind,
            StepKind::CopyPartition { .. } | StepKind::MovePartition { .. }
        ) {
            // 合法搬迁次序是数据先写、表后提交；只有受测数据步的 regions 为空。
            steps.push(table());
        }
        let error = Plan::write(steps, identity, support::write_context::for_stamp([0; 32]))
            .expect_err("写目标步骤没有声明区间必须拒绝");
        assert!(
            matches!(error, Refusal::PlanWriteStepWithoutRegion),
            "{kind:?} 应精确死于 PlanWriteStepWithoutRegion，实际为 {error:?}"
        );
    }
}
