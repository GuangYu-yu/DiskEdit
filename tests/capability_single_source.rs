//! 缩/扩与内容属性能力单点：能力事实只由档案（catalog）给出。
//!
//! 档案是"该内容能做什么、需要哪些程序、要不要探针、搬移时要修哪张表"的唯一承载。
//! 判定层与执行层都只消费档案，不得再按文件系统族名重新判断能力。

use std::collections::BTreeSet;
use std::path::Path;

use diskedit_core::fs::{ContentKind, Support, Verb, catalog};

mod support;
/// 判定/执行层允许保留的族名引用。当前为空：NTFS 的 HiddenSectors 已作为档案
/// 移动修复字段登记。新增条目必须先在档案登记对应字段，例外表只减不增。
const FAMILY_EXCEPTIONS: &[(&str, &str)] = &[];

/// 框架程序：临时挂载的 mount/umount 不属于文件系统族能力。
const FRAMEWORK_PROGRAMS: &[&str] = &["Mount", "Umount"];

#[test]
fn app_does_not_hardcode_family_capability() {
    let base = Path::new(env!("CARGO_MANIFEST_DIR"));
    let roots = [base.join("src")];
    let sources =
        support::collect_text(&roots, &support::WalkOptions::rust_text()).expect("源码读取失败");

    // 遍历必须真的落到生产代码上：根目录改名或过滤过宽时，空集合不能让闸空跑通过。
    let relative: Vec<String> = sources
        .iter()
        .map(|(path, _)| support::relative_path(base, path))
        .collect();
    for sentinel in [
        "src/app/execute/filesystem/resize.rs",
        "src/app/observe/resize.rs",
        "src/app/execute/filesystem/property.rs",
    ] {
        assert!(
            relative.iter().any(|path| path == sentinel),
            "能力单点闸没有扫到 {sentinel}；遍历根或扩展名过滤已失效"
        );
    }
    assert!(
        relative.len() >= 40,
        "能力单点闸只扫到 {} 个文件，遍历疑似失效",
        relative.len()
    );

    let mut errors = Vec::new();
    for (path, text) in &sources {
        let file = support::relative_path(base, path);
        // 平台层与命令行生成器另有职责：平台把身份翻成可执行名（由平台闸约束），
        // 生成器只读档案。能力选择规则覆盖其余全部 src 模块，包括 crate 根。
        if file.starts_with("src/platform/") || file.starts_with("src/bin/") {
            continue;
        }
        // `testing.rs` / `tests.rs` 由 `#[cfg(test)] mod` 引入，不属于生产代码。
        if matches!(
            path.file_name().and_then(|name| name.to_str()),
            Some("testing.rs" | "tests.rs")
        ) {
            continue;
        }
        let code = support::code_only(&support::non_test_code(text));
        // 折叠空白后再匹配记号：`Program :: from_kind`、`FsKind :: X` 这类写法
        // 编译后与紧凑写法完全等价，不能靠空格绕过闸。
        let squeezed_code: String = code.split_whitespace().collect();
        let mut saw_identity = false;
        let mut saw_kind = false;
        let mut saw_alias = false;
        for (line_no, line) in code.lines().enumerate() {
            let squeezed_line: String = line.split_whitespace().collect();
            if let Some(family) = fs_kind_family(&squeezed_line) {
                let allowed = FAMILY_EXCEPTIONS
                    .iter()
                    .any(|(allowed_file, allowed)| *allowed_file == file && *allowed == family);
                if !allowed {
                    errors.push(format!(
                        "{file}:{} 按族名 `{family}` 做能力判断：{}",
                        line_no + 1,
                        line.trim()
                    ));
                }
            }
            // 外部程序身份只在 core 的档案里出现；应用层需要程序时从步骤取。
            // 这是一条无例外的规则：没有按程序名分支、没有按种类选程序的表，
            // 也就没有第二份能力事实。
            if let Some(program) = program_literal(&squeezed_line) {
                saw_identity = true;
                errors.push(format!(
                    "{file}:{} 应用层写出程序身份 `Program::{program}`；程序只能来自 core 的步骤：{}",
                    line_no + 1,
                    line.trim()
                ));
            }
            // `Program::from_kind(kind)` 需要一个身份种类；应用层不能写种类。
            // 这里匹配裸 `ProgramKind` 与 `from_kind(`，这样把种类藏进类型别名
            // 或在类型路径上用 `<Program>::` 也躲不过。
            if squeezed_line.contains("ProgramKind")
                || squeezed_line.contains("from_kind(")
                || squeezed_line.contains("<Program>::")
                || squeezed_line.contains("Program::{")
                || squeezed_line.contains("Program::*")
            {
                saw_kind = true;
                errors.push(format!(
                    "{file}:{} 应用层写出程序身份种类或构造入口；身份只能来自 core 的步骤：{}",
                    line_no + 1,
                    line.trim()
                ));
            }
            // `Program` / `ProgramKind` 起别名，或给 `Program` 做类型别名，都会让
            // 上面的字面量检查失去意义。
            if squeezed_line.contains("Programas")
                || squeezed_line.contains("ProgramKindas")
                || (squeezed_line.starts_with("type") && squeezed_line.contains("=Program"))
            {
                saw_alias = true;
                errors.push(format!(
                    "{file}:{} 把程序身份类型起别名；程序只能从 core 的步骤取：{}",
                    line_no + 1,
                    line.trim()
                ));
            }
        }
        // 记号跨行拆开时，单行看不到；用整段折叠文本补一次文件级检查。
        if !saw_identity && squeezed_code.contains("Program::") {
            errors.push(format!(
                "{file} 出现跨行的程序身份记号；程序只能来自 core 的步骤"
            ));
        }
        if !saw_kind
            && (squeezed_code.contains("ProgramKind")
                || squeezed_code.contains("from_kind(")
                || squeezed_code.contains("<Program>::"))
        {
            errors.push(format!(
                "{file} 出现跨行的程序身份种类或构造入口；身份只能来自 core 的步骤"
            ));
        }
        if !saw_alias
            && (squeezed_code.contains("Programas") || squeezed_code.contains("ProgramKindas"))
        {
            errors.push(format!(
                "{file} 把程序身份类型起别名；程序只能从 core 的步骤取"
            ));
        }
        if (squeezed_code.contains("type") && squeezed_code.contains("=Program"))
            || (squeezed_code.contains("type") && squeezed_code.contains("=ProgramKind"))
        {
            errors.push(format!(
                "{file} 给程序身份类型做类型别名；程序只能从 core 的步骤取"
            ));
        }
    }
    assert!(errors.is_empty(), "能力单点闸发现回潮：{errors:#?}");
}

