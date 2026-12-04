//! 内容属性（卷标、UUID）的写入与回读核对。

use std::path::Path;

use diskedit_core::fs::{ContentKind, FsKind, LabelParse, Program, profile};

use super::resize::run_checked;
use super::*;
use crate::app::decide::PropertyValue;
use crate::app::observe::ContentProperty;
use crate::platform::{Platform, ToolOutcome, ToolRunner};

/// 写一次内容属性：按内容与请求形态选工具，写入后按档案登记的回读出口核对。
///
/// 工具退 0 不等于写了盘：卷标写后用同族读回命令读出目标上的实际标签并与请求值比对；
/// UUID 同样读回比对（显式值相等，生成值与写前不同）。回读程序、旗标与解析策略全部来自
/// 档案；回读失败、输出解析不出或比对不一致，都按事后条件不成立交回，不宣布成功。
pub(super) fn set_property(
    platform: &dyn Platform,
    device: &Path,
    property: ContentProperty,
    value: &PropertyValue,
    content: ContentKind,
    before: Option<&str>,
) -> Result<(), (ExecError, bool)> {
    let (program, args) = attr_invocation(property, value, content, device).ok_or_else(|| {
        (
            ExecError::InvalidPlan(
                "this content kind and request form have no attribute tool".to_owned(),
            ),
            true,
        )
    })?;
    run_checked(platform, program, &args)
        .map(|_| ())
        .map_err(|(error, _)| (error, true))?;
    if property == ContentProperty::Label {
        verify_label(platform, device, content, value)?;
        return Ok(());
    }
    let Some((read_program, read_args)) = uuid_read_invocation(content, device) else {
        return Ok(());
    };
    let run = platform
        .run(read_program, &read_args, crate::platform::TOOL_DEADLINE)
        .map_err(|error| (ExecError::from(error), true))?;
    let shown = run.outcome_text();
    let after = match run.outcome {
        ToolOutcome::Succeeded => uuid_from_output(content, &run.stdout).ok_or_else(|| {
            (
                ExecError::Postcondition(format!(
                    "{} printed no uuid in its output",
                    platform.tool_name(read_program)
                )),
                true,
            )
        })?,
        ToolOutcome::Failed(_) | ToolOutcome::Indeterminate(_) => {
            return Err((
                ExecError::Postcondition(format!(
                    "{} {shown} while reading the uuid back: {}",
                    platform.tool_name(read_program),
                    run.stderr.trim()
                )),
                true,
            ));
        }
    };
    uuid_verdict(value, before, &after).map_err(|why| {
        (
            ExecError::Postcondition(format!("uuid readback failed: {why}")),
            true,
        )
    })
}

/// 卷标写后核对：走档案登记的同族读回命令，读出目标上的实际标签并与请求值比对。
pub(super) fn verify_label<P: ToolRunner + ?Sized>(
    platform: &P,
    device: &Path,
    content: ContentKind,
    value: &PropertyValue,
) -> Result<(), (ExecError, bool)> {
    let PropertyValue::Text(want) = value else {
        return Err((
            ExecError::InvalidPlan("a label cannot be generated".to_owned()),
            true,
        ));
    };
    let Some((read_program, read_args, parse)) = label_read_invocation(content, device) else {
        return Err((
            ExecError::InvalidPlan(
                "this content kind has no label read-back registered".to_owned(),
            ),
            true,
        ));
    };
    let run = platform
        .run(read_program, &read_args, crate::platform::TOOL_DEADLINE)
        .map_err(|error| (ExecError::from(error), true))?;
    match run.outcome {
        ToolOutcome::Succeeded => {}
        ToolOutcome::Failed(_) | ToolOutcome::Indeterminate(_) => {
            return Err((
                ExecError::Postcondition(format!(
                    "{} {} while reading the label back: {}",
                    platform.tool_name(read_program),
                    run.outcome_text(),
                    run.stderr.trim()
                )),
                true,
            ));
        }
    }
    let Some(after) = label_from_output(parse, &run.stdout) else {
        return Err((
            ExecError::Postcondition(format!(
                "{} printed no parseable label; the written value cannot be confirmed",
                platform.tool_name(read_program)
            )),
            true,
        ));
    };
    if after.trim() != want.trim() {
        return Err((
            ExecError::Postcondition(format!(
                "label read back {after:?}, expected {want:?}; the write was not confirmed"
            )),
            true,
        ));
    }
    Ok(())
}

/// 卷标回读命令：程序、固定旗标与解析策略取自档案，设备节点追加在末尾。
pub(super) fn label_read_invocation(
    content: ContentKind,
    device: &Path,
) -> Option<(Program, Vec<String>, LabelParse)> {
    let (program, flags, parse) = profile(content).label_readback.verified()?;
    let mut args: Vec<String> = flags.iter().map(|flag| flag.to_string()).collect();
    args.push(device.display().to_string());
    Some((program, args, parse))
}

