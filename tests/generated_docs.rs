//! 生成物守卫：参考、能力矩阵、退出码与双语对照表必须与生成器逐字一致。
//!
//! 手改生成物，或改了命令声明/目录却没有重新生成，这里都会失败。
//!
//! 文档归属：`docs/` 根下的每个条目必须能归入三类之一——由 docsgen 生成、登记为
//! en/zh 双语对、登记为允许单语并写明理由；靠"不在清单里"获得豁免的情况不允许存在。

use std::collections::BTreeSet;
use std::path::PathBuf;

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

/// 登记为 en/zh 双语对的文档：英文侧与中文侧段落一一对应，任一增删段都会红。
const BILINGUAL_PAIRS: &[(&str, &str)] = &[
    ("docs/en/reference.md", "docs/zh/reference.md"),
    (
        "docs/en/capability-matrix.md",
        "docs/zh/capability-matrix.md",
    ),
    ("docs/en/exit-codes.md", "docs/zh/exit-codes.md"),
    ("docs/en/internals.md", "docs/zh/internals.md"),
    ("docs/en/interop.md", "docs/zh/interop.md"),
];

/// 登记为允许单语的根级文档及理由：它不是面向双语用户的指南，因此不要求译文。
const MONOLINGUAL: &[(&str, &str)] = &[(
    "docs/policy.md",
    "策略说明：兜底与拒绝政策的论证，面向维护者，不是双语用户指南",
)];

fn docsgen() -> std::process::Command {
    std::process::Command::new(env!("CARGO_BIN_EXE_docsgen"))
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
    let write = std::env::var_os("DISKEDIT_WRITE_DOCS").is_some_and(|value| value == "1");
    let mut expected = generated_files();

    // 先把生成物落盘，再读回文件计算双语对照表：否则对照表描述的是上一版内容，
    // 一次写模式运行后仍与新版不一致。
    if write {
        for (relative, text) in &expected {
            let path = root().join(relative);
            std::fs::write(&path, text)
                .unwrap_or_else(|error| panic!("写入 {} 失败: {error}", path.display()));
        }
    }

    // 双语逐段对照表：英文与中文一侧的任何增删段都会让这里失败。
    let texts: Vec<(String, String, String, String)> = BILINGUAL_PAIRS
        .iter()
        .map(|(en, zh)| (en.to_string(), read(en), zh.to_string(), read(zh)))
        .collect();
    let pairs: Vec<(&str, &str, &str, &str)> = texts
        .iter()
        .map(|(en, en_text, zh, zh_text)| {
            (en.as_str(), en_text.as_str(), zh.as_str(), zh_text.as_str())
        })
        .collect();
    expected.push((I18N_CATALOGUE.to_owned(), i18n_catalogue(&pairs)));

    for (relative, expected) in expected {
        if write && relative == I18N_CATALOGUE {
            let path = root().join(&relative);
            std::fs::write(&path, &expected)
                .unwrap_or_else(|error| panic!("写入 {} 失败: {error}", path.display()));
        }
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
/// docsgen 自报的每个路径在磁盘上真实存在，避免路径改名后旧文件仍满足归属表、
/// 而新路径只存在于 `--dump` 输出里。
#[test]
fn root_docs_belong_to_a_registered_class() {
    let root = root();
    let docs = root.join("docs");

    let files = generated_files();
    let generated: BTreeSet<&str> = files
        .iter()
        .map(|(path, _)| path.as_str())
        .chain(std::iter::once(I18N_CATALOGUE))
        .collect();
    let write = std::env::var_os("DISKEDIT_WRITE_DOCS").is_some_and(|value| value == "1");
    let mut errors: Vec<String> = if write {
        // 写模式由 generated_docs_match_their_sources 落盘；此时新登记路径可能
        // 尚不存在，不能与生成过程竞速。
        Vec::new()
    } else {
        files
            .iter()
            .map(|(path, _)| path.as_str())
            .chain(std::iter::once(I18N_CATALOGUE))
            .filter(|relative| !root.join(relative).is_file())
            .map(|relative| format!("docsgen 登记的生成文件不存在: {relative}"))
            .collect()
    };

    let mut bilingual_en: BTreeSet<&str> = BTreeSet::new();
    let mut bilingual_zh: BTreeSet<&str> = BTreeSet::new();
    for (en, zh) in BILINGUAL_PAIRS {
        bilingual_en.insert(*en);
        bilingual_zh.insert(*zh);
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

    // en/zh 目录内每个 Markdown 都必须登记在双语对里。
    for language in ["docs/en", "docs/zh"] {
        let directory = root.join(language);
        for entry in support::top_level_entries(&directory) {
            let relative = entry
                .strip_prefix(&root)
                .expect("条目位于 docs 之下")
                .to_string_lossy()
                .replace('\\', "/");
            let registered = if language == "docs/en" {
                bilingual_en.contains(relative.as_str())
            } else {
                bilingual_zh.contains(relative.as_str())
            };
            if !registered {
                errors.push(format!("{relative} 未登记为双语对成员"));
            }
        }
    }

    assert!(errors.is_empty(), "文档归属未登记: {errors:?}");
}

/// 双语目录只放 Markdown：机器可读的对照表固定放 `docs/catalogue.json`。
/// 任何把 JSON/其他产物塞进 `docs/en`、`docs/zh` 的行为都会被这条挡下。
#[test]
fn bilingual_docs_hold_only_markdown() {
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