/// 平台层也不得把内容种类直接映射到程序身份。
///
/// 平台负责"程序身份 → 可执行名/调用方式"（`tools.rs` 的名称表），这是平台职责；
/// 但"哪种内容用哪个程序"属于 core 的档案。一个文件内同时出现内容判别与程序身份，
/// 通常就是在平台/来宾侧重建了一份能力表（例如来宾 worker 曾自写 FsKind→程序）。
#[test]
fn platform_does_not_remap_content_kinds_to_programs() {
    let base = Path::new(env!("CARGO_MANIFEST_DIR"));
    let roots = [base.join("src/platform")];
    let sources =
        support::collect_text(&roots, &support::WalkOptions::rust_text()).expect("源码读取失败");
    assert!(
        sources.len() >= 20,
        "平台闸只扫到 {} 个文件，遍历疑似失效",
        sources.len()
    );
    let mut errors = Vec::new();
    for (path, text) in &sources {
        let file = support::relative_path(base, path);
        let code = support::code_only(&support::non_test_code(text));
        let squeezed: String = code.split_whitespace().collect();
        let has_kind = ["FsKind", "ContentKind", "MkfsKind"]
            .iter()
            .any(|needle| squeezed.contains(needle));
        // `ProgramKind` 与 `from_kind` 同为构造程序身份的入口；别名/通配会让
        // 单纯的字面量检查失效，所以把别名与折叠空白形式也算进来。
        let has_identity = squeezed.contains("Program::")
            || squeezed.contains("ProgramKind::")
            || squeezed.contains("from_kind(")
            || squeezed.contains("<Program>::");
        let aliased = squeezed.contains("Programas")
            || squeezed.contains("ProgramKindas")
            || (squeezed.contains("type") && squeezed.contains("=Program"));
        // 平台只把收到的身份翻成可执行名，不需要自己造身份。`from_kind` /
        // `Program::` 在此一律禁止，避免把"种类→身份"拆到两个文件里各取一半。
        if squeezed.contains("from_kind(")
            || squeezed.contains("Program::")
            || squeezed.contains("<Program>::")
        {
            errors.push(format!(
                "{file} 在平台层构造程序身份：平台只消费 core 给出的身份"
            ));
        }
        if has_kind && (has_identity || aliased) {
            errors.push(format!(
                "{file} 同时出现内容判别与程序身份：能力映射必须在 core 的档案，平台只做身份到可执行名的翻译"
            ));
        }
    }
    assert!(
        errors.is_empty(),
        "平台层出现能力表的第二份表示：{errors:#?}"
    );
}

