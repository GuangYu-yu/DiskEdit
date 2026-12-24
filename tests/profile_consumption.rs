//! 档案字段消费：`Profile` 的每一列都要有对应的消费者。
//!
//! 动词列（`grow`/`shrink`/`attrs`/`check`/`mkfs`）与 [`Verb`] 变体一一对应，
//! 由 [`Profile::support`] 单点取用；其余非动词列的类型名必须在 `src/` 判定层被
//! 命名，否则该档案列写了却没人消费。
//!
//! `PENDING_REMOVAL` 列出暂时豁免消费审计的非动词列：移除后从此清单拿掉，闸随之
//! 收紧；清单里出现已经不存在的列会直接报红，防止豁免变成永久例外。清单为空时
//! 全部非动词列都必须有消费者。

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use diskedit_core::fs::catalog;
use diskedit_core::fs::{ContentKind, MountNeed, Program, ProgramKind, Support, Verb};

mod support;
/// 待删的非动词列；移除后从此清单删除，闸随之收紧。
const PENDING_REMOVAL: &[&str] = &[];

#[test]
fn verb_columns_match_the_verb_enum() {
    let catalog = read_catalog();
    let fields = profile_fields(&catalog);
    let verb_fields: BTreeSet<String> = fields
        .iter()
        .filter(|(name, _)| VERB_NAMES.contains(&name.as_str()))
        .map(|(name, _)| name.clone())
        .collect();
    let expected: BTreeSet<String> = VERB_NAMES.iter().map(|name| name.to_string()).collect();
    assert_eq!(verb_fields, expected, "Profile 动词列与 Verb 变体不一致");
}

#[test]
fn every_audited_non_verb_column_type_is_named_in_src() {
    let catalog = read_catalog();
    let fields = profile_fields(&catalog);
    let base = Path::new(env!("CARGO_MANIFEST_DIR"));
    let sources =
        support::collect_text(&support::root_src(base), &support::WalkOptions::rust_text())
            .expect("源码读取失败");
    let code = sources
        .iter()
        .map(|(_, text)| {
            support::code_only(text)
                .lines()
                .filter(|line| !line.trim_start().starts_with("use "))
                .collect::<Vec<_>>()
                .join("\n")
        })
        .collect::<Vec<_>>()
        .join("\n");

    let field_names: BTreeSet<String> = fields.iter().map(|(name, _)| name.clone()).collect();
    for pending in PENDING_REMOVAL {
        assert!(
            field_names.contains(*pending),
            "PENDING_REMOVAL 里的列 `{pending}` 在 Profile 已不存在，豁免应删除"
        );
    }

    for (field, type_name) in &fields {
        if VERB_NAMES.contains(&field.as_str()) || PENDING_REMOVAL.contains(&field.as_str()) {
            continue;
        }
        let named = code.match_indices(type_name.as_str()).any(|(index, _)| {
            let rest = &code[index + type_name.len()..];
            rest.chars()
                .next()
                .is_none_or(|next| !next.is_alphanumeric() && next != '_')
        });
        assert!(
            named,
            "档案列 `{field}` 的类型 `{type_name}` 在 src/ 没有被命名（无消费者）"
        );
    }
}

/// 一个档案动词列声明的去重程序集合。
fn cell_programs(kind: ContentKind, verb: Verb) -> Vec<Program> {
    let mut programs = Vec::new();
    if let Support::Tools(steps) = catalog::profile(kind).support(verb) {
        assert!(
            !steps.is_empty(),
            "{kind:?} 的 {verb:?} 列声称可用却没有步骤"
        );
        for step in steps {
            if !programs.contains(&step.program) {
                programs.push(step.program);
            }
        }
    }
    programs
}

