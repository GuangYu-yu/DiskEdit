//! 内容属性（卷标、UUID）的写入与回读核对。

use crate::app::execute::ExecError;
use crate::app::execute::attempt::ExecutionAttempt;

use std::path::Path;

use diskedit_core::fs::{
    ContentKind, LabelParse, OperandError, Program, PropertyTemplate, UuidParse, UuidRead,
    UuidWrite, profile,
};

use super::resize::run_checked;
use crate::app::decide::PropertyValue;

/// 一次属性写的请求事实、属性与写前值。
pub(super) struct PropertyWrite<'a> {
    pub(super) property: ContentProperty,
    pub(super) value: &'a PropertyValue,
    pub(super) content: ContentKind,
    pub(super) before: Option<&'a str>,
}
use crate::app::observe::ContentProperty;
use crate::platform::{Launched, Platform, ToolOutcome, ToolRunner};

/// 写一次内容属性：按内容与请求形态选工具，写入后按档案登记的回读出口核对。
///
/// 没有登记回读出口的内容类别在写入前就拒绝；有回读出口时，工具退 0 也不等于写了盘：
/// 卷标写后用同族读回命令读出目标上的实际标签并与请求值比对；UUID 同样读回比对
/// （显式值相等，生成值与写前不同）。回读程序、旗标与解析策略全部来自档案；
/// 回读失败、输出解析不出或比对不一致，都按事后条件不成立交回，不宣布成功。
#[cfg(test)]
pub(super) fn set_property(
    platform: &dyn Platform,
    device: &Path,
    property: ContentProperty,
    value: &PropertyValue,
    content: ContentKind,
    before: Option<&str>,
) -> Result<(), ExecError> {
    set_property_attempt(platform, device, property, value, content, before).0
}

#[cfg(test)]
fn set_property_attempt(
    platform: &dyn Platform,
    device: &Path,
    property: ContentProperty,
    value: &PropertyValue,
    content: ContentKind,
    before: Option<&str>,
) -> (
    Result<(), ExecError>,
    crate::app::execute::attempt::Exposure,
) {
    let invocation = match prepare_property(property, value, content, device) {
        Ok(invocation) => invocation,
        Err(error) => {
            return (
                Err(error),
                crate::app::execute::attempt::Exposure::BeforeWrite,
            );
        }
    };
    let mut attempt = ExecutionAttempt::for_test();
    let write = PropertyWrite {
        property,
        value,
        content,
        before,
    };
    let result = execute_property(platform, device, write, invocation, &mut attempt);
    (result, attempt.exposure())
}

/// 属性写的写前准备：读回出口与完整命令行都在这里确定，失败时尚未动过目标字节。
///
/// 读回出口决定一次属性写能否进入写流程：没有它就无法证明目标上的值变了，
/// 属性写会在调用工具前被拒绝。
pub(super) fn prepare_property(
    property: ContentProperty,
    value: &PropertyValue,
    content: ContentKind,
    device: &Path,
) -> Result<(Program, Vec<String>), ExecError> {
    if !readback_available(property, content, device) {
        return Err(no_readback_error(property, content));
    }
    let invocation = attr_invocation(property, value, content, device)
        .map_err(|error| ExecError::InvalidPlan(error.to_string()))?;
    invocation.ok_or_else(|| {
        ExecError::InvalidPlan(
            "this content kind and request form have no attribute tool".to_owned(),
        )
    })
}

/// 执行已准备好的属性写命令，并按档案登记的回读出口核对结果。
pub(super) fn execute_property(
    platform: &dyn Platform,
    device: &Path,
    write: PropertyWrite<'_>,
    (program, args): (Program, Vec<String>),
    attempt: &mut ExecutionAttempt,
) -> Result<(), ExecError> {
    let PropertyWrite {
        property,
        value,
        content,
        before,
    } = write;
    run_checked(platform, program, &args, attempt).map(|_| ())?;
    if property == ContentProperty::Label {
        verify_label(platform, device, content, value)?;
        return Ok(());
    }
    let read_invocation = uuid_read_invocation(content, device)
        .map_err(|error| ExecError::InvalidPlan(error.to_string()))?;
    let (read_program, read_args) =
        read_invocation.ok_or_else(|| no_readback_error(property, content))?;
    let run = match platform.run(read_program, &read_args, crate::platform::TOOL_DEADLINE) {
        Launched::Started(run) => run,
        Launched::Unstarted(error) => return Err(ExecError::from(error)),
    };
    let shown = run.outcome_text();
    let after = match run.outcome {
        ToolOutcome::Succeeded => uuid_from_output(content, &run.stdout).ok_or_else(|| {
            ExecError::Postcondition(format!(
                "{} printed no uuid in its output",
                platform.tool_name(read_program)
            ))
        })?,
        ToolOutcome::Failed(_) | ToolOutcome::Indeterminate(_) => {
            return Err(ExecError::Postcondition(format!(
                "{} {shown} while reading the uuid back: {}",
                platform.tool_name(read_program),
                run.stderr.trim()
            )));
        }
    };
    uuid_verdict(value, before, &after)
        .map_err(|why| ExecError::Postcondition(format!("uuid readback failed: {why}")))
}

