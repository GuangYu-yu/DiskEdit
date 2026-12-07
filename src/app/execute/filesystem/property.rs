//! 内容属性（卷标、UUID）的写入与回读核对。

use crate::app::execute::ExecError;

use std::path::Path;

use diskedit_core::fs::{ContentKind, FsKind, LabelParse, Program, profile};

use super::resize::run_checked;
use crate::app::decide::PropertyValue;
use crate::app::observe::ContentProperty;
use crate::platform::{Platform, ToolOutcome, ToolRunner};

/// 写一次内容属性：按内容与请求形态选工具，写入后按档案登记的回读出口核对。
///
/// 没有登记回读出口的内容类别在写入前就拒绝；有回读出口时，工具退 0 也不等于写了盘：
/// 卷标写后用同族读回命令读出目标上的实际标签并与请求值比对；UUID 同样读回比对
/// （显式值相等，生成值与写前不同）。回读程序、旗标与解析策略全部来自档案；
/// 回读失败、输出解析不出或比对不一致，都按事后条件不成立交回，不宣布成功。
pub(super) fn set_property(
    platform: &dyn Platform,
    device: &Path,
    property: ContentProperty,
    value: &PropertyValue,
    content: ContentKind,
    before: Option<&str>,
) -> Result<(), (ExecError, bool)> {
    // 读回出口是第一道闸：没有它就无法证明目标上的值变了，任何属性都不进入
    // 写流程。检查先于写命令的存在性，"不可确认"的语义不依赖工具表如何登记。
    if !readback_available(property, content, device) {
        return Err((no_readback_error(property, content), false));
    }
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
    let (read_program, read_args) = uuid_read_invocation(content, device)
        .ok_or_else(|| (no_readback_error(property, content), true))?;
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

/// 该属性在内容类型上是否有读回出口；没有就不能开始写。
pub(super) fn readback_available(
    property: ContentProperty,
    content: ContentKind,
    device: &Path,
) -> bool {
    match property {
        ContentProperty::Label => label_read_invocation(content, device).is_some(),
        ContentProperty::Uuid => uuid_read_invocation(content, device).is_some(),
    }
}

/// 缺读回出口时的拒绝：点名内容类型与属性，说明拒绝发生在写入之前。
pub(super) fn no_readback_error(property: ContentProperty, content: ContentKind) -> ExecError {
    let what = match property {
        ContentProperty::Label => "label",
        ContentProperty::Uuid => "UUID",
    };
    // 类别与卷标读回闸（判定层的 `ContentUnsupported`）同族：缺读回出口是能力边界，
    // 不是计划不自洽。
    ExecError::Unsupported(format!(
        "{} has no read-back command for a {what} write; refusing to write a value that cannot be confirmed",
        content.as_str()
    ))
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
        return Err((no_readback_error(ContentProperty::Label, content), true));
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

/// UUID 回读命令；写命令与回读命令同源，写后才能证明目标上的值真的变了。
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
        ContentKind::Filesystem(FsKind::Ntfs) => Some((Program::Ntfslabel, vec!["-v".into(), dev])),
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
        ExecError::Unsupported("this content kind has no uuid readback".to_owned())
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
        ContentKind::Filesystem(FsKind::Ntfs) => {
            // `ntfslabel -v` 在 `Serial number : <hex>` 行打印 8 字节卷序列号
            // （小写、无前缀）；裸 `ntfsinfo` 不打印序列号、无参数还会直接失败，
            // 不能当读回出口。
            let line = text.lines().find(|line| {
                line.trim_start()
                    .to_ascii_lowercase()
                    .starts_with("serial number")
            })?;
            line.split_once(':')?.1.trim().to_owned()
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

#[cfg(test)]
mod tests {
    use std::path::Path;

    use diskedit_core::fs::{ContentKind, FsKind, Program, uuid_program};

    use super::super::testing::{Probe, tool_run};
    use super::*;
    use crate::app::decide::PropertyValue;
    use crate::app::observe::ContentProperty;
    use crate::platform::{ToolOutcome, ToolRun};

    #[test]
    fn label_commands_follow_each_family() {
        let device = Path::new("fake1");
        let label = PropertyValue::Text("LABEL".to_owned());
        for (kind, program, args) in [
            (
                ContentKind::Filesystem(FsKind::Ext),
                Program::Tune2fs,
                vec!["-L", "LABEL", "fake1"],
            ),
            (
                ContentKind::Filesystem(FsKind::Xfs),
                Program::XfsAdmin,
                vec!["-L", "LABEL", "fake1"],
            ),
            (
                ContentKind::Filesystem(FsKind::Btrfs),
                Program::Btrfs,
                vec!["filesystem", "label", "fake1", "LABEL"],
            ),
            (
                ContentKind::Filesystem(FsKind::Ntfs),
                Program::Ntfslabel,
                vec!["fake1", "LABEL"],
            ),
            (
                ContentKind::Filesystem(FsKind::Vfat),
                Program::Fatlabel,
                vec!["fake1", "LABEL"],
            ),
            (
                ContentKind::Filesystem(FsKind::Exfat),
                Program::Exfatlabel,
                vec!["fake1", "LABEL"],
            ),
            (
                ContentKind::Swap,
                Program::Swaplabel,
                vec!["-L", "LABEL", "fake1"],
            ),
        ] {
            let (got_program, got_args) =
                attr_invocation(ContentProperty::Label, &label, kind, device).expect("有工具");
            assert_eq!(got_program, program, "{kind:?}");
            assert_eq!(got_args, args, "{kind:?}");
        }
        // 非文本形态写不了卷标。
        assert!(
            attr_invocation(
                ContentProperty::Label,
                &PropertyValue::Generate,
                ContentKind::Filesystem(FsKind::Ext),
                device
            )
            .is_none()
        );
    }

    #[test]
    fn label_readback_invocation_follows_the_archive() {
        let device = Path::new("fake1");
        for (kind, program, args) in [
            (
                ContentKind::Filesystem(FsKind::Ext),
                Program::Tune2fs,
                vec!["-l", "fake1"],
            ),
            (
                ContentKind::Filesystem(FsKind::Xfs),
                Program::XfsAdmin,
                vec!["-l", "fake1"],
            ),
            (
                ContentKind::Filesystem(FsKind::Btrfs),
                Program::Btrfs,
                vec!["filesystem", "show", "fake1"],
            ),
            (
                ContentKind::Filesystem(FsKind::Ntfs),
                Program::Ntfslabel,
                vec!["fake1"],
            ),
            (
                ContentKind::Filesystem(FsKind::Vfat),
                Program::Fatlabel,
                vec!["fake1"],
            ),
            (
                ContentKind::Filesystem(FsKind::Exfat),
                Program::Exfatlabel,
                vec!["fake1"],
            ),
            (ContentKind::Swap, Program::Swaplabel, vec!["fake1"]),
        ] {
            let (got_program, got_args, _) =
                label_read_invocation(kind, device).expect("档案登记了回读出口");
            assert_eq!(got_program, program, "{kind:?}");
            assert_eq!(got_args, args, "{kind:?}");
        }
        assert!(label_read_invocation(ContentKind::Unknown, device).is_none());
    }

    #[test]
    fn label_output_is_parsed_per_the_registered_strategy() {
        let device = Path::new("fake1");
        let cases = [
            (
                ContentKind::Filesystem(FsKind::Ext),
                "Filesystem volume name:   DATA\n",
                "DATA",
            ),
            (
                ContentKind::Filesystem(FsKind::Xfs),
                "label = \"DATA\"\n",
                "DATA",
            ),
            (
                ContentKind::Filesystem(FsKind::Btrfs),
                "Label: \"DATA\"  uuid: 12345678-0000-4000-8000-000000000000\n",
                "DATA",
            ),
            (ContentKind::Filesystem(FsKind::Ntfs), "DATA\n", "DATA"),
            (ContentKind::Filesystem(FsKind::Vfat), "DATA\n", "DATA"),
            (
                ContentKind::Filesystem(FsKind::Exfat),
                "exfatprogs version : 1.2.2\nlabel: DATA\n",
                "DATA",
            ),
            (ContentKind::Swap, "LABEL: SWAP\n", "SWAP"),
        ];
        for (kind, stdout, expected) in cases {
            let (_, _, parse) = label_read_invocation(kind, device).expect("档案登记了回读出口");
            assert_eq!(
                label_from_output(parse, stdout),
                Some(expected.to_owned()),
                "{kind:?}"
            );
        }
        // 原始行工具的空标签就是空白输出；空串归一为空标签。
        let (_, _, ntfs_parse) =
            label_read_invocation(ContentKind::Filesystem(FsKind::Ntfs), device).expect("");
        assert_eq!(label_from_output(ntfs_parse, ""), Some(String::new()));
        // 空标签工具回 `<none>`，归一为空串；输出里找不到登记的前缀则解析不出。
        let (_, _, ext_parse) =
            label_read_invocation(ContentKind::Filesystem(FsKind::Ext), device).expect("");
        assert_eq!(
            label_from_output(ext_parse, "Filesystem volume name:   <none>\n"),
            Some(String::new())
        );
        assert_eq!(label_from_output(ext_parse, "noise\n"), None);
    }

    fn label_probe(replies: Vec<ToolRun>) -> Probe {
        Probe::with_replies(replies)
    }

    #[test]
    fn set_label_is_confirmed_by_a_read_back_matching_value() {
        let probe = label_probe(vec![
            tool_run(ToolOutcome::Succeeded, ""),
            tool_run(ToolOutcome::Succeeded, "Filesystem volume name:   DATA\n"),
        ]);
        let result = set_property(
            &probe,
            Path::new("fake1"),
            ContentProperty::Label,
            &PropertyValue::Text("DATA".to_owned()),
            ContentKind::Filesystem(FsKind::Ext),
            None,
        );
        assert!(result.is_ok(), "{result:?}");
        let calls = probe.calls();
        assert_eq!(calls.len(), 2, "写后必须再回读一次");
        assert_eq!(calls[0].0, Program::Tune2fs);
        assert_eq!(calls[0].1, vec!["-L", "DATA", "fake1"]);
        assert_eq!(calls[1].0, Program::Tune2fs);
        assert_eq!(calls[1].1, vec!["-l", "fake1"]);
    }

    #[test]
    fn a_label_write_whose_read_back_disagrees_is_refused() {
        let probe = label_probe(vec![
            tool_run(ToolOutcome::Succeeded, ""),
            tool_run(ToolOutcome::Succeeded, "Filesystem volume name:   OLD\n"),
        ]);
        let result = set_property(
            &probe,
            Path::new("fake1"),
            ContentProperty::Label,
            &PropertyValue::Text("DATA".to_owned()),
            ContentKind::Filesystem(FsKind::Ext),
            None,
        );
        assert!(matches!(result, Err((ExecError::Postcondition(_), true))));
        assert_eq!(probe.calls().len(), 2, "不一致也要走写完回读");
    }

    #[test]
    fn an_unparseable_label_read_back_is_not_a_success() {
        let probe = label_probe(vec![
            tool_run(ToolOutcome::Succeeded, ""),
            tool_run(ToolOutcome::Succeeded, "completely unrecognized output\n"),
        ]);
        let result = set_property(
            &probe,
            Path::new("fake1"),
            ContentProperty::Label,
            &PropertyValue::Text("DATA".to_owned()),
            ContentKind::Filesystem(FsKind::Ext),
            None,
        );
        assert!(matches!(result, Err((ExecError::Postcondition(_), true))));
    }

    #[test]
    fn a_label_read_back_with_a_failed_exit_is_refused() {
        let probe = label_probe(vec![
            tool_run(ToolOutcome::Succeeded, ""),
            tool_run(ToolOutcome::Failed(2), "still old label\n"),
        ]);
        let result = set_property(
            &probe,
            Path::new("fake1"),
            ContentProperty::Label,
            &PropertyValue::Text("DATA".to_owned()),
            ContentKind::Filesystem(FsKind::Ext),
            None,
        );
        assert!(matches!(result, Err((ExecError::Postcondition(_), true))));
    }

    #[test]
    fn uuid_commands_follow_each_request_form() {
        let device = Path::new("fake1");
        let uuid = PropertyValue::Text("00010203-0405-0607-0809-0a0b0c0d0e0f".to_owned());
        let generate = PropertyValue::Generate;
        for (kind, value, program, args) in [
            (
                ContentKind::Filesystem(FsKind::Ext),
                &uuid,
                Program::Tune2fs,
                vec!["-U", "00010203-0405-0607-0809-0a0b0c0d0e0f", "fake1"],
            ),
            (
                ContentKind::Filesystem(FsKind::Ext),
                &generate,
                Program::Tune2fs,
                vec!["-U", "random", "fake1"],
            ),
            (
                ContentKind::Filesystem(FsKind::Xfs),
                &generate,
                Program::XfsAdmin,
                vec!["-U", "generate", "fake1"],
            ),
            (
                ContentKind::Filesystem(FsKind::Btrfs),
                &generate,
                Program::Btrfstune,
                vec!["-f", "-u", "fake1"],
            ),
            (
                ContentKind::Swap,
                &uuid,
                Program::Swaplabel,
                vec!["-U", "00010203-0405-0607-0809-0a0b0c0d0e0f", "fake1"],
            ),
            (
                ContentKind::Filesystem(FsKind::Ntfs),
                &generate,
                Program::Ntfslabel,
                vec!["--new-serial", "fake1"],
            ),
        ] {
            let (got_program, got_args) =
                attr_invocation(ContentProperty::Uuid, value, kind, device).expect("有工具");
            assert_eq!(got_program, program, "{kind:?}");
            assert_eq!(got_args, args, "{kind:?}");
        }
        // ntfs 的显式值、swap 的生成形式都没有工具：绝不静默降级。
        assert!(
            attr_invocation(
                ContentProperty::Uuid,
                &uuid,
                ContentKind::Filesystem(FsKind::Ntfs),
                device
            )
            .is_none()
        );
        assert!(
            attr_invocation(ContentProperty::Uuid, &generate, ContentKind::Swap, device).is_none()
        );
    }

    #[test]
    fn uuids_are_read_back_from_each_tool_output() {
        let ext = "Filesystem UUID: 4d4f4e4b-0000-4000-8000-000000000000\n";
        assert_eq!(
            uuid_from_output(ContentKind::Filesystem(FsKind::Ext), ext).as_deref(),
            Some("4d4f4e4b000040008000000000000000")
        );
        let xfs = "name = fake1\nUUID = 4d4f4e4b-0000-4000-8000-000000000000\n";
        assert_eq!(
            uuid_from_output(ContentKind::Filesystem(FsKind::Xfs), xfs).as_deref(),
            Some("4d4f4e4b000040008000000000000000")
        );
        let swap = "LABEL: SWAP\nUUID: 4d4f4e4b-0000-4000-8000-000000000000\n";
        assert_eq!(
            uuid_from_output(ContentKind::Swap, swap).as_deref(),
            Some("4d4f4e4b000040008000000000000000")
        );
        let btrfs = "\tdevid    1 size 100MiB used 5MiB path fake1\n\tuuid: 4d4f4e4b-0000-4000-8000-000000000000\n";
        assert_eq!(
            uuid_from_output(ContentKind::Filesystem(FsKind::Btrfs), btrfs).as_deref(),
            Some("4d4f4e4b000040008000000000000000")
        );
        assert!(uuid_from_output(ContentKind::Filesystem(FsKind::Ntfs), "").is_none());
    }

    #[test]
    fn an_attribute_without_a_read_back_is_refused_before_any_write() {
        // vfat 的 UUID 连写命令都没有，回读出口同样为空：执行层必须在动盘前
        // 按"内容类型不支持读回"拒绝，而不是写完假装成功。
        let probe = crate::platform::testing::FakePlatform::with_replies(Vec::new());
        let result = set_property(
            &probe,
            Path::new("fake1"),
            ContentProperty::Uuid,
            &PropertyValue::Generate,
            ContentKind::Filesystem(FsKind::Vfat),
            None,
        );
        let Err((ExecError::Unsupported(why), _)) = result else {
            panic!("无可读回出口的属性写入必须在写前拒绝：{result:?}");
        };
        assert!(why.contains("read-back"), "{why}");
        assert!(why.contains("vfat"), "{why}");
        assert!(
            probe.calls().is_empty(),
            "拒绝发生在写入前，外部程序不得被调用：{:?}",
            probe.calls()
        );
    }

    #[test]
    fn every_writable_uuid_has_a_read_back() {
        // 档案不变量：凡登记了 UUID 写命令的内容类型，必须同时有回读出口。
        // 新工具只加写不加读时，这条会在单元层面拦下"写完假成功"的回归。
        let device = Path::new("fake1");
        for kind in FsKind::ALL
            .into_iter()
            .map(ContentKind::Filesystem)
            .chain([ContentKind::Swap])
        {
            for value in [
                PropertyValue::Text("00000000-0000-4000-8000-000000000000".to_owned()),
                PropertyValue::Generate,
            ] {
                if attr_invocation(ContentProperty::Uuid, &value, kind, device).is_some() {
                    assert!(
                        uuid_read_invocation(kind, device).is_some(),
                        "{kind:?} 可写 UUID 却没有回读出口"
                    );
                }
            }
        }
    }

    #[test]
    fn the_decide_layer_uuid_declaration_matches_the_execute_layer_tools() {
        // 判定层按 `uuid_program`/`uuid_support` 放行，执行层按 `attr_invocation` 落地：
        // 两份登记若漂移，判定层放行的请求会在执行层以"无工具"拒绝。这里逐类别逐
        // 形态对齐，漂移在单元层面红。
        let device = Path::new("fake1");
        for kind in ContentKind::ALL {
            for generate in [false, true] {
                let value = if generate {
                    PropertyValue::Generate
                } else {
                    PropertyValue::Text("00000000-0000-4000-8000-000000000000".to_owned())
                };
                let declared = uuid_program(kind, generate);
                match attr_invocation(ContentProperty::Uuid, &value, kind, device) {
                    Some((program, _)) => {
                        assert_eq!(
                            Some(program),
                            declared,
                            "{kind:?} generate={generate} 执行层与判定层登记不一致"
                        );
                    }
                    None => assert_eq!(
                        declared, None,
                        "{kind:?} generate={generate} 判定层放行而执行层没有工具"
                    ),
                }
            }
        }
    }

    #[test]
    fn ntfs_serial_has_both_a_write_and_a_read_back() {
        // ntfs 的随机写走 `ntfslabel --new-serial`，回读走同族的 `ntfslabel -v`：
        // 写前拒绝的旧洞以"补上读回"而不是"保留拒绝"关闭。
        //
        // 输出取自 ntfs-3g 2022.10.3 的真实回显；裸 `ntfsinfo` 不打印序列号、
        // 无参数还会以 "You must specify an inode to learn about." 失败，不能当
        // 读回出口。
        let device = Path::new("fake1");
        let kind = ContentKind::Filesystem(FsKind::Ntfs);
        let (program, args) = uuid_read_invocation(kind, device).expect("ntfs 必须登记回读出口");
        assert_eq!(program, Program::Ntfslabel);
        assert_eq!(args, vec!["-v", "fake1"]);
        let text = "Serial number : 73fb1cfc74d88ec4\nVolume label :  \n";
        assert_eq!(
            uuid_from_output(kind, text).as_deref(),
            Some("73fb1cfc74d88ec4")
        );
        // 读不出登记的那一行就不猜。
        assert_eq!(uuid_from_output(kind, "Volume label : NLAB\n"), None);
    }

    #[test]
    fn uuid_verdict_separates_explicit_from_generated() {
        let want = PropertyValue::Text("4d4f4e4b-0000-4000-8000-000000000000".to_owned());
        // 大小写与分隔符差异不算不同。
        assert!(uuid_verdict(&want, None, "4D4F4E4B000040008000000000000000").is_ok());
        assert!(uuid_verdict(&want, None, "11111111-1111-4111-8111-111111111111").is_err());
        // 生成值必须真的变了："工具退 0 但没写"在这里失败。
        assert!(
            uuid_verdict(
                &PropertyValue::Generate,
                Some("4d4f4e4b-0000-4000-8000-000000000000"),
                "4d4f4e4b-0000-4000-8000-000000000000"
            )
            .is_err()
        );
        assert!(
            uuid_verdict(
                &PropertyValue::Generate,
                Some("4d4f4e4b-0000-4000-8000-000000000000"),
                "11111111-1111-4111-8111-111111111111"
            )
            .is_ok()
        );
    }
}
