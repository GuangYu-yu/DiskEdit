//! 文档生成器：参考、能力矩阵、退出码与程序清单的唯一来源。
//!
//! 生成物入库，`tests/generated_docs.rs` 逐字比对；手改生成物、或改了事实却没跑
//! `cargo run --bin docsgen -- --write` 重新生成，都会让守卫用例失败。命令面读
//! `diskedit::app::cli::declare`，文件系统能力读 `diskedit_core::fs::catalog`，
//! 退出码读 `diskedit::app::report::exit`；本文件只负责排版，不新增事实。

use std::collections::BTreeMap;

use diskedit::app::cli::declare::{self, Effect, Group, TargetSuffix};
use diskedit::app::report::exit;
use diskedit_core::fs::{ContentKind, Program, Support, Verb, catalog};

/// 生成物：相对仓库根的路径与完整内容。
pub fn files() -> Vec<(&'static str, String)> {
    vec![
        ("docs/en/reference.md", reference()),
        ("docs/en/capability-matrix.md", capability_matrix()),
        ("docs/en/exit-codes.md", exit_codes()),
        ("docs/zh/capability-matrix.md", capability_matrix_zh()),
    ]
}

/// 双语逐段对照表的入库文件名（相对仓库根）。
///
/// 双语目录（`docs/en`、`docs/zh`）只放 Markdown；对照表单独放 `docs/` 下，
/// 由本函数生成、`tests/generated_docs.rs` 逐字比对——任何一侧增删段都会红。
pub const I18N_CATALOGUE: &str = "docs/catalogue.json";

/// 登记的 en/zh 双语对：登记表的唯一书写位置。
///
/// 测试侧不另存一份同表：`tests/generated_docs.rs` 通过 `--pairs` 读本表作为
/// 「登记了哪些双语对」的唯一来源；`--write` 落盘对照表时也按这张表读回两侧
/// 文档逐段核对。新增一对必须只改这里。
const BILINGUAL_PAIRS: &[(&str, &str)] = &[
    ("docs/en/reference.md", "docs/zh/reference.md"),
    ("docs/en/exit-codes.md", "docs/zh/exit-codes.md"),
    ("docs/en/internals.md", "docs/zh/internals.md"),
    ("docs/en/interop.md", "docs/zh/interop.md"),
];

/// 一段：标题行与它下面的段落（按空行分段，每段取首行作识读标签）。
struct DocSection<'a> {
    heading: &'a str,
    paragraphs: Vec<&'a str>,
}

fn sections_of(text: &str) -> Vec<DocSection<'_>> {
    let mut out: Vec<DocSection<'_>> = Vec::new();
    let mut paragraph_open = false;
    for line in text.lines() {
        if line.starts_with('#') {
            paragraph_open = false;
            out.push(DocSection {
                heading: line,
                paragraphs: Vec::new(),
            });
            continue;
        }
        let empty = line.trim().is_empty();
        if let Some(section) = out.last_mut() {
            if empty {
                paragraph_open = false;
            } else if !paragraph_open {
                section.paragraphs.push(line);
                paragraph_open = true;
            }
        }
    }
    out
}

fn json_escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 2);
    for ch in text.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\t' => out.push_str("\\t"),
            c => out.push(c),
        }
    }
    out
}

/// 一行只由反引号标识符与逗号分隔符组成时，它是机器清单（如程序名录），
/// 不属于译文：两侧必须逐字相同，语言无关。
fn is_machine_list(line: &str) -> bool {
    let mut rest = line.trim();
    loop {
        let Some(after_open) = rest.strip_prefix('`') else {
            return false;
        };
        let Some(close) = after_open.find('`') else {
            return false;
        };
        rest = after_open[close + 1..].trim_start();
        if rest.is_empty() {
            return true;
        }
        let Some(after_comma) = rest.strip_prefix(',') else {
            return false;
        };
        rest = after_comma.trim_start();
    }
}

/// 表格里单个反引号包裹的标识符。
fn backticked_spans(line: &str) -> Vec<&str> {
    let mut spans = Vec::new();
    let mut rest = line;
    while let Some(start) = rest.find('`') {
        let after = &rest[start + 1..];
        let Some(end) = after.find('`') else {
            break;
        };
        spans.push(&after[..end]);
        rest = &after[end + 1..];
    }
    spans
}

/// 选项行：首列恰好是一个反引号包裹的选项名（`--foo` / `-f`）。
fn option_name(line: &str) -> Option<&str> {
    let row = line.trim().strip_prefix('|')?;
    let first = row.split('|').next()?.trim();
    let name = first.strip_prefix('`')?.strip_suffix('`')?;
    let is_option = name.starts_with('-')
        && name.len() > 1
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-');
    is_option.then_some(name)
}