/// 该属性在内容类型上是否有读回出口；没有就不能开始写。
pub(super) fn readback_available(
    property: ContentProperty,
    content: ContentKind,
    _device: &Path,
) -> bool {
    let row = profile(content);
    match property {
        ContentProperty::Label => row.label_readback.verified().is_some(),
        ContentProperty::Uuid => row.uuid_read.is_some(),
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
) -> Result<(), ExecError> {
    let PropertyValue::Label(label) = value else {
        return Err(ExecError::InvalidPlan(
            "a label value is required to verify a label".to_owned(),
        ));
    };
    let want = label.text();
    let read_invocation = label_read_invocation(content, device)
        .map_err(|error| ExecError::InvalidPlan(error.to_string()))?;
    let Some((read_program, read_args, parse)) = read_invocation else {
        return Err(no_readback_error(ContentProperty::Label, content));
    };
    let run = match platform.run(read_program, &read_args, crate::platform::TOOL_DEADLINE) {
        Launched::Started(run) => run,
        Launched::Unstarted(error) => return Err(ExecError::from(error)),
    };
    match run.outcome {
        ToolOutcome::Succeeded => {}
        ToolOutcome::Failed(_) | ToolOutcome::Indeterminate(_) => {
            return Err(ExecError::Postcondition(format!(
                "{} {} while reading the label back: {}",
                platform.tool_name(read_program),
                run.outcome_text(),
                run.stderr.trim()
            )));
        }
    }
    let Some(after) = label_from_output(parse, &run.stdout) else {
        return Err(ExecError::Postcondition(format!(
            "{} printed no parseable label; the written value cannot be confirmed",
            platform.tool_name(read_program)
        )));
    };
    if after != *want {
        return Err(ExecError::Postcondition(format!(
            "label read back {after:?}, expected {want:?}; the write was not confirmed"
        )));
    }
    Ok(())
}

/// 卷标回读命令：程序、固定旗标与解析策略取自档案，设备节点经统一操作数校验后追加。
pub(super) fn label_read_invocation(
    content: ContentKind,
    device: &Path,
) -> Result<Option<(Program, Vec<String>, LabelParse)>, OperandError> {
    let Some(device) = device.to_str() else {
        return Err(OperandError::NotUtf8);
    };
    profile(content).label_readback.expand(device)
}

/// 36 字符连字符十六进制 UUID 形态（8-4-4-4-12）。
fn is_hyphenated_uuid(text: &str) -> bool {
    text.len() == 36
        && text
            .match_indices('-')
            .map(|(index, _)| index)
            .eq([8, 13, 18, 23])
        && text
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() || byte == b'-')
}

/// 找首条（忽略行前空白与 ASCII 大小写后）以 `prefix` 开头的行，返回前缀之后的切片。
fn prefixed_rest<'a>(text: &'a str, prefix: &str) -> Option<&'a str> {
    let prefix_lower = prefix.to_ascii_lowercase();
    text.lines()
        .map(|line| line.trim_end_matches('\r'))
        .find_map(|line| {
            let line = line.trim_start();
            line.to_ascii_lowercase()
                .starts_with(&prefix_lower)
                .then(|| line.get(prefix.len()..).unwrap_or(""))
        })
}