/// 回读输出的唯一解释处：按登记的解析策略取卷标；取不回为 `None`。
pub(super) fn label_from_output(parse: LabelParse, text: &str) -> Option<String> {
    match parse {
        LabelParse::Labelled { prefix } => {
            let prefix_lower = prefix.to_ascii_lowercase();
            let line = text
                .lines()
                .find(|line| line.trim().to_ascii_lowercase().starts_with(&prefix_lower))?;
            let rest = line.trim().get(prefix.len()..).unwrap_or("").trim();
            Some(label_text(rest))
        }
        LabelParse::RawLine => {
            let first = text.lines().find_map(|line| {
                let trimmed = line.trim();
                (!trimmed.is_empty()).then(|| label_text(trimmed))
            });
            // 原始行工具空标签就是空白输出；找不到非空行按空标签交回，比对阶段再判一致与否。
            Some(first.unwrap_or_default())
        }
    }
}

/// 裁掉工具输出里的引号与空白；引号闭合后多出的字段（如同行的 uuid）不属于卷标；
/// `<none>`/`none` 归一为空标签。
pub(super) fn label_text(value: &str) -> String {
    let value = value.trim();
    let stripped = if let Some(inner) = value.strip_prefix('"') {
        inner.split_once('"').map_or(inner, |(label, _)| label)
    } else if let Some(inner) = value.strip_prefix('\'') {
        inner.split_once('\'').map_or(inner, |(label, _)| label)
    } else {
        value
    };
    let stripped = stripped.trim();
    if stripped == "<none>" || stripped.eq_ignore_ascii_case("none") {
        String::new()
    } else {
        stripped.to_owned()
    }
}

/// 属性写入的完整命令行（含设备）。卷标与 UUID 的写法在各工具里不同。
pub(super) fn attr_invocation(
    property: ContentProperty,
    value: &PropertyValue,
    content: ContentKind,
    device: &Path,
) -> Option<(Program, Vec<String>)> {
    let dev = device.display().to_string();
    let text = match value {
        PropertyValue::Text(text) => Some(text.clone()),
        PropertyValue::Generate => None,
    };
    match property {
        ContentProperty::Label => {
            let label = text?;
            Some(match content {
                ContentKind::Filesystem(FsKind::Ext) => {
                    (Program::Tune2fs, vec!["-L".into(), label, dev])
                }
                ContentKind::Filesystem(FsKind::Xfs) => {
                    (Program::XfsAdmin, vec!["-L".into(), label, dev])
                }
                ContentKind::Filesystem(FsKind::Btrfs) => (
                    Program::Btrfs,
                    vec!["filesystem".into(), "label".into(), dev, label],
                ),
                ContentKind::Filesystem(FsKind::Ntfs) => (Program::Ntfslabel, vec![dev, label]),
                ContentKind::Filesystem(FsKind::Vfat) => (Program::Fatlabel, vec![dev, label]),
                ContentKind::Filesystem(FsKind::Exfat) => (Program::Exfatlabel, vec![dev, label]),
                ContentKind::Swap => (Program::Swaplabel, vec!["-L".into(), label, dev]),
                ContentKind::Filesystem(_)
                | ContentKind::Lvm2Pv
                | ContentKind::Luks
                | ContentKind::BitLocker
                | ContentKind::Unknown => return None,
            })
        }
        ContentProperty::Uuid => Some(match (content, value) {
            (ContentKind::Filesystem(FsKind::Ext), PropertyValue::Text(uuid)) => {
                (Program::Tune2fs, vec!["-U".into(), uuid.clone(), dev])
            }
            (ContentKind::Filesystem(FsKind::Ext), PropertyValue::Generate) => {
                (Program::Tune2fs, vec!["-U".into(), "random".into(), dev])
            }
            (ContentKind::Filesystem(FsKind::Xfs), PropertyValue::Text(uuid)) => {
                (Program::XfsAdmin, vec!["-U".into(), uuid.clone(), dev])
            }
            (ContentKind::Filesystem(FsKind::Xfs), PropertyValue::Generate) => {
                (Program::XfsAdmin, vec!["-U".into(), "generate".into(), dev])
            }
            (ContentKind::Filesystem(FsKind::Btrfs), PropertyValue::Text(uuid)) => (
                Program::Btrfstune,
                vec!["-f".into(), "-U".into(), uuid.clone(), dev],
            ),
            (ContentKind::Filesystem(FsKind::Btrfs), PropertyValue::Generate) => {
                (Program::Btrfstune, vec!["-f".into(), "-u".into(), dev])
            }
            (ContentKind::Swap, PropertyValue::Text(uuid)) => {
                (Program::Swaplabel, vec!["-U".into(), uuid.clone(), dev])
            }
            (ContentKind::Filesystem(FsKind::Ntfs), PropertyValue::Generate) => {
                (Program::Ntfslabel, vec!["--new-serial".into(), dev])
            }
            (ContentKind::Filesystem(_), PropertyValue::Text(_) | PropertyValue::Generate)
            | (ContentKind::Swap, PropertyValue::Generate)
            | (ContentKind::Lvm2Pv, _)
            | (ContentKind::Luks, _)
            | (ContentKind::BitLocker, _)
            | (ContentKind::Unknown, _) => return None,
        }),
    }
}