/// 每个 (内容, 动词) 的代表步骤种类，覆盖离线与在线形态、LVM 收缩与增长链。
fn representative_steps(kind: ContentKind, verb: Verb) -> Vec<diskedit::app::decide::StepKind> {
    use diskedit::app::decide::StepKind;

    let online_grow = |filesystem| StepKind::GrowFilesystemOnline {
        mount_point: PathBuf::from("/mnt"),
        device: PathBuf::from("/dev/sda1"),
        disk: PathBuf::from("/dev/sda"),
        partition: 1,
        filesystem,
        bytes: 0,
    };
    let online_shrink = |filesystem| StepKind::ShrinkFilesystemOnline {
        mount_point: PathBuf::from("/mnt"),
        device: PathBuf::from("/dev/sda1"),
        disk: PathBuf::from("/dev/sda"),
        partition: 1,
        filesystem,
        bytes: 0,
    };
    match (kind, verb) {
        (ContentKind::Filesystem(_), Verb::Mkfs) => diskedit_core::fs::MkfsKind::ALL
            .into_iter()
            .find(|candidate| candidate.content() == kind)
            .map(|filesystem| {
                let label = diskedit_core::fs::FsLabel::new(
                    diskedit_core::fs::LabelChannel::Mkfs,
                    kind,
                    "DATA",
                )
                .expect("DATA is a valid mkfs label for this filesystem");
                vec![
                    StepKind::MakeFilesystem {
                        partition: 0,
                        filesystem,
                        label: None,
                    },
                    StepKind::MakeFilesystem {
                        partition: 0,
                        filesystem,
                        label: Some(label),
                    },
                ]
            })
            .unwrap_or_default(),
        (ContentKind::Filesystem(filesystem), Verb::Grow) => vec![
            StepKind::GrowFilesystem {
                partition: 0,
                filesystem,
                bytes: 0,
            },
            online_grow(filesystem),
        ],
        (ContentKind::Filesystem(filesystem), Verb::Shrink) => vec![
            StepKind::ShrinkFilesystem {
                partition: 0,
                filesystem,
                bytes: 0,
            },
            online_shrink(filesystem),
        ],
        (ContentKind::Swap, Verb::Grow) => vec![StepKind::RebuildSwap {
            partition: 0,
            start_bytes: 0,
            bytes: 0,
        }],
        (ContentKind::Lvm2Pv, Verb::Shrink) => vec![StepKind::LvmPvShrink {
            partition: 0,
            start_bytes: 0,
            bytes: 0,
        }],
        (ContentKind::Lvm2Pv, Verb::Grow) => vec![
            StepKind::LvmGrowChain {
                partition: 0,
                start_bytes: 0,
                old_bytes: 0,
                new_bytes: 0,
                lv_target: None,
            },
            StepKind::LvmGrowChain {
                partition: 0,
                start_bytes: 0,
                old_bytes: 0,
                new_bytes: 0,
                lv_target: Some(diskedit::app::decide::LvGrowTarget {
                    path: "vg/data".to_owned(),
                    target_bytes: 4 << 20,
                }),
            },
        ],
        _ => Vec::new(),
    }
}

/// Lvm2Pv 扩容链期望的档案程序集合：PV 收缩步骤程序加 grow_lv 专属的 LV
/// 观测与扩展工具。
fn lvm_grow_cell() -> Vec<Program> {
    let mut programs = cell_programs(ContentKind::Lvm2Pv, Verb::Shrink);
    for program in [
        catalog::LVM_LV_REPORT.program,
        catalog::LVM_LV_EXTEND.program,
        Program::from_kind(ProgramKind::Blkid),
    ] {
        if !programs.contains(&program) {
            programs.push(program);
        }
    }
    programs
}