/// 回读输出的唯一解释处：按登记的语法格式精确解码卷标；格式不符或缺正向证据为 `None`。
///
/// 只剥该格式自身的包装符；值中的引号与字面 `none` 是否属于标签由各格式的真实输出
/// 语法决定。
pub(super) fn label_from_output(parse: LabelParse, text: &str) -> Option<String> {
    match parse {
        LabelParse::ExtVolumeName => {
            // e2p `ls.c`：`Filesystem volume name:   %.*s` 或 `<none>`。格式冒号后有固定列填充，
            // 跳过填充空白后原值不再 trim；空标签只认精确的 `<none>` 标记。
            let rest = prefixed_rest(text, LabelParse::EXT_VOLUME_NAME_PREFIX)?.trim_start();
            if rest == "<none>" {
                Some(String::new())
            } else {
                Some(rest.to_owned())
            }
        }
        LabelParse::XfsLabelLine => {
            // xfs_db 与 xfs_io 都打印 `label = "<V>"`，内部 `"` 不转义：必须外层以 `"` 起、
            // 以 `"` 收尾且包裹长度至少 2 字节，只剥最外一对 `"`。
            let rest = prefixed_rest(text, LabelParse::XFS_LABEL_PREFIX)?.trim_start();
            if rest.len() < 2 {
                return None;
            }
            let inner = rest.strip_prefix('"')?.strip_suffix('"')?;
            Some(inner.to_owned())
        }
        LabelParse::BtrfsLabelLine => {
            // btrfs-progs `filesystem show`：`Label: '<V>' ` 或 `Label: none ` 后接 ` uuid: %s`，
            // 故标签后有尾锚 `'  uuid: <uuid>`，空编码为 `none  uuid: <uuid>`。用 `rfind` 取
            // 最后尾锚以保留标签内部可能出现的单引号与 `'  uuid: ` 片段。
            let rest = prefixed_rest(text, LabelParse::BTRFS_LABEL_PREFIX)?.trim_start();
            const UUID_ANCHOR: &str = "'  uuid: ";
            if let Some(at) = rest.rfind(UUID_ANCHOR) {
                let uuid = &rest[at + UUID_ANCHOR.len()..];
                if !is_hyphenated_uuid(uuid) {
                    return None;
                }
                let inner = rest.get(..at)?.strip_prefix('\'')?;
                return Some(inner.to_owned());
            }
            let uuid = rest.strip_prefix("none  uuid: ")?;
            if is_hyphenated_uuid(uuid) {
                Some(String::new())
            } else {
                None
            }
        }
        LabelParse::RawLine => {
            // 原始行工具直接打印裸值行，不剥引号、不归一 `none`。
            // 取首条非空行，行内文本不裁改；空标签时输出空白，空串交回比对阶段核对。
            let first = text.lines().find_map(|line| {
                let line = line.trim_end_matches('\r');
                (!line.trim().is_empty()).then(|| line.to_owned())
            });
            Some(first.unwrap_or_default())
        }
        LabelParse::ExfatLabelLine => {
            // exfatprogs `exfat_info("label: %s\n")` 在 `label:` 后放一个格式空格；空标签时
            // `exfat_read_volume_label` 直接退出且不打该行，版本横幅写 stderr，故 stdout 全空白。
            // `verify_label` 只在读回工具以 `ToolOutcome::Succeeded` 退出后调用本函数；
            // 其它非空但无 `label:` 行的 stdout 不能证明空标签，返回 `None`。
            if let Some(rest) = prefixed_rest(text, LabelParse::EXFAT_LABEL_PREFIX) {
                let value = rest.strip_prefix(' ').unwrap_or(rest);
                return Some(value.to_owned());
            }
            if text.trim().is_empty() {
                Some(String::new())
            } else {
                None
            }
        }
        LabelParse::SwapLabelLine => {
            // util-linux `swaplabel` 有标签时打 `LABEL: %s\n`，空标签不打印 `LABEL:` 行；
            // 只有同时存在形态合法的 `UUID: <uuid>` 行才正向证明空标签，避免探测失败或
            // 异常输出被当成空标签。值本身剥掉 `LABEL:` 后单个格式空格，其余原样保留。
            if let Some(rest) = prefixed_rest(text, LabelParse::SWAP_LABEL_PREFIX) {
                let value = rest.strip_prefix(' ').unwrap_or(rest);
                return Some(value.to_owned());
            }
            for line in text.lines() {
                let line = line.trim_end_matches('\r').trim();
                if let Some(rest) = line.strip_prefix(LabelParse::SWAP_UUID_PREFIX)
                    && is_hyphenated_uuid(rest.trim())
                {
                    return Some(String::new());
                }
            }
            None
        }
    }
}

