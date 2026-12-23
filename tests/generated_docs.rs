//! 生成物守卫：参考、能力矩阵、退出码与双语对照表必须与生成器逐字一致。
//!
//! 手改生成物，或改了命令声明/目录却没有重新生成，这里都会失败。
//!
//! 文档归属：`docs/` 根下的每个条目必须能归入三类之一——由 docsgen 生成、登记为
//! en/zh 双语对、登记为允许单语并写明理由；靠"不在清单里"获得豁免的情况不允许存在。
//!
//! 能力事实只有一处：README 只能链到生成矩阵，不得自己再摆一张按内容类别的表。
//! 判据用 [`ContentKind::ALL`] 当键集合，不维护文件系统名单。

use std::collections::BTreeSet;
use std::path::PathBuf;

use diskedit_core::fs::ContentKind;

mod support;

/// 生成物根目录：仓库根。
fn root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn read(relative: &str) -> String {
    let path = root().join(relative);
    std::fs::read_to_string(&path)
        .unwrap_or_else(|error| panic!("读取 {} 失败: {error}", path.display()))
}

/// 写盘入口哨兵：`DISKEDIT_WRITE_DOCS` 不被读取，写盘只由 `docsgen --write` 触发。
///
/// 环境里若出现 `DISKEDIT_WRITE_DOCS=1`，说明调用方试图用环境变量控制写盘；此时用例在入口
/// 直接 panic 红出，而不是当作没有设置。其余取值（`0`、空串、`true`、乱码）都不表达
/// 写盘请求，一律不拦。需要重新生成文档请走 `cargo run --bin docsgen -- --write`。
fn reject_env_write_override() {
    reject_env_write_override_value(std::env::var_os("DISKEDIT_WRITE_DOCS").as_deref());
}

/// 纯判据：只有取值逐字为 `1` 才拒绝；其余取值（`0`、空串、`true`、乱码等）
/// 都不拦。抽出取值入参，便于夹具用例直接覆盖哨兵分支。
fn reject_env_write_override_value(value: Option<&std::ffi::OsStr>) {
    if let Some(value) = value
        && value == "1"
    {
        panic!(
            "不接受环境变量 DISKEDIT_WRITE_DOCS={value:?} 触发写盘；\
             本测试只做只读比对，不写盘。\n\
             需要重新生成文档时运行：cargo run --bin docsgen -- --write"
        );
    }
}

/// 登记表的唯一来源是 docsgen：`--pairs` 打印登记的 en/zh 双语对，本测试不另存一份
/// 同表。英文侧与中文侧段落一一对应，任一增删段都会红。
fn bilingual_pairs() -> Vec<(String, String)> {
    let output = docsgen()
        .arg("--pairs")
        .output()
        .expect("运行 docsgen --pairs");
    assert!(output.status.success(), "docsgen --pairs 失败");
    serde_json::from_slice(&output.stdout).expect("docsgen --pairs 输出应为二元组数组")
}

/// 登记为允许单语的根级文档及理由：它不是面向双语用户的指南，因此不要求译文。
const MONOLINGUAL: &[(&str, &str)] = &[(
    "docs/policy.md",
    "策略说明：兜底与拒绝政策的论证，面向维护者，不是双语用户指南",
)];

fn docsgen() -> support::process::IsolatedCommand {
    support::process::docsgen()
}

fn generated_files() -> Vec<(String, String)> {
    let output = docsgen().arg("--dump").output().expect("运行 docsgen");
    assert!(output.status.success(), "docsgen --dump 失败");
    serde_json::from_slice(&output.stdout).expect("docsgen 输出应为文件数组")
}

