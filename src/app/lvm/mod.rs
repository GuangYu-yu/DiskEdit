//! LVM 共享领域：只读查询、目标 LV 选择与报表解析。
//!
//! 本模块只经平台角色端口运行查询程序，不出现系统路径。PV resize 与 LV extend
//! 属于执行层，位于 `app::execute::lvm`。设备身份按 [`DeviceMatch`] 三态判定：
//! "无法证明相同"不等于"不同"，按拒绝处理。
//!
//! accepted-residual: D-DECIDABLE — LV 扩容使用步骤携带的绝对 LV 目标，中断窗口内
//! 记录不携带独立的 LV 目标事实；只看到仍未吸收 PV 的新判定无法重建待完成的 LV
//! 目标并拒绝。f2fs 扩容没有尺寸读回、btrfs 在线收缩下界由执行期工具判定，
//! 同属这一类。

use std::path::Path;

use diskedit_core::fs::{
    CONTENT_TYPE_READ, FsKind, LVM_LV_REPORT, LVM_PV_REPORT, LVM_VG_REPORT, LvmPositional, Program,
    filesystem_from_type_token,
};

use crate::platform::{DeviceMatch, PlatformError, TargetIo, ToolOutcome, ToolRunner};

/// LVM 链失败的四态。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LvmError {
    /// 工具未安装；装包后重试有意义。
    ToolMissing(String),
    /// 请求与卷现状对不上（`--lv` 写错、PV 上没有 LV、LV 不唯一）。
    Refused(String),
    /// 目标存在但当前不可用（LV 非活动）。
    Inactive(String),
    /// 工具已运行但失败，或报表不可解析。
    Failed(String),
}

impl LvmError {
    /// 补救提示。
    pub fn hint(&self) -> String {
        match self {
            Self::ToolMissing(_) => format!("install the missing tool and re-run: {self}"),
            Self::Refused(_) => {
                format!("{self} — pick the target LV explicitly (--lv NAME) and re-run")
            }
            Self::Inactive(_) => {
                format!("{self} — activate it (lvchange -ay <lv path>) and re-run")
            }
            Self::Failed(_) => {
                "resize the PV, then extend the LV and its filesystem explicitly".to_string()
            }
        }
    }
}

impl std::fmt::Display for LvmError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ToolMissing(message)
            | Self::Refused(message)
            | Self::Inactive(message)
            | Self::Failed(message) => f.write_str(message),
        }
    }
}

/// 选定的目标 LV。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LvSelection {
    pub path: String,
    pub extent_bytes: u64,
    pub size: u64,
    /// LV 当前承载的文件系统族；`lvextend -r` 的写后回读按它选择尺寸探针。
    pub content: FsKind,
}

/// `pvs` 的尺寸字段。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PvSizeReport {
    pub dev_size: u64,
    pub pv_size: u64,
    pub pe_start: u64,
    pub pv_pe_count: u64,
    pub pv_pe_alloc_count: u64,
}

/// 执行一次 LVM 外部程序并取 stdout；区分"工具缺失"与"命令失败"。
pub(crate) fn tool_stdout<P: ToolRunner + ?Sized>(
    platform: &P,
    program: Program,
    args: &[String],
) -> Result<String, LvmError> {
    tool_stdout_with(platform, program, args, &mut |_| {})
}

/// 同 [`tool_stdout`]，但在解释工具结局前先把工具结局交给调用方（写工具据此登记暴露）。
pub(crate) fn tool_stdout_with<P: ToolRunner + ?Sized>(
    platform: &P,
    program: Program,
    args: &[String],
    on_outcome: &mut dyn FnMut(&ToolOutcome),
) -> Result<String, LvmError> {
    validate_arguments(program, args)?;
    let name = platform.tool_name(program);
    if !platform.tool_available(program) {
        return Err(LvmError::ToolMissing(format!(
            "LVM tooling missing: {name} not found in PATH (install lvm2)"
        )));
    }
    let run = match platform.run(program, args, crate::platform::TOOL_DEADLINE) {
        crate::platform::Launched::Started(run) => run,
        crate::platform::Launched::Unstarted(error) => {
            return Err(LvmError::Failed(format!(
                "{name} failed: {}",
                describe(&error)
            )));
        }
    };
    on_outcome(&run.outcome);
    match run.outcome {
        ToolOutcome::Succeeded => Ok(run.stdout),
        // 结局不可知不知道外部动作是否已发生：文案与普通非零退出分开，上层据此
        // 不重试、也不宣称目标未变。
        ToolOutcome::Indeterminate(_) => Err(LvmError::Failed(format!(
            "{name}: {}; whether it changed anything is unknown",
            run.outcome_text()
        ))),
        ToolOutcome::Failed(_) => Err(LvmError::Failed(format!(
            "{name} failed: {}",
            run.stderr.trim()
        ))),
    }
}

fn describe(error: &PlatformError) -> String {
    error.to_string()
}

fn report_value(value: &str, field: &str, kind: LvmPositional) -> Result<(), LvmError> {
    if kind.value_is_valid(value) {
        return Ok(());
    }
    let description = match kind {
        LvmPositional::Device => "an absolute device path",
        LvmPositional::AbsoluteDevice => {
            "an absolute device path in the device directory (not a dev/-prefixed report path)"
        }
        LvmPositional::Volume => "a safe volume name",
    };
    Err(LvmError::Failed(format!(
        "LVM report field {field} is not {description}: {value:?} — refusing to pass it to the tool"
    )))
}

fn report_name(value: &str, field: &str) -> Result<(), LvmError> {
    report_value(value, field, LvmPositional::Volume)
}

fn report_device(value: &str, field: &str) -> Result<(), LvmError> {
    report_value(value, field, LvmPositional::Device)
}

fn report_absolute_device(value: &str, field: &str) -> Result<(), LvmError> {
    report_value(value, field, LvmPositional::AbsoluteDevice)
}

/// 所有报表来源的值都只能出现在 `--` 之后；位置参数类别由 core 的程序身份描述给出。
fn validate_arguments(program: Program, args: &[String]) -> Result<(), LvmError> {
    program
        .validate_lvm_arguments(args)
        .map_err(|error| LvmError::Failed(error.to_string()))
}