/// 同一选项名在各命令表里可出现多次；按出现次序收集它的反引号标识符集合。
fn option_rows(text: &str) -> BTreeMap<&str, Vec<Vec<&str>>> {
    let mut rows: BTreeMap<&str, Vec<Vec<&str>>> = BTreeMap::new();
    for line in text.lines() {
        if let Some(name) = option_name(line) {
            rows.entry(name).or_default().push(backticked_spans(line));
        }
    }
    rows
}

/// 选项表的逐行守卫：英文某行提到的每个标识符（旗标、子命令、字段名）都必须
/// 出现在中文同名选项的同一行里。段落计数与机器清单都看不见这种漂移——少写
/// 一句互斥约束、漏掉一个旗标，中文侧仍能全绿。
fn audit_option_rows(zh_path: &str, en_path: &str, en_text: &str, zh_text: &str) {
    let en = option_rows(en_text);
    let zh = option_rows(zh_text);
    for (name, en_occurrences) in &en {
        let Some(zh_occurrences) = zh.get(name) else {
            panic!("{zh_path} 缺少 {en_path} 里的选项行 `{name}`");
        };
        assert_eq!(
            en_occurrences.len(),
            zh_occurrences.len(),
            "{zh_path} 的 `{name}` 行数与 {en_path} 不一致"
        );
        for (en_tokens, zh_tokens) in en_occurrences.iter().zip(zh_occurrences) {
            for token in en_tokens {
                assert!(
                    zh_tokens.contains(token),
                    "{zh_path} 的 `{name}` 行漏了 `{token}`——{en_path} 同一行提到了它"
                );
            }
        }
    }
}

/// 生成双语对照表：英文生成物与中文译本的每一段一一对应，段序与段落数一致。
///
/// `pairs` 是 `(英文路径, 英文正文, 中文路径, 中文正文)`。不对齐即 panic——
/// 生成器本身就是守卫，失败消息指出缺哪一段，写盘不会发生。
pub fn i18n_catalogue(pairs: &[(&str, &str, &str, &str)]) -> String {
    let mut out = String::from(
        "{\n  \"generated_by\": \"docsgen\",\n  \"note\": \"Bilingual section ledger: every English section needs a Chinese section in the same order with the same paragraph count. Generated file; do not edit by hand.\",\n  \"regenerate\": \"cargo run --bin docsgen -- --write\",\n  \"documents\": [\n",
    );
    for (index, (en_path, en_text, zh_path, zh_text)) in pairs.iter().enumerate() {
        let en_sections = sections_of(en_text);
        let zh_sections = sections_of(zh_text);
        assert_eq!(
            en_sections.len(),
            zh_sections.len(),
            "{zh_path} 的段数与 {en_path} 不一致：英文 {} 段、中文 {} 段",
            en_sections.len(),
            zh_sections.len()
        );
        out.push_str(&format!(
            "    {{\n      \"en\": \"{}\",\n      \"zh\": \"{}\",\n      \"sections\": [\n",
            json_escape(en_path),
            json_escape(zh_path)
        ));
        for (position, (en, zh)) in en_sections.iter().zip(&zh_sections).enumerate() {
            let is_command = en.heading.trim_start_matches('#').trim().starts_with('`');
            if is_command {
                assert_eq!(
                    en.heading, zh.heading,
                    "{} 的第 {position} 段标题与 {} 不一致：命令标题必须逐字相同",
                    zh_path, en_path
                );
            }
            assert_eq!(
                en.paragraphs.len(),
                zh.paragraphs.len(),
                "{} 的 `{}` 段落数与 {} 不一致（英文 {}、中文 {}）——译文漏段或英文新增未译",
                zh_path,
                en.heading.trim_start_matches('#').trim(),
                en_path,
                en.paragraphs.len(),
                zh.paragraphs.len()
            );
            for (en_paragraph, zh_paragraph) in en.paragraphs.iter().zip(&zh.paragraphs) {
                if is_machine_list(en_paragraph) {
                    assert_eq!(
                        en_paragraph, zh_paragraph,
                        "{} 的机器清单与 {} 不一致——这类行不翻译，必须逐字抄成同一行",
                        zh_path, en_path
                    );
                }
            }
            audit_option_rows(zh_path, en_path, en_text, zh_text);
            out.push_str(&format!(
                "        {{ \"en\": \"{}\", \"zh\": \"{}\", \"paragraphs\": {} }}{}\n",
                json_escape(en.heading),
                json_escape(zh.heading),
                en.paragraphs.len(),
                if position + 1 == en_sections.len() {
                    ""
                } else {
                    ","
                }
            ));
        }
        out.push_str(&format!(
            "      ]\n    }}{}\n",
            if index + 1 == pairs.len() { "" } else { "," }
        ));
    }
    out.push_str("  ]\n}\n");
    out
}

