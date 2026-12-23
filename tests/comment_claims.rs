//! 注释旗标闸：生产源码注释里出现的每个 `--flag` 必须已在命令面声明，
//! 或在外部/示例登记表里写明理由；登记项在注释里失效（不再出现）同样判红。
//!
//! 扫描面固定为 `src/` 与 `crates/*/src` 的全部 `.rs` 文件；旗标只从注释视图
//! （[`support::comment_text`]）里取，代码与字符串、字符字面量内容不参与对账。

mod support;

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use diskedit::app::cli::declare;
use support::{WalkOptions, comment_text, relative_path, root_src_and_crate_srcs};

/// 注释里出现、但不属于本工具声明面的旗标登记表。
///
/// 每条写明归属：外部程序/工具的开关、docsgen 生成器自身的入口，或文档/解析器
/// 注释里的占位示例。登记不是第二处声明：若某条已进 [`OPTIONS`]，应从本表移除。
const REGISTERED: &[(&str, &str)] = &[
    (
        "--info",
        "外部程序 ntfsresize 的最小尺寸探测旗标；catalog.rs 注释引用其探测输出行，不是本工具选项。",
    ),
    (
        "--new-serial",
        "外部程序 ntfslabel 的旗标：重新生成 NTFS serial；property.rs 注释说明 ntfs 随机写走该外部命令，不是本工具选项。",
    ),
    (
        "--show",
        "外部程序 losetup 的旗标：输出新建回环设备的路径；process.rs 注释说明回环设备名形态，不是本工具选项。",
    ),
    (
        "--find",
        "外部程序 losetup 的旗标：定位第一个未使用的回环设备；mount.rs 注释说明绑定视图前查找空闲设备的参数组合，不是本工具选项。",
    ),
    (
        "--detach",
        "外部程序 losetup 的旗标：解绑回环设备；mount.rs 注释说明销毁绑定路径的清理方式，不是本工具选项。",
    ),
    (
        "--foo",
        "docsgen.rs 注释里的占位示例选项名（与 `-f` 并列举例选项行长什么样），不对应任何真实命令面。",
    ),
    (
        "--value",
        "parse.rs 注释里的内联取值占位（`--name=--value` 说明值以 `-` 开头时的写法），不是真实旗标。",
    ),
    (
        "--bin",
        "外部工具 cargo 的选项：`cargo run --bin <name>` 选择要运行的二进制；docsgen.rs 注释给出生成器重生成命令 `cargo run --bin docsgen -- --write`，不是 DiskEdit 命令面选项。",
    ),
    (
        "--write",
        "docsgen 文档生成器自身的入口（写盘模式）：把生成物与对照表落盘；它是仓库内生成器的子命令，不是 DiskEdit CLI 命令面选项。",
    ),
    (
        "--dump",
        "docsgen 文档生成器自身的入口（打印模式）：把生成物 JSON 打印到 stdout，不写盘；不是 DiskEdit CLI 命令面选项。",
    ),
    (
        "--i18n",
        "docsgen 文档生成器自身的入口（对照表模式）：读 stdin 对照对生成对照表，只打印；不是 DiskEdit CLI 命令面选项。",
    ),
    (
        "--pairs",
        "docsgen 文档生成器自身的入口（打印模式）：把登记的 en/zh 双语对 JSON 打印到 stdout，不写盘；不是 DiskEdit CLI 命令面选项。",
    ),
];

/// 登记条目基线：登记表当前条目数（12）。
///
/// 本闸断言登记条目数不超过该基线。强度边界：仓库内测试只挡「只加登记、不改基线」的
/// 悄悄放宽；表与基线同时改动它挡不住，后者靠版本历史复核。确需新增登记，须先写明
/// 归属与理由，再把本基线一并上调。
const REGISTERED_BASELINE: usize = 12;
/// 从一行注释文本抽取 `--[a-z][a-z0-9-]*` 形态的旗标。
///
/// 只认解析出来的部分：正文散文里的裸命令名、中文计数不猜；取值后的 `=` 截止。
fn extract_flags(line: &str) -> Vec<String> {
    let bytes = line.as_bytes();
    let mut flags = Vec::new();
    let mut index = 0;
    while index + 2 < bytes.len() {
        if bytes[index] == b'-' && bytes[index + 1] == b'-' {
            let mut end = index + 2;
            if end < bytes.len() && bytes[end].is_ascii_lowercase() {
                while end < bytes.len()
                    && (bytes[end].is_ascii_lowercase()
                        || bytes[end].is_ascii_digit()
                        || bytes[end] == b'-')
                {
                    end += 1;
                }
                while end > index + 3 && bytes[end - 1] == b'-' {
                    end -= 1;
                }
                flags.push(line[index..end].to_owned());
                index = end;
            } else {
                index += 2;
            }
        } else {
            index += 1;
        }
    }
    flags
}

/// 声明面旗标集合，取自 [`OPTIONS`] 单一来源。
fn declared_flags() -> BTreeSet<&'static str> {
    declare::OPTIONS
        .iter()
        .map(|definition| definition.name)
        .collect()
}

/// 登记旗标集合。
fn registered_flags() -> BTreeSet<&'static str> {
    REGISTERED.iter().map(|(flag, _)| *flag).collect()
}

