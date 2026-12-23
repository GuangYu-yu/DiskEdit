//! 测试守卫共用的源码投影、目录遍历、证据与进程环境辅助。
//!
//! 文本投影只留下指定视图：注释里的示例、字面量里的单词不应混进代码结论。
#![allow(dead_code)] // 不同测试二进制只消费其中一部分辅助入口。

pub mod evidence;
pub mod process;
pub mod process_command;
pub mod production_ast;
pub mod write_context;

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

/// 把注释、字符串与字符字面量替换成空格，换行保持不变。
pub fn code_only(source: &str) -> String {
    let bytes = source.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if let Some(end) = comment(bytes, index) {
            blank(&mut out, &bytes[index..end]);
            index = end;
        } else if let Some(end) = literal(bytes, index) {
            blank(&mut out, &bytes[index..end]);
            index = end;
        } else {
            out.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8(out).expect("整段替换为空格后仍应是 UTF-8")
}

/// 只把注释替换成空格；字符串与字符字面量原样保留。
///
/// 平台假设可能直接写在路径字符串里，因此不能像 [`code_only`] 那样把字面量
/// 一并抹掉；文档注释里提到的设备名与工具名则不属于代码假设。
pub fn comments_only(source: &str) -> String {
    let bytes = source.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if let Some(end) = comment(bytes, index) {
            blank(&mut out, &bytes[index..end]);
            index = end;
        } else if let Some(end) = literal(bytes, index) {
            out.extend_from_slice(&bytes[index..end]);
            index = end;
        } else {
            out.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8(out).expect("整段替换为空格后仍应是 UTF-8")
}

/// 只保留注释：代码与字符串、字符字面量替换成空格，换行保持不变。
///
/// 与 [`code_only`]、[`comments_only`] 共用同一对词法器；注释里引用的旗标与
/// 命令名在这个视图里单独对账，代码与字面量内容不会混进来。
pub fn comment_text(source: &str) -> String {
    let bytes = source.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if let Some(end) = comment(bytes, index) {
            out.extend_from_slice(&bytes[index..end]);
            index = end;
        } else if let Some(end) = literal(bytes, index) {
            blank(&mut out, &bytes[index..end]);
            index = end;
        } else {
            blank(&mut out, &bytes[index..index + 1]);
            index += 1;
        }
    }
    String::from_utf8(out).expect("整段替换为空格后仍应是 UTF-8")
}

fn blank(out: &mut Vec<u8>, bytes: &[u8]) {
    out.extend(
        bytes
            .iter()
            .map(|byte| if *byte == b'\n' { b'\n' } else { b' ' }),
    );
}

/// 只保留字符串与字符字面量：注释与代码替换成空格，换行保持不变。
///
/// 与 [`code_only`]、[`comments_only`]、[`comment_text`] 共用同一对词法器。
/// 内部编号只允许活在注释记号里，用户可见文本（字面量内容）不得携带编号，
/// 因此这个视图单独把字面量交出来对账。返回 `(视图文本, 字面量跨度数)`，
/// 跨度数在同一次遍历里累计，用例用它防空转。
pub fn literal_text(source: &str) -> (String, usize) {
    let bytes = source.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    let mut spans = 0usize;
    while index < bytes.len() {
        if let Some(end) = comment(bytes, index) {
            blank(&mut out, &bytes[index..end]);
            index = end;
        } else if let Some(end) = literal(bytes, index) {
            spans += 1;
            out.extend_from_slice(&bytes[index..end]);
            index = end;
        } else {
            blank(&mut out, &bytes[index..index + 1]);
            index += 1;
        }
    }
    (
        String::from_utf8(out).expect("整段替换为空格后仍应是 UTF-8"),
        spans,
    )
}

/// 从 `start` 起的注释结束位置（不含）。
fn comment(bytes: &[u8], start: usize) -> Option<usize> {
    match (bytes[start], bytes.get(start + 1)) {
        (b'/', Some(b'/')) => {
            let mut at = start;
            while at < bytes.len() && bytes[at] != b'\n' {
                at += 1;
            }
            Some(at)
        }
        (b'/', Some(b'*')) => {
            let mut depth = 0usize;
            let mut at = start;
            while at < bytes.len() {
                if bytes[at] == b'/' && bytes.get(at + 1) == Some(&b'*') {
                    depth += 1;
                    at += 2;
                } else if bytes[at] == b'*' && bytes.get(at + 1) == Some(&b'/') {
                    depth -= 1;
                    at += 2;
                    if depth == 0 {
                        break;
                    }
                } else {
                    at += 1;
                }
            }
            Some(at)
        }
        _ => None,
    }
}

/// 从 `start` 起的字面量结束位置（不含）；不是字面量开头时返回 `None`。
fn literal(bytes: &[u8], start: usize) -> Option<usize> {
    if bytes[start] == b'\'' {
        return char_literal(bytes, start);
    }
    let mut at = start;
    let mut prefixed = false;
    if matches!(bytes[start], b'b' | b'c') && bytes.get(start + 1) == Some(&b'r') {
        at = start + 2;
        prefixed = true;
    } else if bytes[start] == b'r' {
        at = start + 1;
        prefixed = true;
    }
    let mut hashes = 0;
    while bytes.get(at) == Some(&b'#') {
        hashes += 1;
        at += 1;
    }
    if bytes.get(at) != Some(&b'"') {
        return None;
    }
    let mut cursor = at + 1;
    if prefixed || hashes > 0 {
        while cursor < bytes.len() {
            if bytes[cursor] == b'"' && hashes_at(bytes, cursor + 1, hashes) {
                return Some(cursor + 1 + hashes);
            }
            cursor += 1;
        }
        return Some(bytes.len());
    }
    while cursor < bytes.len() {
        match bytes[cursor] {
            b'\\' => cursor += 2,
            b'"' => return Some(cursor + 1),
            _ => cursor += 1,
        }
    }
    Some(bytes.len())
}

/// 字符字面量；裸生命周期不算。
fn char_literal(bytes: &[u8], start: usize) -> Option<usize> {
    if bytes.get(start + 1) == Some(&b'\\') {
        let mut at = start + 2;
        while at < bytes.len() && bytes[at] != b'\'' {
            at += 1;
        }
        return Some((at + 1).min(bytes.len()));
    }
    match (bytes.get(start + 1), bytes.get(start + 2)) {
        (Some(inner), Some(quote)) if *inner != b'\n' && *inner != b'\'' && *quote == b'\'' => {
            Some(start + 3)
        }
        _ => None,
    }
}

fn hashes_at(bytes: &[u8], at: usize, count: usize) -> bool {
    bytes.len() >= at + count && bytes[at..at + count].iter().all(|byte| *byte == b'#')
}

/// 递归遍历一个或多个根目录的选项。
#[derive(Clone, Copy, Debug)]
pub struct WalkOptions {
    /// 只收集该扩展名（不含点）；`None` 收集全部文件。
    pub extension: Option<&'static str>,
    /// 是否读取文件内容；`false` 只收集路径。
    pub read_text: bool,
    /// 读目录/文件失败时收集进错误表；`false` 则就地 panic。
    pub collect_errors: bool,
    /// 遍历时跳过的目录名（构建产物与 VCS 内部目录不属于项目编辑面）。
    pub exclude_dirs: &'static [&'static str],
}

