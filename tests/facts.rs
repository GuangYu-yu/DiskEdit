//! 可枚举面的满射锚点：工具全集与登记元素双向相等，豁免与检查用例各有登记。
//!
//! 七个面各自有一个全集入口；这里不另存清单，全集在运行时取自入口本身。
//! 登记表只写"某个元素归哪个写点、由哪条用例守住"。

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use diskedit::app::cli::declared_entries;
use diskedit::app::report::LayoutField;
use diskedit_core::fs::{ContentKind, FsKind, Program};

mod support;
/// 可枚举的面。
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Face {
    CoreArea,
    Command,
    ExitCode,
    FsKind,
    LayoutField,
    CatalogRow,
    Doc,
}

impl Face {
    fn name(self) -> &'static str {
        match self {
            Face::CoreArea => "CoreArea",
            Face::Command => "Command",
            Face::ExitCode => "ExitCode",
            Face::FsKind => "FsKind",
            Face::LayoutField => "LayoutField",
            Face::CatalogRow => "CatalogRow",
            Face::Doc => "Doc",
        }
    }
}

/// 元素与写点的关系。
#[derive(Clone, Copy)]
enum Kind {
    /// 元素的每个取值都对应一处写点。
    Mapped,
    /// 元素由写点派生，另有一条用例守住分叉。
    Derived,
}

impl Kind {
    fn describe(self) -> &'static str {
        match self {
            Kind::Mapped => "映射",
            Kind::Derived => "派生",
        }
    }
}

/// 豁免的类别。
#[derive(Clone, Copy)]
enum Exemption {
    /// 内部结构，没有对外事实。
    Internal,
    /// 叙述性内容，不是机械事实。
    Narrative,
    /// 由生成器产出。
    Generated,
}

impl Exemption {
    fn describe(self) -> &'static str {
        match self {
            Exemption::Internal => "内部",
            Exemption::Narrative => "叙述",
            Exemption::Generated => "生成",
        }
    }
}

/// 一个面的登记：全集元素、写点路径、层级、关系与守用例。
struct FaceSpec {
    face: Face,
    elements: &'static [&'static str],
    owner: &'static str,
    kind: Kind,
    check: &'static str,
}

/// 不进满射核对的元素及其理由。
struct Exempted {
    face: Face,
    element: &'static str,
    reason: &'static str,
    exemption: Exemption,
}