/// 生成物与 `COMMANDS` 的一致性约束；生成器与用例共用。
pub fn check_consistency() {
    for command in declare::COMMANDS {
        // 写命令必须同时声明 `--yes`：确认门接受这个选项，且参考里要能看出它。
        if command.effect.is_write() {
            assert!(
                command.accepts("--yes"),
                "写命令 {} 没有声明 --yes；确认门无法成立",
                command.name
            );
        }
        for option in command.options() {
            assert!(
                declare::arity(option).is_some(),
                "选项 {option} 没有声明取值形状（命令 {}）",
                command.name
            );
            assert!(
                OPTIONS.iter().any(|(known, _, _)| *known == option),
                "选项 {option} 缺少文档条目（命令 {}）",
                command.name
            );
        }
    }
    // 选项表与命令面的选项集合互为子集：多写或少写一条都会让生成物与声明分叉。
    for (option, value, _) in OPTIONS {
        let arity = declare::arity(option).unwrap_or_else(|| {
            panic!("文档里的选项 {option} 不在命令面声明中");
        });
        assert_eq!(
            arity == declare::Arity::Value,
            *value != SWITCH_DISPLAY,
            "选项 {option} 的取值形状与文档的数量列不一致"
        );
    }
    assert_eq!(
        OPTIONS.len(),
        declare::OPTIONS.len(),
        "文档选项数与命令面声明的选项数不一致"
    );
}

/// 开关选项的数量列：`—` 表示不带值。
const SWITCH_DISPLAY: &str = "—";

const HEADER: &str = "Generated from `app/cli/declare.rs`, `app/report/exit.rs` and \
                      `diskedit_core::fs::catalog` by `docsgen`.\nRegenerate with \
                      `cargo run --bin docsgen -- --write`.\nCI compares the \
                      working tree with the generator output. Do not edit by hand.\n\n";

/// 中文生成物抬头：事实来源与重生成方式同英文，措辞面向中文用户。
const HEADER_ZH: &str = "由 `app/cli/declare.rs`、`app/report/exit.rs` 与 \
                         `diskedit_core::fs::catalog` 经 `docsgen` 生成。\n用 \
                         `cargo run --bin docsgen -- --write` 重新生成。\n\
                         CI 将工作树与生成器输出逐字比对；请勿手改。\n\n";

/// 选项的展示值与说明；顺序即文档顺序，生成前会按声明核对完整性。
const OPTIONS: &[(&str, &str, &str)] = &[
    (
        "--alias",
        "`NAME`",
        "name a target without WWN, EUI or repeatable serial (nbd, rbd, dm, md)",
    ),
    ("--align", "`A`", "placement alignment: mib|none"),
    (
        "--allow-move",
        "—",
        "relocate blocking partitions after printing the plan",
    ),
    (
        "--chunk",
        "`MiB`",
        "resume granularity in MiB, 1..=64; default 4 for new jobs",
    ),
    (
        "--discard-replay",
        "—",
        "confirm giving up a range `DiskEdit replay` could still replay",
    ),
    (
        "--dry-run",
        "—",
        "print the plan and stop before the first write; no --yes needed",
    ),
    ("--end", "`LBA`", "new end LBA for in-place resizing"),
    (
        "--fs-only",
        "—",
        "resize only the filesystem: grow it into its partition, or through a mountpoint",
    ),
    (
        "--grow-lv",
        "—",
        "also grow the LV: the one named by --lv, else the only LV",
    ),
    (
        "--grow-to-end",
        "—",
        "pin the end at the last usable LBA (fill semantics)",
    ),
    (
        "--json",
        "—",
        "print structured output instead of text: per-partition detail for layout, the check conclusion for check",
    ),
    (
        "--keep-partuuid",
        "—",
        "reuse the source PARTUUID instead of generating a new one",
    ),
    (
        "--label",
        "`S`",
        "filesystem label (omitted means an empty label, not a default)",
    ),
    ("--lv", "`NAME`", "the LV to grow (implies --grow-lv)"),
    (
        "--name",
        "`S`",
        "entry name for the partition this command creates",
    ),
    (
        "--no-fs",
        "—",
        "skip the filesystem step of the grown partition (mutually exclusive with --fs-only)",
    ),
    (
        "--overwrite-data",
        "—",
        "accept overwriting bytes an existing partition holds",
    ),
    (
        "--part-number",
        "`N`",
        "1-based entry slot; it must be empty",
    ),
    (
        "--root",
        "`ROOT`",
        "scan a record container directory instead of listing a target's record",
    ),
    ("--random", "—", "ask the target to generate a new value"),
    (
        "--sector-size",
        "`N`",
        "logical sector size override for raw images (power of two, at most 65536)",
    ),
    (
        "--start",
        "`LBA|end|align`",
        "new start: an LBA, `end` for tail packing, or `align` for the next 1 MiB boundary",
    ),
    (
        "--table",
        "`gpt|mbr`",
        "partition table type: gpt (default) or mbr",
    ),
    (
        "--type-guid",
        "`GUID|0xNN`",
        "required by `add`: GPT type GUID text or MBR type byte 0xNN; with `set flag`, explicitly sets the type while changing the flag, while omission preserves the current type",
    ),
    ("--yes", "—", "acknowledge a write before it starts"),
];