fn i18n_catalogue(pairs: &[(&str, &str, &str, &str)]) -> String {
    let payload = serde_json::to_string(pairs).expect("序列化对照对");
    let mut child = docsgen()
        .arg("--i18n")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .expect("启动 docsgen --i18n");
    use std::io::Write;
    child
        .stdin
        .take()
        .expect("stdin")
        .write_all(payload.as_bytes())
        .expect("写入对照对");
    let output = child.wait_with_output().expect("等待 docsgen");
    assert!(
        output.status.success(),
        "docsgen --i18n 失败：{}",
        String::from_utf8_lossy(&output.stderr).trim()
    );
    String::from_utf8(output.stdout).expect("目录应为 UTF-8")
}

const I18N_CATALOGUE: &str = "docs/catalogue.json";

#[test]
fn generated_docs_match_their_sources() {
    reject_env_write_override();
    let mut expected = generated_files();

    // 双语逐段对照表：英文与中文一侧的任何增删段都会让这里失败。
    let pairs = bilingual_pairs();
    let texts: Vec<(String, String, String, String)> = pairs
        .iter()
        .map(|(en, zh)| (en.clone(), read(en), zh.clone(), read(zh)))
        .collect();
    let pairs: Vec<(&str, &str, &str, &str)> = texts
        .iter()
        .map(|(en, en_text, zh, zh_text)| {
            (en.as_str(), en_text.as_str(), zh.as_str(), zh_text.as_str())
        })
        .collect();
    expected.push((I18N_CATALOGUE.to_owned(), i18n_catalogue(&pairs)));

    for (relative, expected) in expected {
        let path = root().join(&relative);
        let actual = std::fs::read_to_string(&path)
            .unwrap_or_else(|error| panic!("读取 {} 失败: {error}", path.display()));
        assert_eq!(
            actual, expected,
            "{relative} 与生成器不一致；改的是声明就重新生成，改的是生成物就撤销手改"
        );
    }
}

/// 文档归属闸：根级条目必须属于生成产物、登记双语对或登记单语三类之一。
/// 生成文件的内容一致性由 `generated_docs_match_their_sources` 负责；这里额外要求
/// docsgen 自报的每个路径在磁盘上真实存在，避免路径改名后原路径上的残留文件仍满足归属表、
/// 而新路径只存在于 `--dump` 输出里。
#[test]
fn root_docs_belong_to_a_registered_class() {
    reject_env_write_override();
    let root = root();
    let docs = root.join("docs");

    let files = generated_files();
    let generated: BTreeSet<&str> = files
        .iter()
        .map(|(path, _)| path.as_str())
        .chain(std::iter::once(I18N_CATALOGUE))
        .collect();
    // 生成物缺失一律红：不存在的路径不能靠「写模式还没落盘」获得豁免。
    let mut errors: Vec<String> = files
        .iter()
        .map(|(path, _)| path.as_str())
        .chain(std::iter::once(I18N_CATALOGUE))
        .filter(|relative| !root.join(relative).is_file())
        .map(|relative| format!("docsgen 登记的生成文件不存在: {relative}"))
        .collect();

    let registered_pairs = bilingual_pairs();
    let mut bilingual_en: BTreeSet<&str> = BTreeSet::new();
    let mut bilingual_zh: BTreeSet<&str> = BTreeSet::new();
    for (en, zh) in &registered_pairs {
        bilingual_en.insert(en.as_str());
        bilingual_zh.insert(zh.as_str());
        assert!(root.join(en).is_file(), "双语对英文侧缺失: {en}");
        assert!(root.join(zh).is_file(), "双语对中文侧缺失: {zh}");
    }

    for (path, reason) in MONOLINGUAL {
        assert!(!reason.trim().is_empty(), "{path} 登记为单语必须写明理由");
        assert!(root.join(path).is_file(), "登记的单语文档不存在: {path}");
    }

    for entry in support::top_level_entries(&docs) {
        let relative = entry
            .strip_prefix(&root)
            .expect("条目位于 docs 之下")
            .to_string_lossy()
            .replace('\\', "/");
        if entry.is_dir() {
            if relative != "docs/en" && relative != "docs/zh" {
                errors.push(format!("未登记的 docs 子目录: {relative}"));
            }
            continue;
        }
        let registered = generated.contains(relative.as_str())
            || bilingual_en.contains(relative.as_str())
            || bilingual_zh.contains(relative.as_str())
            || MONOLINGUAL.iter().any(|(path, _)| *path == relative);
        if !registered {
            errors.push(format!(
                "根级文档 {relative} 不属于生成产物、双语对或登记单语三类之一"
            ));
        }
    }

    // en/zh 目录内每个 Markdown 都必须登记：生成物或双语对成员二者居一。
    for language in ["docs/en", "docs/zh"] {
        let directory = root.join(language);
        for entry in support::top_level_entries(&directory) {
            let relative = entry
                .strip_prefix(&root)
                .expect("条目位于 docs 之下")
                .to_string_lossy()
                .replace('\\', "/");
            let bilingual = if language == "docs/en" {
                bilingual_en.contains(relative.as_str())
            } else {
                bilingual_zh.contains(relative.as_str())
            };
            let registered = generated.contains(relative.as_str()) || bilingual;
            if !registered {
                errors.push(format!("{relative} 既不是生成物，也未登记为双语对成员"));
            }
        }
    }

    assert!(errors.is_empty(), "文档归属未登记: {errors:?}");
}