/// 属性写入的完整命令行（含设备）。卷标与 UUID 的模板取自档案；设备操作数与
/// 字面值由纯核模板展开统一校验与逐字代入。
pub(super) fn attr_invocation(
    property: ContentProperty,
    value: &PropertyValue,
    content: ContentKind,
    device: &Path,
) -> Result<Option<(Program, Vec<String>)>, OperandError> {
    let Some(device) = device.to_str() else {
        return Err(OperandError::NotUtf8);
    };
    match property {
        ContentProperty::Label => {
            let PropertyValue::Label(label) = value else {
                return Ok(None);
            };
            let write: Option<PropertyTemplate> = profile(content).label_write;
            let Some(write) = write else {
                return Ok(None);
            };
            Ok(Some((write.program, write.expand(device, label.text())?)))
        }
        ContentProperty::Uuid => {
            let write: Option<UuidWrite> = profile(content).uuid_write;
            let Some(write) = write else {
                return Ok(None);
            };
            let args = match value {
                PropertyValue::Text(uuid) => write.expand_explicit(device, uuid)?,
                PropertyValue::Generate => write.expand_generated(device)?,
                PropertyValue::Label(_) => return Ok(None),
            };
            Ok(args.map(|args| (write.program, args)))
        }
    }
}

/// UUID 回读命令；写命令与回读命令同源，写后才能证明目标上的值真的变了。
pub(super) fn uuid_read_invocation(
    kind: ContentKind,
    device: &Path,
) -> Result<Option<(Program, Vec<String>)>, OperandError> {
    let Some(device) = device.to_str() else {
        return Err(OperandError::NotUtf8);
    };
    let read: Option<UuidRead> = profile(kind).uuid_read;
    let Some(read) = read else {
        return Ok(None);
    };
    Ok(Some((read.program, read.expand(device)?)))
}