/// 生成物与帮助里出现的可执行文件名；与 `Cargo.toml` 的 bin 名一致。
pub const PROGRAM: &str = "DiskEdit";

fn reference() -> String {
    check_consistency();
    let mut out = String::from(HEADER);
    out.push_str(&format!(
        "# {PROGRAM} command reference\n\nWrite commands on a block device without a WWN, EUI or \
         repeatable serial\n(nbd, rbd, dm, md) need `--alias NAME`; images and devices with \
         an\nidentity of their own reject the flag.\n"
    ));
    for (group, heading) in [
        (Group::Everyday, "## Commands"),
        (Group::LowLevel, "## Low-level"),
    ] {
        out.push_str(&format!("\n{heading}\n"));
        for command in declare::COMMANDS
            .iter()
            .filter(|command| command.group == group)
        {
            out.push_str(&format!(
                "\n### `{}`\n\n{}\n\n```text\n",
                command.name, command.summary
            ));
            for variant in command.variants {
                out.push_str(&format!("{PROGRAM} {} {}\n", command.name, variant.syntax));
            }
            out.push_str("```\n\n| property | value | options |\n|---|---|---|\n");
            let suffix = suffix_summary(command);
            let confirm = confirmation_summary(command);
            out.push_str(&format!(
                "| {suffix} | {confirm} | {} |\n",
                options_of(command)
            ));
        }
    }
    out.push_str("\n## options\n\n| option | value | description |\n|---|---|---|\n");
    for (option, value, description) in OPTIONS {
        out.push_str(&format!("| `{option}` | {value} | {description} |\n"));
    }
    out
}

/// 全部形态的后缀要求：相同则写单句，不同则按形态列全差异。
fn suffix_summary(command: &declare::CommandDef) -> String {
    let phrase = |target: TargetSuffix| match target {
        TargetSuffix::Any => "with or without a suffix",
        TargetSuffix::Whole => "no partition suffix",
        TargetSuffix::Partition => "`:N` or `:last` required",
    };
    let mut kinds: Vec<TargetSuffix> = Vec::new();
    for variant in command.variants {
        if !kinds.contains(&variant.target) {
            kinds.push(variant.target);
        }
    }
    if let [kind] = kinds.as_slice() {
        return phrase(*kind).to_owned();
    }
    let parts: Vec<&str> = kinds.iter().map(|kind| phrase(*kind)).collect();
    format!("varies by form: {}", parts.join("; "))
}

/// 确认要求：写命令若任一形态支持 `--dry-run`，同时写明该形态不需要确认。
fn confirmation_summary(command: &declare::CommandDef) -> String {
    match command.effect {
        Effect::ReadOnly => "none".to_owned(),
        Effect::Write => {
            let dry_run_variants = command
                .variants
                .iter()
                .filter(|variant| variant.options.contains(&"--dry-run"))
                .count();
            if dry_run_variants == 0 {
                "required (`--yes`)".to_owned()
            } else if dry_run_variants == command.variants.len() {
                "required (`--yes`); `--dry-run` needs no confirmation".to_owned()
            } else {
                "required (`--yes`); `--dry-run` forms need no confirmation".to_owned()
            }
        }
    }
}

fn options_of(command: &declare::CommandDef) -> String {
    let options = command.options();
    if options.is_empty() {
        return "—".to_owned();
    }
    options
        .iter()
        .map(|option| format!("`{option}`"))
        .collect::<Vec<_>>()
        .join(", ")
}