/// 双语目录只放 Markdown：机器可读的对照表固定放 `docs/catalogue.json`。
/// 任何把 JSON/其他产物塞进 `docs/en`、`docs/zh` 的行为都会被这条挡下。
#[test]
fn bilingual_docs_hold_only_markdown() {
    reject_env_write_override();
    for language in ["docs/en", "docs/zh"] {
        let directory = root().join(language);
        let entries = support::top_level_entries(&directory);
        for path in entries {
            assert_eq!(
                path.extension().and_then(|extension| extension.to_str()),
                Some("md"),
                "{} 只允许 Markdown，发现 {}（对照表放 docs/catalogue.json）",
                language,
                path.display()
            );
        }
    }
    let catalogue = root().join(I18N_CATALOGUE);
    assert!(
        catalogue.is_file(),
        "双语对照表应位于 docs/ 下：{}",
        catalogue.display()
    );
}

/// 表格首格的归一形：只留字母并小写，`ext2/3/4` 归一成 `ext`。
fn cell_key(cell: &str) -> String {
    cell.chars()
        .filter(char::is_ascii_alphabetic)
        .map(|character| character.to_ascii_lowercase())
        .collect()
}

/// 首格指向某个内容类别的表格行——这类行就是在复述能力表。
fn capability_rows(markdown: &str, kinds: &[&str]) -> Vec<String> {
    markdown
        .lines()
        .filter_map(|line| {
            let first = line
                .trim()
                .strip_prefix('|')?
                .split('|')
                .next()?
                .replace('`', "");
            let key = cell_key(&first);
            kinds
                .contains(&key.as_str())
                .then(|| line.trim().to_owned())
        })
        .collect()
}

#[test]
fn readme_does_not_restate_the_capability_table() {
    let kinds: Vec<String> = ContentKind::ALL
        .iter()
        .map(|kind| cell_key(kind.as_str()))
        .collect();
    let kinds: Vec<&str> = kinds.iter().map(String::as_str).collect();
    let mut offenders = Vec::new();
    for readme in ["README.md", "README.zh-CN.md"] {
        for row in capability_rows(&read(readme), &kinds) {
            offenders.push(format!("{readme}: {row}"));
        }
    }
    assert!(
        offenders.is_empty(),
        "README 不得复述按内容类别的能力表，能力事实只在生成矩阵里：{offenders:?}"
    );
}