impl WalkOptions {
    /// 收集 `.rs` 源码文本；读失败就地 panic。
    pub const fn rust_text() -> Self {
        Self {
            extension: Some("rs"),
            read_text: true,
            collect_errors: false,
            exclude_dirs: &[],
        }
    }

    /// 收集 `.rs` 源码路径，不读内容。
    pub const fn rust_paths() -> Self {
        Self {
            extension: Some("rs"),
            read_text: false,
            collect_errors: false,
            exclude_dirs: &[],
        }
    }

    /// 收集 `.rs` 源码文本；读失败记进错误表，不当作空目录。
    pub const fn rust_text_track_errors() -> Self {
        Self {
            extension: Some("rs"),
            read_text: true,
            collect_errors: true,
            exclude_dirs: &[],
        }
    }
}

/// 一次目录遍历收集到的文件：路径与读取到的文本（未读内容时为 `None`）。
pub struct Collected {
    pub path: PathBuf,
    pub text: Option<String>,
}

/// 递归遍历 `roots`，按选项收集文件。
///
/// `collect_errors` 为 `true` 时，任何读目录/读文件失败都记入错误表并在结束时整体返回；
/// 为 `false` 时失败就地 panic。
pub fn walk(roots: &[PathBuf], options: &WalkOptions) -> Result<Vec<Collected>, Vec<String>> {
    let mut files = Vec::new();
    let mut errors = Vec::new();
    for root in roots {
        walk_dir(root, options, &mut files, &mut errors);
    }
    if options.collect_errors && !errors.is_empty() {
        return Err(errors);
    }
    Ok(files)
}