/// 能力矩阵的语言标签：行序、列顺序、段结构与走表逻辑全部由渲染器固定，
/// 本结构只提供各语言的措辞。新增一列要改 `columns` 与行单元格两处，
/// 渲染器用等长断言把两者绑在一起，漏改一处即 panic。
struct MatrixLabels {
    header: &'static str,
    /// 标题中程序名之后的部分。
    title: &'static str,
    intro: &'static str,
    row_label: &'static str,
    columns: [&'static str; 7],
    support: fn(Support) -> &'static str,
    programs_heading: &'static str,
    programs_intro: &'static str,
    gate_heading: &'static str,
    gate_intro: fn(writable: &str) -> String,
    gate_row_label: &'static str,
    gate_columns: [&'static str; 3],
    gate_cells: fn(Effect) -> [&'static str; 3],
}

const MATRIX_EN: MatrixLabels = MatrixLabels {
    header: HEADER,
    title: "capability matrix",
    intro: "One row per content kind the tool identifies. A cell is the support class\n\
            reported by the filesystem catalogue; the steps each class runs are declared\n\
            there as well.",
    row_label: "content",
    columns: [
        "grow",
        "shrink",
        "attributes",
        "check",
        "mkfs",
        "label",
        "UUID",
    ],
    support: |support| match support {
        Support::Tools(_) => "supported",
        Support::NotApplicable => "not applicable",
        Support::Unsupported(_) => "unsupported",
    },
    programs_heading: "Programs",
    programs_intro: "External programs the catalogue refers to, by identity:",
    gate_heading: "Runtime gate",
    gate_intro: |writable| {
        format!(
            "Writing is supported on {writable} only. Elsewhere the dispatch gate refuses\n\
             any command whose effect is to write; read-only entries are admitted and run\n\
             where the host has a backend for them. Image files never need root for table writes;\n\
             block devices do."
        )
    },
    gate_row_label: "command",
    gate_columns: ["image file", "block device", "other platforms"],
    gate_cells: |effect| match effect {
        Effect::ReadOnly => ["yes", "yes", "yes"],
        Effect::Write => ["yes", "yes (root)", "refused (6)"],
    },
};

const MATRIX_ZH: MatrixLabels = MatrixLabels {
    header: HEADER_ZH,
    title: "能力矩阵",
    intro: "本工具可识别的每一种内容各占一行。单元格给出文件系统档案表报告的支持类别；\n\
            每类能力执行的步骤序列同样由该表声明。",
    row_label: "内容",
    columns: ["扩容", "收缩", "属性", "检查", "建卷", "标签", "UUID"],
    support: |support| match support {
        Support::Tools(_) => "支持",
        Support::NotApplicable => "不适用",
        Support::Unsupported(_) => "不支持",
    },
    programs_heading: "程序",
    programs_intro: "档案表引用到的外部程序（按身份）：",
    gate_heading: "Runtime gate",
    gate_intro: |writable| {
        format!(
            "写入只在 {writable} 上支持；其他平台的分派闸门拒绝效果为写入的命令，\
             只读入口放行，并在宿主具备后端时运行。镜像的表区写入从不需要 root，块设备需要。"
        )
    },
    gate_row_label: "命令",
    gate_columns: ["镜像文件", "块设备", "其他平台"],
    gate_cells: |effect| match effect {
        Effect::ReadOnly => ["可以", "可以", "可以"],
        Effect::Write => ["可以", "可以（需 root）", "拒绝（6）"],
    },
};

/// 双语共用的矩阵渲染器：内容行序、七列能力顺序、程序名录与闸门命令序都在这里走表。
///
/// 列标题（[`MatrixLabels::columns`]）与每行的单元格是两处手写；两者数量相等由本函数
/// 断言，表头分隔行也按列数生成，所以宽度不会和内容错开。
fn render_capability_matrix(labels: &MatrixLabels) -> String {
    let mut out = String::from(labels.header);
    let separator = format!("|{}", "---|".repeat(labels.columns.len() + 1));
    out.push_str(&format!(
        "# {PROGRAM} {title}\n\n{intro}\n\n| {row_label} | {columns} |\n{separator}\n",
        title = labels.title,
        intro = labels.intro,
        row_label = labels.row_label,
        columns = labels.columns.join(" | "),
    ));
    for kind in ContentKind::ALL {
        let profile = catalog::profile(kind);
        let mut cells: Vec<&str> = [
            Verb::Grow,
            Verb::Shrink,
            Verb::Attrs,
            Verb::Check,
            Verb::Mkfs,
        ]
        .into_iter()
        .map(|verb| (labels.support)(profile.support(verb)))
        .collect();
        // 标签 / UUID 写能力只有「可用 / 不可用」两档，事实取自写模板是否登记。
        let mark = |writable: bool| if writable { "✓" } else { SWITCH_DISPLAY };
        cells.push(mark(profile.label_write.is_some()));
        cells.push(mark(profile.uuid_write.is_some()));
        assert_eq!(
            cells.len(),
            labels.columns.len(),
            "列标题与行单元格数量不一致：新增一列要同时改 columns 与该行的 cells"
        );
        out.push_str(&format!(
            "| `{}` | {} |\n",
            kind.as_str(),
            cells.join(" | ")
        ));
    }
    out.push_str(&format!(
        "\n## {programs_heading}\n\n{programs_intro}\n\n",
        programs_heading = labels.programs_heading,
        programs_intro = labels.programs_intro
    ));
    let programs: Vec<String> = Program::ALL
        .iter()
        .map(|program| format!("`{:?}`", program.kind()))
        .collect();
    out.push_str(&programs.join(", "));
    let writable = diskedit::platform::WRITING_HOSTS.join(", ");
    out.push_str(&format!(
        "\n\n## {gate_heading}\n\n{gate_intro}\n\n| {gate_row_label} | {gate_columns} \
         |\n{gate_separator}\n",
        gate_heading = labels.gate_heading,
        gate_intro = (labels.gate_intro)(&writable),
        gate_row_label = labels.gate_row_label,
        gate_columns = labels.gate_columns.join(" | "),
        gate_separator = "|---|---|---|---|"
    ));
    for command in declare::COMMANDS {
        let [image, block, other] = (labels.gate_cells)(command.effect);
        out.push_str(&format!(
            "| `{}` | {image} | {block} | {other} |\n",
            command.name
        ));
    }
    out
}

fn capability_matrix() -> String {
    render_capability_matrix(&MATRIX_EN)
}

/// 中文能力矩阵：事实与走表逻辑同英文版，仅标签取自 `MATRIX_ZH`。
fn capability_matrix_zh() -> String {
    render_capability_matrix(&MATRIX_ZH)
}

fn exit_codes() -> String {
    let mut out = String::from(HEADER);
    out.push_str(&format!(
        "# {PROGRAM} exit status\n\nSeven values; the mapping lives in \
         `app/report/exit.rs`.\n\n| code | meaning |\n|---|---|\n"
    ));
    for (code, meaning) in [
        (
            exit::SUCCESS,
            "success: nothing written and no record created, or the record was cleaned up and the \
             kernel view is in sync, or a full rollback completed",
        ),
        (
            exit::INTERNAL,
            "internal error or a broken invariant before any target byte was written",
        ),
        (exit::USAGE, "usage or parse error"),
        (
            exit::REFUSED,
            "request refused, record damaged, evidence points at a foreign or damaged object, or \
             check found problems, was refused, was interrupted, or ended without a conclusive \
             filesystem result",
        ),
        (
            exit::ENVIRONMENT,
            "I/O or environment failure with no target bytes or record entry changed; includes an \
             incomplete record directory walk, a directory-enumeration error, or a failed \
             record-entry read during a read-only scan",
        ),
        (
            exit::PARTIAL,
            "partial completion, a record awaits recovery, or persistent state is reached while \
             the kernel view is stale",
        ),
        (exit::UNSUPPORTED, "capability unsupported"),
    ] {
        out.push_str(&format!("| {code} | {meaning} |\n"));
    }
    out
}

/// 用法说明：四个模式互斥；不带参数打印本说明并以 exit 0 退出。
fn usage() {
    println!(
        "用法: cargo run --bin docsgen -- <模式>\n\
         --dump    把生成物清单（路径 + 内容 JSON）打印到 stdout\n\
         --pairs   把登记的 en/zh 双语对打印到 stdout\n\
         --i18n    从 stdin 读入四元组数组，把双语对照表打印到 stdout\n\
         --write   把生成物与双语对照表落盘\n\n\
         四个模式互斥；除上述四种模式外不接受任何参数。"
    );
}

/// 解析 `--i18n` 的 stdin；读取或 JSON 失败都是用法错误，不是 panic。
fn parse_i18n_input(
    mut input: impl std::io::Read,
) -> Result<Vec<(String, String, String, String)>, String> {
    let mut text = String::new();
    input
        .read_to_string(&mut text)
        .map_err(|error| format!("无法读入对照对: {error}"))?;
    serde_json::from_str(&text).map_err(|error| format!("对照对应为四元组数组: {error}"))
}

/// 四种模式互斥：`--write` 把生成物与对照表落盘；`--dump`、`--i18n`、`--pairs`
/// 只打印到 stdout，不写盘。参数解析分四个独立分支：
///
/// 1. 未知参数：不在模式名单里的参数一律 exit 2，并在 stderr 点名那个未知项；
/// 2. 混用：同时选中两个及以上模式 exit 2；
/// 3. 无参数：独立分支，打印用法、exit 0，不是兜底；
/// 4. 恰好一个模式：进入对应分发。
fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let modes = ["--dump", "--i18n", "--pairs", "--write"];

    // 分支 1：未知参数——点名未知项，不允许静默掉进「无参数」兜底。
    let unknown: Vec<&str> = args
        .iter()
        .map(String::as_str)
        .filter(|arg| !modes.contains(arg))
        .collect();
    if !unknown.is_empty() {
        eprintln!(
            "错误: 未知参数 {:?}；已知模式为 --dump / --i18n / --pairs / --write。",
            unknown
        );
        usage();
        std::process::exit(i32::from(exit::USAGE));
    }

    let selected: Vec<&str> = modes
        .iter()
        .copied()
        .filter(|mode| args.iter().any(|arg| arg == mode))
        .collect();

    // 分支 2：模式混用——写盘目的与打印目的混在一起，本次运行的副作用就不可判读。
    if selected.len() > 1 {
        eprintln!(
            "错误: 同时指定了 {:?}；--write 写盘，--dump/--i18n/--pairs 只打印，四种模式互斥，混用会让副作用不可判读。",
            selected
        );
        std::process::exit(i32::from(exit::USAGE));
    }

    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));