/// 该代表步骤在对应档案单元之外真正需要的程序。
fn allowed_extra(kind: ContentKind, verb: Verb, program: Program) -> bool {
    if verb == Verb::Mkfs {
        let row = catalog::profile(kind);
        return row
            .type_readback
            .verified()
            .is_some_and(|(probe, _)| probe == program)
            || row
                .label_readback
                .verified()
                .is_some_and(|(reader, _, _)| reader == program);
    }
    if kind.filesystem().is_none() || !matches!(verb, Verb::Grow | Verb::Shrink) {
        return false;
    }
    let row = catalog::profile(kind);
    let mount_needed = row.mount != MountNeed::Never && row.support(verb).steps().is_some();
    if mount_needed
        && (program == catalog::MOUNT_STEP.program || program == catalog::UMOUNT_STEP.program)
    {
        return true;
    }
    row.size_readback
        .probe()
        .is_some_and(|(probe, _, _, _)| probe == program)
}

/// 一个动词列与其代表步骤集合的程序对账判据；输入可构造，供负例直接使用。
fn agreement_errors(
    kind: ContentKind,
    verb: Verb,
    cell: &[Program],
    steps: &[(diskedit::app::decide::StepKind, Vec<Program>)],
) -> Vec<String> {
    let mut errors = Vec::new();
    let union: Vec<Program> = steps
        .iter()
        .flat_map(|(_, programs)| programs.iter().copied())
        .collect();
    for program in cell {
        if !union.contains(program) {
            errors.push(format!(
                "{kind:?} 的 {verb:?} 档案程序 {program:?} 没有步骤种类声明它"
            ));
        }
    }
    for (step, programs) in steps {
        for program in programs {
            let extra = allowed_extra(kind, verb, *program);
            if !cell.contains(program) && !extra {
                errors.push(format!(
                    "{kind:?} 的 {verb:?} 步骤必需程序多出未登记来源的程序：{program:?}"
                ));
            }
        }
        if let diskedit::app::decide::StepKind::MakeFilesystem {
            filesystem,
            label: Some(_),
            ..
        } = step
            && let Some((reader, _, _)) = catalog::profile(filesystem.content())
                .label_readback
                .verified()
            && !programs.contains(&reader)
        {
            errors.push(format!(
                "{kind:?} 的 {verb:?} 带标签建卷步骤漏报标签回读程序：{reader:?}"
            ));
        }
    }
    errors
}