const FACES: &[FaceSpec] = &[
    FaceSpec {
        face: Face::CoreArea,
        elements: &[
            "evidence.rs",
            "fingerprint.rs",
            "fs",
            "geometry",
            "lib.rs",
            "policy",
            "record",
            "region",
            "table",
            "text.rs",
            "write.rs",
        ],
        owner: "crates/core/src",
        kind: Kind::Mapped,
        check: "",
    },
    FaceSpec {
        face: Face::Command,
        elements: &[
            "layout",
            "records list",
            "records verify",
            "records show",
            "undo",
            "replay",
            "release",
            "resize",
            "move",
            "copy",
            "delete",
            "set",
            "check",
            "mkfs",
            "new",
            "add",
        ],
        owner: "src/app/cli/declare.rs",
        kind: Kind::Derived,
        check: "tests/inventory.rs::entry_matrix_matches_the_declared_entries",
    },
    FaceSpec {
        face: Face::ExitCode,
        elements: &[
            "SUCCESS",
            "INTERNAL",
            "USAGE",
            "REFUSED",
            "ENVIRONMENT",
            "PARTIAL",
            "UNSUPPORTED",
        ],
        owner: "src/app/report/exit.rs",
        kind: Kind::Derived,
        check: "tests/contract.rs::outcomes_and_refusals_map_to_the_seven_codes",
    },
    FaceSpec {
        face: Face::FsKind,
        elements: &[
            "Squashfs", "Erofs", "Ext", "Xfs", "Btrfs", "F2fs", "Exfat", "Vfat", "Ntfs", "HfsPlus",
            "Apfs", "Bcachefs", "Jfs", "Reiserfs", "Udf",
        ],
        owner: "crates/core/src/fs/profile.rs",
        kind: Kind::Mapped,
        check: "",
    },
    FaceSpec {
        face: Face::LayoutField,
        elements: &[
            "label",
            "damaged",
            "sector_size",
            "size_bytes",
            "disk_guid",
            "last_part",
            "partitions",
            "coexisting_issues",
        ],
        owner: "src/app/report/mod.rs",
        kind: Kind::Derived,
        check: "tests/report_fields.rs::layout_json_and_text_cover_every_defined_field",
    },
    FaceSpec {
        face: Face::CatalogRow,
        elements: &[
            "squashfs",
            "erofs",
            "ext",
            "xfs",
            "btrfs",
            "f2fs",
            "exfat",
            "vfat",
            "ntfs",
            "hfsplus",
            "apfs",
            "bcachefs",
            "jfs",
            "reiserfs",
            "udf",
            "swap",
            "lvm2_pv",
            "luks",
            "bitlocker",
            "unknown",
        ],
        owner: "crates/core/src/fs/catalog.rs",
        kind: Kind::Derived,
        check: "tests/invariants.rs::every_content_kind_has_exactly_one_catalog_row",
    },
    FaceSpec {
        face: Face::Doc,
        elements: &[
            "catalogue.json",
            "policy.md",
            "en/capability-matrix.md",
            "en/exit-codes.md",
            "en/internals.md",
            "en/interop.md",
            "en/reference.md",
            "zh/capability-matrix.md",
            "zh/exit-codes.md",
            "zh/internals.md",
            "zh/interop.md",
            "zh/reference.md",
        ],
        owner: "docs",
        kind: Kind::Derived,
        check: "tests/generated_docs.rs::generated_docs_match_their_sources",
    },
];

const EXEMPT: &[Exempted] = &[
    Exempted {
        face: Face::CoreArea,
        element: "lib.rs",
        reason: "模块声明与再导出，没有独立事实",
        exemption: Exemption::Internal,
    },
    Exempted {
        face: Face::Doc,
        element: "policy.md",
        reason: "设计理由，不是机械事实",
        exemption: Exemption::Narrative,
    },
    Exempted {
        face: Face::Doc,
        element: "en/internals.md",
        reason: "设计理由，不是机械事实",
        exemption: Exemption::Narrative,
    },
    Exempted {
        face: Face::Doc,
        element: "en/interop.md",
        reason: "设计理由，不是机械事实",
        exemption: Exemption::Narrative,
    },
    Exempted {
        face: Face::Doc,
        element: "zh/internals.md",
        reason: "设计理由，不是机械事实",
        exemption: Exemption::Narrative,
    },
    Exempted {
        face: Face::Doc,
        element: "zh/interop.md",
        reason: "设计理由，不是机械事实",
        exemption: Exemption::Narrative,
    },
    Exempted {
        face: Face::Doc,
        element: "catalogue.json",
        reason: "由 docsgen 生成，逐字比对用例已覆盖",
        exemption: Exemption::Generated,
    },
];

/// 每个面的工具全集。
#[derive(Default)]
struct Derived {
    core_area: BTreeSet<String>,
    command: BTreeSet<String>,
    exit_code: BTreeSet<String>,
    fs_kind: BTreeSet<String>,
    layout_field: BTreeSet<String>,
    catalog_row: BTreeSet<String>,
    doc: BTreeSet<String>,
}

impl Derived {
    fn get(&self, face: Face) -> &BTreeSet<String> {
        match face {
            Face::CoreArea => &self.core_area,
            Face::Command => &self.command,
            Face::ExitCode => &self.exit_code,
            Face::FsKind => &self.fs_kind,
            Face::LayoutField => &self.layout_field,
            Face::CatalogRow => &self.catalog_row,
            Face::Doc => &self.doc,
        }
    }