fn walk_dir(
    dir: &Path,
    options: &WalkOptions,
    files: &mut Vec<Collected>,
    errors: &mut Vec<String>,
) {
    if dir.is_file() {
        if options
            .extension
            .is_none_or(|extension| dir.extension().and_then(|ext| ext.to_str()) == Some(extension))
        {
            let text = if options.read_text {
                match std::fs::read_to_string(dir) {
                    Ok(text) => Some(text),
                    Err(error) => {
                        if options.collect_errors {
                            errors.push(format!("读取 {} 失败：{error}", dir.display()));
                            None
                        } else {
                            panic!("读取 {} 失败: {error}", dir.display());
                        }
                    }
                }
            } else {
                None
            };
            files.push(Collected {
                path: dir.to_owned(),
                text,
            });
        }
        return;
    }
    if !dir.is_dir() {
        // 路径在磁盘上不存在：按空目录处理，不记入错误。
        return;
    }
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) => {
            if options.collect_errors {
                errors.push(format!("读取 {} 失败：{error}", dir.display()));
            } else {
                panic!("读取目录 {} 失败: {error}", dir.display());
            }
            return;
        }
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            let skipped = path
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| options.exclude_dirs.contains(&name));
            if !skipped {
                walk_dir(&path, options, files, errors);
            }
        } else if options.extension.is_none_or(|extension| {
            path.extension().and_then(|ext| ext.to_str()) == Some(extension)
        }) {
            if options.read_text {
                match std::fs::read_to_string(&path) {
                    Ok(text) => files.push(Collected {
                        path,
                        text: Some(text),
                    }),
                    Err(error) => {
                        if options.collect_errors {
                            errors.push(format!("读取 {} 失败：{error}", path.display()));
                        } else {
                            panic!("读取 {} 失败: {error}", path.display());
                        }
                    }
                }
            } else {
                files.push(Collected { path, text: None });
            }
        }
    }
}

/// 递归收集 `roots` 下 `.rs` 源码的路径与文本。
pub fn collect_text(
    roots: &[PathBuf],
    options: &WalkOptions,
) -> Result<Vec<(PathBuf, String)>, Vec<String>> {
    Ok(walk(roots, options)?
        .into_iter()
        .map(|file| (file.path, file.text.expect("选项要求读取文本")))
        .collect())
}

/// 递归收集 `roots` 下符合扩展名的文件路径。
pub fn collect_paths(
    roots: &[PathBuf],
    options: &WalkOptions,
) -> Result<Vec<PathBuf>, Vec<String>> {
    Ok(walk(roots, options)?
        .into_iter()
        .map(|file| file.path)
        .collect())
}

/// 递归收集 `roots` 下文件相对 `base` 的 POSIX 相对路径集合。
pub fn collect_relative(
    roots: &[PathBuf],
    base: &Path,
    extension: Option<&'static str>,
) -> BTreeSet<String> {
    let options = WalkOptions {
        extension,
        read_text: false,
        collect_errors: false,
        exclude_dirs: &[],
    };
    walk(roots, &options)
        .expect("遍历文档目录失败")
        .into_iter()
        .map(|file| {
            file.path
                .strip_prefix(base)
                .expect("路径位于基点之下")
                .to_string_lossy()
                .replace('\\', "/")
        })
        .collect()
}

/// 由本次 `create_dir` 成功创建的临时目录。
///
/// 构造时不删除同名旧目录；创建成功后才由 `Drop` 整棵清理。
pub struct OwnedDir {
    path: PathBuf,
}

impl OwnedDir {
    pub fn create(path: PathBuf) -> std::io::Result<Self> {
        std::fs::create_dir(&path)?;
        Ok(Self { path })
    }
}

impl std::ops::Deref for OwnedDir {
    type Target = Path;

    fn deref(&self) -> &Self::Target {
        &self.path
    }
}

impl AsRef<Path> for OwnedDir {
    fn as_ref(&self) -> &Path {
        &self.path
    }
}

impl Drop for OwnedDir {
    fn drop(&mut self) {
        drop(std::fs::remove_dir_all(&self.path));
    }
}