/// 夹具：判定只认「首格是内容类别」的行，操作表与退出码表必须放过。
#[test]
fn the_capability_row_detector_separates_unrelated_tables() {
    let kinds = ["ext", "xfs", "ntfs"];
    let capability = "| FS | mkfs | grow |\n|---|---|---|\n| ext2/3/4 | ✓ | ✓ |\n| xfs | ✓ | ✓ |\n";
    assert_eq!(capability_rows(capability, &kinds).len(), 2);

    let operations = "| Operation | Image file |\n|---|---|\n| `layout` / `records` | no root |\n";
    assert!(
        capability_rows(operations, &kinds).is_empty(),
        "操作表不得被当成能力表"
    );

    let exit_codes = "| Code | Meaning |\n|---|---|\n| 0 | success |\n";
    assert!(capability_rows(exit_codes, &kinds).is_empty());
}

/// 参考文档里一个命令段落（从 `### `name`` 到下一个三级标题或结尾）。
fn reference_section<'a>(reference: &'a str, name: &str) -> &'a str {
    let marker = format!("### `{name}`");
    let start = reference
        .find(&marker)
        .unwrap_or_else(|| panic!("参考文档缺少 {name} 段落"));
    let rest = &reference[start + marker.len()..];
    let end = rest.find("\n### ").unwrap_or(rest.len());
    &rest[..end]
}

/// 命令面的每个形态都必须有唯一的选择器组合，非默认形态不能共享判别项。
#[test]
fn exported_surface_selectors_distinguish_every_variant() {
    let document: serde_json::Value =
        serde_json::from_str(&diskedit::app::cli::declare::surface_json())
            .expect("命令面应是合法 JSON");
    for command in document["commands"].as_array().expect("commands 数组") {
        let name = command["name"].as_str().expect("命令名");
        let mut seen: BTreeSet<Vec<String>> = BTreeSet::new();
        for variant in command["variants"].as_array().expect("variants 数组") {
            let selectors: Vec<String> = variant["selectors"]
                .as_array()
                .expect("selectors 数组")
                .iter()
                .map(|selector| selector.as_str().expect("选择器为字符串").to_owned())
                .collect();
            assert!(
                seen.insert(selectors.clone()),
                "{name} 的形态 `{}` 与其他形态共享同一组 selectors：{selectors:?}",
                variant["syntax"].as_str().unwrap_or_default()
            );
        }
    }
}

/// 性质表逐形态成行，覆盖每个声明形态的后缀、确认要求与效果。
#[test]
fn reference_property_rows_describe_every_variant() {
    let reference = generated_files()
        .into_iter()
        .find(|(path, _)| path == "docs/en/reference.md")
        .expect("参考文档应由生成器产出")
        .1;
    for command in diskedit::app::cli::declare::COMMANDS {
        let section = reference_section(&reference, command.name);
        for variant in command.variants {
            let prefix = format!(
                "| `DiskEdit {} {}` |",
                command.name,
                variant.syntax.replace('|', "\\|")
            );
            let row = section
                .lines()
                .find(|line| line.starts_with(&prefix))
                .unwrap_or_else(|| {
                    panic!(
                        "{} 的形态 `{}` 没有独立行：{section}",
                        command.name, variant.syntax
                    )
                });
            assert!(
                row.contains(command.confirmation(variant).describe()),
                "{} 的形态 `{}` 确认列不符：{row}",
                command.name,
                variant.syntax
            );
        }
    }
    let resize = reference_section(&reference, "resize");
    for needle in [
        "with or without a suffix",
        "`:N` or `:last` required",
        "no partition suffix",
        "required (`--yes`); `--dry-run` needs no confirmation",
    ] {
        assert!(
            resize.contains(needle),
            "resize 性质行缺少 {needle}：{resize}"
        );
    }
    let add = reference_section(&reference, "add");
    assert!(
        add.contains("required (`--yes`); `--dry-run` needs no confirmation"),
        "add 性质行应说明 --dry-run 免确认：{add}"
    );
    let layout = reference_section(&reference, "layout");
    assert!(
        layout.contains("| no partition suffix | none |"),
        "只读命令的确认列应为 none：{layout}"
    );
}