    fn set_of(&mut self, face: Face) -> &mut BTreeSet<String> {
        match face {
            Face::CoreArea => &mut self.core_area,
            Face::Command => &mut self.command,
            Face::ExitCode => &mut self.exit_code,
            Face::FsKind => &mut self.fs_kind,
            Face::LayoutField => &mut self.layout_field,
            Face::CatalogRow => &mut self.catalog_row,
            Face::Doc => &mut self.doc,
        }
    }
}

fn root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn core_areas(base: &Path) -> BTreeSet<String> {
    support::dir_entry_names(&base.join("crates/core/src"))
}

fn docs(base: &Path) -> BTreeSet<String> {
    let directory = base.join("docs");
    support::collect_relative(std::slice::from_ref(&directory), &directory, None)
}

/// 从源码文本里取 `pub const <大写名>: u8 = ...` 的常量名。
fn exit_codes(text: &str) -> Vec<String> {
    let mut names = Vec::new();
    for line in text.lines() {
        let Some(rest) = line.trim().strip_prefix("pub const ") else {
            continue;
        };
        let Some((name, _)) = rest.split_once(": u8 =") else {
            continue;
        };
        let name = name.trim();
        let uppercase = !name.is_empty()
            && name.chars().all(|character| {
                character.is_ascii_uppercase() || character.is_ascii_digit() || character == '_'
            });
        if uppercase {
            names.push(name.to_owned());
        }
    }
    names
}

fn real_derived() -> Derived {
    let base = root();
    let mut derived = Derived::default();
    derived.set_of(Face::CoreArea).extend(core_areas(&base));
    derived
        .set_of(Face::Command)
        .extend(declared_entries().map(str::to_owned));
    derived
        .set_of(Face::ExitCode)
        .extend(exit_codes(include_str!("../src/app/report/exit.rs")));
    derived
        .set_of(Face::FsKind)
        .extend(FsKind::ALL.iter().map(|kind| format!("{kind:?}")));
    derived
        .set_of(Face::LayoutField)
        .extend(LayoutField::ALL.iter().map(|field| field.name().to_owned()));
    derived
        .set_of(Face::CatalogRow)
        .extend(ContentKind::ALL.iter().map(|kind| kind.as_str().to_owned()));
    derived.set_of(Face::Doc).extend(docs(&base));
    derived
}

/// 检查用例引用形如 `tests/xxx.rs::fn_name`，文件存在且含该函数定义。
fn check_exists(base: &Path, reference: &str) -> bool {
    let Some((file, function)) = reference.split_once("::") else {
        return false;
    };
    let path = base.join(file);
    let Ok(text) = std::fs::read_to_string(&path) else {
        return false;
    };
    support::code_only(&text).contains(&format!("fn {function}("))
}

/// 元素在写点上可观察：目录写点下要有同名项，文件写点的正文里要有这个名字。
fn observed_at_write_point(base: &Path, owner: &str, element: &str) -> bool {
    let path = base.join(owner);
    if path.is_dir() {
        return path.join(element).exists();
    }
    let Ok(text) = std::fs::read_to_string(&path) else {
        return false;
    };
    contains_token(&support::code_only(&text), element)
}

/// 按标识符边界找名字，避免 `Ext` 命中 `Ext2`。
fn contains_token(text: &str, name: &str) -> bool {
    text.match_indices(name).any(|(index, _)| {
        let before = text[..index].chars().next_back();
        let after = text[index + name.len()..].chars().next();
        before.is_none_or(|character| !character.is_alphanumeric() && character != '_')
            && after.is_none_or(|character| !character.is_alphanumeric() && character != '_')
    })
}