    // 分支 3：无参数——独立分支，打印用法、exit 0；不是「匹配不上」的兜底。
    let Some(mode) = selected.first().copied() else {
        usage();
        return;
    };
    match mode {
        "--dump" => {
            let json = serde_json::to_string(&files()).expect("序列化生成文件");
            print!("{json}");
        }
        "--pairs" => {
            let json = serde_json::to_string(BILINGUAL_PAIRS).expect("序列化对照对");
            print!("{json}");
        }
        "--i18n" => {
            let pairs = match parse_i18n_input(std::io::stdin()) {
                Ok(pairs) => pairs,
                Err(error) => {
                    eprintln!("用法错误: {error}");
                    usage();
                    std::process::exit(i32::from(exit::USAGE));
                }
            };
            let refs: Vec<(&str, &str, &str, &str)> = pairs
                .iter()
                .map(|(en, en_text, zh, zh_text)| {
                    (en.as_str(), en_text.as_str(), zh.as_str(), zh_text.as_str())
                })
                .collect();
            print!("{}", i18n_catalogue(&refs));
        }
        "--write" => write_docs(root),
        _ => unreachable!("模式仅由上面的 modes 列表登记"),
    }
}

/// 在内存中算出全部落盘内容：先渲染生成物，再核对双语对并算出对照表。
///
/// 双语校验失败会在返回前 panic；调用方尚未触碰目标目录。
fn rendered_docs(root: &std::path::Path) -> Vec<(String, String)> {
    let generated = files();
    let mut output: Vec<(String, String)> = generated
        .iter()
        .map(|(relative, text)| ((*relative).to_owned(), text.clone()))
        .collect();
    let lookup = |relative: &str| -> String {
        if let Some((_, text)) = generated.iter().find(|(path, _)| *path == relative) {
            return text.clone();
        }
        std::fs::read_to_string(root.join(relative))
            .unwrap_or_else(|error| panic!("读取双语对 {relative} 失败: {error}"))
    };
    let texts: Vec<(String, String, String, String)> = BILINGUAL_PAIRS
        .iter()
        .map(|(en, zh)| ((*en).to_owned(), lookup(en), (*zh).to_owned(), lookup(zh)))
        .collect();
    let refs: Vec<(&str, &str, &str, &str)> = texts
        .iter()
        .map(|(en, en_text, zh, zh_text)| {
            (en.as_str(), en_text.as_str(), zh.as_str(), zh_text.as_str())
        })
        .collect();
    output.push((I18N_CATALOGUE.to_owned(), i18n_catalogue(&refs)));
    output
}