/// 目录顶层全部直接子项路径，按路径排序；读不到目录时 panic。
pub fn top_level_entries(dir: &Path) -> Vec<PathBuf> {
    let entries = std::fs::read_dir(dir)
        .unwrap_or_else(|error| panic!("读取 {} 失败: {error}", dir.display()));
    let mut paths: Vec<PathBuf> = entries.flatten().map(|entry| entry.path()).collect();
    paths.sort();
    paths
}

/// 列出目录顶层条目名：子目录与 `.rs` 文件都计入，按文件名排序。
pub fn dir_entry_names(dir: &Path) -> BTreeSet<String> {
    let mut names = BTreeSet::new();
    for path in top_level_entries(dir) {
        let is_rust = path
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| ext == "rs");
        if (path.is_dir() || is_rust)
            && let Some(name) = path.file_name().and_then(|name| name.to_str())
        {
            names.insert(name.to_owned());
        }
    }
    names
}

/// 生产源码根：`src/`。
pub fn root_src(base: &Path) -> Vec<PathBuf> {
    vec![base.join("src")]
}

/// `src/` 与整个 `crates/`（递归按扩展名过滤）。
pub fn root_src_and_crates(base: &Path) -> Vec<PathBuf> {
    vec![base.join("src"), base.join("crates")]
}

/// 仓库相对路径，统一用 `/` 分隔。
pub fn relative_path(base: &Path, path: &Path) -> String {
    path.strip_prefix(base)
        .unwrap_or(path)
        .to_string_lossy()
        .replace('\\', "/")
}

/// 生产源码；`include_tests` 为真时把 `tests/` 也纳入。
///
/// 所有架构目标共用这一份遍历：扫描原语只在这里定义，新增目标不得另抄一份。
pub fn rust_sources(
    base: &Path,
    include_tests: bool,
    errors: &mut Vec<String>,
) -> Result<Vec<(PathBuf, String)>, Vec<String>> {
    let roots = if include_tests {
        root_src_tests_and_crate_srcs(base, errors)
    } else {
        root_src_and_crate_srcs(base, errors)
    };
    let mut files = collect_text(&roots, &WalkOptions::rust_text_track_errors())?;
    files.sort_by(|left, right| left.0.cmp(&right.0));
    Ok(files)
}

/// 去掉所有 `#[cfg(test)]` 块，只留生产代码。
///
/// 先对源码做 [`code_only`] 投影（注释与字符串、字符字面量抹成空格），再在投影上
/// 数花括号配深，字符串与注释里的花括号不干扰。按「属性行 + 下一个 item」定位：
/// 属性组（含隔着空行、文档注释的后续属性行）之后第一个 item 行；从该 item 起在
/// 投影上走深度——尚未开块（深度 0、未遇到 `{`）时遇到 `;` 按声明跳过该行，遇到
/// `{` 则按配平跳到收尾行。签名跨多行的项（函数、impl 等）也由配平兜住；属性与
/// item 同行的情形同样处理。文件末尾就是 `#[cfg(test)]` 块时一直跳到文件末，
/// 不 panic。
///
/// 同一个 item 的文档注释与前序属性也算这个 item 的一部分，随它一起切掉：只切属性
/// 与 item 会留下挂在空处的 `///`，投影就不再是可解析的 Rust 文本。
pub fn non_test_code(source: &str) -> String {
    let projection = code_only(source);
    let lines: Vec<&str> = source.lines().collect();
    let proj: Vec<&str> = projection.lines().collect();
    let mut out: Vec<&str> = Vec::with_capacity(lines.len());
    let mut index = 0usize;
    while index < lines.len() {
        if !attr_is_cfg_test(proj[index]) {
            out.push(lines[index]);
            index += 1;
            continue;
        }
        while out.last().is_some_and(|line| belongs_to_item(line)) {
            out.pop();
        }
        let item_start = item_start(&proj, index);
        index = skip_test_item(&proj, item_start);
    }
    let mut kept = String::new();
    for line in out {
        kept.push_str(line);
        kept.push('\n');
    }
    kept
}

/// 读取文件的生产视图。除文件内联的 `#[cfg(test)]` item 外，还识别由父模块
/// `#[cfg(test)] mod tests;` 引入的外部测试文件。
///
/// 只按父模块中的顶层声明逐文件认定，不能仅凭文件名或所在目录豁免整棵子树。
pub fn production_source(path: &Path, source: &str) -> String {
    if is_cfg_test_module(path) {
        String::new()
    } else {
        non_test_code(source)
    }
}