/// 每个族的每个动词列：档案步骤程序必须出现在步骤种类声明的必需程序里。
///
/// 必需程序集合只从 `StepKind::required_programs` 派生；代表覆盖离线、在线与
/// LVM 增长/收缩步骤，漂移（丢程序或多出未登记程序）就红。
#[test]
fn every_verb_cell_agrees_with_its_step_program_declaration() {
    use diskedit::app::decide::StepKind;

    let mut checked_steps = 0usize;
    let mut covered_tags = BTreeSet::new();
    let mut lvm_grow_lv = BTreeSet::new();
    for kind in ContentKind::ALL {
        for verb in Verb::ALL {
            let steps = representative_steps(kind, verb);
            if steps.is_empty() {
                continue;
            }
            for step in &steps {
                checked_steps += 1;
                covered_tags.insert(step.tag());
                if let StepKind::LvmGrowChain { lv_target, .. } = step {
                    lvm_grow_lv.insert(lv_target.is_some());
                }
            }
            let cell = if kind == ContentKind::Lvm2Pv && verb == Verb::Grow {
                lvm_grow_cell()
            } else {
                cell_programs(kind, verb)
            };
            let required: Vec<(StepKind, Vec<Program>)> = steps
                .into_iter()
                .map(|step| {
                    let programs = step.required_programs();
                    (step, programs)
                })
                .collect();
            for (step, programs) in &required {
                if let StepKind::LvmGrowChain { lv_target, .. } = step {
                    let grow_lv = lv_target.is_some();
                    for program in [
                        catalog::LVM_PV_REPORT.program,
                        catalog::LVM_VG_REPORT.program,
                        catalog::LVM_PV_RESIZE.program,
                    ] {
                        assert!(
                            programs.contains(&program),
                            "LvmGrowChain 必需程序缺少 {program:?}"
                        );
                    }
                    assert_eq!(
                        programs.contains(&catalog::LVM_LV_REPORT.program),
                        grow_lv,
                        "LvmGrowChain(grow_lv={grow_lv}) 的 lvs 必需性不符"
                    );
                    assert_eq!(
                        programs.contains(&catalog::LVM_LV_EXTEND.program),
                        grow_lv,
                        "LvmGrowChain(grow_lv={grow_lv}) 的 lvextend 必需性不符"
                    );
                }
            }
            let errors = agreement_errors(kind, verb, &cell, &required);
            assert!(
                errors.is_empty(),
                "{kind:?} 的 {verb:?} 与步骤声明不一致：\n{}",
                errors.join("\n")
            );
        }
    }
    assert!(
        checked_steps >= 70,
        "代表步骤覆盖不足（{checked_steps} < 70），门禁可能漏检"
    );
    for tag in [
        StepKind::GrowFilesystemOnline {
            mount_point: PathBuf::new(),
            device: PathBuf::new(),
            disk: PathBuf::new(),
            partition: 0,
            filesystem: diskedit_core::fs::FsKind::Ext,
            bytes: 0,
        }
        .tag(),
        StepKind::ShrinkFilesystemOnline {
            mount_point: PathBuf::new(),
            device: PathBuf::new(),
            disk: PathBuf::new(),
            partition: 0,
            filesystem: diskedit_core::fs::FsKind::Btrfs,
            bytes: 0,
        }
        .tag(),
        StepKind::LvmGrowChain {
            partition: 0,
            start_bytes: 0,
            old_bytes: 0,
            new_bytes: 0,
            lv_target: None,
        }
        .tag(),
    ] {
        assert!(covered_tags.contains(&tag), "代表步骤缺少类型码 {tag}");
    }
    assert_eq!(
        lvm_grow_lv,
        BTreeSet::from([false, true]),
        "代表步骤必须同时覆盖 grow_lv 的两种取值"
    );
}

#[test]
fn representative_step_deletions_turn_the_agreement_gate_red() {
    use diskedit::app::decide::StepKind;

    let kind = ContentKind::Filesystem(diskedit_core::fs::FsKind::Ext);
    let cell = cell_programs(kind, Verb::Grow);
    let representatives: Vec<(StepKind, Vec<Program>)> = representative_steps(kind, Verb::Grow)
        .into_iter()
        .map(|step| {
            let programs = step.required_programs();
            (step, programs)
        })
        .collect();
    assert!(
        agreement_errors(kind, Verb::Grow, &cell, &representatives).is_empty(),
        "基准代表集合应通过"
    );

    let mut missing_from_cell = cell.clone();
    let resize2fs = Program::from_kind(diskedit_core::fs::ProgramKind::Resize2fs);
    missing_from_cell.retain(|program| *program != resize2fs);
    let errors = agreement_errors(kind, Verb::Grow, &missing_from_cell, &representatives);
    assert!(
        errors.iter().any(|error| error.contains("Resize2fs")),
        "档案删除步骤程序必须判红：{errors:?}"
    );

    let mut missing_from_steps = representatives.clone();
    for (_, programs) in &mut missing_from_steps {
        programs.retain(|program| *program != resize2fs);
    }
    let errors = agreement_errors(kind, Verb::Grow, &cell, &missing_from_steps);
    assert!(
        errors.iter().any(|error| error.contains("Resize2fs")),
        "步骤声明删除档案程序必须判红：{errors:?}"
    );

    let empty: Vec<(StepKind, Vec<Program>)> = Vec::new();
    let errors = agreement_errors(kind, Verb::Grow, &cell, &empty);
    assert!(!errors.is_empty(), "没有任何代表步骤时不得通过");
}