/// 尺寸回读的族表只能由档案给出：执行层不得再按族名选探针或决定回读对象。
///
/// 档案是"该族有没有只读尺寸探针、探针读设备还是挂载点、输出按哪种几何解析"的唯一
/// 承载。执行层再写一份白名单，新增或删除探针时两份表示必然分叉：一层认为无需回读，
/// 另一层仍在回读，或反过来把未经回读的工具退出码当作成功。
#[test]
fn execute_does_not_redeclare_the_size_readback_table() {
    let base = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut errors = Vec::new();

    for file in ["verify.rs", "online.rs"] {
        let source = std::fs::read_to_string(base.join("src/app/execute/filesystem").join(file))
            .unwrap_or_else(|error| panic!("读取 {file} 失败: {error}"));
        let code = support::code_only(&support::non_test_code(&source));
        for (line_index, line) in code.lines().enumerate() {
            if line.contains("FsKind::") {
                errors.push(format!(
                    "{file}:{} 按族名选尺寸探针或回读对象；回读方式必须来自 catalog::Profile：{}",
                    line_index + 1,
                    line.trim()
                ));
            }
        }
    }

    let resize = std::fs::read_to_string(base.join("src/app/execute/filesystem/resize.rs"))
        .expect("读取 resize.rs");
    let code = support::code_only(&support::non_test_code(&resize));
    for (needle, why) in [
        ("FsKind::Ext | FsKind::Ntfs", "以白名单决定是否回读"),
        ("kind == FsKind::Xfs", "以族名决定探针读挂载点"),
    ] {
        if code.contains(needle) {
            errors.push(format!("resize.rs 仍{why}：`{needle}`"));
        }
    }

    assert!(
        errors.is_empty(),
        "尺寸回读事实出现第二份表示：\n{}",
        errors.join("\n")
    );
}

/// 在线扩缩与 swap 重建的程序身份已经完全由档案的步骤给出；这两个文件里再出现
/// `Program::`，必然是同一事实的第二份表示（执行层不再需要知道程序名）。
#[test]
fn capability_execution_files_do_not_name_programs() {
    let base = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut errors = Vec::new();
    for file in ["online.rs", "swap.rs"] {
        let source = std::fs::read_to_string(base.join("src/app/execute/filesystem").join(file))
            .unwrap_or_else(|error| panic!("读取 {file} 失败: {error}"));
        let code = support::code_only(&support::non_test_code(&source));
        for (line_index, line) in code.lines().enumerate() {
            if line.contains("Program::") {
                errors.push(format!(
                    "{file}:{} 再次写出程序身份；该能力程序只能来自档案步骤：{}",
                    line_index + 1,
                    line.trim()
                ));
            }
        }
    }
    assert!(
        errors.is_empty(),
        "在线/swap 执行层出现程序身份的第二份表示：\n{}",
        errors.join("\n")
    );
}