/// 报表里"是否为同一设备"的判据。
fn matches<P: TargetIo + ?Sized>(platform: &P, target: &str, reported: &str) -> DeviceMatch {
    platform.compare_devices(Path::new(target), Path::new(reported))
}

/// 取 `report[].<key>[]` 数组，展平多个 report 元素。
fn report_rows(json: &str, key: &str) -> Result<Vec<serde_json::Value>, LvmError> {
    let value: serde_json::Value = serde_json::from_str(json)
        .map_err(|error| LvmError::Failed(format!("LVM report is not valid JSON: {error}")))?;
    let Some(reports) = value.get("report").and_then(|report| report.as_array()) else {
        return Err(LvmError::Failed(
            "LVM report has no `report` array".to_string(),
        ));
    };
    Ok(reports
        .iter()
        .filter_map(|report| report.get(key).and_then(|value| value.as_array()))
        .flatten()
        .cloned()
        .collect())
}

fn report_parsable(json: &str) -> bool {
    serde_json::from_str::<serde_json::Value>(json)
        .ok()
        .and_then(|value| value.get("report").and_then(|r| r.as_array()).map(|_| ()))
        .is_some()
}

/// `lvmreport` 的 devices 条目形如 `dev/sda3(0)`：去掉 PE 偏移。
fn strip_pe_offset(entry: &str) -> &str {
    let text = entry.trim();
    if let Some(at) = text.rfind('(')
        && text.ends_with(')')
        && text[at + 1..text.len() - 1]
            .bytes()
            .all(|byte| byte.is_ascii_digit())
    {
        return &text[..at];
    }
    text
}

/// 从 `pvs` JSON 解析 `part_dev` 所属 VG；`Ok(None)` 表示 PV 不属于任何 VG。
fn parse_pv_vg(
    json: &str,
    part_dev: &str,
    device_matches: &dyn Fn(&str) -> DeviceMatch,
) -> Result<Option<String>, LvmError> {
    let mut saw_target: Option<Option<String>> = None;
    for row in report_rows(json, "pv")? {
        let Some(name) = row.get("pv_name").and_then(|value| value.as_str()) else {
            return Err(LvmError::Failed(
                "pvs report row has no pv_name although the report asked for it — refusing to trust it"
                    .to_string(),
            ));
        };
        report_device(name, "pv_name")?;
        match device_matches(name) {
            DeviceMatch::Same => {
                let vg = match row.get("vg_name") {
                    Some(value) => {
                        let Some(vg) = value.as_str() else {
                            return Err(LvmError::Failed(
                                "pvs: vg_name is not a string in the report — refusing to trust it"
                                    .to_string(),
                            ));
                        };
                        // 空 vg_name 是"不属于任何 VG"的既有报表表达；非空值将作为
                        // lvs/vgs 的位置参数，必须在离开报表解析前拒绝危险形状。
                        if vg.is_empty() {
                            None
                        } else {
                            report_name(vg, "vg_name")?;
                            Some(vg.to_string())
                        }
                    }
                    None => None,
                };
                match &saw_target {
                    Some(previous) if *previous != vg => {
                        return Err(LvmError::Failed(format!(
                            "pvs: contradictory vg_name values for {part_dev}: {previous:?} and {vg:?} — refusing to trust the report"
                        )));
                    }
                    Some(_) => {}
                    None => saw_target = Some(vg),
                }
            }
            DeviceMatch::Different => {}
            DeviceMatch::Unknown(why) => {
                return Err(LvmError::Failed(format!(
                    "pvs: cannot prove whether {name} is {part_dev} ({why}) — refusing to trust the report"
                )));
            }
        }
    }
    match saw_target {
        Some(vg) => Ok(vg),
        None => Err(LvmError::Failed(format!(
            "pvs: no report for {part_dev} — is it an LVM2 PV?"
        ))),
    }
}

/// 从 `lvs` JSON 解析落在 `part_dev` 上的顶层 LV。
fn parse_lvs_on_pv(
    json: &str,
    part_dev: &str,
    device_matches: &dyn Fn(&str) -> DeviceMatch,
) -> Result<Vec<(String, String)>, LvmError> {
    let mut seen = std::collections::HashSet::new();
    let mut names_to_paths = std::collections::BTreeMap::new();
    let mut out = Vec::new();
    for row in report_rows(json, "lv")? {
        let Some(name) = row
            .get("lv_name")
            .and_then(|value| value.as_str())
            .map(str::to_string)
        else {
            return Err(LvmError::Failed(
                "lvs report row has no lv_name although the report asked for it — refusing to trust it"
                    .to_string(),
            ));
        };
        if name.starts_with('[') {
            continue;
        }
        report_name(&name, "lv_name")?;
        let Some(path) = row
            .get("lv_path")
            .and_then(|value| value.as_str())
            .map(str::to_string)
        else {
            return Err(LvmError::Failed(format!(
                "lvs report row for {name} has no lv_path although the report asked for it — refusing to trust it"
            )));
        };
        report_absolute_device(&path, "lv_path")?;
        let Some(devices) = row.get("devices").and_then(|value| value.as_str()) else {
            return Err(LvmError::Failed(format!(
                "lvs report row for {name} has no devices although the report asked for it — refusing to trust it"
            )));
        };
        let mut on_target = false;
        for entry in devices.split(',') {
            let reported = strip_pe_offset(entry);
            report_device(reported, "devices")?;
            match device_matches(reported) {
                DeviceMatch::Same => {
                    on_target = true;
                    break;
                }
                DeviceMatch::Different => {}
                DeviceMatch::Unknown(why) => {
                    return Err(LvmError::Failed(format!(
                        "lvs: cannot prove whether {entry} is {part_dev} ({why}) — refusing to trust the report"
                    )));
                }
            }
        }
        if on_target && seen.insert((name.clone(), path.clone())) {
            if let Some(previous) = names_to_paths.insert(name.clone(), path.clone())
                && previous != path
            {
                return Err(LvmError::Failed(format!(
                    "lvs: contradictory lv_path values for LV {name}: {previous} and {path} — refusing to trust the report"
                )));
            }
            if let Some((other, _)) = out
                .iter()
                .find(|(other_name, other_path)| other_path == &path && other_name != &name)
            {
                return Err(LvmError::Failed(format!(
                    "lvs: contradictory lv_name values for {path}: {other} and {name} — refusing to trust the report"
                )));
            }
            out.push((name, path));
        }
    }
    Ok(out)
}