/// UUID 回读命令；ntfs 的 serial 没有回读出口，返回 `None`。
pub(super) fn uuid_read_invocation(
    kind: ContentKind,
    device: &Path,
) -> Option<(Program, Vec<String>)> {
    let dev = device.display().to_string();
    match kind {
        ContentKind::Filesystem(FsKind::Ext) => Some((Program::Tune2fs, vec!["-l".into(), dev])),
        ContentKind::Filesystem(FsKind::Xfs) => Some((Program::XfsAdmin, vec!["-u".into(), dev])),
        ContentKind::Filesystem(FsKind::Btrfs) => Some((
            Program::Btrfs,
            vec!["filesystem".into(), "show".into(), dev],
        )),
        ContentKind::Swap => Some((Program::Swaplabel, vec![dev])),
        ContentKind::Filesystem(_)
        | ContentKind::Lvm2Pv
        | ContentKind::Luks
        | ContentKind::BitLocker
        | ContentKind::Unknown => None,
    }
}

/// 只读回读一次 UUID；读失败发生在任何写入之前，按"未动过目标"返回。
pub(super) fn read_uuid<P: ToolRunner + ?Sized>(
    platform: &P,
    kind: ContentKind,
    device: &Path,
) -> Result<String, ExecError> {
    let (program, args) = uuid_read_invocation(kind, device).ok_or_else(|| {
        ExecError::InvalidPlan("this content kind has no uuid readback".to_owned())
    })?;
    let run = platform
        .run(program, &args, crate::platform::TOOL_DEADLINE)
        .map_err(ExecError::from)?;
    match run.outcome {
        ToolOutcome::Succeeded => uuid_from_output(kind, &run.stdout).ok_or_else(|| {
            ExecError::Io(format!(
                "{} {} printed no uuid in its output",
                platform.tool_name(program),
                args.join(" ")
            ))
        }),
        ToolOutcome::Failed(_) | ToolOutcome::Indeterminate(_) => Err(ExecError::Io(format!(
            "{} {} {} while reading the uuid",
            platform.tool_name(program),
            args.join(" "),
            run.outcome_text()
        ))),
    }
}

/// 从回读输出里取 UUID 文本。
pub(super) fn uuid_from_output(kind: ContentKind, text: &str) -> Option<String> {
    let raw = match kind {
        ContentKind::Filesystem(FsKind::Ext) => labelled_line(text, "Filesystem UUID:")?.to_owned(),
        ContentKind::Filesystem(FsKind::Xfs) => labelled_line(text, "UUID =")?.to_owned(),
        ContentKind::Swap => labelled_line(text, "UUID:")?.to_owned(),
        ContentKind::Filesystem(FsKind::Btrfs) => {
            let at = text.find("uuid:")?;
            text[at + "uuid:".len()..]
                .split_whitespace()
                .next()?
                .to_string()
        }
        ContentKind::Filesystem(_)
        | ContentKind::Lvm2Pv
        | ContentKind::Luks
        | ContentKind::BitLocker
        | ContentKind::Unknown => return None,
    };
    let value = raw.trim();
    (!value.is_empty()).then(|| normalize_uuid(value))
}

/// UUID 的比较方式：去掉分隔符与大括号、转小写。写入期望值与回读值都经它。
pub(super) fn normalize_uuid(text: &str) -> String {
    text.chars()
        .filter(|c| !matches!(c, '-' | '{' | '}'))
        .flat_map(char::to_lowercase)
        .collect()
}

pub(super) fn labelled_line<'a>(text: &'a str, prefix: &str) -> Option<&'a str> {
    text.lines()
        .find_map(|line| line.trim().strip_prefix(prefix))
        .map(str::trim)
}

/// 回读判定：显式值要求相等，生成值要求与写前不同。
pub(super) fn uuid_verdict(
    value: &PropertyValue,
    before: Option<&str>,
    after: &str,
) -> Result<(), String> {
    match value {
        PropertyValue::Text(want) => {
            if normalize_uuid(after) == normalize_uuid(want) {
                Ok(())
            } else {
                Err(format!("expected {want}, read back {after}"))
            }
        }
        PropertyValue::Generate => {
            if before.is_some_and(|old| normalize_uuid(old) == normalize_uuid(after)) {
                Err(format!("it is still {after}, the value did not change"))
            } else {
                Ok(())
            }
        }
    }
}