fn audit(
    faces: &[FaceSpec],
    derived: &Derived,
    exempted: &[Exempted],
    base: &Path,
) -> Result<(), Vec<String>> {
    let mut errors = Vec::new();

    for spec in faces {
        let available = derived.get(spec.face);
        let registered: BTreeSet<String> = spec
            .elements
            .iter()
            .map(|name| (*name).to_owned())
            .collect();

        let missing: Vec<&str> = available
            .iter()
            .map(String::as_str)
            .filter(|name| !registered.contains(*name))
            .collect();
        if !missing.is_empty() {
            errors.push(format!(
                "{} 未登记：{}",
                spec.face.name(),
                missing.join("、")
            ));
        }

        let unknown: Vec<&str> = spec
            .elements
            .iter()
            .copied()
            .filter(|name| !available.contains(*name))
            .collect();
        if !unknown.is_empty() {
            errors.push(format!(
                "{} 登记了不存在：{}",
                spec.face.name(),
                unknown.join("、")
            ));
        }

        let exempt_here: BTreeSet<&str> = exempted
            .iter()
            .filter(|item| item.face == spec.face)
            .map(|item| item.element)
            .collect();
        let live = spec
            .elements
            .iter()
            .any(|name| !exempt_here.contains(*name));
        if live && !base.join(spec.owner).exists() {
            errors.push(format!(
                "{} 的写点不存在：{}（{}）",
                spec.face.name(),
                spec.owner,
                spec.kind.describe()
            ));
        }

        match spec.kind {
            Kind::Mapped => {
                for element in spec
                    .elements
                    .iter()
                    .filter(|name| !exempt_here.contains(*name))
                {
                    if !observed_at_write_point(base, spec.owner, element) {
                        errors.push(format!(
                            "{} 的元素 {} 在写点 {} 上观察不到",
                            spec.face.name(),
                            element,
                            spec.owner
                        ));
                    }
                }
                if !spec.check.is_empty() && !check_exists(base, spec.check) {
                    errors.push(format!(
                        "{} 的检查用例不存在：{}",
                        spec.face.name(),
                        spec.check
                    ));
                }
            }
            Kind::Derived => {
                if spec.check.is_empty() {
                    errors.push(format!("{} 是派生面却没有检查用例", spec.face.name()));
                } else if !check_exists(base, spec.check) {
                    errors.push(format!(
                        "{} 的检查用例不存在：{}",
                        spec.face.name(),
                        spec.check
                    ));
                }
            }
        }
    }

    let mut seen: BTreeSet<(Face, &str)> = BTreeSet::new();
    for item in exempted {
        if item.reason.trim().is_empty() {
            errors.push(format!(
                "{} 的豁免 {} 缺少理由（{}）",
                item.face.name(),
                item.element,
                item.exemption.describe()
            ));
        }
        if !seen.insert((item.face, item.element)) {
            errors.push(format!(
                "{} 的豁免 {} 重复登记",
                item.face.name(),
                item.element
            ));
        }
        match faces.iter().find(|spec| spec.face == item.face) {
            Some(spec) => {
                if !spec.elements.contains(&item.element) {
                    errors.push(format!(
                        "{} 的豁免 {} 不在登记元素里",
                        item.face.name(),
                        item.element
                    ));
                }
            }
            None => errors.push(format!(
                "{} 的豁免 {} 没有对应面",
                item.face.name(),
                item.element
            )),
        }
    }

    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors)
    }
}

#[test]
fn every_face_covers_its_enumerated_set() {
    let base = root();
    audit(FACES, &real_derived(), EXEMPT, &base)
        .unwrap_or_else(|errors| panic!("{}", errors.join("\n")));
}

/// 最小合法夹具：一个面、一个元素，写点是一个临时文件。
fn fixture() -> (Vec<FaceSpec>, Derived, Vec<Exempted>) {
    let faces = vec![FaceSpec {
        face: Face::CoreArea,
        elements: &["Alpha"],
        owner: "src/write.rs",
        kind: Kind::Mapped,
        check: "",
    }];
    let mut derived = Derived::default();
    derived.set_of(Face::CoreArea).insert("Alpha".to_owned());
    (faces, derived, Vec::new())
}