#[test]
fn deleting_grow_lv_chain_tools_turns_the_agreement_gate_red() {
    use diskedit::app::decide::StepKind;

    let kind = ContentKind::Lvm2Pv;
    let cell = lvm_grow_cell();
    let catalog_programs = catalog::lvm_grow_chain_programs(true);
    for tool in [
        catalog::LVM_LV_REPORT.program,
        catalog::LVM_LV_EXTEND.program,
    ] {
        assert!(
            catalog_programs.contains(&tool),
            "grow_lv 链的程序清单缺少 {tool:?}"
        );
        assert!(
            cell.contains(&tool),
            "档案期望集合必须把 grow_lv 工具列为必需：{tool:?}"
        );
    }
    let representatives: Vec<(StepKind, Vec<Program>)> = representative_steps(kind, Verb::Grow)
        .into_iter()
        .map(|step| {
            let programs = step.required_programs();
            (step, programs)
        })
        .collect();
    assert!(
        agreement_errors(kind, Verb::Grow, &cell, &representatives).is_empty(),
        "基准 LVM 扩容链应通过"
    );

    for tool in [
        catalog::LVM_LV_REPORT.program,
        catalog::LVM_LV_EXTEND.program,
    ] {
        let mut deleted = representatives.clone();
        for (_, programs) in &mut deleted {
            programs.retain(|program| *program != tool);
        }
        let errors = agreement_errors(kind, Verb::Grow, &cell, &deleted);
        assert!(
            errors
                .iter()
                .any(|error| error.contains(&format!("{tool:?}"))),
            "从程序清单删掉 {tool:?} 必须判红：{errors:?}"
        );
    }
}

#[test]
fn omitting_mkfs_label_readback_turns_agreement_gate_red() {
    use diskedit::app::decide::StepKind;

    let kind = ContentKind::Filesystem(diskedit_core::fs::FsKind::Ext);
    let cell = cell_programs(kind, Verb::Mkfs);
    let reader = catalog::profile(kind)
        .label_readback
        .verified()
        .map(|(program, _, _)| program)
        .expect("ext registers a verified label read-back program");

    let complete: Vec<(StepKind, Vec<Program>)> = representative_steps(kind, Verb::Mkfs)
        .into_iter()
        .map(|step| {
            let mut programs = step.required_programs();
            if matches!(step, StepKind::MakeFilesystem { label: Some(_), .. })
                && !programs.contains(&reader)
            {
                programs.push(reader);
            }
            (step, programs)
        })
        .collect();
    assert!(
        agreement_errors(kind, Verb::Mkfs, &cell, &complete).is_empty(),
        "complete mkfs programs including label read-back must pass: {:?}",
        agreement_errors(kind, Verb::Mkfs, &cell, &complete)
    );

    let mut missing_reader = complete.clone();
    for (_, programs) in &mut missing_reader {
        programs.retain(|program| *program != reader);
    }
    let errors = agreement_errors(kind, Verb::Mkfs, &cell, &missing_reader);
    assert!(
        errors
            .iter()
            .any(|error| error.contains(&format!("{reader:?}"))),
        "deleting the label read-back program from every labeled mkfs step must turn agreement_errors red: {errors:?}"
    );

    // 不带卷标的建卷步骤不需要标签回读程序：漏报它只在带卷标时判红。
    let unlabeled: Vec<(StepKind, Vec<Program>)> = vec![(
        StepKind::MakeFilesystem {
            partition: 0,
            filesystem: diskedit_core::fs::MkfsKind::Ext4,
            label: None,
        },
        cell.clone()
            .into_iter()
            .chain([catalog::profile(kind)
                .type_readback
                .verified()
                .expect("ext type read-back")
                .0])
            .collect(),
    )];
    assert!(
        agreement_errors(kind, Verb::Mkfs, &cell, &unlabeled).is_empty(),
        "mkfs without a label must not be forced to declare the label read-back tool: {:?}",
        agreement_errors(kind, Verb::Mkfs, &cell, &unlabeled)
    );
}