#[test]
fn reference_shows_value_domains_variant_rows_and_recovery_semantics() {
    let raw = generated_files()
        .into_iter()
        .find(|(path, _)| path == "docs/en/reference.md")
        .expect("参考文档应由生成器产出")
        .1;
    // 表格单元里的竖线按 Markdown 规则转义；断言按渲染后的文本核对。
    let reference = raw.replace("\\|", "|");
    assert!(
        reference.contains("| form | target suffix | confirmation | allowed options | effect |"),
        "参考文档的属性表应拆成可判读的列：{reference}"
    );
    assert!(
        !reference.contains("--align A"),
        "参考文档不应显示不透明的占位符 A：{reference}"
    );
    assert!(
        reference.contains("`mib|none`") || reference.contains("--align mib|none"),
        "参考文档应显示 --align 的真实取值域 mib|none：{reference}"
    );
    assert!(
        reference.contains("--table-only"),
        "参考文档应记录 --table-only 等价别名：{reference}"
    );

    let resize = reference_section(&reference, "resize");
    let rows: Vec<&str> = resize
        .lines()
        .filter(|line| line.starts_with("| `DiskEdit resize "))
        .collect();
    assert_eq!(rows.len(), 5, "resize 的五个形态应各占一行：{resize}");
    let size_row = rows
        .iter()
        .find(|row| row.contains("<TARGET>[:N] <SIZE>"))
        .unwrap_or_else(|| panic!("resize 尺寸形态缺少独立行：{resize}"));
    for needle in ["--align mib|none", "--dry-run", "--table-only", "--no-fs"] {
        assert!(
            size_row.contains(needle),
            "resize 尺寸形态行缺少 {needle}：{size_row}"
        );
    }
    for row in rows
        .iter()
        .filter(|row| row.contains("--end") || row.contains("--grow-to-end"))
    {
        assert!(
            row.contains("--align mib|none") && row.contains("--dry-run"),
            "终点形态行应显示 --align 与 --dry-run：{row}"
        );
    }
    let add = reference_section(&reference, "add");
    assert!(
        add.lines()
            .any(|line| line.starts_with("| `DiskEdit add ") && line.contains("--dry-run")),
        "add 形态行应显示 --dry-run：{add}"
    );

    let move_section = reference_section(&reference, "move");
    assert!(
        move_section.contains("`--start LBA|end|align`"),
        "move 的 --start 值域应为 LBA|end|align：{move_section}"
    );
    let copy_section = reference_section(&reference, "copy");
    assert!(
        copy_section.contains("`--start LBA|end`"),
        "copy 的 --start 值域应为 LBA|end：{copy_section}"
    );
    let add_section = reference_section(&reference, "add");
    assert!(
        add_section.contains("`--start LBA`"),
        "add 的 --start 值域应为 LBA：{add_section}"
    );

    let records_list = reference_section(&reference, "records list");
    assert!(
        records_list.contains("--root") && records_list.contains("--alias"),
        "records list 应说明 --root 与 --alias 的使用规则：{records_list}"
    );
    let verify = reference_section(&reference, "records verify");
    assert!(
        verify.contains("32 hexadecimal"),
        "records verify 应说明记录 ID 的 32 位十六进制格式：{verify}"
    );
    let release = reference_section(&reference, "release");
    for needle in ["record.<N>.abandoned", "--discard-replay", "replayable"] {
        assert!(
            release.contains(needle),
            "release 应说明归档与 --discard-replay 语义（缺 {needle}）：{release}"
        );
    }
}

/// 夹具：写盘环境变量哨兵只在取值逐字为 `1` 时红出；其余取值与未设置都不拦。
#[test]
fn env_write_override_sentinel_panics_only_on_one() {
    let one = std::ffi::OsStr::new("1");
    assert!(
        std::panic::catch_unwind(|| reject_env_write_override_value(Some(one))).is_err(),
        "DISKEDIT_WRITE_DOCS=1 必须红出"
    );
    for other in ["0", "", "true", "yes"] {
        reject_env_write_override_value(Some(std::ffi::OsStr::new(other)));
    }
    reject_env_write_override_value(None);
}