/// 当前文件是否被其父模块显式声明为仅测试模块。
pub fn is_cfg_test_module(path: &Path) -> bool {
    let Some(module) = path.file_stem().and_then(|name| name.to_str()) else {
        return false;
    };
    let Some(directory) = path.parent() else {
        return false;
    };
    let mut parents = vec![directory.join("mod.rs"), directory.join("lib.rs")];
    if let Some(name) = directory.file_name().and_then(|name| name.to_str())
        && let Some(parent) = directory.parent()
    {
        parents.push(parent.join(format!("{name}.rs")));
    }
    parents.into_iter().any(|parent| {
        std::fs::read_to_string(parent)
            .is_ok_and(|source| declares_cfg_test_module(&source, module))
    })
}

/// 父模块源码是否在顶层用 `#[cfg(test)] mod <module>;` 声明外部文件。
pub fn declares_cfg_test_module(parent_source: &str, module: &str) -> bool {
    let Ok(file) = syn::parse_file(parent_source) else {
        return false;
    };
    file.items.iter().any(|item| {
        let syn::Item::Mod(item) = item else {
            return false;
        };
        item.content.is_none()
            && item.ident == module
            && item.attrs.iter().any(|attr| {
                attr.path().is_ident("cfg")
                    && attr
                        .parse_args::<syn::Ident>()
                        .is_ok_and(|condition| condition == "test")
            })
    })
}

/// 这一行是否属于紧随其后的 item：外层文档注释或属性行。
///
/// `//!` 是内层文档注释，属于模块而不是下一个 item，不参与回退。
fn belongs_to_item(line: &str) -> bool {
    let trimmed = line.trim_start();
    trimmed.starts_with("///") || trimmed.starts_with("#[")
}

/// 定位属性组后第一个 item 行；属性与 item 同行时起点就是当前行。
fn item_start(proj: &[&str], index: usize) -> usize {
    if inline_after_attr(proj[index]).is_some() {
        return index;
    }
    let mut cursor = index;
    while cursor < proj.len() {
        let code = proj[cursor].trim();
        if code.is_empty() || is_attr_line(proj[cursor]) || is_doc_line(code) {
            cursor += 1;
        } else {
            return cursor;
        }
    }
    index
}

/// 从 `start` 行起跳过一个 `#[cfg(test)]` item，返回下一行号。
///
/// 尚未开块时深度 0 遇到 `;` 按声明只跳该行；开过块后按配平跳到收尾行；
/// 走到文件末仍未配平时退到文件末。
fn skip_test_item(proj: &[&str], start: usize) -> usize {
    let mut depth = 0i32;
    let mut opened = false;
    for (idx, line) in proj.iter().enumerate().skip(start) {
        let opens = line.matches('{').count() as i32;
        let closes = line.matches('}').count() as i32;
        depth += opens - closes;
        if opens > 0 {
            opened = true;
        }
        let semi_at_depth_zero = depth == 0 && line.contains(';');
        if !opened && semi_at_depth_zero {
            return idx + 1;
        }
        if opened && depth == 0 {
            return idx + 1;
        }
    }
    proj.len()
}

/// 一行是否为属性行（`#[...]`；内部属性 `#![...]` 不参与 item 属性组）。
fn is_attr_line(code: &str) -> bool {
    code.trim_start().starts_with("#[")
}

/// 该行属性是否携带 `#[cfg(test)]`。
fn attr_is_cfg_test(code: &str) -> bool {
    is_attr_line(code) && code.contains("cfg(test)")
}

/// 一行是否为文档注释（`///` / `//!`）。
fn is_doc_line(code: &str) -> bool {
    code.starts_with("///") || code.starts_with("//!")
}

/// 属性与 item 同行时，返回 `#[...]` 之后的 item 片段；纯属性行返回 `None`。
fn inline_after_attr(code: &str) -> Option<&str> {
    let trimmed = code.trim_start();
    if !trimmed.starts_with("#[") {
        return None;
    }
    let bytes = trimmed.as_bytes();
    let mut depth = 0i32;
    let mut at = 1; // 跳过 `#`
    while at < bytes.len() {
        match bytes[at] {
            b'[' => depth += 1,
            b']' => {
                depth -= 1;
                if depth == 0 {
                    at += 1;
                    break;
                }
            }
            _ => {}
        }
        at += 1;
    }
    let rest = trimmed[at..].trim();
    if rest.is_empty() { None } else { Some(rest) }
}