/// 只读回读一次 UUID；读失败发生在任何写入之前，按"未动过目标"返回。
pub(super) fn read_uuid<P: ToolRunner + ?Sized>(
    platform: &P,
    kind: ContentKind,
    device: &Path,
) -> Result<String, ExecError> {
    let (program, args) = uuid_read_invocation(kind, device)
        .map_err(|error| ExecError::InvalidPlan(error.to_string()))?
        .ok_or_else(|| {
            ExecError::Unsupported("this content kind has no uuid readback".to_owned())
        })?;
    let run = match platform.run(program, &args, crate::platform::TOOL_DEADLINE) {
        Launched::Started(run) => run,
        Launched::Unstarted(error) => return Err(ExecError::from(error)),
    };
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
    let read: Option<UuidRead> = profile(kind).uuid_read;
    let read = read?;
    let parse = read.parse;
    let raw = match parse {
        UuidParse::Labelled(prefix) => labelled_line(text, prefix)?.to_owned(),
        UuidParse::AfterUuidField => {
            let at = text.find("uuid:")?;
            text[at + "uuid:".len()..]
                .split_whitespace()
                .next()?
                .to_string()
        }
        UuidParse::NtfsSerial => {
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
        PropertyValue::Label(_) => Err("a label value is not a UUID".to_owned()),
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use diskedit_core::fs::{
        ContentKind, FsKind, FsLabel, LabelChannel, Program, ProgramKind, uuid_program,
    };

    use super::super::testing::{Probe, tool_run};
    use super::*;
    use crate::app::decide::PropertyValue;

    use crate::app::observe::ContentProperty;
    use crate::platform::{ToolOutcome, ToolRun};

    fn ext_label_value(text: &str) -> PropertyValue {
        let label = FsLabel::new(
            LabelChannel::Set,
            ContentKind::Filesystem(FsKind::Ext),
            text,
        )
        .expect("valid ext test label");
        PropertyValue::Label(label)
    }

    #[test]
    fn label_commands_follow_each_family() {
        let device = Path::new("fake1");
        for (kind, program, args) in [
            (
                ContentKind::Filesystem(FsKind::Ext),
                Program::from_kind(ProgramKind::Tune2fs),
                vec!["-L", "LABEL", "fake1"],
            ),
            (
                ContentKind::Filesystem(FsKind::Xfs),
                Program::from_kind(ProgramKind::XfsAdmin),
                vec!["-L", "LABEL", "fake1"],
            ),
            (
                ContentKind::Filesystem(FsKind::Btrfs),
                Program::from_kind(ProgramKind::Btrfs),
                vec!["filesystem", "label", "fake1", "LABEL"],
            ),
            (
                ContentKind::Filesystem(FsKind::Ntfs),
                Program::from_kind(ProgramKind::Ntfslabel),
                vec!["fake1", "LABEL"],
            ),
            (
                ContentKind::Filesystem(FsKind::Vfat),
                Program::from_kind(ProgramKind::Fatlabel),
                vec!["fake1", "LABEL"],
            ),
            (
                ContentKind::Filesystem(FsKind::Exfat),
                Program::from_kind(ProgramKind::Exfatlabel),
                vec!["fake1", "LABEL"],
            ),
            (
                ContentKind::Swap,
                Program::from_kind(ProgramKind::Swaplabel),
                vec!["-L", "LABEL", "fake1"],
            ),
        ] {
            let label = PropertyValue::Label(
                FsLabel::new(LabelChannel::Set, kind, "LABEL").expect("valid label"),
            );
            let (got_program, got_args) =
                attr_invocation(ContentProperty::Label, &label, kind, device)
                    .expect("操作数安全")
                    .expect("有工具");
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
            .expect("操作数安全")
            .is_none()
        );
    }

    #[test]
    fn label_readback_invocation_follows_the_archive() {
        let device = Path::new("fake1");
        for (kind, program, args) in [
            (
                ContentKind::Filesystem(FsKind::Ext),
                Program::from_kind(ProgramKind::Tune2fs),
                vec!["-l", "fake1"],
            ),
            (
                ContentKind::Filesystem(FsKind::Xfs),
                Program::from_kind(ProgramKind::XfsAdmin),
                vec!["-l", "fake1"],
            ),
            (
                ContentKind::Filesystem(FsKind::Btrfs),
                Program::from_kind(ProgramKind::Btrfs),
                vec!["filesystem", "show", "fake1"],
            ),
            (
                ContentKind::Filesystem(FsKind::Ntfs),
                Program::from_kind(ProgramKind::Ntfslabel),
                vec!["fake1"],
            ),
            (
                ContentKind::Filesystem(FsKind::Vfat),
                Program::from_kind(ProgramKind::Fatlabel),
                vec!["fake1"],
            ),
            (
                ContentKind::Filesystem(FsKind::Exfat),
                Program::from_kind(ProgramKind::Exfatlabel),
                vec!["fake1"],
            ),
            (
                ContentKind::Swap,
                Program::from_kind(ProgramKind::Swaplabel),
                vec!["fake1"],
            ),
        ] {
            let (got_program, got_args, _) = label_read_invocation(kind, device)
                .expect("操作数安全")
                .expect("档案登记了回读出口");
            assert_eq!(got_program, program, "{kind:?}");
            assert_eq!(got_args, args, "{kind:?}");
        }
        assert!(
            label_read_invocation(ContentKind::Unknown, device)
                .expect("操作数安全")
                .is_none()
        );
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
                "Label: 'DATA'  uuid: 12345678-0000-4000-8000-000000000000\n",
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
            let (_, _, parse) = label_read_invocation(kind, device)
                .expect("操作数安全")
                .expect("档案登记了回读出口");
            assert_eq!(
                label_from_output(parse, stdout),
                Some(expected.to_owned()),
                "{kind:?}"
            );
        }
        // 原始行工具的空标签就是空白输出；空串归一为空标签。
        let (_, _, ntfs_parse) =
            label_read_invocation(ContentKind::Filesystem(FsKind::Ntfs), device)
                .expect("操作数安全")
                .expect("档案登记了回读出口");
        assert_eq!(label_from_output(ntfs_parse, ""), Some(String::new()));
        // 空标签工具回 `<none>`，归一为空串；输出里找不到登记的前缀则解析不出。
        let (_, _, ext_parse) = label_read_invocation(ContentKind::Filesystem(FsKind::Ext), device)
            .expect("操作数安全")
            .expect("档案登记了回读出口");
        assert_eq!(
            label_from_output(ext_parse, "Filesystem volume name:   <none>\n"),
            Some(String::new())
        );
        assert_eq!(label_from_output(ext_parse, "noise\n"), None);
    }

    fn parsed_label(kind: ContentKind, stdout: &str) -> Option<String> {
        let (_, _, parse) = label_read_invocation(kind, Path::new("fake1"))
            .expect("safe operand")
            .expect("label readback registered");
        label_from_output(parse, stdout)
    }

    const TEST_UUID: &str = "4d4f4e4b-0000-4000-8000-000000000000";

    #[test]
    fn ext_label_readback_decodes_volume_name_field_exactly() {
        let ext = ContentKind::Filesystem(FsKind::Ext);
        assert_eq!(
            parsed_label(
                ext,
                "Filesystem volume name:   MY DATA\nFilesystem UUID: 4d4f4e4b-0000-4000-8000-000000000000\n"
            ),
            Some("MY DATA".to_owned())
        );
        assert_eq!(
            parsed_label(ext, "Filesystem volume name:   <none>\n"),
            Some(String::new())
        );
        assert_eq!(
            parsed_label(ext, "Filesystem volume name:   none\n"),
            Some("none".to_owned()),
            "only the exact <none> token denotes an empty ext label"
        );
        assert_eq!(
            parsed_label(ext, "Filesystem volume name:   'QUOTED\n"),
            Some("'QUOTED".to_owned()),
            "a leading quote in the value is part of the label"
        );
        assert_eq!(
            parsed_label(ext, "Filesystem volume name:   \"Q\"UOTE\n"),
            Some("\"Q\"UOTE".to_owned())
        );
        assert_eq!(parsed_label(ext, "noise\n"), None);
    }

    #[test]
    fn xfs_label_readback_unwraps_outer_quotes_only() {
        let xfs = ContentKind::Filesystem(FsKind::Xfs);
        assert_eq!(
            parsed_label(xfs, "label = \"DATA\"\n"),
            Some("DATA".to_owned())
        );
        assert_eq!(
            parsed_label(xfs, "label = \"AB\"CD\"\n"),
            Some("AB\"CD".to_owned()),
            "xfs_db does not escape inner double quotes; strip only the outer pair"
        );
        assert_eq!(parsed_label(xfs, "label = \"\"\n"), Some(String::new()));
        assert_eq!(
            parsed_label(xfs, "label = \"AB\"CD\"\r\n"),
            Some("AB\"CD".to_owned())
        );
        assert_eq!(
            parsed_label(xfs, "label = \"unclosed\n"),
            None,
            "unterminated quote is malformed"
        );
        assert_eq!(parsed_label(xfs, "label = unquoted\n"), None);
        assert_eq!(parsed_label(xfs, "label = \"\n"), None);
        assert_eq!(parsed_label(xfs, "noise\n"), None);
    }

    #[test]
    fn btrfs_label_readback_uses_uuid_tail_anchor() {
        let btrfs = ContentKind::Filesystem(FsKind::Btrfs);
        let uuid_line = format!("uuid: {TEST_UUID}");
        assert_eq!(
            parsed_label(
                btrfs,
                &format!("Label: 'DATA'  {uuid_line}\n\tTotal devices 1 FS bytes used 10MiB\n")
            ),
            Some("DATA".to_owned())
        );
        assert_eq!(
            parsed_label(btrfs, &format!("Label: 'ab'cd'  {uuid_line}\n")),
            Some("ab'cd".to_owned()),
            "inner single quotes are not escaped by btrfs-progs"
        );
        assert_eq!(
            parsed_label(btrfs, &format!("Label: 'a  uuid: b'  {uuid_line}\n")),
            Some("a  uuid: b".to_owned()),
            "the trailing uuid anchor must match the last occurrence"
        );
        assert_eq!(
            parsed_label(btrfs, &format!("Label: none  {uuid_line}\n")),
            Some(String::new()),
            "upstream empty label form is `Label: none  uuid: ...`"
        );
        assert_eq!(parsed_label(btrfs, "Label: 'DATA'\n"), None);
        assert_eq!(
            parsed_label(btrfs, "Label: 'DATA'  uuid: not-a-uuid\n"),
            None
        );
        assert_eq!(
            parsed_label(btrfs, &format!("Label: none  {uuid_line}x\n")),
            None
        );
    }

    #[test]
    fn raw_line_label_readback_keeps_value_without_unquoting_or_none_mapping() {
        for kind in [
            ContentKind::Filesystem(FsKind::Ntfs),
            ContentKind::Filesystem(FsKind::Vfat),
        ] {
            assert_eq!(
                parsed_label(kind, "\"QUOTED\"\n"),
                Some("\"QUOTED\"".to_owned()),
                "{kind:?} raw line must not strip quotes"
            );
            assert_eq!(
                parsed_label(kind, "none\n"),
                Some("none".to_owned()),
                "{kind:?} raw line must not normalize literal none"
            );
            assert_eq!(
                parsed_label(kind, "'SINGLE'\n"),
                Some("'SINGLE'".to_owned())
            );
            assert_eq!(parsed_label(kind, "MY DATA\n"), Some("MY DATA".to_owned()));
            assert_eq!(parsed_label(kind, ""), Some(String::new()));
            assert_eq!(parsed_label(kind, "\n"), Some(String::new()));
        }
    }

    #[test]
    fn exfat_label_readback_distinguishes_empty_stdout_from_unrecognized_output() {
        let exfat = ContentKind::Filesystem(FsKind::Exfat);
        assert_eq!(
            parsed_label(exfat, "label: MY DATA\n"),
            Some("MY DATA".to_owned())
        );
        assert_eq!(parsed_label(exfat, "label: 'Q\n"), Some("'Q".to_owned()));
        assert_eq!(parsed_label(exfat, ""), Some(String::new()));
        assert_eq!(parsed_label(exfat, "\r\n  \r\n"), Some(String::new()));
        assert_eq!(
            parsed_label(exfat, "exfatprogs version : 1.4.4\n"),
            None,
            "non-empty stdout without a label line is unrecognized, not an empty label"
        );
        assert_eq!(parsed_label(exfat, "unexpected line\n"), None);
    }

    #[test]
    fn swap_label_readback_uses_label_line_or_uuid_presence_as_evidence() {
        let swap = ContentKind::Swap;
        assert_eq!(
            parsed_label(swap, &format!("LABEL: SWAP\nUUID:  {TEST_UUID}\n")),
            Some("SWAP".to_owned())
        );
        assert_eq!(
            parsed_label(swap, &format!("UUID:  {TEST_UUID}\n")),
            Some(String::new()),
            "swaplabel omits LABEL for an empty label but prints a valid UUID"
        );
        assert_eq!(
            parsed_label(swap, "LABEL: 'SW'\n"),
            Some("'SW'".to_owned()),
            "value after LABEL: is taken verbatim without quote stripping"
        );
        assert_eq!(
            parsed_label(swap, "LABEL: 'SW\n"),
            Some("'SW".to_owned()),
            "an unclosed leading quote is also kept verbatim"
        );
        assert_eq!(
            parsed_label(swap, "LABEL: none\n"),
            Some("none".to_owned()),
            "value after LABEL: is not normalized"
        );
        assert_eq!(parsed_label(swap, ""), None);
        assert_eq!(parsed_label(swap, "UUID: not-a-uuid\n"), None);
        assert_eq!(parsed_label(swap, "unrecognized banner\n"), None);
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
            &ext_label_value("DATA"),
            ContentKind::Filesystem(FsKind::Ext),
            None,
        );
        assert!(result.is_ok(), "{result:?}");
        let calls = probe.calls();
        assert_eq!(calls.len(), 2, "写后必须再回读一次");
        assert_eq!(calls[0].0, Program::from_kind(ProgramKind::Tune2fs));
        assert_eq!(calls[0].1, vec!["-L", "DATA", "fake1"]);
        assert_eq!(calls[1].0, Program::from_kind(ProgramKind::Tune2fs));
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
            &ext_label_value("DATA"),
            ContentKind::Filesystem(FsKind::Ext),
            None,
        );
        assert!(matches!(result, Err(ExecError::Postcondition(_))));
        assert_eq!(probe.calls().len(), 2, "不一致也要走写完回读");
    }

    #[test]
    fn label_readback_compares_exactly_without_trim_masking() {
        let probe = label_probe(vec![
            tool_run(ToolOutcome::Succeeded, ""),
            tool_run(ToolOutcome::Succeeded, "Filesystem volume name:   DATA\n"),
        ]);
        let result = set_property(
            &probe,
            Path::new("fake1"),
            ContentProperty::Label,
            &ext_label_value("'DATA"),
            ContentKind::Filesystem(FsKind::Ext),
            None,
        );
        assert!(
            matches!(result, Err(ExecError::Postcondition(_))),
            "read-back must not trim or unquote away a mismatch with the requested value: {result:?}"
        );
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
            &ext_label_value("DATA"),
            ContentKind::Filesystem(FsKind::Ext),
            None,
        );
        assert!(matches!(result, Err(ExecError::Postcondition(_))));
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
            &ext_label_value("DATA"),
            ContentKind::Filesystem(FsKind::Ext),
            None,
        );
        assert!(matches!(result, Err(ExecError::Postcondition(_))));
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
                Program::from_kind(ProgramKind::Tune2fs),
                vec!["-U", "00010203-0405-0607-0809-0a0b0c0d0e0f", "fake1"],
            ),
            (
                ContentKind::Filesystem(FsKind::Ext),
                &generate,
                Program::from_kind(ProgramKind::Tune2fs),
                vec!["-U", "random", "fake1"],
            ),
            (
                ContentKind::Filesystem(FsKind::Xfs),
                &generate,
                Program::from_kind(ProgramKind::XfsAdmin),
                vec!["-U", "generate", "fake1"],
            ),
            (
                ContentKind::Filesystem(FsKind::Btrfs),
                &generate,
                Program::from_kind(ProgramKind::Btrfstune),
                vec!["-f", "-u", "fake1"],
            ),
            (
                ContentKind::Swap,
                &uuid,
                Program::from_kind(ProgramKind::Swaplabel),
                vec!["-U", "00010203-0405-0607-0809-0a0b0c0d0e0f", "fake1"],
            ),
            (
                ContentKind::Filesystem(FsKind::Ntfs),
                &generate,
                Program::from_kind(ProgramKind::Ntfslabel),
                vec!["--new-serial", "fake1"],
            ),
        ] {
            let (got_program, got_args) =
                attr_invocation(ContentProperty::Uuid, value, kind, device)
                    .expect("操作数安全")
                    .expect("有工具");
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
            .expect("操作数安全")
            .is_none()
        );
        assert!(
            attr_invocation(ContentProperty::Uuid, &generate, ContentKind::Swap, device)
                .expect("操作数安全")
                .is_none()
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
        let Err(ExecError::Unsupported(why)) = result else {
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
    fn a_missing_write_template_is_not_marked_as_started_or_written() {
        // readback 存在但请求形态没有写模板：失败仍发生在任何工具启动之前。
        let probe = crate::platform::testing::FakePlatform::with_replies(Vec::new());
        let (result, exposure) = set_property_attempt(
            &probe,
            Path::new("fake1"),
            ContentProperty::Uuid,
            &PropertyValue::Generate,
            ContentKind::Swap,
            None,
        );
        let Err(ExecError::InvalidPlan(_)) = result else {
            panic!("swap 生成 UUID 写模板缺失应按计划错误拒绝：{result:?}");
        };
        assert_eq!(
            exposure,
            crate::app::execute::attempt::Exposure::BeforeWrite,
            "没有启动工具就不得标记已写"
        );
        assert!(probe.calls().is_empty());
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
                if attr_invocation(ContentProperty::Uuid, &value, kind, device)
                    .expect("操作数安全")
                    .is_some()
                {
                    assert!(
                        uuid_read_invocation(kind, device)
                            .expect("操作数安全")
                            .is_some(),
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
                match attr_invocation(ContentProperty::Uuid, &value, kind, device)
                    .expect("操作数安全")
                {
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
        // 缺读回出口的内容在写前拒绝，而不是写完不核对。
        //
        // 输出取自 ntfs-3g 2022.10.3 的真实回显；裸 `ntfsinfo` 不打印序列号、
        // 无参数还会以 "You must specify an inode to learn about." 失败，不能当
        // 读回出口。
        let device = Path::new("fake1");
        let kind = ContentKind::Filesystem(FsKind::Ntfs);
        let (program, args) = uuid_read_invocation(kind, device)
            .expect("操作数安全")
            .expect("ntfs 必须登记回读出口");
        assert_eq!(program, Program::from_kind(ProgramKind::Ntfslabel));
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