/// 档案行自洽：支持项必须有步骤，不支持项必须给出理由；属性命令与卷标读回同源。
#[test]
fn catalog_rows_are_internally_consistent() {
    for kind in ContentKind::ALL {
        let row = catalog::profile(kind);
        for verb in Verb::ALL {
            match row.support(verb) {
                Support::Tools(steps) => {
                    assert!(!steps.is_empty(), "{kind:?} {verb:?} 登记为可用却没有步骤");
                }
                Support::Unsupported(why) => {
                    assert!(
                        !why.trim().is_empty(),
                        "{kind:?} {verb:?} 登记为不支持却没有理由"
                    );
                }
                Support::NotApplicable => {}
            }
        }
        // 写卷标的族必须同时登记写模板与回读出口；两处程序身份必须一致。
        if let Some(write) = row.label_write {
            let read = row
                .label_readback
                .verified()
                .unwrap_or_else(|| panic!("{kind:?} 写卷标却没有回读出口"));
            assert_eq!(read.0, write.program, "{kind:?} 卷标写与回读使用了不同程序");
        }
        // UUID 的写形式必须与回读出口同时存在或同时缺席。
        if row.uuid_write.is_some() {
            assert!(row.uuid_read.is_some(), "{kind:?} 写 UUID 却没有回读出口");
        }
    }
}

/// `Verb::ALL` 与从 catalog.rs 源码抽取的枚举变体集双向对账：漏一个变体或多一个不存在的变体都必须红。
#[test]
fn verb_array_matches_the_verb_enum_bidirectionally() {
    let base = Path::new(env!("CARGO_MANIFEST_DIR"));
    let source = std::fs::read_to_string(base.join("crates/core/src/fs/catalog.rs"))
        .unwrap_or_else(|error| panic!("读 catalog.rs 失败: {error}"));
    let enumerated = support::enum_variants(&support::code_only(&source), "Verb");
    assert!(
        !enumerated.is_empty(),
        "未能从 catalog.rs 解析出任何 Verb 变体"
    );

    let sample: BTreeSet<String> = Verb::ALL.iter().map(|verb| format!("{verb:?}")).collect();

    let missing: Vec<&String> = enumerated.difference(&sample).collect();
    let stale: Vec<&String> = sample.difference(&enumerated).collect();
    assert!(
        missing.is_empty(),
        "Verb::ALL 漏了枚举变体（新增动词必须补进 ALL）：{missing:?}"
    );
    assert!(
        stale.is_empty(),
        "Verb::ALL 引用了生产里不存在的 Verb 变体：{stale:?}"
    );
}

/// 写类程序序列只有一份：执行层不得再自行声明 resize 工具身份或参数。
///
/// 档案的步骤模板是"哪个程序、按什么顺序、带什么参数"的唯一承载。执行层再写一份
/// `grow_plan`，新增或删除程序时两份表示必然分叉：档案登记了，执行层不跑；或执行层
/// 跑了档案没登记。挂了临时挂载的框架程序（mount/umount）不属于族能力，允许保留。
#[test]
fn every_write_sequence_comes_from_the_catalog() {
    let base = Path::new(env!("CARGO_MANIFEST_DIR"));
    let source = std::fs::read_to_string(base.join("src/app/execute/filesystem/resize.rs"))
        .expect("读取 resize.rs");
    let code = support::code_only(&support::non_test_code(&source));
    let mut errors = Vec::new();

    for (line_index, line) in code.lines().enumerate() {
        for token in ["grow_plan", "GrowPlan"] {
            if line.contains(token) {
                errors.push(format!(
                    "resize.rs:{} 仍保留 resize 计划副本 `{token}`：{}",
                    line_index + 1,
                    line.trim()
                ));
            }
        }
        if let Some(program) = program_literal(line)
            && !FRAMEWORK_PROGRAMS.contains(&program.as_str())
        {
            errors.push(format!(
                "resize.rs:{} 硬编码外部程序 `{program}`；程序序列必须来自 catalog::Profile 的步骤模板：{}",
                line_index + 1,
                line.trim()
            ));
        }
    }

    assert!(
        errors.is_empty(),
        "写类程序序列出现第二份表示：\n{}",
        errors.join("\n")
    );
}

/// 一行（已折叠空白）里第一个 `Program::<name>` 的名字。
fn program_literal(line: &str) -> Option<String> {
    let at = line.find("Program::")?;
    let rest = &line[at + "Program::".len()..];
    let name: String = rest
        .chars()
        .take_while(|c| c.is_alphanumeric() || *c == '_')
        .collect();
    (!name.is_empty()).then_some(name)
}

fn fs_kind_family(line: &str) -> Option<&str> {
    let needle = "FsKind::";
    let at = line.find(needle)?;
    let rest = &line[at + needle.len()..];
    rest.split(|c: char| !(c.is_alphanumeric() || c == '_'))
        .next()
}