#[test]
fn generated_uuid_tools_are_declared_nondeterministic() {
    use diskedit_core::fs::Determinism;

    for kind in ContentKind::ALL {
        let Some(write) = catalog::profile(kind).uuid_write else {
            continue;
        };
        if write.generated.is_some() {
            assert_eq!(
                write.program.determinism(),
                Determinism::Nondeterministic,
                "{kind:?} generates a random UUID with {:?} but is declared deterministic",
                write.program
            );
        }
    }
}

/// 每个 `StepKind` 变体都必须在 `required_programs` 的穷尽匹配里有声明。
///
/// 该闸读取 `step.rs` 源码：枚举体里的变体集合与 `required_programs` 内 `Self::`
/// 分支集合必须一致，且函数里不得用通配分支兜底。新增步骤种类漏登记程序会在此报红。
#[test]
fn every_step_kind_declares_its_required_programs() {
    let source = std::fs::read_to_string(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("src/app/decide/plan/step.rs"),
    )
    .expect("读取 step.rs 失败");
    let code = support::code_only(&source);
    let enum_start = code
        .find("pub enum StepKind {")
        .expect("找不到 StepKind 枚举");
    let enum_body = support::block_body(&code[enum_start..]);
    let mut variants = BTreeSet::new();
    for line in enum_body.lines() {
        let trimmed = line.trim();
        let name: String = trimmed
            .chars()
            .take_while(|c| c.is_alphanumeric() || *c == '_')
            .collect();
        if name.chars().next().is_some_and(|c| c.is_ascii_uppercase()) {
            variants.insert(name);
        }
    }
    assert!(
        variants.len() >= 19,
        "StepKind 变体普查命中过少：{variants:?}"
    );

    let function_start = code
        .find("pub fn required_programs")
        .expect("找不到 StepKind::required_programs");
    let rest = &code[function_start..];
    let end = rest[1..]
        .find("\n    pub fn ")
        .map_or(rest.len(), |offset| offset + 1);
    let function = &rest[..end];
    assert!(
        !function.contains("_ =>"),
        "required_programs 不得用通配分支吞掉未声明的新步骤种类"
    );
    let mut declared = BTreeSet::new();
    let mut cursor = 0;
    while let Some(index) = function[cursor..].find("Self::") {
        let start = cursor + index + "Self::".len();
        let name: String = function[start..]
            .chars()
            .take_while(|c| c.is_alphanumeric() || *c == '_')
            .collect();
        if !name.is_empty() {
            declared.insert(name);
        }
        cursor = start;
    }
    assert_eq!(
        declared, variants,
        "required_programs 的声明集合与 StepKind 变体集合不一致"
    );
}

const VERB_NAMES: &[&str] = &["grow", "shrink", "attrs", "check", "mkfs"];

fn read_catalog() -> String {
    std::fs::read_to_string(
        env!("CARGO_MANIFEST_DIR").to_owned() + "/crates/core/src/fs/catalog.rs",
    )
    .unwrap_or_else(|error| panic!("读 catalog.rs 失败: {error}"))
}

/// `Profile` 结构体的 (字段名, 类型名)。
fn profile_fields(catalog: &str) -> Vec<(String, String)> {
    let code = support::code_only(catalog);
    let start = code
        .find("pub struct Profile")
        .expect("catalog.rs 中找不到 `pub struct Profile`")
        + "pub struct Profile".len();
    let body = support::block_body(&code[start..]);
    body.lines()
        .filter_map(|line| {
            let line = line.trim().trim_end_matches(',');
            let (field, ty) = line.split_once(':')?;
            let field = field.trim().trim_start_matches("pub").trim();
            let ty = ty.trim();
            if field.is_empty() || ty.is_empty() {
                return None;
            }
            Some((field.to_owned(), ty.to_owned()))
        })
        .collect()
}