/// 夹具用的临时目录：写点文件里写着夹具元素，不依赖仓库里的真实文件。
///
/// 每个进程内递增编号，同一进程并行调用也不会共用并互删。
fn fixture_base() -> PathBuf {
    static SERIAL: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let serial = SERIAL.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let base = std::env::temp_dir().join(format!("diskedit-facts-{}-{serial}", std::process::id()));
    let src = base.join("src");
    std::fs::create_dir_all(&src).expect("临时目录可建");
    std::fs::write(src.join("write.rs"), "pub struct Alpha;\n").expect("夹具文件可写");
    base
}

#[test]
fn positive_controls_reject_each_defect() {
    let base = fixture_base();

    let (faces, derived, exempted) = fixture();
    assert!(
        audit(&faces, &derived, &exempted, &base).is_ok(),
        "夹具本身应通过"
    );

    let (faces, mut derived, exempted) = fixture();
    derived.set_of(Face::CoreArea).insert("beta".to_owned());
    let errors = audit(&faces, &derived, &exempted, &base).expect_err("工具全集多出的元素应被拒绝");
    assert!(
        errors.iter().any(|error| error.contains("未登记")),
        "{errors:?}"
    );

    let (mut faces, derived, exempted) = fixture();
    faces[0].elements = &["alpha", "beta"];
    let errors = audit(&faces, &derived, &exempted, &base).expect_err("登记多出的元素应被拒绝");
    assert!(
        errors.iter().any(|error| error.contains("登记了不存在")),
        "{errors:?}"
    );

    let (faces, derived, _) = fixture();
    let exempted = vec![Exempted {
        face: Face::CoreArea,
        element: "gamma",
        reason: "示例理由",
        exemption: Exemption::Narrative,
    }];
    let errors = audit(&faces, &derived, &exempted, &base).expect_err("豁免未登记元素应被拒绝");
    assert!(
        errors.iter().any(|error| error.contains("gamma")),
        "{errors:?}"
    );

    let (faces, derived, _) = fixture();
    let exempted = vec![Exempted {
        face: Face::CoreArea,
        element: "alpha",
        reason: "",
        exemption: Exemption::Internal,
    }];
    let errors = audit(&faces, &derived, &exempted, &base).expect_err("豁免缺少理由应被拒绝");
    assert!(
        errors.iter().any(|error| error.contains("缺少理由")),
        "{errors:?}"
    );

    let (mut faces, derived, exempted) = fixture();
    faces[0].owner = "src/nope.rs";
    let errors = audit(&faces, &derived, &exempted, &base).expect_err("不存在的写点应被拒绝");
    assert!(
        errors.iter().any(|error| error.contains("src/nope.rs")),
        "{errors:?}"
    );

    let (mut faces, derived, exempted) = fixture();
    faces[0].kind = Kind::Derived;
    faces[0].check = "tests/nope.rs::nope";
    let errors = audit(&faces, &derived, &exempted, &base).expect_err("不存在的检查用例应被拒绝");
    assert!(
        errors.iter().any(|error| error.contains("tests/nope.rs")),
        "{errors:?}"
    );

    let (mut faces, mut derived, exempted) = fixture();
    faces[0].elements = &["Alpha", "Beta"];
    derived.set_of(Face::CoreArea).insert("Beta".to_owned());
    let errors =
        audit(&faces, &derived, &exempted, &base).expect_err("写点上观察不到的元素应被拒绝");
    assert!(
        errors
            .iter()
            .any(|error| error.contains("Beta") && error.contains("观察不到")),
        "{errors:?}"
    );

    std::fs::remove_dir_all(&base).expect("临时目录可移除");
}

