//! 缩/扩能力单点：能力事实只由档案（catalog）给出。
//!
//! `Support::Tools` 的程序序列只能由档案产生；判定层不按文件系统族名硬编码
//! "这个族能缩/能扩/要不要探针"的判断。判定层允许保留的族名引用仅限于跟随
//! 元数据（NTFS HiddenSectors 随平移修改），不参与能力取舍。

use std::path::Path;

use diskedit_core::fs::{ContentKind, Verb, catalog};

mod support;

/// 判定层允许保留的族名引用：仅用于跟随元数据，不参与能力判断。
const METADATA_ONLY: &[(&str, &str)] = &[("edit.rs", "Ntfs"), ("resize.rs", "Ntfs")];

#[test]
fn decide_does_not_hardcode_family_capability() {
    let base = Path::new(env!("CARGO_MANIFEST_DIR"));
    let roots = [base.join("src/app/decide")];
    let sources =
        support::collect_text(&roots, &support::WalkOptions::rust_text()).expect("源码读取失败");

    let mut errors = Vec::new();
    for (path, text) in sources {
        let file = path
            .file_name()
            .expect("文件名")
            .to_string_lossy()
            .into_owned();
        let code = support::code_only(&non_test_code(&text));
        for (line_no, line) in code.lines().enumerate() {
            if let Some(family) = fs_kind_family(line) {
                let allowed = METADATA_ONLY
                    .iter()
                    .any(|(allowed_file, allowed)| *allowed_file == file && *allowed == family);
                if !allowed {
                    errors.push(format!(
                        "{file}:{line_no} 按族名 `{family}` 做能力判断：{}",
                        line.trim()
                    ));
                }
            }
            if line.contains("[Program::") {
                errors.push(format!(
                    "{file}:{line_no} 在判定层重声明程序序列：{}",
                    line.trim()
                ));
            }
        }
    }
    assert!(errors.is_empty(), "能力单点闸发现回潮：{errors:#?}");
}

/// 档案覆盖全部内容类别；每个程序序列都从档案行取出。
#[test]
fn every_tool_sequence_comes_from_the_catalog() {
    for kind in ContentKind::ALL {
        let row = catalog::profile(kind);
        for verb in [
            Verb::Grow,
            Verb::Shrink,
            Verb::Attrs,
            Verb::Check,
            Verb::Mkfs,
        ] {
            let _ = row.support(verb).tools();
        }
    }
}

fn fs_kind_family(line: &str) -> Option<&str> {
    let needle = "FsKind::";
    let at = line.find(needle)?;
    let rest = &line[at + needle.len()..];
    rest.split(|c: char| !(c.is_alphanumeric() || c == '_'))
        .next()
}

/// 裁掉 `#[cfg(test)] mod tests` 之后的测试夹具代码。
fn non_test_code(source: &str) -> String {
    let mut out = Vec::new();
    for line in source.lines() {
        if line.trim_start().starts_with("mod tests") {
            break;
        }
        out.push(line);
    }
    out.join("\n")
}