/// 各 crate 的 `src/` 子目录；读不到 `crates/` 时把失败记进 `errors`。
pub fn crate_src_roots(base: &Path, errors: &mut Vec<String>) -> Vec<PathBuf> {
    let mut roots = Vec::new();
    match std::fs::read_dir(base.join("crates")) {
        Ok(entries) => {
            for entry in entries.flatten() {
                let src = entry.path().join("src");
                if src.is_dir() {
                    roots.push(src);
                }
            }
        }
        Err(error) => errors.push(format!(
            "读取 {} 失败：{error}",
            base.join("crates").display()
        )),
    }
    roots
}

/// `src/` 与各 crate 的 `src/`。
pub fn root_src_and_crate_srcs(base: &Path, errors: &mut Vec<String>) -> Vec<PathBuf> {
    let mut roots = root_src(base);
    roots.extend(crate_src_roots(base, errors));
    roots
}

/// `src/`、`tests/` 与各 crate 的 `src/`。
pub fn root_src_tests_and_crate_srcs(base: &Path, errors: &mut Vec<String>) -> Vec<PathBuf> {
    let mut roots = root_src(base);
    roots.push(base.join("tests"));
    roots.extend(crate_src_roots(base, errors));
    roots
}

/// `src/`、纯核 `crates/core/src` 与 `tests/`。
pub fn root_src_core_and_tests(base: &Path) -> Vec<PathBuf> {
    vec![
        base.join("src"),
        base.join("crates/core/src"),
        base.join("tests"),
    ]
}

/// 从一行记号文本抽取规范 residual 编号 `D-<字母、数字或连字符>`。
///
/// 源码注释和 HTML 文档注释共用这一规则；`D4` 这类缺连字符的拼写返回 `None`，
/// 由声明对账按无效记号拒绝，而不是静默忽略。
fn residual_id(line: &str) -> Option<String> {
    let rest = line.split("accepted-residual:").nth(1)?;
    let token = rest.split_whitespace().next()?;
    let id = token.trim_matches(|c: char| !c.is_ascii_alphanumeric() && c != '-');
    let suffix = id.strip_prefix("D-")?;
    if suffix.is_empty()
        || !suffix
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
    {
        return None;
    }
    Some(id.to_owned())
}

/// 所有显式拼写的 residual 记号；与 [`residual_ids_in_text`] 配合识别无效记号。
pub fn residual_marker_tokens(text: &str) -> impl Iterator<Item = &str> {
    text.lines().filter_map(|line| {
        let rest = line.split("accepted-residual:").nth(1)?;
        rest.split_whitespace().next()
    })
}

/// 一段文本里所有 residual 记号的编号集合（单一抽取实现）。
pub fn residual_ids_in_text(text: &str) -> BTreeSet<String> {
    text.lines().filter_map(residual_id).collect()
}

/// 从一份 internals 文档文本里抽 HTML 注释 `<!-- accepted-residual: D-XXX -->` 的编号集合。
pub fn documented_residual_ids(text: &str) -> BTreeSet<String> {
    residual_ids_in_text(text)
}

/// 从净化器后的源码文本里取 `pub enum <name>` 块内的变体名。
pub fn enum_variants(code: &str, enum_name: &str) -> BTreeSet<String> {
    let Some(start) = code.find(&format!("pub enum {enum_name}")) else {
        panic!("{enum_name} 中找不到 `pub enum {enum_name}`");
    };
    let body = block_body(&code[start + "pub enum ".len() + enum_name.len()..]);
    body.lines()
        .filter_map(|line| {
            let line = line.trim().trim_end_matches(',');
            if line.is_empty() {
                return None;
            }
            let name = line
                .split('{')
                .next()
                .and_then(|head| head.split('(').next())
                .unwrap_or(line)
                .trim();
            if name.is_empty()
                || !name
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
            {
                return None;
            }
            Some(name.to_owned())
        })
        .collect()
}

/// 取结构体/枚举块内容：按花括号配深，跳过字段或变体里的 `{}`。
pub fn block_body(text: &str) -> &str {
    let open = text.find('{').expect("块缺少左大括号");
    let mut depth = 0i32;
    for (index, byte) in text[open..].bytes().enumerate() {
        match byte {
            b'{' => depth += 1,
            b'}' => {
                depth -= 1;
                if depth == 0 {
                    return &text[open + 1..open + index];
                }
            }
            _ => {}
        }
    }
    panic!("块缺少右大括号");
}