/// 从 `vgs` JSON 解析 VG extent 字节数；非正整数按不可解析拒绝（下一步要拿它作除数）。
fn parse_extent_size(json: &str) -> Result<u64, LvmError> {
    let rows = report_rows(json, "vg")?;
    let mut rows = rows.into_iter();
    let row = rows
        .next()
        .ok_or_else(|| LvmError::Failed("vgs: report has no VG row".to_string()))?;
    if rows.next().is_some() {
        return Err(LvmError::Failed(
            "vgs: expected exactly one VG row — refusing to trust the report".to_string(),
        ));
    }
    let token = row
        .get("vg_extent_size")
        .and_then(|value| value.as_str())
        .ok_or_else(|| LvmError::Failed("vgs: no vg_extent_size in report".to_string()))?;
    if token.chars().any(char::is_control) {
        return Err(LvmError::Failed(format!(
            "vgs: vg_extent_size contains a control character: {token:?}"
        )));
    }
    match parse_num_field(token.trim()) {
        Some(extent @ 1..) => Ok(extent),
        _ => Err(LvmError::Failed(format!(
            "vgs: vg_extent_size is not a positive integer: {token}"
        ))),
    }
}

/// 字节/计数字段：十进制整数，或带全零小数部分的定点渲染。
fn parse_num_field(field: &str) -> Option<u64> {
    let (int, frac) = match field.split_once('.') {
        Some((int, frac)) => (int, Some(frac)),
        None => (field, None),
    };
    if int.is_empty() || !int.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    if let Some(frac) = frac
        && (frac.is_empty() || !frac.bytes().all(|byte| byte == b'0'))
    {
        return None;
    }
    int.parse().ok()
}

fn parse_pv_size(
    stdout: &str,
    part_dev: &str,
    device_matches: &dyn Fn(&str) -> DeviceMatch,
) -> Result<PvSizeReport, LvmError> {
    let mut rows = stdout.lines().filter(|line| !line.trim().is_empty());
    let row = match (rows.next(), rows.next()) {
        (Some(row), None) => row,
        (None, _) => {
            return Err(LvmError::Failed(
                "pvs: empty report — cannot verify the PV size".to_string(),
            ));
        }
        (Some(_), Some(_)) => {
            return Err(LvmError::Failed(
                "pvs: expected exactly one PV row — cannot verify the PV size".to_string(),
            ));
        }
    };
    let fields: Vec<&str> = row.split('|').collect();
    if fields.len() != 6 {
        return Err(LvmError::Failed(format!(
            "pvs: expected 6 fields (pv_name,dev_size,pv_size,pe_start,pv_pe_count,pv_pe_alloc_count), got {} in {row:?}",
            fields.len()
        )));
    }
    let reported_device = fields[0].trim();
    report_device(reported_device, "pv_name")?;
    match device_matches(reported_device) {
        DeviceMatch::Same => {}
        DeviceMatch::Different => {
            return Err(LvmError::Failed(format!(
                "pvs: report row is for {}, not {part_dev} — cannot verify the PV size",
                fields[0].trim()
            )));
        }
        DeviceMatch::Unknown(why) => {
            return Err(LvmError::Failed(format!(
                "pvs: cannot prove whether {} is {part_dev} ({why}) — refusing to trust the report",
                fields[0].trim()
            )));
        }
    }
    let num = |index: usize, field: &str| {
        parse_num_field(fields[index].trim()).ok_or_else(|| {
            LvmError::Failed(format!(
                "pvs: unparsable {field} {:?} in {row:?}",
                fields[index]
            ))
        })
    };
    let report = PvSizeReport {
        dev_size: num(1, "dev_size")?,
        pv_size: num(2, "pv_size")?,
        pe_start: num(3, "pe_start")?,
        pv_pe_count: num(4, "pv_pe_count")?,
        pv_pe_alloc_count: num(5, "pv_pe_alloc_count")?,
    };
    if report.dev_size == 0 || report.pv_size == 0 || report.pv_pe_count == 0 {
        return Err(LvmError::Failed(format!(
            "pvs: report describes a zero-size PV ({row:?}) — the device is unreadable or mapped twice; cannot trust the report"
        )));
    }
    if report.pv_pe_alloc_count > report.pv_pe_count {
        return Err(LvmError::Failed(format!(
            "pvs: report allocates {} extents of {} on {part_dev} — contradictory fields; cannot trust the report",
            report.pv_pe_alloc_count, report.pv_pe_count
        )));
    }
    if report.pv_size > report.dev_size {
        return Err(LvmError::Failed(format!(
            "pvs: report says pv_size {} exceeds dev_size {} on {part_dev} — contradictory fields; cannot trust the report",
            report.pv_size, report.dev_size
        )));
    }
    if report.pe_start >= report.pv_size {
        return Err(LvmError::Failed(format!(
            "pvs: report says pe_start {} is not below pv_size {} on {part_dev} — contradictory fields; cannot trust the report",
            report.pe_start, report.pv_size
        )));
    }
    Ok(report)
}

/// 已分配段的统计。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct AllocSegments {
    allocated_extents: u64,
    max_end: u64,
}