/// `--write` 落盘流程：先在内存算完全部生成物与对照表，全部成功后再逐文件写入。
fn write_docs(root: &std::path::Path) {
    for (relative, text) in rendered_docs(root) {
        std::fs::write(root.join(relative), text).expect("写生成文档");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invalid_i18n_json_is_a_usage_error_instead_of_a_panic() {
        let error = parse_i18n_input(&b"not json"[..]).expect_err("无效 JSON 必须返回错误");
        assert!(error.contains("四元组数组"), "{error}");
        let valid = parse_i18n_input(&b"[]"[..]).expect("空数组是合法输入");
        assert!(valid.is_empty());
    }

    #[test]
    fn reference_mentions_every_declared_syntax() {
        let reference = files()
            .into_iter()
            .find(|(path, _)| *path == "docs/en/reference.md")
            .expect("参考文档应由生成器产出")
            .1;
        for command in declare::COMMANDS {
            for variant in command.variants {
                let syntax = format!("{PROGRAM} {} {}", command.name, variant.syntax);
                assert!(
                    reference.contains(&syntax),
                    "参考文档缺少声明过的调用形态 {syntax}"
                );
            }
        }
    }

    fn temporary_docs_root(tag: &str) -> std::path::PathBuf {
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("时钟晚于纪元")
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "diskedit-docsgen-{tag}-{}-{unique}",
            std::process::id()
        ));
        std::fs::create_dir_all(&root).expect("临时目录可建");
        root
    }

    struct RemoveRoot(std::path::PathBuf);

    impl Drop for RemoveRoot {
        fn drop(&mut self) {
            drop(std::fs::remove_dir_all(&self.0));
        }
    }

    fn copy_directory(source: &std::path::Path, destination: &std::path::Path) {
        std::fs::create_dir_all(destination).expect("目标目录可建");
        for entry in std::fs::read_dir(source).expect("源目录可枚举") {
            let entry = entry.expect("目录项可读");
            let path = entry.path();
            let target = destination.join(entry.file_name());
            if path.is_dir() {
                copy_directory(&path, &target);
            } else {
                std::fs::copy(&path, &target).expect("文档可复制");
            }
        }
    }

    fn snapshot(root: &std::path::Path) -> std::collections::BTreeMap<std::path::PathBuf, Vec<u8>> {
        fn walk(
            base: &std::path::Path,
            directory: &std::path::Path,
            out: &mut std::collections::BTreeMap<std::path::PathBuf, Vec<u8>>,
        ) {
            for entry in std::fs::read_dir(directory).expect("目录可枚举") {
                let entry = entry.expect("目录项可读");
                let path = entry.path();
                if path.is_dir() {
                    walk(base, &path, out);
                } else {
                    out.insert(
                        path.strip_prefix(base).expect("条目位于根下").to_path_buf(),
                        std::fs::read(&path).expect("文件可读"),
                    );
                }
            }
        }
        let mut out = std::collections::BTreeMap::new();
        walk(root, root, &mut out);
        out
    }

    fn seed_bilingual_docs(root: &std::path::Path) {
        let repository = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        copy_directory(&repository.join("docs/en"), &root.join("docs/en"));
        copy_directory(&repository.join("docs/zh"), &root.join("docs/zh"));
    }

    fn assert_unchanged(
        tag: &str,
        before: &std::collections::BTreeMap<std::path::PathBuf, Vec<u8>>,
        after: &std::collections::BTreeMap<std::path::PathBuf, Vec<u8>>,
    ) {
        let mut differences = Vec::new();
        for (path, bytes) in before {
            match after.get(path) {
                None => differences.push(format!("{} 被删除", path.display())),
                Some(other) if other != bytes => {
                    differences.push(format!("{} 被改写", path.display()))
                }
                Some(_) => {}
            }
        }
        for path in after.keys().filter(|path| !before.contains_key(*path)) {
            differences.push(format!("{} 被新增", path.display()));
        }
        assert!(
            differences.is_empty(),
            "{tag} 校验失败时目标目录必须零写入：{differences:?}"
        );
    }

    #[test]
    fn write_docs_leaves_the_tree_untouched_when_bilingual_validation_fails() {
        for (tag, missing_option_row) in
            [("missing-option-row", true), ("paragraph-mismatch", false)]
        {
            let root = temporary_docs_root(tag);
            let _cleanup = RemoveRoot(root.clone());
            seed_bilingual_docs(&root);
            // 磁盘上的生成物故意过期：一旦写盘发生，前后快照就会不同。
            std::fs::write(root.join("docs/en/reference.md"), "stale reference\n")
                .expect("占位文件可写");
            std::fs::write(root.join("docs/zh/capability-matrix.md"), "stale matrix\n")
                .expect("占位文件可写");
            if missing_option_row {
                let path = root.join("docs/zh/reference.md");
                let text = std::fs::read_to_string(&path).expect("中文参考可读");
                let mut removed = false;
                let kept: Vec<&str> = text
                    .lines()
                    .filter(|line| {
                        if !removed && line.starts_with("| `--alias`") {
                            removed = true;
                            false
                        } else {
                            true
                        }
                    })
                    .collect();
                assert!(removed, "夹具应含 `--alias` 选项行");
                std::fs::write(&path, format!("{}\n", kept.join("\n"))).expect("缺行夹具可写");
            } else {
                let path = root.join("docs/zh/internals.md");
                let mut text = std::fs::read_to_string(&path).expect("中文 internals 可读");
                text.push_str("\n额外的未译段落。\n");
                std::fs::write(&path, text).expect("段落夹具可写");
            }
            let before = snapshot(&root);
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                write_docs(&root);
            }));
            assert!(result.is_err(), "{tag} 的校验失败应阻止写盘");
            assert_unchanged(tag, &before, &snapshot(&root));
            assert!(!root.join(I18N_CATALOGUE).exists(), "{tag} 不得写出对照表");
        }
    }

    #[test]
    fn write_docs_is_idempotent_and_matches_generated_files() {
        let root = temporary_docs_root("idempotent");
        let _cleanup = RemoveRoot(root.clone());
        seed_bilingual_docs(&root);

        write_docs(&root);
        let first = snapshot(&root);
        for (relative, text) in files() {
            let actual = first
                .get(&std::path::PathBuf::from(relative))
                .unwrap_or_else(|| panic!("生成物 {relative} 应落盘"));
            assert_eq!(
                String::from_utf8(actual.clone()).expect("生成物为 UTF-8"),
                text,
                "{relative} 应等于生成器输出"
            );
        }
        assert!(
            first.contains_key(&std::path::PathBuf::from(I18N_CATALOGUE)),
            "对照表应落盘"
        );

        write_docs(&root);
        assert_eq!(snapshot(&root), first, "再次运行 --write 应逐字节不变");
    }

    /// 手写文档里引用的记录布局必须与代码常量逐字一致：改了常量却漏改文档，
    /// 或文档描述了实现里没有的路径，都会在这里红。
    #[test]
    fn the_documented_record_layout_matches_the_code() {
        use diskedit::app::execute::transaction::LOCK_FILE;
        use diskedit::app::observe::records::{IMAGE_DIR, RECORD_FILE};

        let layout = format!("<state_root>/{IMAGE_DIR}/<key>/{RECORD_FILE}");
        for path in ["docs/en/internals.md", "docs/zh/internals.md"] {
            let text = std::fs::read_to_string(path).expect("文档应可读");
            assert!(
                text.contains(&layout),
                "{path} 没有写出实现使用的记录路径 {layout}"
            );
            assert!(
                text.contains(LOCK_FILE),
                "{path} 没有写出实现使用的锁文件名 {LOCK_FILE}"
            );
        }
    }
}