/// 扫描 `src/` 与 `crates/*/src` 全部 `.rs`，返回（相对路径, 注释视图文本）。
fn scanned_sources() -> Vec<(std::path::PathBuf, String)> {
    let base = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut errors = Vec::new();
    let roots = root_src_and_crate_srcs(base, &mut errors);
    support::collect_text(&roots, &WalkOptions::rust_text_track_errors())
        .unwrap_or_else(|errors| panic!("源码遍历失败：{}", errors.join("\n")))
}

/// 判据本体：把一批（相对路径, 源码）的注释视图里未声明、未登记的旗标列出来。
///
/// 闸与它的夹具走同一条代码路径——夹具喂给本函数的输入若不能产出非空结果，
/// 说明这条判据已经失去拒绝能力。
fn unknown_flags(sources: &[(std::path::PathBuf, String)]) -> Vec<String> {
    let declared = declared_flags();
    let registered = registered_flags();
    let mut unknown = Vec::new();
    for (path, source) in sources {
        let relative = relative_path(Path::new(env!("CARGO_MANIFEST_DIR")), path);
        for line in comment_text(source).lines() {
            if line.trim().is_empty() {
                continue;
            }
            for flag in extract_flags(line) {
                if !declared.contains(flag.as_str()) && !registered.contains(flag.as_str()) {
                    unknown.push(format!("{relative}: {flag}"));
                }
            }
        }
    }
    unknown
}

#[test]
fn comment_flags_are_declared_or_registered() {
    let sources = scanned_sources();
    assert!(!sources.is_empty(), "扫描面必须覆盖 src/ 与 crates/*/src");

    let mut comment_lines = 0usize;
    let mut flag_occurrences = 0usize;
    let mut seen: BTreeMap<String, Vec<String>> = BTreeMap::new();

    for (path, source) in &sources {
        let comments = comment_text(source);
        let relative = relative_path(Path::new(env!("CARGO_MANIFEST_DIR")), path);
        for line in comments.lines() {
            if line.trim().is_empty() {
                continue;
            }
            comment_lines += 1;
            for flag in extract_flags(line) {
                flag_occurrences += 1;
                seen.entry(flag.clone()).or_default().push(relative.clone());
            }
        }
    }
    let unknown = unknown_flags(&sources);

    assert!(comment_lines > 0, "注释条数不得为零，否则闸是空转");
    assert!(flag_occurrences > 0, "扫描到的旗标不得为零，否则闸是空转");

    eprintln!(
        "comment_claims: {} files, {} comment lines, {} flag occurrences, {} distinct flags",
        sources.len(),
        comment_lines,
        flag_occurrences,
        seen.len()
    );
    for flag in seen.keys() {
        eprintln!("  {flag} ({} 处)", seen[flag].len());
    }

    assert!(
        unknown.is_empty(),
        "注释里有未声明且未登记的旗标：\n{}\n\n两条出路（二选一）：\n\
         1. 登记为外部旗标：在上方 REGISTERED 登记表里写明归属——外部程序名、外部工具名，\
         或本仓库哪个文件里的占位示例；不要用「豁免」这类词。\n\
         2. 改注释：把注释改成不引用该旗标（旗标本就不是本工具命令面的一部分）。",
        unknown.join("\n")
    );
}

#[test]
fn registered_flags_still_appear_in_comments() {
    let sources = scanned_sources();
    let registered = registered_flags();
    let declared = declared_flags();

    // 基线闸：登记条目数不得超过基线。边界：只挡「只加登记、不改基线」的悄悄放宽；
    // 同时改表与基线本测试放行，真正不可逆的约束是版本历史。
    let count = REGISTERED.len();
    assert!(
        count <= REGISTERED_BASELINE,
        "登记条目 {count} 超过基线 {REGISTERED_BASELINE}：增加条目是放宽闸，须说明理由并上调基线"
    );

    for (flag, reason) in REGISTERED {
        assert!(
            !declared.contains(flag),
            "登记项 {flag} 已在声明面，应从登记表移除：{reason}"
        );
    }

    let mut all_comments = String::new();
    for (_, source) in &sources {
        all_comments.push_str(&comment_text(source));
        all_comments.push('\n');
    }
    for flag in registered {
        assert!(
            all_comments.contains(flag),
            "登记项 {flag} 已不在源码注释里出现，登记表失效：{}",
            REGISTERED
                .iter()
                .find(|(name, _)| *name == flag)
                .map(|(_, reason)| *reason)
                .unwrap_or("")
        );
    }
}

/// 夹具：合成源码喂给判据本体，确认它既能拒也能放。
///
/// 这是本闸唯一的自我证明——它调用的是闸本身用的 [`unknown_flags`]，
/// 所以判据一旦失去拒绝能力，这里先红。
#[test]
fn the_judgement_rejects_an_undeclared_flag_and_passes_a_declared_one() {
    let synthetic = |body: &str| vec![(PathBuf::from("synthetic.rs"), body.to_owned())];

    let rejected = unknown_flags(&synthetic("// 用 recover --release 放弃\n"));
    assert_eq!(rejected, vec!["synthetic.rs: --release".to_owned()]);

    let passed = unknown_flags(&synthetic(
        "fn f() {}\n// 用 resize --dry-run 先看落位预览\n",
    ));
    assert!(passed.is_empty(), "已声明旗标不应被拒：{passed:?}");

    let literal = unknown_flags(&synthetic("let note = \"see --fake in a string\";\n"));
    assert!(
        literal.is_empty(),
        "字符串字面量内容不得进注释对账：{literal:?}"
    );
}