fn parse_alloc_end(
    stdout: &str,
    part_dev: &str,
    device_matches: &dyn Fn(&str) -> DeviceMatch,
) -> Result<AllocSegments, LvmError> {
    let mut allocated_extents = 0u64;
    let mut max_end = 0u64;
    let mut rows = 0usize;
    for line in stdout.lines().filter(|line| !line.trim().is_empty()) {
        rows += 1;
        let fields: Vec<&str> = line.split('|').collect();
        if fields.len() != 4 {
            return Err(LvmError::Failed(format!(
                "pvs --segments: expected 4 fields (pv_name,pvseg_start,pvseg_size,lv_name), got {} in {line:?}",
                fields.len()
            )));
        }
        let reported_device = fields[0].trim();
        report_device(reported_device, "pv_name")?;
        match device_matches(reported_device) {
            DeviceMatch::Same => {}
            DeviceMatch::Different => {
                return Err(LvmError::Failed(format!(
                    "pvs --segments: report row is for {}, not {part_dev} — cannot bound the allocated area",
                    fields[0].trim()
                )));
            }
            DeviceMatch::Unknown(why) => {
                return Err(LvmError::Failed(format!(
                    "pvs --segments: cannot prove whether {} is {part_dev} ({why}) — refusing to trust the report",
                    fields[0].trim()
                )));
            }
        }
        let num = |index: usize, field: &str| {
            parse_num_field(fields[index].trim()).ok_or_else(|| {
                LvmError::Failed(format!(
                    "pvs --segments: unparsable {field} {:?} in {line:?}",
                    fields[index]
                ))
            })
        };
        let start = num(1, "pvseg_start")?;
        let size = num(2, "pvseg_size")?;
        if fields[3].trim().is_empty() {
            continue;
        }
        let end = start.checked_add(size).ok_or_else(|| {
            LvmError::Failed(format!("pvs --segments: extent end overflows in {line:?}"))
        })?;
        allocated_extents = allocated_extents.checked_add(size).ok_or_else(|| {
            LvmError::Failed(format!(
                "pvs --segments: extent count overflows in {line:?}"
            ))
        })?;
        max_end = max_end.max(end);
    }
    if rows == 0 {
        return Err(LvmError::Failed(
            "pvs --segments: empty report — cannot bound the allocated area".to_string(),
        ));
    }
    Ok(AllocSegments {
        allocated_extents,
        max_end,
    })
}

/// `lvs` 一行五字段。
#[derive(Clone, Debug, PartialEq, Eq)]
struct LvRow {
    name: String,
    vg: String,
    path: String,
    size: u64,
    attr: String,
}

fn parse_lv_rows(stdout: &str) -> Result<Vec<LvRow>, LvmError> {
    let mut rows = Vec::new();
    for line in stdout.lines().filter(|line| !line.trim().is_empty()) {
        let fields: Vec<&str> = line.split('|').collect();
        if fields.len() != 5 {
            return Err(LvmError::Failed(format!(
                "lvs: expected 5 fields (lv_name,vg_name,lv_path,lv_size,lv_attr), got {} in {line:?}",
                fields.len()
            )));
        }
        let size = parse_num_field(fields[3].trim()).ok_or_else(|| {
            LvmError::Failed(format!(
                "lvs: unparsable lv_size {:?} in {line:?}",
                fields[3]
            ))
        })?;
        let (name, vg, path, attr) = (
            fields[0].trim(),
            fields[1].trim(),
            fields[2].trim(),
            fields[4].trim(),
        );
        // LVM 内部池元数据 LV 不是可扩展的顶层 LV；其空 lv_path 不参与选取。
        if name.starts_with('[') {
            continue;
        }
        report_name(name, "lv_name")?;
        report_name(vg, "vg_name")?;
        report_absolute_device(path, "lv_path")?;
        if attr.len() != 10 || attr.chars().any(|c| c.is_control() || c.is_whitespace()) {
            return Err(LvmError::Failed(format!(
                "lvs: lv_attr is not the 10-character flag string: {attr:?} in {line:?}"
            )));
        }
        if size == 0 {
            return Err(LvmError::Failed(format!(
                "lvs: report describes a zero-size LV in {line:?} — cannot extend it"
            )));
        }
        rows.push(LvRow {
            name: name.to_string(),
            vg: vg.to_string(),
            path: path.to_string(),
            size,
            attr: attr.to_string(),
        });
    }
    Ok(rows)
}

/// `lv_attr` 第五位记激活状态。
fn attr_is_active(attr: &str) -> bool {
    attr.as_bytes().get(4) == Some(&b'a')
}

/// 一条 LV 的当前尺寸、所在 VG 与激活状态。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LvState {
    pub name: String,
    pub vg: String,
    pub size: u64,
    pub active: bool,
}

/// 该分区所属 VG；`Ok(None)` 表示 PV 不属于任何 VG。
pub fn vg_of<P: ToolRunner + TargetIo + ?Sized>(
    platform: &P,
    part_dev: &str,
) -> Result<Option<String>, LvmError> {
    let stdout = tool_stdout(
        platform,
        LVM_PV_REPORT.program,
        &[
            "--reportformat".to_string(),
            "json".to_string(),
            "-o".to_string(),
            "pv_name,vg_name".to_string(),
            "--".to_string(),
            part_dev.to_string(),
        ],
    )?;
    if !report_parsable(&stdout) {
        return Err(LvmError::Failed(
            "pvs: unparsable report in output".to_string(),
        ));
    }
    parse_pv_vg(&stdout, part_dev, &|reported| {
        matches(platform, part_dev, reported)
    })
}

/// 落在该 PV 上的顶层 LV。
pub fn lvs_on_pv<P: ToolRunner + TargetIo + ?Sized>(
    platform: &P,
    vg: &str,
    part_dev: &str,
) -> Result<Vec<(String, String)>, LvmError> {
    let stdout = tool_stdout(
        platform,
        LVM_LV_REPORT.program,
        &[
            "--reportformat".to_string(),
            "json".to_string(),
            "-o".to_string(),
            "lv_name,lv_path,devices".to_string(),
            "--".to_string(),
            vg.to_string(),
        ],
    )?;
    if !report_parsable(&stdout) {
        return Err(LvmError::Failed(
            "lvs: unparsable report in output".to_string(),
        ));
    }
    parse_lvs_on_pv(&stdout, part_dev, &|reported| {
        matches(platform, part_dev, reported)
    })
}