#[test]
fn exit_codes_are_declared_only_in_exit_rs() {
    let base = root();
    let sources = support::collect_text(
        &support::root_src(&base),
        &support::WalkOptions::rust_text(),
    )
    .expect("源码读取失败");
    let mut located: Vec<(String, Vec<String>)> = Vec::new();
    for (path, text) in sources {
        let names = exit_codes(&text);
        if !names.is_empty() {
            let relative = path
                .strip_prefix(&base)
                .expect("路径位于仓库根之下")
                .to_string_lossy()
                .replace('\\', "/");
            located.push((relative, names));
        }
    }

    assert_eq!(
        located.len(),
        1,
        "退出码只在 src/app/report/exit.rs 声明：{located:?}"
    );
    assert_eq!(located[0].0, "src/app/report/exit.rs");
    assert_eq!(located[0].1.len(), 7, "退出码恰好七处：{located:?}");
    let unique: BTreeSet<&str> = located[0].1.iter().map(String::as_str).collect();
    assert_eq!(unique.len(), 7, "七个常量名互不重复");
}

fn assert_unique(label: &str, names: Vec<String>) {
    let mut seen = BTreeSet::new();
    for name in &names {
        assert!(!name.is_empty(), "{label} 存在空名字");
        assert!(seen.insert(name.clone()), "{label} 名字重复：{name}");
    }
}

#[test]
fn enumerated_names_are_unique() {
    assert_unique(
        "FsKind",
        FsKind::ALL.iter().map(|kind| format!("{kind:?}")).collect(),
    );
    assert_unique(
        "LayoutField",
        LayoutField::ALL
            .iter()
            .map(|field| field.name().to_owned())
            .collect(),
    );
    assert_unique(
        "CatalogRow",
        ContentKind::ALL
            .iter()
            .map(|kind| kind.as_str().to_owned())
            .collect(),
    );
    assert_unique("Command", declared_entries().map(str::to_owned).collect());
}

/// 从净化器后的源码文本抽取所有 `ProgramKind::<名称>` 中的名称。
fn program_kind_tokens(code: &str) -> Vec<String> {
    let mut names = Vec::new();
    let mut rest = code;
    while let Some(at) = rest.find("ProgramKind::") {
        rest = &rest[at + "ProgramKind::".len()..];
        let end = rest
            .find(|ch: char| !ch.is_ascii_alphanumeric() && ch != '_')
            .unwrap_or(rest.len());
        names.push(rest[..end].to_owned());
        rest = &rest[end..];
    }
    names
}

#[test]
fn tools_table_covers_every_program_identity_exactly_once() {
    let base = root();
    let tools = base.join("src/platform/linux/tools.rs");
    let text = std::fs::read_to_string(&tools).expect("linux/tools.rs 可读");
    // 只扫 TOOLS 表声明区域；表外的计数断言引用 `ProgramKind::COUNT`，不是身份行。
    let start = text.find("const TOOLS:").expect("缺少 TOOLS 表");
    let end = text[start..].find("];").expect("TOOLS 表右括号") + start;
    let rows = program_kind_tokens(&support::code_only(&text[start..end]));

    let expected: BTreeSet<String> = Program::ALL
        .iter()
        .map(|program| format!("{:?}", program.kind()))
        .collect();

    let mut actual: BTreeSet<String> = BTreeSet::new();
    let mut duplicates: Vec<String> = Vec::new();
    for name in &rows {
        if !actual.insert(name.clone()) {
            duplicates.push(name.clone());
        }
    }

    let missing: Vec<&str> = expected
        .iter()
        .map(String::as_str)
        .filter(|name| !actual.contains(*name))
        .collect();
    let extra: Vec<&str> = actual
        .iter()
        .map(String::as_str)
        .filter(|name| !expected.contains(*name))
        .collect();

    let mut errors = Vec::new();
    if rows.len() != Program::COUNT {
        errors.push(format!(
            "TOOLS 表行数 {} 与登记身份数 {} 不一致",
            rows.len(),
            Program::COUNT
        ));
    }
    if !missing.is_empty() {
        errors.push(format!("TOOLS 表缺少身份：{}", missing.join("、")));
    }
    if !extra.is_empty() {
        errors.push(format!("TOOLS 表登记了不存在的身份：{}", extra.join("、")));
    }
    if !duplicates.is_empty() {
        errors.push(format!("TOOLS 表身份重复：{}", duplicates.join("、")));
    }
    assert!(errors.is_empty(), "{}", errors.join("\n"));
}