/// VG extent 大小（字节）。
pub fn vg_extent_size<P: ToolRunner + ?Sized>(platform: &P, vg: &str) -> Result<u64, LvmError> {
    let stdout = tool_stdout(
        platform,
        LVM_VG_REPORT.program,
        &[
            "--reportformat".to_string(),
            "json".to_string(),
            "--units".to_string(),
            "b".to_string(),
            "--nosuffix".to_string(),
            "-o".to_string(),
            "vg_extent_size".to_string(),
            "--".to_string(),
            vg.to_string(),
        ],
    )?;
    parse_extent_size(&stdout)
}

/// 按路径取 LV 的当前尺寸，并核对它仍由这块 PV 承载。
pub fn lv_state<P: ToolRunner + TargetIo + ?Sized>(
    platform: &P,
    part_dev: &str,
    lv_path: &str,
) -> Result<LvState, LvmError> {
    let vg = vg_of(platform, part_dev)?.ok_or_else(|| {
        LvmError::Refused(format!(
            "{part_dev} is a PV outside any VG — nothing to extend"
        ))
    })?;
    let on_pv = lvs_on_pv(platform, &vg, part_dev)?;
    if !on_pv.iter().any(|(_, path)| path == lv_path) {
        let names = on_pv
            .iter()
            .map(|(name, _)| name.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        return Err(LvmError::Refused(format!(
            "LV {lv_path} is no longer one of the top-level LVs on {part_dev} (VG {vg}: {names})"
        )));
    }
    let stdout = tool_stdout(
        platform,
        LVM_LV_REPORT.program,
        &[
            "--noheadings".to_string(),
            "--nosuffix".to_string(),
            "--units".to_string(),
            "b".to_string(),
            "--separator".to_string(),
            "|".to_string(),
            "-o".to_string(),
            "lv_name,vg_name,lv_path,lv_size,lv_attr".to_string(),
            "--".to_string(),
            vg.to_string(),
        ],
    )?;
    let rows = parse_lv_rows(&stdout)?;
    let mut hit: Vec<LvRow> = rows.into_iter().filter(|row| row.path == lv_path).collect();
    if hit.len() != 1 {
        return Err(LvmError::Failed(format!(
            "lvs: expected exactly one row for {lv_path}, got {}",
            hit.len()
        )));
    }
    let row = hit.pop().expect("the length check leaves exactly one row");
    if row.vg != vg {
        return Err(LvmError::Failed(format!(
            "lvs: {lv_path} is reported in VG {} rather than {vg} — refusing to extend it",
            row.vg
        )));
    }
    Ok(LvState {
        name: row.name,
        vg: row.vg,
        size: row.size,
        active: attr_is_active(&row.attr),
    })
}

/// 采集 PV 的尺寸字段。
pub fn pv_size_report<P: ToolRunner + TargetIo + ?Sized>(
    platform: &P,
    part_dev: &str,
) -> Result<PvSizeReport, LvmError> {
    let stdout = tool_stdout(
        platform,
        LVM_PV_REPORT.program,
        &[
            "--noheadings".to_string(),
            "--nosuffix".to_string(),
            "--units".to_string(),
            "b".to_string(),
            "--separator".to_string(),
            "|".to_string(),
            "-o".to_string(),
            "pv_name,dev_size,pv_size,pe_start,pv_pe_count,pv_pe_alloc_count".to_string(),
            "--".to_string(),
            part_dev.to_string(),
        ],
    )?;
    parse_pv_size(&stdout, part_dev, &|reported| {
        matches(platform, part_dev, reported)
    })
}

/// 只读采集 PV 当前尺寸；无法取得唯一可信报表时保留错误，不折算成“已完成”。
pub fn pv_current_report<P: ToolRunner + TargetIo + ?Sized>(
    platform: &P,
    device: &Path,
) -> Result<PvSizeReport, LvmError> {
    let device = device.to_str().ok_or_else(|| {
        LvmError::Failed("the partition device path is not valid UTF-8".to_owned())
    })?;
    pv_size_report(platform, device)
}

/// 已分配 extent 的最小合法末端字节数 `pe_start + max_end × extent`。
pub fn pv_allocated_end_bytes<P: ToolRunner + TargetIo + ?Sized>(
    platform: &P,
    part_dev: &str,
) -> Result<u64, LvmError> {
    let report = pv_size_report(platform, part_dev)?;
    pv_allocated_end_from_report(platform, part_dev, &report)
}

/// 在同一份 PV 报表上继续求已分配 extent 末端，避免为两个事实重复运行 `pvs`。
pub fn pv_allocated_end_from_report<P: ToolRunner + TargetIo + ?Sized>(
    platform: &P,
    part_dev: &str,
    report: &PvSizeReport,
) -> Result<u64, LvmError> {
    if report.pv_pe_alloc_count == 0 {
        return Ok(report.pe_start);
    }
    let vg = vg_of(platform, part_dev)?.ok_or_else(|| {
        LvmError::Refused(format!(
            "{part_dev} reports {} allocated extents but belongs to no VG — cannot bound the allocated area",
            report.pv_pe_alloc_count
        ))
    })?;
    let extent = vg_extent_size(platform, &vg)?;
    let stdout = tool_stdout(
        platform,
        LVM_PV_REPORT.program,
        &[
            "--segments".to_string(),
            "--noheadings".to_string(),
            "--nosuffix".to_string(),
            "--separator".to_string(),
            "|".to_string(),
            "-o".to_string(),
            "pv_name,pvseg_start,pvseg_size,lv_name".to_string(),
            "--".to_string(),
            part_dev.to_string(),
        ],
    )?;
    let segments = parse_alloc_end(&stdout, part_dev, &|reported| {
        matches(platform, part_dev, reported)
    })?;
    if segments.allocated_extents != report.pv_pe_alloc_count {
        return Err(LvmError::Failed(format!(
            "pvs --segments accounts for {} allocated extents but pvs reports {} — cannot bound the allocated area",
            segments.allocated_extents, report.pv_pe_alloc_count
        )));
    }
    segments
        .max_end
        .checked_mul(extent)
        .and_then(|bytes| bytes.checked_add(report.pe_start))
        .ok_or_else(|| LvmError::Failed("pvs --segments: allocated end overflows".to_string()))
}

/// 只读选择目标顶层 LV：`--lv` 精确匹配裸名或 `vg/lv`；缺省要求该 PV 上只有一个顶层 LV。
pub fn select_lv<P: ToolRunner + TargetIo + ?Sized>(
    platform: &P,
    part_dev: &str,
    want_lv: Option<&str>,
) -> Result<LvSelection, LvmError> {
    let vg = vg_of(platform, part_dev)?.ok_or_else(|| {
        LvmError::Refused(format!(
            "{part_dev} is a PV outside any VG — nothing to extend"
        ))
    })?;
    let lvs = lvs_on_pv(platform, &vg, part_dev)?;
    let (name, path) = match want_lv {
        Some(selection) => {
            let matches: Vec<(String, String)> = lvs
                .iter()
                .filter(|(name, path)| {
                    name == selection
                        || path == selection
                        || path.ends_with(&format!("/{selection}"))
                })
                .cloned()
                .collect();
            match matches.as_slice() {
                [(name, path)] => (name.clone(), path.clone()),
                [] => {
                    let names = lvs
                        .iter()
                        .map(|(name, _)| name.as_str())
                        .collect::<Vec<_>>()
                        .join(", ");
                    return Err(LvmError::Refused(format!(
                        "LV {selection:?} not found on {part_dev} in VG {vg} (top-level LVs: {names})"
                    )));
                }
                many => {
                    let names = many
                        .iter()
                        .map(|(name, path)| format!("{name} ({path})"))
                        .collect::<Vec<_>>()
                        .join(", ");
                    return Err(LvmError::Refused(format!(
                        "LV selection {selection:?} is ambiguous on {part_dev} in VG {vg}: {names}"
                    )));
                }
            }
        }
        None => match lvs.len() {
            1 => lvs[0].clone(),
            0 => {
                return Err(LvmError::Refused(format!(
                    "VG {vg}: no top-level LV uses {part_dev} — nothing to extend"
                )));
            }
            _ => {
                let names = lvs
                    .iter()
                    .map(|(name, _)| name.as_str())
                    .collect::<Vec<_>>()
                    .join(", ");
                return Err(LvmError::Refused(format!(
                    "VG {vg}: multiple LVs on {part_dev} — pick one with --lv NAME (candidates: {names})"
                )));
            }
        },
    };
    let extent_bytes = vg_extent_size(platform, &vg)?;
    let state = lv_state(platform, part_dev, &path)?;
    if state.name != name {
        return Err(LvmError::Failed(format!(
            "lvs: selected LV {path} is reported as name {:?} rather than {name:?} — contradictory report",
            state.name
        )));
    }
    if !state.active {
        return Err(LvmError::Inactive(format!(
            "LV {path} is not active — --grow-lv extends an active LV only (lvextend -r resizes the live filesystem)"
        )));
    }
    let content = probe_lv_content(platform, &path)?;
    Ok(LvSelection {
        path,
        extent_bytes,
        size: state.size,
        content,
    })
}

/// 从 LV 设备节点读回文件系统类型；无法识别或不是受支持文件系统一律拒绝，
/// 不把未知内容带进 `lvextend -r` 的写后核对。
fn probe_lv_content<P: ToolRunner + ?Sized>(platform: &P, path: &str) -> Result<FsKind, LvmError> {
    let token = crate::app::readback::probe(platform, CONTENT_TYPE_READ, Path::new(path)).map_err(
        |error| match error {
            crate::app::readback::ReadbackError::ToolMissing { name, .. } => LvmError::ToolMissing(
                format!("content-type probe tool is missing: {name} not found in PATH"),
            ),
            crate::app::readback::ReadbackError::NoProbe(reason) => LvmError::Failed(format!(
                "cannot read back the filesystem type of LV {path}: no content-type read-back probe is registered: {reason}"
            )),
            crate::app::readback::ReadbackError::Operand(reason)
            | crate::app::readback::ReadbackError::Failed(reason) => LvmError::Failed(format!(
                "cannot read back the filesystem type of LV {path}: {reason}"
            )),
        },
    )?;
    filesystem_from_type_token(&token).ok_or_else(|| {
        LvmError::Failed(format!(
            "LV {path} identifies as {token:?}, not a supported filesystem whose size can be read back after lvextend -r"
        ))
    })
}

#[cfg(test)]
mod tests {
    use diskedit_core::fs::ProgramKind;

    use super::*;

    const PVS_JSON: &str = r#"{
      "report": [ { "pv": [ {"pv_name":"dev/sda3","vg_name":"vg0"},
                            {"pv_name":"dev/sdb1","vg_name":""} ] } ]
    }"#;
    const LVS_JSON: &str = r#"{
      "report": [ { "lv": [
        {"lv_name":"root","lv_path":"/dev/vg0/root","devices":"dev/sda3(0)"},
        {"lv_name":"data","lv_path":"/dev/vg0/data","devices":"dev/sda3(128),dev/sdb1(0)"},
        {"lv_name":"other","lv_path":"/dev/vg0/other","devices":"dev/sdb1(0)"},
        {"lv_name":"[pool0]","lv_path":"","devices":"dev/sda3(256)"}
      ] } ]
    }"#;

    fn exact(target: &str) -> impl Fn(&str) -> DeviceMatch + '_ {
        move |reported| {
            if reported == target {
                DeviceMatch::Same
            } else {
                DeviceMatch::Different
            }
        }
    }

    #[test]
    fn lv_content_type_probe_requires_a_known_filesystem_token() {
        use crate::platform::testing::FakePlatform;
        use crate::platform::{ToolOutcome, ToolRun};

        let reply = |stdout: &str, outcome: ToolOutcome| ToolRun {
            outcome,
            stdout: stdout.to_owned(),
            stderr: String::new(),
        };
        let platform = FakePlatform::with_replies(vec![reply("ext4\n", ToolOutcome::Succeeded)]);
        assert_eq!(
            probe_lv_content(&platform, "dev/vg0/root").expect("ext4 应被识别"),
            FsKind::Ext
        );
        let calls = platform.calls.lock().unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].0, Program::from_kind(ProgramKind::Blkid));
        assert_eq!(
            calls[0].1,
            vec!["-p", "-o", "value", "-s", "TYPE", "--", "dev/vg0/root"]
        );

        let unknown =
            FakePlatform::with_replies(vec![reply("LVM2_member\n", ToolOutcome::Succeeded)]);
        let error = probe_lv_content(&unknown, "dev/vg0/root").expect_err("非文件系统必须拒绝");
        assert!(error.to_string().contains("LVM2_member"), "{error}");

        let failed = FakePlatform::with_replies(vec![reply("", ToolOutcome::Failed(2))]);
        let error = probe_lv_content(&failed, "dev/vg0/root").expect_err("探针失败必须拒绝");
        assert!(error.to_string().contains("cannot read back"), "{error}");
    }

    #[test]
    fn pv_vg_matches_exact_device() {
        let same = exact("dev/sda3");
        assert_eq!(
            parse_pv_vg(PVS_JSON, "dev/sda3", &same).unwrap(),
            Some("vg0".into())
        );
        let same = exact("dev/sdb1");
        assert_eq!(parse_pv_vg(PVS_JSON, "dev/sdb1", &same).unwrap(), None);
        let same = exact("dev/sdc1");
        assert!(parse_pv_vg(PVS_JSON, "dev/sdc1", &same).is_err());
    }

    #[test]
    fn lvs_match_prefix_not_substring() {
        let lvs = parse_lvs_on_pv(LVS_JSON, "dev/sda3", &exact("dev/sda3")).unwrap();
        let names: Vec<&str> = lvs.iter().map(|(name, _)| name.as_str()).collect();
        assert_eq!(names, vec!["root", "data"]);
    }

    #[test]
    fn unknown_device_identity_is_refused() {
        let m = |name: &str| {
            if name == "dev/sda3" {
                DeviceMatch::Same
            } else {
                DeviceMatch::Unknown("stat failed".into())
            }
        };
        let error = parse_lvs_on_pv(LVS_JSON, "dev/sda3", &m).expect_err("身份不可证明");
        assert!(error.to_string().contains("cannot prove"), "{error}");
    }

    /// 一块 PV 上有多个顶层 LV 且未给 `--lv`：必须拒绝并点名候选，且在选取前不运行
    /// 任何写类工具（收缩程序不得出现）。
    #[test]
    fn a_pv_with_multiple_lvs_requires_an_explicit_selection() {
        use crate::platform::testing::FakePlatform;
        use crate::platform::{DeviceMatch, ToolOutcome, ToolRun};

        let single_pv = r#"{"report":[{"pv":[{"pv_name":"dev/sda3","vg_name":"vg0"}]}]}"#;
        let platform = FakePlatform {
            device_match: DeviceMatch::Same,
            ..FakePlatform::with_replies(vec![
                ToolRun {
                    outcome: ToolOutcome::Succeeded,
                    stdout: single_pv.to_owned(),
                    stderr: String::new(),
                },
                ToolRun {
                    outcome: ToolOutcome::Succeeded,
                    stdout: LVS_JSON.to_owned(),
                    stderr: String::new(),
                },
            ])
        };
        let error = select_lv(&platform, "dev/sda3", None).expect_err("多个顶层 LV 必须拒绝");
        let text = error.to_string();
        assert!(text.contains("multiple LVs"), "{text}");
        assert!(text.contains("--lv NAME"), "{text}");
        assert!(text.contains("root") && text.contains("data"), "{text}");
        let calls = platform.calls.lock().unwrap();
        assert!(
            calls
                .iter()
                .all(|(program, _)| *program != Program::from_kind(ProgramKind::Pvresize)),
            "选择失败前不得运行收缩程序：{calls:?}"
        );
    }

    #[test]
    fn pe_offset_is_stripped_from_report_entries() {
        assert_eq!(strip_pe_offset("dev/sda3(0)"), "dev/sda3");
        assert_eq!(strip_pe_offset(" dev/sda3(128) "), "dev/sda3");
        assert_eq!(strip_pe_offset("dev/mapper/vg-lv"), "dev/mapper/vg-lv");
        assert_eq!(strip_pe_offset("dev/weird(name)"), "dev/weird(name)");
    }

    #[test]
    fn allocated_segments_skip_free_rows() {
        let rows = "dev/sda3|0|128|root\ndev/sda3|128|64|data\ndev/sda3|192|64|\n";
        let segments = parse_alloc_end(rows, "dev/sda3", &exact("dev/sda3")).unwrap();
        assert_eq!(
            segments,
            AllocSegments {
                allocated_extents: 192,
                max_end: 192,
            }
        );
    }

    #[test]
    fn allocated_segments_reject_unexpected_shape() {
        for bad in [
            "dev/sda3|0|128\n",
            "dev/sda3|0|x|root\n",
            "",
            "dev/sdb1|0|128|root\n",
        ] {
            assert!(
                parse_alloc_end(bad, "dev/sda3", &exact("dev/sda3")).is_err(),
                "{bad:?} must be refused"
            );
        }
    }

    #[test]
    fn extent_size_strips_decimal() {
        let json = r#"{"report":[{"vg":[{"vg_extent_size":"4194304.00"}]}]}"#;
        assert_eq!(parse_extent_size(json), Ok(4_194_304));
        assert!(parse_extent_size("{}").is_err());
        let zero = r#"{"report":[{"vg":[{"vg_extent_size":"0"}]}]}"#;
        assert!(parse_extent_size(zero).is_err());
    }

    #[test]
    fn a_malformed_report_is_an_error_not_an_empty_list() {
        assert!(report_rows("not json", "pv").is_err());
        assert!(report_rows("{}", "pv").is_err());
        assert!(
            report_rows(r#"{"report":[{"pv":[]}]}"#, "pv")
                .unwrap()
                .is_empty()
        );
    }

    const PVS_PLAIN: &str = "dev/sda3|21474836480.00|21474834432.00|1048576.00|5119|5119\n";

    #[test]
    fn pv_size_row_is_parsed_strictly() {
        let report = parse_pv_size(PVS_PLAIN, "dev/sda3", &exact("dev/sda3")).unwrap();
        assert_eq!(
            report,
            PvSizeReport {
                dev_size: 21_474_836_480,
                pv_size: 21_474_834_432,
                pe_start: 1_048_576,
                pv_pe_count: 5_119,
                pv_pe_alloc_count: 5_119,
            }
        );
    }

    #[test]
    fn pv_size_rows_that_cannot_be_verified_are_refused() {
        let matcher = exact("dev/sda3");
        for bad in [
            "",
            "dev/sda3|1|2|3\n",
            "dev/sda3|1|2|3|4\ndev/sdb1|1|2|3|4\n",
            "dev/sda3|1|2|3|4x\n",
            "dev/sda3|1.5|2|3|4\n",
            "dev/sdb1|1|2|3|4\n",
            "dev/sda3|0|0|0|0|0\n",
        ] {
            assert!(
                parse_pv_size(bad, "dev/sda3", &matcher).is_err(),
                "{bad:?} must be refused"
            );
        }
        let unknown = |_: &str| DeviceMatch::Unknown("stat failed".into());
        assert!(parse_pv_size(PVS_PLAIN, "dev/sda3", &unknown).is_err());
    }

    #[test]
    fn multi_report_rows_are_merged() {
        let json = r#"{"report":[{"lv":[{"lv_name":"a"}]},{"lv":[{"lv_name":"b"}]}]}"#;
        let names: Vec<String> = report_rows(json, "lv")
            .unwrap()
            .iter()
            .filter_map(|row| row.get("lv_name").and_then(|value| value.as_str()))
            .map(str::to_string)
            .collect();
        assert_eq!(names, vec!["a", "b"]);
    }

    #[test]
    fn duplicate_report_rows_collapse() {
        let json = r#"{"report":[
            {"lv":[{"lv_name":"lv1","lv_path":"/dev/vg/lv1","devices":"dev/loop0p1(0)"}]},
            {"lv":[{"lv_name":"lv1","lv_path":"/dev/vg/lv1","devices":"dev/loop0p1(0)"}]}
        ]}"#;
        assert_eq!(
            parse_lvs_on_pv(json, "dev/loop0p1", &exact("dev/loop0p1"))
                .unwrap()
                .len(),
            1
        );
    }

    #[test]
    fn report_values_that_could_be_argv_options_are_refused() {
        for bad in ["", "--all", "-o", "bad\nname", "bad\0name"] {
            assert!(report_name(bad, "vg_name").is_err(), "{bad:?}");
        }
        for bad in ["", "sda3", "-q", "dev/sda3\n", "relative/image"] {
            assert!(report_device(bad, "pv_name").is_err(), "{bad:?}");
        }
        assert!(report_name("vg-0", "vg_name").is_ok());
        assert!(report_absolute_device("dev/vg0/root", "lv_path").is_err());
        assert!(report_absolute_device("/dev/vg0/root", "lv_path").is_ok());
        assert!(report_device("dev/sda3", "devices").is_ok());
    }

    #[test]
    fn argv_positional_validation_covers_every_lvm_entry_point() {
        let lv = Program::from_kind(ProgramKind::Lvs);
        let valid = [
            "--reportformat".to_string(),
            "json".to_string(),
            "-o".to_string(),
            "lv_name,vg_name".to_string(),
            "--".to_string(),
            "vg-0".to_string(),
        ];
        validate_arguments(lv, &valid).expect("正常报表参数与 VG 名应通过");
        for bad in ["--all", "-o", "vg\nname"] {
            let mut args = valid.clone();
            args[5] = bad.to_owned();
            assert!(validate_arguments(lv, &args).is_err(), "{bad:?}");
        }
        let without_separator = &valid[..4];
        assert!(validate_arguments(lv, without_separator).is_err());

        let pvresize = Program::from_kind(ProgramKind::Pvresize);
        let device = |value: &str| vec!["--yes".to_string(), "--".to_string(), value.to_owned()];
        assert!(
            validate_arguments(pvresize, &device("dev/sda3")).is_err(),
            "pvresize 写目标只收绝对 /dev 路径"
        );
        validate_arguments(pvresize, &device("/dev/sda3")).expect("绝对设备路径应通过");
        assert!(validate_arguments(pvresize, &device("--setphysicalvolumesize")).is_err());

        let pvs = Program::from_kind(ProgramKind::Pvs);
        assert!(
            validate_arguments(pvs, &device("dev/sda3")).is_ok(),
            "只读 pvs 仍接受 dev/ 报表形态设备"
        );

        let lvextend = Program::from_kind(ProgramKind::Lvextend);
        let args = [
            "-l".to_string(),
            "+8".to_string(),
            "-r".to_string(),
            "--".to_string(),
            "/dev/vg0/root".to_string(),
        ];
        validate_arguments(lvextend, &args).expect("-l 的数值是选项值，LV 路径按绝对设备校验");
        assert!(
            validate_arguments(lvextend, &device("dev/vg0/root")).is_err(),
            "lvextend 位置参数同样拒绝 dev/ 相对形态"
        );
    }

    #[test]
    fn attr_activation_is_the_fifth_character() {
        assert!(attr_is_active("-wi-a-----"));
        assert!(!attr_is_active("-wi-------"));
        assert!(!attr_is_active(""));
    }

    #[test]
    fn lvs_lv_path_requires_absolute_dev_path_while_devices_keeps_dev_prefix() {
        let relative_lv_path = r#"{"report":[{"lv":[
            {"lv_name":"root","lv_path":"dev/vg0/root","devices":"dev/sda3(0)"}
        ]}]}"#;
        assert!(
            parse_lvs_on_pv(relative_lv_path, "dev/sda3", &exact("dev/sda3")).is_err(),
            "lv_path must be an absolute /dev/ path before being passed to lvextend"
        );

        let absolute_lv_path = r#"{"report":[{"lv":[
            {"lv_name":"root","lv_path":"/dev/vg0/root","devices":"dev/sda3(0)"}
        ]}]}"#;
        let parsed = parse_lvs_on_pv(absolute_lv_path, "dev/sda3", &exact("dev/sda3"))
            .expect("absolute lv_path with dev/-prefixed devices entry is valid");
        assert_eq!(
            parsed,
            vec![("root".to_owned(), "/dev/vg0/root".to_owned())]
        );
    }
}
