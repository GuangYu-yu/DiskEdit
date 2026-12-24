//! 每类内容一行的能力档案。
//!
//! 档案是数据：五列能力各给出可用的程序序列、不适用或带原因的拒绝。
//! [`profile`] 对 [`ContentKind`] 的匹配是穷尽的——新增种类不写表就无法编译。
//! `Support::Tools` 里的程序按执行顺序排列，这就是该能力的步骤程序。

use super::profile::{ContentKind, FsKind, MkfsKind};
use super::program::Program;
use crate::geometry::{ArithmeticError, bytes_to_units_exact};

/// 目标操作数或字面值不能安全交给外部工具。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OperandError {
    /// 目标为空或句柄没有路径。
    Empty,
    /// 包含控制字符，会破坏 argv 或输出语法。
    ControlCharacter,
    /// 目标路径不是有效的 UTF-8，无法原样转交外部程序。
    NotUtf8,
}

impl std::fmt::Display for OperandError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Empty => f.write_str("the tool target operand is empty"),
            Self::ControlCharacter => {
                f.write_str("the tool target operand contains a control character")
            }
            Self::NotUtf8 => f.write_str("the tool target path is not valid UTF-8"),
        }
    }
}

impl std::error::Error for OperandError {}

/// 把路径转成工具操作数；非 UTF-8 路径直接拒绝而不是有损替换。
pub fn path_operand(path: &std::path::Path) -> Result<String, OperandError> {
    let text = path.to_str().ok_or(OperandError::NotUtf8)?;
    target_operand(text)
}

/// 把设备或挂载点渲染为工具操作数：拒绝空值与控制字符，并确保以 `-` 开头的相对
/// 路径不会被工具当作选项解析（加 `./` 前缀不改变其指向的文件）。
pub fn target_operand(value: &str) -> Result<String, OperandError> {
    if value.is_empty() {
        return Err(OperandError::Empty);
    }
    if value.chars().any(char::is_control) {
        return Err(OperandError::ControlCharacter);
    }
    if value.starts_with('-') {
        return Ok(format!("./{value}"));
    }
    Ok(value.to_owned())
}

/// 把调用方给出的字面值（卷标、UUID 文本）渲染为参数：逐字保留，只拒绝控制字符。
pub fn literal_operand(value: &str) -> Result<String, OperandError> {
    if value.chars().any(char::is_control) {
        return Err(OperandError::ControlCharacter);
    }
    Ok(value.to_owned())
}

/// 步骤模板展开失败：尺寸换算不整或目标操作数不安全。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ExpandError {
    Arithmetic(ArithmeticError),
    Operand(OperandError),
}

impl std::fmt::Display for ExpandError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Arithmetic(error) => error.fmt(f),
            Self::Operand(error) => error.fmt(f),
        }
    }
}

impl std::error::Error for ExpandError {}

impl From<ArithmeticError> for ExpandError {
    fn from(error: ArithmeticError) -> Self {
        Self::Arithmetic(error)
    }
}

impl From<OperandError> for ExpandError {
    fn from(error: OperandError) -> Self {
        Self::Operand(error)
    }
}

/// 步骤参数：固定文本，或执行时按操作数代入。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Arg {
    /// 固定文本。
    Literal(&'static str),
    /// 被操作的设备节点。
    Device,
    /// 临时挂载点。
    MountPoint,
    /// 目标字节数的十进制表示。
    Bytes,
    /// 目标字节数按 512 字节扇区计，带 `s` 后缀。
    Sectors,
    /// 目标字节数按 KiB 计，带 `k` 后缀。
    Kilobytes,
}

/// 一条步骤的参数来源。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ArgSpec {
    /// 参数由调用点在运行时构造；本能力只登记程序。
    Caller,
    /// 按顺序代入的固定参数模板。
    Template(&'static [Arg]),
}

/// 一条执行步骤：外部程序及其参数来源。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Step {
    pub program: Program,
    pub args: ArgSpec,
}

impl Arg {
    /// 与工具单位有关的参数在此唯一换算；其他参数不产生尺寸约束。
    fn render_size(self, bytes: u64) -> Result<Option<String>, ArithmeticError> {
        match self {
            Self::Sectors => Ok(Some(format!("{}s", bytes_to_units_exact(bytes, 512)?))),
            Self::Kilobytes => Ok(Some(format!("{}k", bytes_to_units_exact(bytes, 1024)?))),
            Self::Literal(_) | Self::Device | Self::MountPoint | Self::Bytes => Ok(None),
        }
    }
}

impl Step {
    /// 只登记程序、参数由调用点构造的步骤。
    pub const fn caller(program: Program) -> Self {
        Self {
            program,
            args: ArgSpec::Caller,
        }
    }

    /// 在计划构造期验证模板中的尺寸参数，避免外部工具启动后才发现余数。
    pub fn validate_size_args(self, bytes: u64) -> Result<(), ArithmeticError> {
        let ArgSpec::Template(args) = self.args else {
            return Ok(());
        };
        for arg in args {
            arg.render_size(bytes)?;
        }
        Ok(())
    }

    /// 把参数模板代入操作数。
    ///
    /// `None` 表示步骤不由模板驱动或缺少必需路径；尺寸单位不能无损换算时返回
    /// `Err`。`resize2fs` 的 `s` 固定表示 512 字节；btrfs 的无后缀尺寸按字节解释。
    /// 这些工具单位都与设备逻辑扇区无关。
    pub fn expand(
        self,
        device: Option<&str>,
        mount: Option<&str>,
        bytes: u64,
    ) -> Result<Option<Vec<String>>, ExpandError> {
        let ArgSpec::Template(args) = self.args else {
            return Ok(None);
        };
        let mut out = Vec::with_capacity(args.len());
        for arg in args {
            out.push(match arg {
                Arg::Literal(text) => (*text).to_owned(),
                Arg::Device => match device {
                    Some(value) => target_operand(value)?,
                    None => return Ok(None),
                },
                Arg::MountPoint => match mount {
                    Some(value) => target_operand(value)?,
                    None => return Ok(None),
                },
                Arg::Bytes => bytes.to_string(),
                Arg::Sectors | Arg::Kilobytes => match arg.render_size(bytes)? {
                    Some(rendered) => rendered,
                    None => unreachable!("尺寸参数必然生成字符串"),
                },
            });
        }
        Ok(Some(out))
    }
}

/// 一项能力。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Support {
    /// 需要这些步骤，按执行顺序排列。
    Tools(&'static [Step]),
    /// 本操作对该内容没有可作用的对象，不是失败。
    NotApplicable,
    /// 认得出来但本实现不做，理由随变体携带。
    Unsupported(&'static str),
}

impl Support {
    /// 需要的步骤；不适用与不支持都没有步骤。
    pub const fn steps(self) -> Option<&'static [Step]> {
        match self {
            Self::Tools(steps) => Some(steps),
            Self::NotApplicable | Self::Unsupported(_) => None,
        }
    }

    /// 能否由本实现执行。
    pub const fn is_supported(self) -> bool {
        matches!(self, Self::Tools(_) | Self::NotApplicable)
    }

    pub const fn reason(self) -> Option<&'static str> {
        match self {
            Self::Tools(_) | Self::NotApplicable => None,
            Self::Unsupported(why) => Some(why),
        }
    }
}

/// 操作方向。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verb {
    Grow,
    Shrink,
    Attrs,
    Check,
    Mkfs,
}

impl Verb {
    /// 全部操作方向，顺序与档案列一致。
    pub const ALL: [Verb; 5] = [
        Verb::Grow,
        Verb::Shrink,
        Verb::Attrs,
        Verb::Check,
        Verb::Mkfs,
    ];
}

/// 挂载要求。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MountNeed {
    /// 不需要挂载。
    Never,
    /// 扩容需要挂载，收缩另行拒绝。
    Grow,
    /// 扩容与收缩都需要挂载。
    GrowAndShrink,
}

/// 收缩下限探针输出的解析策略。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MinSizeParse {
    /// `resize2fs -P` 的最小块数 × `dumpe2fs -h` 的 `Block size`。
    ExtGeometry,
    /// `ntfsresize --info` 的 `You might resize at … bytes`。
    NtfsInfo,
    /// 平台从 btrfs 超级块读出的本设备已分配字节数。
    BtrfsSuperblock,
}

/// 收缩下限的采集方式。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShrinkFloor {
    /// 收缩前运行这些只读程序，按登记策略解析出最小尺寸；写前核对下限。
    Probed {
        programs: &'static [Program],
        parse: MinSizeParse,
    },
    /// 收缩不由最小尺寸探针收口（在线收缩、换区重建或本就不支持收缩）。
    Direct,
}

impl ShrinkFloor {
    /// 需要的最小尺寸探针程序；不需要探针时为 `None`。
    pub const fn programs(self) -> Option<&'static [Program]> {
        match self {
            Self::Probed { programs, .. } => Some(programs),
            Self::Direct => None,
        }
    }

    /// 探针输出的解析策略；不需要探针时为 `None`。
    pub const fn parse(self) -> Option<MinSizeParse> {
        match self {
            Self::Probed { parse, .. } => Some(parse),
            Self::Direct => None,
        }
    }

    /// 是否由只读探针采集下限。
    pub const fn is_probed(self) -> bool {
        matches!(self, Self::Probed { .. })
    }
}

/// 在已有挂载上扩容文件系统的方式。
///
/// 变体携带完整步骤：程序身份与参数模板同源，argv 只由这份参数模板生成。这样
/// "档案声明支持在线扩容、执行层却没有参数形态"的分叉无法被构造。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OnlineGrow {
    /// 程序以分区设备为参数。
    Device(Step),
    /// 程序以挂载点为参数。
    MountPoint(Step),
    /// 该内容没有在线扩容方式，理由随变体携带。
    Unsupported(&'static str),
}

impl OnlineGrow {
    /// 需要的程序；不支持时为 `None`。
    pub const fn program(self) -> Option<Program> {
        match self {
            Self::Device(step) | Self::MountPoint(step) => Some(step.program),
            Self::Unsupported(_) => None,
        }
    }

    /// 完整步骤；不支持时为 `None`。
    pub const fn step(self) -> Option<Step> {
        match self {
            Self::Device(step) | Self::MountPoint(step) => Some(step),
            Self::Unsupported(_) => None,
        }
    }

    /// 不支持的原因；支持时为 `None`。
    pub const fn reason(self) -> Option<&'static str> {
        match self {
            Self::Unsupported(why) => Some(why),
            Self::Device(_) | Self::MountPoint(_) => None,
        }
    }

    /// 程序是否需要挂载点而不是设备节点。
    pub const fn takes_mount_point(self) -> bool {
        matches!(self, Self::MountPoint(_))
    }
}

/// 回读输出里卷标的语法格式。
///
/// 变体只标识工具输出的精确语法形态并携带对应格式常量；取值解释器在 app 层唯一一处，
/// 纯核不解析外部工具输出。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LabelParse {
    /// `tune2fs -l`：`Filesystem volume name:   <V>`，空标签为 `<none>`。
    ExtVolumeName,
    /// `xfs_admin -l`：`label = "<V>"`，外层一对双引号包裹，内部双引号不转义。
    XfsLabelLine,
    /// `btrfs filesystem show`：`Label: '<V>'  uuid: <uuid>`，空标签为 `Label: none  uuid: <uuid>`。
    BtrfsLabelLine,
    /// 裸行输出（`ntfslabel` 非 verbose、`fatlabel`）：首条非空行即卷标。
    RawLine,
    /// `exfatlabel`：非空卷标打印 `label: <V>`；空标签 stdout 无该行且全为空白（横幅在 stderr）。
    ExfatLabelLine,
    /// `swaplabel`：非空卷标打印 `LABEL: <V>`；空标签不打 `LABEL:` 行但打 `UUID:` 行。
    SwapLabelLine,
}

impl LabelParse {
    /// `tune2fs -l` 卷标行前缀。
    pub const EXT_VOLUME_NAME_PREFIX: &'static str = "Filesystem volume name:";
    /// `xfs_admin -l` 卷标行前缀。
    pub const XFS_LABEL_PREFIX: &'static str = "label =";
    /// `btrfs filesystem show` 卷标行前缀。
    pub const BTRFS_LABEL_PREFIX: &'static str = "Label:";
    /// `exfatlabel` 卷标行前缀。
    pub const EXFAT_LABEL_PREFIX: &'static str = "label:";
    /// `swaplabel` 卷标行前缀。
    pub const SWAP_LABEL_PREFIX: &'static str = "LABEL:";
    /// `swaplabel` UUID 行前缀。
    pub const SWAP_UUID_PREFIX: &'static str = "UUID:";
}

/// 卷标写后的回读核对方式。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LabelReadback {
    /// 写后用该程序按固定旗标加设备节点回读；输出按登记策略解析出卷标并与请求值比对。
    Verified {
        program: Program,
        flags: &'static [&'static str],
        parse: LabelParse,
    },
    /// 认得出来但本实现没有可核对的回读出口；写后无法证明标签落盘，理由随变体携带。
    Unverified(&'static str),
}

impl LabelReadback {
    /// 已登记回读出口的程序、固定旗标与解析策略；不可核对时为 `None`。
    pub const fn verified(self) -> Option<(Program, &'static [&'static str], LabelParse)> {
        match self {
            Self::Verified {
                program,
                flags,
                parse,
            } => Some((program, flags, parse)),
            Self::Unverified(_) => None,
        }
    }

    /// 不可核对的固定理由；可核对时为 `None`。
    pub const fn reason(self) -> Option<&'static str> {
        match self {
            Self::Verified { .. } => None,
            Self::Unverified(why) => Some(why),
        }
    }

    /// 展开一次卷标回读 argv：登记的程序、固定旗标与解析策略，加安全校验后的设备。
    pub fn expand(
        self,
        device: &str,
    ) -> Result<Option<(Program, Vec<String>, LabelParse)>, OperandError> {
        let Self::Verified {
            program,
            flags,
            parse,
        } = self
        else {
            return Ok(None);
        };
        let mut args: Vec<String> = flags.iter().map(|flag| (*flag).to_owned()).collect();
        args.push(target_operand(device)?);
        Ok(Some((program, args, parse)))
    }
}

/// 内容类型写后回读方式。
///
/// 程序身份、固定旗标与读取方式只在这里登记；解释器把输出当作单一类型标识，
/// 不做猜测或归并，再由调用方与期望类型或已知识别表核对。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TypeReadback {
    /// 写后用该程序按固定旗标加设备节点读回类型标识。
    Verified {
        program: Program,
        flags: &'static [&'static str],
    },
    /// 本实现没有内容类型回读出口；理由随变体携带。
    Unverified(&'static str),
}

impl TypeReadback {
    /// 已登记的类型回读程序与固定旗标；不可回读时为 `None`。
    pub const fn verified(self) -> Option<(Program, &'static [&'static str])> {
        match self {
            Self::Verified { program, flags } => Some((program, flags)),
            Self::Unverified(_) => None,
        }
    }

    /// 不可回读的固定原因；可回读时为 `None`。
    pub const fn reason(self) -> Option<&'static str> {
        match self {
            Self::Verified { .. } => None,
            Self::Unverified(why) => Some(why),
        }
    }

    /// 展开一次类型回读 argv：登记的程序、固定旗标与安全校验后的设备。
    pub fn expand(self, device: &str) -> Result<Option<(Program, Vec<String>)>, OperandError> {
        let Self::Verified { program, flags } = self else {
            return Ok(None);
        };
        let mut args: Vec<String> = flags.iter().map(|flag| (*flag).to_owned()).collect();
        args.push(target_operand(device)?);
        Ok(Some((program, args)))
    }
}

/// 从目标读回内容类型标识的探针；不预先假定目标属于哪一族。
pub const CONTENT_TYPE_READ: TypeReadback = TypeReadback::Verified {
    program: Program::Blkid,
    flags: &["-p", "-o", "value", "-s", "TYPE", "--"],
};

/// 尺寸探针读哪个对象。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProbeTarget {
    /// 分区或文件系统所在的设备节点。
    Device,
    /// 已挂载的挂载点；由内核视图回答尺寸。
    MountPoint,
}

/// 尺寸探针输出的解析策略。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SizeParse {
    /// `dumpe2fs -h` 的 `Block count` 与 `Block size`。
    ExtGeometry,
    /// `ntfsresize --info` 的 `Current volume size` 与 `Cluster size`。
    NtfsVolume,
    /// `btrfs inspect-internal dump-super` 的 `total_bytes` 与 `sectorsize`。
    BtrfsSuperblock,
    /// `xfs_growfs -n` 的 `data` 行 `bsize` 与 `blocks`。
    XfsDataGeometry,
}

/// 写类尺寸工具返回后的回读核对方式。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SizeReadback {
    /// 用只读探针回读实际尺寸，按方向核对目标字节数。
    Probe {
        program: Program,
        flags: &'static [&'static str],
        parse: SizeParse,
        target: ProbeTarget,
    },
    /// 本实现没有尺寸回读出口；写类工具的退出码即结果，原因随变体携带。
    ExitCode(&'static str),
}

impl SizeReadback {
    /// 回读探针的程序、固定旗标、解析策略与读取对象；无探针时为 `None`。
    pub const fn probe(self) -> Option<(Program, &'static [&'static str], SizeParse, ProbeTarget)> {
        match self {
            Self::Probe {
                program,
                flags,
                parse,
                target,
            } => Some((program, flags, parse, target)),
            Self::ExitCode(_) => None,
        }
    }

    /// 是否存在只读尺寸探针。
    pub const fn is_probe(self) -> bool {
        matches!(self, Self::Probe { .. })
    }

    /// 没有探针时的固定原因；有探针时为 `None`。
    pub const fn reason(self) -> Option<&'static str> {
        match self {
            Self::Probe { .. } => None,
            Self::ExitCode(why) => Some(why),
        }
    }
}

/// 内容属性写入的参数来源。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PropertyArg {
    /// 固定文本。
    Literal(&'static str),
    /// 被操作的设备节点。
    Device,
    /// 调用方给出的卷标或 UUID 文本。
    Value,
}

/// 卷标写入的命令与参数模板。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PropertyTemplate {
    pub program: Program,
    pub args: &'static [PropertyArg],
}

impl PropertyTemplate {
    /// 按模板展开一次写入 argv：设备操作数经过统一校验，值逐字保留。
    pub fn expand(self, device: &str, value: &str) -> Result<Vec<String>, OperandError> {
        expand_property_args(self.args, device, value)
    }
}

/// UUID 写入命令：显式值与生成值各一份参数模板。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UuidWrite {
    pub program: Program,
    /// 写入调用方指定的 UUID 值；不支持该形式时为 `None`。
    pub explicit: Option<&'static [PropertyArg]>,
    /// 要求目标生成新 UUID；不支持该形式时为 `None`。
    pub generated: Option<&'static [PropertyArg]>,
}

impl UuidWrite {
    /// 展开显式 UUID 写入；该内容不支持显式值时返回 `None`。
    pub fn expand_explicit(
        self,
        device: &str,
        value: &str,
    ) -> Result<Option<Vec<String>>, OperandError> {
        match self.explicit {
            Some(args) => Ok(Some(expand_property_args(args, device, value)?)),
            None => Ok(None),
        }
    }

    /// 展开生成新 UUID 的写入；该内容不支持生成值时返回 `None`。
    pub fn expand_generated(self, device: &str) -> Result<Option<Vec<String>>, OperandError> {
        match self.generated {
            Some(args) => Ok(Some(expand_property_args(args, device, "")?)),
            None => Ok(None),
        }
    }
}

/// UUID 回读输出的解析策略。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UuidParse {
    /// 取带指定前缀的一行，前缀之后的文本为 UUID。
    Labelled(&'static str),
    /// 取 `uuid:` 字段之后第一个空白分隔词。
    AfterUuidField,
    /// 取以 `serial number` 开头的行，冒号之后的文本（ntfs 卷序列号）。
    NtfsSerial,
}

/// UUID 回读命令与解析策略。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UuidRead {
    pub program: Program,
    pub args: &'static [PropertyArg],
    pub parse: UuidParse,
}

impl UuidRead {
    /// 按模板展开一次回读 argv。
    pub fn expand(self, device: &str) -> Result<Vec<String>, OperandError> {
        expand_property_args(self.args, device, "")
    }
}

fn expand_property_args(
    args: &[PropertyArg],
    device: &str,
    value: &str,
) -> Result<Vec<String>, OperandError> {
    args.iter()
        .map(|arg| match arg {
            PropertyArg::Literal(text) => Ok((*text).to_owned()),
            PropertyArg::Device => target_operand(device),
            PropertyArg::Value => literal_operand(value),
        })
        .collect()
}

/// 检查工具输出的行语法族。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CheckGrammar {
    E2fsck,
    XfsRepair,
    BtrfsCheck,
    NtfsFix,
    FsckVfat,
    FsckExfat,
    /// 没有已接入的检查器；诊断不会用这个语法形成结论。
    None,
}

/// 一次检查退出码所表达的结论。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CheckExitClass {
    /// 检查完成且没有发现错误。
    Clean,
    /// 退出码本身证明检查发现了文件系统问题。
    Problems,
    /// 工具在检查文件系统之前拒绝了请求。
    Refused,
    /// 退出码不足以区分目标损坏与工具故障。
    Unknown,
}

/// 检查器退出码契约；依据各工具手册与只读检查参数登记。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CheckExitContract {
    /// e2fsck(8) 只读模式位掩码：0 无错误；1/2/4 位表示发现错误；16 用法错误；
    /// 其余非零码表示运行故障或取消。
    E2fsckBits,
    /// fsck.fat(8)：0 无错误；1 发现错误或内部不一致；2 用法错误且未访问卷。
    FsckFat,
    /// xfs_repair -n：0 未发现损坏；1 损坏或运行错误（两者须由输出区分）；2 脏日志无法继续。
    XfsRepairNoModify,
    /// 工具以 0 表示检查完成且未报错，非零不足以判定是目标损坏还是工具故障。
    ZeroClean,
    /// 没有登记的退出码契约，只能依据输出终态语法判断。
    OutputOnly,
}

impl CheckExitContract {
    /// 按契约把退出码归类；未登记的码不反推目标损坏。
    pub const fn class(self, code: i32) -> CheckExitClass {
        match self {
            Self::E2fsckBits => {
                if code == 0 {
                    CheckExitClass::Clean
                } else if code & (1 | 2 | 4) != 0 {
                    CheckExitClass::Problems
                } else if code & 16 != 0 {
                    CheckExitClass::Refused
                } else {
                    CheckExitClass::Unknown
                }
            }
            Self::FsckFat => match code {
                0 => CheckExitClass::Clean,
                1 => CheckExitClass::Problems,
                2 => CheckExitClass::Refused,
                _ => CheckExitClass::Unknown,
            },
            Self::XfsRepairNoModify => match code {
                0 => CheckExitClass::Clean,
                2 => CheckExitClass::Refused,
                _ => CheckExitClass::Unknown,
            },
            Self::ZeroClean => {
                if code == 0 {
                    CheckExitClass::Clean
                } else {
                    CheckExitClass::Unknown
                }
            }
            Self::OutputOnly => CheckExitClass::Unknown,
        }
    }
}

/// 检查器输出语法：退出码契约、否定句、问题行、明确干净终态与拒绝运行行。
///
/// `clean_final` 的每个元素是一组标记，同一行必须同时包含组内所有标记才算命中，
/// 避免靠单个进度词（如 "checking"、"blocks"）认证完成。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CheckRules {
    pub exit: CheckExitContract,
    pub negations: &'static [&'static str],
    pub problems: &'static [&'static str],
    pub clean_final: &'static [&'static [&'static str]],
    pub refusals: &'static [&'static str],
}

const CHECK_NEGATIONS: &[&str] = &[
    "no errors detected",
    "0 errors detected",
    "no error found",
    "no errors found",
    "0 errors found",
    "no problems",
    "0 problems",
    "no corruption",
    "no errors",
];

const CHECK_PROBLEMS: &[&str] = &[
    "corrupt",
    "corruption",
    "damage",
    "damaged",
    "bad block",
    "bad inode",
    "bad ",
    "orphan",
    "errors detected",
    "error:",
    "errors:",
    "checksum",
    "wrong fs",
    "invalid",
    "failed",
    "not clean",
];

const CHECK_REFUSALS: &[&str] = &[
    "is mounted",
    "already mounted",
    "device is busy",
    "is busy",
    "permission denied",
    "operation not permitted",
    "could not open",
    "cannot open",
    "no such file or directory",
    "not a valid",
    "bad magic",
    "invalid argument",
    "usage:",
];

/// 某套检查语法登记的退出码契约与输出语法。
pub const fn check_rules(grammar: CheckGrammar) -> CheckRules {
    match grammar {
        CheckGrammar::E2fsck => CheckRules {
            exit: CheckExitContract::E2fsckBits,
            negations: CHECK_NEGATIONS,
            problems: &[
                "corrupt",
                "corruption",
                "damage",
                "bad block",
                "bad inode",
                "bad ",
                "orphan",
                "errors detected",
                "error:",
                "errors:",
                "checksum",
                "wrong fs",
                "unattached",
                "duplicate",
                "illegal",
                "invalid",
                "inode ",
                "should be",
                "not clean",
            ],
            clean_final: &[&["non-contiguous"], &[": clean,", " blocks"]],
            refusals: CHECK_REFUSALS,
        },
        CheckGrammar::XfsRepair => CheckRules {
            exit: CheckExitContract::XfsRepairNoModify,
            negations: CHECK_NEGATIONS,
            problems: CHECK_PROBLEMS,
            clean_final: &[&["no modify flag set"]],
            refusals: &[
                "is mounted",
                "already mounted",
                "device is busy",
                "is busy",
                "permission denied",
                "operation not permitted",
                "could not open",
                "cannot open",
                "no such file or directory",
                "not a valid",
                "bad magic",
                "invalid argument",
                "usage:",
                "dirty log",
                "unable to proceed",
            ],
        },
        CheckGrammar::BtrfsCheck => CheckRules {
            exit: CheckExitContract::ZeroClean,
            negations: CHECK_NEGATIONS,
            problems: CHECK_PROBLEMS,
            clean_final: &[&["bytes used", "no error found"]],
            refusals: CHECK_REFUSALS,
        },
        CheckGrammar::NtfsFix => CheckRules {
            exit: CheckExitContract::OutputOnly,
            negations: CHECK_NEGATIONS,
            problems: &[
                "error",
                "corrupt",
                "damage",
                "damaged",
                "bad ",
                "invalid",
                "failed",
                "missing",
                "dirty",
                "not clean",
            ],
            clean_final: &[&["was processed successfully"], &["volume is clean"]],
            refusals: CHECK_REFUSALS,
        },
        CheckGrammar::FsckVfat => CheckRules {
            exit: CheckExitContract::FsckFat,
            negations: CHECK_NEGATIONS,
            problems: &[
                "error",
                "corrupt",
                "damage",
                "damaged",
                "bad ",
                "invalid",
                "failed",
                "unable",
                "differ",
                "orphan",
                "reclaimed",
                "broken",
            ],
            clean_final: &[&["files,", "clusters"]],
            refusals: CHECK_REFUSALS,
        },
        CheckGrammar::FsckExfat => CheckRules {
            exit: CheckExitContract::ZeroClean,
            negations: CHECK_NEGATIONS,
            problems: CHECK_PROBLEMS,
            clean_final: &[&["clean.", "directories"], &["clean,", "clusters"]],
            refusals: CHECK_REFUSALS,
        },
        CheckGrammar::None => CheckRules {
            exit: CheckExitContract::OutputOnly,
            negations: &[],
            problems: &[],
            clean_final: &[],
            refusals: &[],
        },
    }
}

/// 平移后需要随新起点修复的表内附加字段。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MoveRepair {
    /// 平移不改变内容元数据。
    None,
    /// NTFS 的 HiddenSectors 必须跟着新起点走。
    NtfsHiddenSectors,
}

/// 收缩前必须证明目标空闲的占用前提。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShrinkPrecondition {
    /// 执行层不额外核对占用。
    None,
    /// 收缩前必须证明目标没有挂载、swap 或多设备成员。
    IdleOnly,
}

/// 一类内容的能力档案。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Profile {
    pub grow: Support,
    pub shrink: Support,
    pub attrs: Support,
    pub check: Support,
    pub mkfs: Support,
    pub mount: MountNeed,
    pub shrink_floor: ShrinkFloor,
    /// 卷标写后的回读核对方式。
    pub label_readback: LabelReadback,
    /// 内容类型写后的回读核对方式。
    pub type_readback: TypeReadback,
    /// 尺寸写后的回读核对方式。
    pub size_readback: SizeReadback,
    /// 卷标写入的命令与参数；本实现不写卷标时为 `None`。
    pub label_write: Option<PropertyTemplate>,
    /// UUID 写入的命令与参数；本实现不写 UUID 时为 `None`。
    pub uuid_write: Option<UuidWrite>,
    /// UUID 回读的命令与解析策略；没有回读出口时为 `None`。
    pub uuid_read: Option<UuidRead>,
    /// 平移后需要修复的表内附加字段。
    pub move_repair: MoveRepair,
    /// 收缩前必须满足的占用前提。
    pub shrink_occupancy: ShrinkPrecondition,
    /// 检查工具输出的行语法族。
    pub check_output: CheckGrammar,
}

impl Profile {
    /// 按方向取对应能力。
    pub const fn support(&self, verb: Verb) -> Support {
        match verb {
            Verb::Grow => self.grow,
            Verb::Shrink => self.shrink,
            Verb::Attrs => self.attrs,
            Verb::Check => self.check,
            Verb::Mkfs => self.mkfs,
        }
    }
}

const fn template(program: Program, args: &'static [Arg]) -> Step {
    Step {
        program,
        args: ArgSpec::Template(args),
    }
}

/// Ext 扩容：检查后离线放大。尺寸核对由档案的 `size_readback` 另行给出。
const EXT_GROW: &[Step] = &[
    template(Program::E2fsck, &[Arg::Literal("-fp"), Arg::Device]),
    template(Program::Resize2fs, &[Arg::Device]),
];
/// Ext 收缩：检查后按 512 字节扇区数离线缩小。
const EXT_SHRINK: &[Step] = &[
    template(Program::E2fsck, &[Arg::Literal("-fp"), Arg::Device]),
    template(Program::Resize2fs, &[Arg::Device, Arg::Sectors]),
];
/// ntfsresize(8)（ntfs-3g 2022.10.3）写明：`-f` 在卷被标记为需要检查时仍可继续，
/// 但会询问确认；重复 `-f -f` 才能在该标记下不询问。ntfsresize 每次实际调整前都会
/// 把卷标记为需要检查，因此连续调整或非交互执行需要双 `-f`，保留两个旗标有手册依据。
const NTFS_GROW: &[Step] = &[template(
    Program::Ntfsresize,
    &[Arg::Literal("-f"), Arg::Literal("-f"), Arg::Device],
)];
const NTFS_SHRINK: &[Step] = &[template(
    Program::Ntfsresize,
    &[
        Arg::Literal("-f"),
        Arg::Literal("--size"),
        Arg::Bytes,
        Arg::Device,
    ],
)];
const F2FS_GROW: &[Step] = &[
    template(Program::FsckF2fs, &[Arg::Device]),
    template(Program::ResizeF2fs, &[Arg::Device]),
];
/// 在线扩容/收缩的步骤与离线路径共用同一份参数模板：同一个程序、同一组参数，
/// 不因为经过挂载点而另写一遍 argv 形态。
const EXT_ONLINE_GROW: Step = template(Program::Resize2fs, &[Arg::Device]);
const XFS_ONLINE_GROW: Step = template(Program::XfsGrowfs, &[Arg::MountPoint]);
const BTRFS_ONLINE_GROW: Step = template(
    Program::Btrfs,
    &[
        Arg::Literal("filesystem"),
        Arg::Literal("resize"),
        Arg::Literal("max"),
        Arg::MountPoint,
    ],
);
const BTRFS_ONLINE_SHRINK: Step = template(
    Program::Btrfs,
    &[
        Arg::Literal("filesystem"),
        Arg::Literal("resize"),
        Arg::Bytes,
        Arg::MountPoint,
    ],
);
const XFS_GROW: &[Step] = &[XFS_ONLINE_GROW];
const BTRFS_GROW: &[Step] = &[BTRFS_ONLINE_GROW];
const BTRFS_SHRINK: &[Step] = &[BTRFS_ONLINE_SHRINK];
const BTRFS_ATTRS: &[Step] = &[Step::caller(Program::Btrfs)];
const BTRFS_CHECK: &[Step] = &[Step::caller(Program::Btrfs)];
const BTRFS_MKFS: &[Step] = &[Step::caller(Program::MkfsBtrfs)];
const EXT_ATTRS: &[Step] = &[Step::caller(Program::Tune2fs)];
const EXT_CHECK: &[Step] = &[Step::caller(Program::E2fsck)];
const EXT_MKFS: &[Step] = &[Step::caller(Program::Mke2fs)];
const XFS_ATTRS: &[Step] = &[Step::caller(Program::XfsAdmin)];
const XFS_CHECK: &[Step] = &[Step::caller(Program::XfsRepair)];
const XFS_MKFS: &[Step] = &[Step::caller(Program::MkfsXfs)];
const F2FS_MKFS: &[Step] = &[Step::caller(Program::MkfsF2fs)];
const NTFS_ATTRS: &[Step] = &[Step::caller(Program::Ntfslabel)];
const NTFS_CHECK: &[Step] = &[Step::caller(Program::Ntfsfix)];
const NTFS_MKFS: &[Step] = &[Step::caller(Program::MkfsNtfs)];
const VFAT_ATTRS: &[Step] = &[Step::caller(Program::Fatlabel)];
const VFAT_CHECK: &[Step] = &[Step::caller(Program::FsckVfat)];
const VFAT_MKFS: &[Step] = &[Step::caller(Program::MkfsVfat)];
const EXFAT_ATTRS: &[Step] = &[Step::caller(Program::Exfatlabel)];
const EXFAT_CHECK: &[Step] = &[Step::caller(Program::FsckExfat)];
const EXFAT_MKFS: &[Step] = &[Step::caller(Program::MkfsExfat)];
const SWAP_ATTRS: &[Step] = &[Step::caller(Program::Swaplabel)];
/// swap 区的重建步骤：保留旧身份重做一个 swap 区，等价于按旧身份建卷。
/// 程序身份只此一份，执行层直接使用该步骤。
pub const SWAP_REBUILD_STEP: Step = Step::caller(Program::Mkswap);
const SWAP_REBUILD: &[Step] = &[SWAP_REBUILD_STEP];
/// LVM 观测、挂载与写链的单个步骤：程序身份只在 core 登记，执行层只消费。
/// 观测集合与执行调用点引用同一组常量，避免"预检查的程序"与"实际跑的程序"分叉。
pub const LVM_PV_REPORT: Step = Step::caller(Program::Pvs);
pub const LVM_VG_REPORT: Step = Step::caller(Program::Vgs);
pub const LVM_LV_REPORT: Step = Step::caller(Program::Lvs);
pub const LVM_PV_RESIZE: Step = Step::caller(Program::Pvresize);
pub const LVM_LV_EXTEND: Step = Step::caller(Program::Lvextend);
/// 临时挂载/卸载与 loop 绑定的框架步骤。
pub const MOUNT_STEP: Step = Step::caller(Program::Mount);
pub const UMOUNT_STEP: Step = Step::caller(Program::Umount);
pub const LOSETUP_STEP: Step = Step::caller(Program::Losetup);

const LVM_SHRINK: &[Step] = &[LVM_PV_REPORT, LVM_VG_REPORT, LVM_PV_RESIZE];

/// 建卷的程序身份与参数形态。
///
/// 程序身份取自该种类 `Mkfs` 行的步骤，固定旗标与文件系统类型属于命令形态，
/// 也只在 core 登记这一份；执行层只把设备路径追加到末尾。`None` 表示该种类
/// 没有可用的建卷工具。
pub fn mkfs_invocation(kind: MkfsKind, label: Option<&str>) -> Option<(Program, Vec<String>)> {
    let program = profile(kind.content())
        .support(Verb::Mkfs)
        .steps()?
        .first()?
        .program;
    let (force, filesystem_type, label_flag) = match kind {
        MkfsKind::Ext2 => (false, Some("ext2"), "-L"),
        MkfsKind::Ext3 => (false, Some("ext3"), "-L"),
        MkfsKind::Ext4 => (false, Some("ext4"), "-L"),
        MkfsKind::Xfs => (true, None, "-L"),
        MkfsKind::Btrfs => (true, None, "-L"),
        MkfsKind::F2fs => (true, None, "-l"),
        MkfsKind::Vfat => (false, None, "-n"),
        MkfsKind::Exfat => (false, None, "-L"),
        MkfsKind::Ntfs => (false, None, "-L"),
        MkfsKind::Swap => (false, None, "-L"),
        MkfsKind::Lvm2Pv => return None,
    };
    let mut args = Vec::new();
    if force {
        args.push("-f".to_owned());
    }
    if let Some(filesystem_type) = filesystem_type {
        args.push("-t".to_owned());
        args.push(filesystem_type.to_owned());
    }
    if let Some(label) = label {
        args.push(label_flag.to_owned());
        args.push(label.to_owned());
    }
    Some((program, args))
}

/// 各族卷标写后的回读出口：程序、固定旗标与输出解析策略。
const EXT_LABEL_READ: LabelReadback = LabelReadback::Verified {
    program: Program::Tune2fs,
    flags: &["-l"],
    parse: LabelParse::ExtVolumeName,
};
const XFS_LABEL_READ: LabelReadback = LabelReadback::Verified {
    program: Program::XfsAdmin,
    flags: &["-l"],
    parse: LabelParse::XfsLabelLine,
};
const BTRFS_LABEL_READ: LabelReadback = LabelReadback::Verified {
    program: Program::Btrfs,
    flags: &["filesystem", "show"],
    parse: LabelParse::BtrfsLabelLine,
};
const NTFS_LABEL_READ: LabelReadback = LabelReadback::Verified {
    program: Program::Ntfslabel,
    flags: &[],
    parse: LabelParse::RawLine,
};
const VFAT_LABEL_READ: LabelReadback = LabelReadback::Verified {
    program: Program::Fatlabel,
    flags: &[],
    parse: LabelParse::RawLine,
};
const EXFAT_LABEL_READ: LabelReadback = LabelReadback::Verified {
    program: Program::Exfatlabel,
    flags: &[],
    parse: LabelParse::ExfatLabelLine,
};
const SWAP_LABEL_READ: LabelReadback = LabelReadback::Verified {
    program: Program::Swaplabel,
    flags: &[],
    parse: LabelParse::SwapLabelLine,
};

/// 各族尺寸回读的探针、旗标、解析策略与读取对象。
const EXT_SIZE_READ: SizeReadback = SizeReadback::Probe {
    program: Program::Dumpe2fs,
    flags: &["-h"],
    parse: SizeParse::ExtGeometry,
    target: ProbeTarget::Device,
};
const NTFS_SIZE_READ: SizeReadback = SizeReadback::Probe {
    program: Program::Ntfsresize,
    flags: &["--info", "--force"],
    parse: SizeParse::NtfsVolume,
    target: ProbeTarget::Device,
};
const BTRFS_SIZE_READ: SizeReadback = SizeReadback::Probe {
    program: Program::Btrfs,
    flags: &["inspect-internal", "dump-super", "-f"],
    parse: SizeParse::BtrfsSuperblock,
    target: ProbeTarget::Device,
};
const XFS_SIZE_READ: SizeReadback = SizeReadback::Probe {
    program: Program::XfsGrowfs,
    flags: &["-n"],
    parse: SizeParse::XfsDataGeometry,
    target: ProbeTarget::MountPoint,
};
/// F2fs 的尺寸工具没有只读查询；写后以工具退出码为结果。
const F2FS_SIZE_READ: SizeReadback = SizeReadback::ExitCode(
    "f2fs exposes no read-only size query; the resize tool's exit code is the result",
);
const NO_SIZE_READ: SizeReadback =
    SizeReadback::ExitCode("this content has no read-back size probe");

/// 各族收缩下限探针的程序与解析策略。
const EXT_SHRINK_FLOOR: ShrinkFloor = ShrinkFloor::Probed {
    programs: &[Program::Resize2fs, Program::Dumpe2fs],
    parse: MinSizeParse::ExtGeometry,
};
const NTFS_SHRINK_FLOOR: ShrinkFloor = ShrinkFloor::Probed {
    programs: &[Program::Ntfsresize],
    parse: MinSizeParse::NtfsInfo,
};
const BTRFS_SHRINK_FLOOR: ShrinkFloor = ShrinkFloor::Probed {
    programs: &[Program::Btrfs],
    parse: MinSizeParse::BtrfsSuperblock,
};

/// LVM PV 链在判定前需要观测的程序集合。
///
/// `grow_lv` 决定是否沿链扩展 LV；`image` 表示目标不是块设备，需先绑定临时 loop。
fn push_program(programs: &mut Vec<Program>, program: Program) {
    if !programs.contains(&program) {
        programs.push(program);
    }
}

fn push_steps(programs: &mut Vec<Program>, steps: &[Step]) {
    for step in steps {
        push_program(programs, step.program);
    }
}

fn steps_need_mount(steps: &[Step]) -> bool {
    steps.iter().any(|step| match step.args {
        ArgSpec::Template(args) => args.contains(&Arg::MountPoint),
        ArgSpec::Caller => false,
    })
}

fn push_size_readback(programs: &mut Vec<Program>, content: ContentKind) {
    if let Some((program, _, _, _)) = profile(content).size_readback.probe() {
        push_program(programs, program);
    }
}

/// 建卷步骤会调用的外部程序：建卷步骤与写后内容类型回读探针；`with_label` 为真且该
/// 内容登记了已验证的卷标回读出口时，还必须包含卷标回读程序（去重）。
pub fn mkfs_programs(filesystem: MkfsKind, with_label: bool) -> Vec<Program> {
    let row = profile(filesystem.content());
    let mut programs = Vec::new();
    if let Some(steps) = row.support(Verb::Mkfs).steps() {
        push_steps(&mut programs, steps);
    }
    if let Some((program, _)) = row.type_readback.verified() {
        push_program(&mut programs, program);
    }
    if with_label && let Some((program, _, _)) = row.label_readback.verified() {
        push_program(&mut programs, program);
    }
    programs
}

/// 离线文件系统扩缩会调用的外部程序：能力步骤、需要挂载时的框架程序与尺寸回读探针。
pub fn filesystem_resize_programs(filesystem: FsKind, verb: Verb) -> Vec<Program> {
    let content = ContentKind::Filesystem(filesystem);
    let row = profile(content);
    let mut programs = Vec::new();
    if let Some(steps) = row.support(verb).steps() {
        push_steps(&mut programs, steps);
        if steps_need_mount(steps) || row.mount != MountNeed::Never {
            push_program(&mut programs, MOUNT_STEP.program);
            push_program(&mut programs, UMOUNT_STEP.program);
        }
    }
    if matches!(verb, Verb::Grow | Verb::Shrink) {
        push_size_readback(&mut programs, content);
    }
    programs
}

/// 在线文件系统扩缩会调用的外部程序：在线步骤程序与尺寸回读探针。
pub fn online_filesystem_programs(filesystem: FsKind, shrink: bool) -> Vec<Program> {
    let content = ContentKind::Filesystem(filesystem);
    let mut programs = Vec::new();
    if shrink {
        if profile(content).shrink.is_supported()
            && let Some(step) = online_shrink(content)
        {
            push_program(&mut programs, step.program);
        }
    } else if let Some(step) = online_grow(content).step() {
        push_program(&mut programs, step.program);
    }
    push_size_readback(&mut programs, content);
    programs
}

/// 重建 swap 区会调用的外部程序。
pub fn swap_rebuild_programs() -> Vec<Program> {
    let mut programs = Vec::new();
    if let Some(steps) = profile(ContentKind::Swap).support(Verb::Grow).steps() {
        push_steps(&mut programs, steps);
    }
    programs
}

/// 离线 PV 收缩会调用的外部程序。
pub fn lvm_shrink_programs() -> Vec<Program> {
    let mut programs = Vec::new();
    if let Some(steps) = profile(ContentKind::Lvm2Pv).support(Verb::Shrink).steps() {
        push_steps(&mut programs, steps);
    }
    programs
}

/// PV 吸收空间（并可选扩 LV）会调用的外部程序。
pub fn lvm_grow_chain_programs(grow_lv: bool) -> Vec<Program> {
    let mut programs = lvm_shrink_programs();
    if grow_lv {
        push_program(&mut programs, LVM_LV_REPORT.program);
        push_program(&mut programs, LVM_LV_EXTEND.program);
        if let Some((program, _)) = CONTENT_TYPE_READ.verified() {
            push_program(&mut programs, program);
        }
    }
    programs
}

/// 卷标属性写入与写后回读会调用的外部程序。
pub fn label_programs(content: ContentKind) -> Vec<Program> {
    let row = profile(content);
    let mut programs = Vec::new();
    if let Some(write) = row.label_write {
        push_program(&mut programs, write.program);
    }
    if let Some((program, _, _)) = row.label_readback.verified() {
        push_program(&mut programs, program);
    }
    programs
}

/// UUID 属性写入（显式值或生成值）与写后回读会调用的外部程序。
pub fn uuid_programs(content: ContentKind, generated: bool) -> Vec<Program> {
    let row = profile(content);
    let mut programs = Vec::new();
    if let Some(write) = row.uuid_write {
        let has_form = if generated {
            write.generated.is_some()
        } else {
            write.explicit.is_some()
        };
        if has_form {
            push_program(&mut programs, write.program);
        }
    }
    if let Some(read) = row.uuid_read {
        push_program(&mut programs, read.program);
    }
    programs
}

pub const fn lvm_observation_programs(grow_lv: bool, image: bool) -> &'static [Program] {
    match (grow_lv, image) {
        (false, false) => &[
            LVM_PV_REPORT.program,
            LVM_VG_REPORT.program,
            LVM_PV_RESIZE.program,
        ],
        (true, false) => &[
            LVM_PV_REPORT.program,
            LVM_VG_REPORT.program,
            LVM_PV_RESIZE.program,
            LVM_LV_REPORT.program,
            LVM_LV_EXTEND.program,
            Program::Blkid,
        ],
        (false, true) => &[
            LVM_PV_REPORT.program,
            LVM_VG_REPORT.program,
            LVM_PV_RESIZE.program,
            Program::Losetup,
        ],
        (true, true) => &[
            LVM_PV_REPORT.program,
            LVM_VG_REPORT.program,
            LVM_PV_RESIZE.program,
            LVM_LV_REPORT.program,
            LVM_LV_EXTEND.program,
            Program::Losetup,
            Program::Blkid,
        ],
    }
}

const fn label_write(program: Program, args: &'static [PropertyArg]) -> PropertyTemplate {
    PropertyTemplate { program, args }
}

const EXT_LABEL_WRITE: PropertyTemplate = label_write(
    Program::Tune2fs,
    &[
        PropertyArg::Literal("-L"),
        PropertyArg::Value,
        PropertyArg::Device,
    ],
);
const XFS_LABEL_WRITE: PropertyTemplate = label_write(
    Program::XfsAdmin,
    &[
        PropertyArg::Literal("-L"),
        PropertyArg::Value,
        PropertyArg::Device,
    ],
);
const BTRFS_LABEL_WRITE: PropertyTemplate = label_write(
    Program::Btrfs,
    &[
        PropertyArg::Literal("filesystem"),
        PropertyArg::Literal("label"),
        PropertyArg::Device,
        PropertyArg::Value,
    ],
);
const NTFS_LABEL_WRITE: PropertyTemplate = label_write(
    Program::Ntfslabel,
    &[PropertyArg::Device, PropertyArg::Value],
);
const VFAT_LABEL_WRITE: PropertyTemplate = label_write(
    Program::Fatlabel,
    &[PropertyArg::Device, PropertyArg::Value],
);
const EXFAT_LABEL_WRITE: PropertyTemplate = label_write(
    Program::Exfatlabel,
    &[PropertyArg::Device, PropertyArg::Value],
);
const SWAP_LABEL_WRITE: PropertyTemplate = label_write(
    Program::Swaplabel,
    &[
        PropertyArg::Literal("-L"),
        PropertyArg::Value,
        PropertyArg::Device,
    ],
);

const EXT_UUID_WRITE: UuidWrite = UuidWrite {
    program: Program::Tune2fs,
    explicit: Some(&[
        PropertyArg::Literal("-U"),
        PropertyArg::Value,
        PropertyArg::Device,
    ]),
    generated: Some(&[
        PropertyArg::Literal("-U"),
        PropertyArg::Literal("random"),
        PropertyArg::Device,
    ]),
};
const XFS_UUID_WRITE: UuidWrite = UuidWrite {
    program: Program::XfsAdmin,
    explicit: Some(&[
        PropertyArg::Literal("-U"),
        PropertyArg::Value,
        PropertyArg::Device,
    ]),
    generated: Some(&[
        PropertyArg::Literal("-U"),
        PropertyArg::Literal("generate"),
        PropertyArg::Device,
    ]),
};
const BTRFS_UUID_WRITE: UuidWrite = UuidWrite {
    program: Program::Btrfstune,
    explicit: Some(&[
        PropertyArg::Literal("-f"),
        PropertyArg::Literal("-U"),
        PropertyArg::Value,
        PropertyArg::Device,
    ]),
    generated: Some(&[
        PropertyArg::Literal("-f"),
        PropertyArg::Literal("-u"),
        PropertyArg::Device,
    ]),
};
const SWAP_UUID_WRITE: UuidWrite = UuidWrite {
    program: Program::Swaplabel,
    explicit: Some(&[
        PropertyArg::Literal("-U"),
        PropertyArg::Value,
        PropertyArg::Device,
    ]),
    generated: None,
};
const NTFS_UUID_WRITE: UuidWrite = UuidWrite {
    program: Program::Ntfslabel,
    explicit: None,
    generated: Some(&[PropertyArg::Literal("--new-serial"), PropertyArg::Device]),
};

const EXT_UUID_READ: UuidRead = UuidRead {
    program: Program::Tune2fs,
    args: &[PropertyArg::Literal("-l"), PropertyArg::Device],
    parse: UuidParse::Labelled("Filesystem UUID:"),
};
const XFS_UUID_READ: UuidRead = UuidRead {
    program: Program::XfsAdmin,
    args: &[PropertyArg::Literal("-u"), PropertyArg::Device],
    parse: UuidParse::Labelled("UUID ="),
};
const BTRFS_UUID_READ: UuidRead = UuidRead {
    program: Program::Btrfs,
    args: &[
        PropertyArg::Literal("filesystem"),
        PropertyArg::Literal("show"),
        PropertyArg::Device,
    ],
    parse: UuidParse::AfterUuidField,
};
const NTFS_UUID_READ: UuidRead = UuidRead {
    program: Program::Ntfslabel,
    args: &[PropertyArg::Literal("-v"), PropertyArg::Device],
    parse: UuidParse::NtfsSerial,
};
const SWAP_UUID_READ: UuidRead = UuidRead {
    program: Program::Swaplabel,
    args: &[PropertyArg::Device],
    parse: UuidParse::Labelled("UUID:"),
};

const READ_ONLY: &str = "read-only identification; this build does not modify this filesystem";
const LUKS_GROW: &str = "LUKS container — open it, grow the inner filesystem on the mapped device, then grow the partition (cryptsetup)";
const LUKS_SHRINK: &str = "LUKS container — shrink the inner filesystem on the mapped device and resize the LUKS header first (cryptsetup)";
const LUKS_MKFS: &str = "LUKS containers are created with cryptsetup, not mkfs";
const BITLOCKER: &str = "BitLocker volume — resize it with Windows tools (manage-bde) or dislocker";
const BITLOCKER_MKFS: &str = "BitLocker volumes are created by Windows, not mkfs";
const UNRECOGNIZED: &str =
    "filesystem type unrecognized — acting on it without identifying it would corrupt data";
const NO_ATTRS: &str = "this content has no filesystem attributes";
const NO_CHECK: &str = "no consistency check is wired for this content";
const LVM_MKFS: &str = "LVM2 PVs are created with pvcreate, not mkfs";

/// 一类内容的档案。匹配穷尽，新增 [`ContentKind`] 分量必须在此给出结论。
pub const fn profile(kind: ContentKind) -> Profile {
    match kind {
        ContentKind::Filesystem(FsKind::Ext) => Profile {
            grow: Support::Tools(EXT_GROW),
            shrink: Support::Tools(EXT_SHRINK),
            attrs: Support::Tools(EXT_ATTRS),
            check: Support::Tools(EXT_CHECK),
            mkfs: Support::Tools(EXT_MKFS),
            mount: MountNeed::Never,
            shrink_floor: EXT_SHRINK_FLOOR,
            label_readback: EXT_LABEL_READ,
            type_readback: CONTENT_TYPE_READ,
            size_readback: EXT_SIZE_READ,
            label_write: Some(EXT_LABEL_WRITE),
            uuid_write: Some(EXT_UUID_WRITE),
            uuid_read: Some(EXT_UUID_READ),
            move_repair: MoveRepair::None,
            shrink_occupancy: ShrinkPrecondition::None,
            check_output: CheckGrammar::E2fsck,
        },
        ContentKind::Filesystem(FsKind::Xfs) => Profile {
            grow: Support::Tools(XFS_GROW),
            shrink: Support::Unsupported(
                "xfs cannot shrink; rebuild the filesystem at the smaller size instead",
            ),
            attrs: Support::Tools(XFS_ATTRS),
            check: Support::Tools(XFS_CHECK),
            mkfs: Support::Tools(XFS_MKFS),
            mount: MountNeed::Grow,
            shrink_floor: ShrinkFloor::Direct,
            label_readback: XFS_LABEL_READ,
            type_readback: CONTENT_TYPE_READ,
            size_readback: XFS_SIZE_READ,
            label_write: Some(XFS_LABEL_WRITE),
            uuid_write: Some(XFS_UUID_WRITE),
            uuid_read: Some(XFS_UUID_READ),
            move_repair: MoveRepair::None,
            shrink_occupancy: ShrinkPrecondition::None,
            check_output: CheckGrammar::XfsRepair,
        },
        ContentKind::Filesystem(FsKind::Btrfs) => Profile {
            grow: Support::Tools(BTRFS_GROW),
            shrink: Support::Tools(BTRFS_SHRINK),
            attrs: Support::Tools(BTRFS_ATTRS),
            check: Support::Tools(BTRFS_CHECK),
            mkfs: Support::Tools(BTRFS_MKFS),
            mount: MountNeed::GrowAndShrink,
            shrink_floor: BTRFS_SHRINK_FLOOR,
            label_readback: BTRFS_LABEL_READ,
            type_readback: CONTENT_TYPE_READ,
            size_readback: BTRFS_SIZE_READ,
            label_write: Some(BTRFS_LABEL_WRITE),
            uuid_write: Some(BTRFS_UUID_WRITE),
            uuid_read: Some(BTRFS_UUID_READ),
            move_repair: MoveRepair::None,
            shrink_occupancy: ShrinkPrecondition::IdleOnly,
            check_output: CheckGrammar::BtrfsCheck,
        },
        ContentKind::Filesystem(FsKind::F2fs) => Profile {
            grow: Support::Tools(F2FS_GROW),
            shrink: Support::Unsupported("f2fs shrink is not wired to a tool"),
            attrs: Support::Unsupported("f2fs attributes are not wired to a tool"),
            check: Support::Unsupported("the f2fs checker has no read-only mode"),
            mkfs: Support::Tools(F2FS_MKFS),
            mount: MountNeed::Never,
            shrink_floor: ShrinkFloor::Direct,
            label_readback: LabelReadback::Unverified(
                "f2fs labels are not wired to a read-back tool",
            ),
            type_readback: CONTENT_TYPE_READ,
            size_readback: F2FS_SIZE_READ,
            label_write: None,
            uuid_write: None,
            uuid_read: None,
            move_repair: MoveRepair::None,
            shrink_occupancy: ShrinkPrecondition::None,
            check_output: CheckGrammar::None,
        },
        ContentKind::Filesystem(FsKind::Ntfs) => Profile {
            grow: Support::Tools(NTFS_GROW),
            shrink: Support::Tools(NTFS_SHRINK),
            attrs: Support::Tools(NTFS_ATTRS),
            check: Support::Tools(NTFS_CHECK),
            mkfs: Support::Tools(NTFS_MKFS),
            mount: MountNeed::Never,
            shrink_floor: NTFS_SHRINK_FLOOR,
            label_readback: NTFS_LABEL_READ,
            type_readback: CONTENT_TYPE_READ,
            size_readback: NTFS_SIZE_READ,
            label_write: Some(NTFS_LABEL_WRITE),
            uuid_write: Some(NTFS_UUID_WRITE),
            uuid_read: Some(NTFS_UUID_READ),
            move_repair: MoveRepair::NtfsHiddenSectors,
            shrink_occupancy: ShrinkPrecondition::None,
            check_output: CheckGrammar::NtfsFix,
        },
        ContentKind::Filesystem(FsKind::Vfat) => Profile {
            grow: Support::Unsupported(
                "the FAT resizer crashes on a partition device view; vfat grow is not offered",
            ),
            shrink: Support::Unsupported("vfat shrink is not wired to a tool"),
            attrs: Support::Tools(VFAT_ATTRS),
            check: Support::Tools(VFAT_CHECK),
            mkfs: Support::Tools(VFAT_MKFS),
            mount: MountNeed::Never,
            shrink_floor: ShrinkFloor::Direct,
            label_readback: VFAT_LABEL_READ,
            type_readback: CONTENT_TYPE_READ,
            size_readback: NO_SIZE_READ,
            label_write: Some(VFAT_LABEL_WRITE),
            uuid_write: None,
            uuid_read: None,
            move_repair: MoveRepair::None,
            shrink_occupancy: ShrinkPrecondition::None,
            check_output: CheckGrammar::FsckVfat,
        },
        ContentKind::Filesystem(FsKind::Exfat) => Profile {
            grow: Support::Unsupported("exfat grow is not wired to a tool"),
            shrink: Support::Unsupported("exfat shrink is not wired to a tool"),
            attrs: Support::Tools(EXFAT_ATTRS),
            check: Support::Tools(EXFAT_CHECK),
            mkfs: Support::Tools(EXFAT_MKFS),
            mount: MountNeed::Never,
            shrink_floor: ShrinkFloor::Direct,
            label_readback: EXFAT_LABEL_READ,
            type_readback: CONTENT_TYPE_READ,
            size_readback: NO_SIZE_READ,
            label_write: Some(EXFAT_LABEL_WRITE),
            uuid_write: None,
            uuid_read: None,
            move_repair: MoveRepair::None,
            shrink_occupancy: ShrinkPrecondition::None,
            check_output: CheckGrammar::FsckExfat,
        },
        ContentKind::Filesystem(
            FsKind::Squashfs
            | FsKind::Erofs
            | FsKind::HfsPlus
            | FsKind::Apfs
            | FsKind::Bcachefs
            | FsKind::Jfs
            | FsKind::Reiserfs
            | FsKind::Udf,
        ) => Profile {
            grow: Support::Unsupported(READ_ONLY),
            shrink: Support::Unsupported(READ_ONLY),
            attrs: Support::Unsupported(READ_ONLY),
            check: Support::Unsupported(READ_ONLY),
            mkfs: Support::Unsupported(READ_ONLY),
            mount: MountNeed::Never,
            shrink_floor: ShrinkFloor::Direct,
            label_readback: LabelReadback::Unverified(READ_ONLY),
            type_readback: CONTENT_TYPE_READ,
            size_readback: NO_SIZE_READ,
            label_write: None,
            uuid_write: None,
            uuid_read: None,
            move_repair: MoveRepair::None,
            shrink_occupancy: ShrinkPrecondition::None,
            check_output: CheckGrammar::None,
        },
        ContentKind::Swap => Profile {
            grow: Support::Tools(SWAP_REBUILD),
            shrink: Support::Unsupported("swap 区域没有原地收缩；按目标尺寸重建"),
            attrs: Support::Tools(SWAP_ATTRS),
            check: Support::Unsupported("swap has no filesystem check"),
            mkfs: Support::Tools(SWAP_REBUILD),
            mount: MountNeed::Never,
            shrink_floor: ShrinkFloor::Direct,
            label_readback: SWAP_LABEL_READ,
            type_readback: CONTENT_TYPE_READ,
            size_readback: NO_SIZE_READ,
            label_write: Some(SWAP_LABEL_WRITE),
            uuid_write: Some(SWAP_UUID_WRITE),
            uuid_read: Some(SWAP_UUID_READ),
            move_repair: MoveRepair::None,
            shrink_occupancy: ShrinkPrecondition::None,
            check_output: CheckGrammar::None,
        },
        ContentKind::Lvm2Pv => Profile {
            grow: Support::NotApplicable,
            shrink: Support::Tools(LVM_SHRINK),
            attrs: Support::Unsupported(NO_ATTRS),
            check: Support::Unsupported("LVM2 PV metadata is checked with pvck, not fsck"),
            mkfs: Support::Unsupported(LVM_MKFS),
            mount: MountNeed::Never,
            shrink_floor: ShrinkFloor::Direct,
            label_readback: LabelReadback::Unverified(NO_ATTRS),
            type_readback: CONTENT_TYPE_READ,
            size_readback: NO_SIZE_READ,
            label_write: None,
            uuid_write: None,
            uuid_read: None,
            move_repair: MoveRepair::None,
            shrink_occupancy: ShrinkPrecondition::None,
            check_output: CheckGrammar::None,
        },
        ContentKind::Luks => Profile {
            grow: Support::Unsupported(LUKS_GROW),
            shrink: Support::Unsupported(LUKS_SHRINK),
            attrs: Support::Unsupported(NO_ATTRS),
            check: Support::Unsupported(NO_CHECK),
            mkfs: Support::Unsupported(LUKS_MKFS),
            mount: MountNeed::Never,
            shrink_floor: ShrinkFloor::Direct,
            label_readback: LabelReadback::Unverified(NO_ATTRS),
            type_readback: CONTENT_TYPE_READ,
            size_readback: NO_SIZE_READ,
            label_write: None,
            uuid_write: None,
            uuid_read: None,
            move_repair: MoveRepair::None,
            shrink_occupancy: ShrinkPrecondition::None,
            check_output: CheckGrammar::None,
        },
        ContentKind::BitLocker => Profile {
            grow: Support::Unsupported(BITLOCKER),
            shrink: Support::Unsupported(BITLOCKER),
            attrs: Support::Unsupported(NO_ATTRS),
            check: Support::Unsupported(NO_CHECK),
            mkfs: Support::Unsupported(BITLOCKER_MKFS),
            mount: MountNeed::Never,
            shrink_floor: ShrinkFloor::Direct,
            label_readback: LabelReadback::Unverified(NO_ATTRS),
            type_readback: CONTENT_TYPE_READ,
            size_readback: NO_SIZE_READ,
            label_write: None,
            uuid_write: None,
            uuid_read: None,
            move_repair: MoveRepair::None,
            shrink_occupancy: ShrinkPrecondition::None,
            check_output: CheckGrammar::None,
        },
        ContentKind::Unknown => Profile {
            grow: Support::Unsupported(UNRECOGNIZED),
            shrink: Support::Unsupported(UNRECOGNIZED),
            attrs: Support::Unsupported(UNRECOGNIZED),
            check: Support::Unsupported(UNRECOGNIZED),
            mkfs: Support::Unsupported(UNRECOGNIZED),
            mount: MountNeed::Never,
            shrink_floor: ShrinkFloor::Direct,
            label_readback: LabelReadback::Unverified(UNRECOGNIZED),
            type_readback: CONTENT_TYPE_READ,
            size_readback: NO_SIZE_READ,
            label_write: None,
            uuid_write: None,
            uuid_read: None,
            move_repair: MoveRepair::None,
            shrink_occupancy: ShrinkPrecondition::None,
            check_output: CheckGrammar::None,
        },
    }
}

/// 一类内容的在线扩容方式。匹配穷尽，新增 [`ContentKind`] 分量必须在此给出结论。
pub const fn online_grow(kind: ContentKind) -> OnlineGrow {
    match kind {
        ContentKind::Filesystem(FsKind::Ext) => OnlineGrow::Device(EXT_ONLINE_GROW),
        ContentKind::Filesystem(FsKind::Xfs) => OnlineGrow::MountPoint(XFS_ONLINE_GROW),
        ContentKind::Filesystem(FsKind::Btrfs) => OnlineGrow::MountPoint(BTRFS_ONLINE_GROW),
        ContentKind::Filesystem(
            FsKind::Squashfs
            | FsKind::Erofs
            | FsKind::F2fs
            | FsKind::Exfat
            | FsKind::Vfat
            | FsKind::Ntfs
            | FsKind::HfsPlus
            | FsKind::Apfs
            | FsKind::Bcachefs
            | FsKind::Jfs
            | FsKind::Reiserfs
            | FsKind::Udf,
        ) => OnlineGrow::Unsupported(
            "this filesystem has no online grow tool; unmount and grow it through a target form",
        ),
        ContentKind::Swap => {
            OnlineGrow::Unsupported("swap has no online grow; rebuild it at the target size")
        }
        ContentKind::Lvm2Pv => OnlineGrow::Unsupported(
            "LVM2 PVs are grown by the physical-volume path, not by a mounted-filesystem resize",
        ),
        ContentKind::Luks => OnlineGrow::Unsupported(LUKS_GROW),
        ContentKind::BitLocker => OnlineGrow::Unsupported(BITLOCKER),
        ContentKind::Unknown => OnlineGrow::Unsupported(UNRECOGNIZED),
    }
}

/// 一类内容的在线收缩步骤；`None` 表示该内容不能在已挂载状态收缩。
/// 匹配穷尽，新增 [`ContentKind`] 分量必须在此给出结论。
pub const fn online_shrink(kind: ContentKind) -> Option<Step> {
    match kind {
        ContentKind::Filesystem(FsKind::Btrfs) => Some(BTRFS_ONLINE_SHRINK),
        ContentKind::Filesystem(_)
        | ContentKind::Swap
        | ContentKind::Lvm2Pv
        | ContentKind::Luks
        | ContentKind::BitLocker
        | ContentKind::Unknown => None,
    }
}

#[cfg(test)]
mod tests {
    use super::super::profile::filesystem_from_type_token;
    use super::*;

    fn steps(kind: ContentKind, verb: Verb) -> Option<&'static [Step]> {
        profile(kind).support(verb).steps()
    }

    #[test]
    fn every_content_kind_has_a_complete_row() {
        assert_eq!(ContentKind::ALL.len(), 20);
        for kind in ContentKind::ALL {
            let row = profile(kind);
            // 五列能力都是合法形态；穷尽匹配保证没有缺席格。
            let all = [row.grow, row.shrink, row.attrs, row.check, row.mkfs];
            assert_eq!(all.len(), 5);
        }
    }

    #[test]
    fn ext_resize_runs_check_then_resize_and_probes_afterwards() {
        assert_eq!(
            steps(ContentKind::Filesystem(FsKind::Ext), Verb::Grow),
            Some(EXT_GROW)
        );
        assert_eq!(
            steps(ContentKind::Filesystem(FsKind::Ext), Verb::Shrink),
            Some(EXT_SHRINK)
        );
        assert_eq!(EXT_GROW[0].program, Program::E2fsck);
        assert_eq!(EXT_GROW[1].program, Program::Resize2fs);
        assert_eq!(EXT_SHRINK[1].program, Program::Resize2fs);
        // 尺寸核对是写后探针，不是写类序列的一步。
        assert_eq!(
            profile(ContentKind::Filesystem(FsKind::Ext))
                .size_readback
                .probe()
                .map(|(program, _, _, _)| program),
            Some(Program::Dumpe2fs)
        );
    }

    /// 扩与缩只在目标操作数上不同：Ext 收缩多一个扇区参数，扫描/检查步骤共用。
    #[test]
    fn ext_grow_and_shrink_differ_in_the_target_argument() {
        assert_eq!(EXT_GROW[0], EXT_SHRINK[0]);
        assert_eq!(EXT_GROW[1].args, ArgSpec::Template(&[Arg::Device]));
        assert_eq!(
            EXT_SHRINK[1].args,
            ArgSpec::Template(&[Arg::Device, Arg::Sectors])
        );
    }

    #[test]
    fn xfs_grows_mounted_and_never_shrinks() {
        let row = profile(ContentKind::Filesystem(FsKind::Xfs));
        assert_eq!(row.mount, MountNeed::Grow);
        assert_eq!(row.grow, Support::Tools(XFS_GROW));
        assert!(!row.shrink.is_supported());
    }

    #[test]
    fn btrfs_shrinks_and_mounts_both_ways() {
        let row = profile(ContentKind::Filesystem(FsKind::Btrfs));
        assert_eq!(row.mount, MountNeed::GrowAndShrink);
        assert_eq!(row.shrink, Support::Tools(BTRFS_SHRINK));
        assert_eq!(row.shrink_floor, BTRFS_SHRINK_FLOOR);
    }

    #[test]
    fn lvm_shrink_proves_extents_before_resizing() {
        assert_eq!(steps(ContentKind::Lvm2Pv, Verb::Shrink), Some(LVM_SHRINK));
        assert_eq!(LVM_SHRINK[0].program, Program::Pvs);
        assert_eq!(LVM_SHRINK[1].program, Program::Vgs);
        assert_eq!(LVM_SHRINK[2].program, Program::Pvresize);
        assert_eq!(profile(ContentKind::Lvm2Pv).grow, Support::NotApplicable);
    }

    #[test]
    fn swap_is_rebuilt_rather_than_resized_in_place() {
        let row = profile(ContentKind::Swap);
        assert_eq!(row.grow, Support::Tools(SWAP_REBUILD));
        assert_eq!(row.mkfs, Support::Tools(SWAP_REBUILD));
        assert!(!row.shrink.is_supported());
    }

    #[test]
    fn read_only_families_are_rejected_everywhere() {
        for kind in [
            FsKind::Squashfs,
            FsKind::Erofs,
            FsKind::HfsPlus,
            FsKind::Apfs,
            FsKind::Bcachefs,
            FsKind::Jfs,
            FsKind::Reiserfs,
            FsKind::Udf,
        ] {
            let row = profile(ContentKind::Filesystem(kind));
            for verb in [
                Verb::Grow,
                Verb::Shrink,
                Verb::Attrs,
                Verb::Check,
                Verb::Mkfs,
            ] {
                assert!(
                    !row.support(verb).is_supported(),
                    "{} {verb:?}",
                    kind.as_str()
                );
            }
        }
    }

    #[test]
    fn unknown_and_encryption_layers_are_rejected() {
        for kind in [
            ContentKind::Luks,
            ContentKind::BitLocker,
            ContentKind::Unknown,
        ] {
            let row = profile(kind);
            for verb in [
                Verb::Grow,
                Verb::Shrink,
                Verb::Attrs,
                Verb::Check,
                Verb::Mkfs,
            ] {
                assert!(!row.support(verb).is_supported(), "{kind:?} {verb:?}");
            }
        }
    }

    #[test]
    fn mkfs_invocations_follow_the_family() {
        assert_eq!(
            mkfs_invocation(MkfsKind::Ext4, None),
            Some((Program::Mke2fs, vec!["-t".to_owned(), "ext4".to_owned()]))
        );
        assert_eq!(
            mkfs_invocation(MkfsKind::Xfs, None),
            Some((Program::MkfsXfs, vec!["-f".to_owned()]))
        );
        assert_eq!(
            mkfs_invocation(MkfsKind::Btrfs, None),
            Some((Program::MkfsBtrfs, vec!["-f".to_owned()]))
        );
        assert_eq!(
            mkfs_invocation(MkfsKind::F2fs, Some("data")),
            Some((
                Program::MkfsF2fs,
                vec!["-f".to_owned(), "-l".to_owned(), "data".to_owned()]
            ))
        );
        assert_eq!(
            mkfs_invocation(MkfsKind::Vfat, Some("BOOT")),
            Some((Program::MkfsVfat, vec!["-n".to_owned(), "BOOT".to_owned()]))
        );
    }

    #[test]
    fn lvm_mkfs_has_no_tool() {
        assert!(mkfs_invocation(MkfsKind::Lvm2Pv, None).is_none());
    }

    #[test]
    fn only_the_mountable_families_grow_online() {
        assert_eq!(
            online_grow(ContentKind::Filesystem(FsKind::Ext)).program(),
            Some(Program::Resize2fs)
        );
        assert_eq!(
            online_grow(ContentKind::Filesystem(FsKind::Xfs)).program(),
            Some(Program::XfsGrowfs)
        );
        assert_eq!(
            online_grow(ContentKind::Filesystem(FsKind::Btrfs)).program(),
            Some(Program::Btrfs)
        );
        assert_eq!(
            online_grow(ContentKind::Filesystem(FsKind::Ext)).step(),
            Some(EXT_ONLINE_GROW)
        );
        assert_eq!(
            online_grow(ContentKind::Filesystem(FsKind::Btrfs)).step(),
            Some(BTRFS_ONLINE_GROW)
        );
        for kind in [
            ContentKind::Filesystem(FsKind::Ntfs),
            ContentKind::Swap,
            ContentKind::Unknown,
        ] {
            assert!(online_grow(kind).program().is_none(), "{kind:?}");
        }
    }

    #[test]
    fn every_referenced_program_is_registered() {
        for kind in ContentKind::ALL {
            let row = profile(kind);
            for verb in [
                Verb::Grow,
                Verb::Shrink,
                Verb::Attrs,
                Verb::Check,
                Verb::Mkfs,
            ] {
                if let Some(steps) = row.support(verb).steps() {
                    for step in steps {
                        assert!(
                            Program::ALL.contains(&step.program),
                            "{:?} referenced by {kind:?} {verb:?} is not registered",
                            step.program
                        );
                    }
                }
            }
            if let Some((program, _, _)) = row.label_readback.verified() {
                assert!(
                    Program::ALL.contains(&program),
                    "{program:?} label read-back by {kind:?} is not registered"
                );
            }
            if let Some((program, _, _, _)) = row.size_readback.probe() {
                assert!(
                    Program::ALL.contains(&program),
                    "{program:?} size read-back by {kind:?} is not registered"
                );
            }
        }
    }

    #[test]
    fn every_label_write_family_has_a_verified_readback() {
        for kind in ContentKind::ALL {
            let row = profile(kind);
            if row.support(Verb::Attrs).steps().is_some() {
                let Some((program, flags, parse)) = row.label_readback.verified() else {
                    panic!("{kind:?} writes a label but registers no read-back");
                };
                // 回读程序与写标签程序同族同身份；旗标与解析策略随档案登记。
                assert!(flags.is_empty() || !flags[0].is_empty());
                match parse {
                    LabelParse::ExtVolumeName
                    | LabelParse::XfsLabelLine
                    | LabelParse::BtrfsLabelLine
                    | LabelParse::RawLine
                    | LabelParse::ExfatLabelLine
                    | LabelParse::SwapLabelLine => {}
                }
                assert!(Program::ALL.contains(&program));
            } else {
                assert!(
                    row.label_readback.verified().is_none(),
                    "{kind:?} 不写标签却登记了回读出口"
                );
            }
        }
    }

    /// 可扩或可缩的族必须表态尺寸回读：要么有探针，要么明确“以退出码为结果”。
    #[test]
    fn every_resizable_family_registers_a_size_readback() {
        for kind in ContentKind::ALL {
            let row = profile(kind);
            let resizable = row.support(Verb::Grow).steps().is_some()
                || row.support(Verb::Shrink).steps().is_some();
            if resizable {
                assert!(
                    row.size_readback.is_probe() || row.size_readback.reason().is_some(),
                    "{kind:?} 可扩缩却没有尺寸回读结论"
                );
            }
        }
    }

    #[test]
    fn target_operands_are_never_parsed_as_tool_options() {
        let step = EXT_GROW[1];
        let args = step
            .expand(Some("-disk.img"), None, 0)
            .expect("参数模板可展开")
            .expect("模板步骤产出参数");
        assert_ne!(args[0], "-disk.img", "目标不得以选项形态交给工具");
        assert_eq!(args[0], "./-disk.img");
        assert!(
            step.expand(Some("bad\npath"), None, 0).is_err(),
            "目标里的控制字符必须拒绝"
        );
        let mount_step = XFS_ONLINE_GROW;
        let args = mount_step
            .expand(None, Some("-mnt"), 0)
            .expect("参数模板可展开")
            .expect("模板步骤产出参数");
        assert_eq!(args[0], "./-mnt");
    }

    #[test]
    fn size_arguments_require_exact_tool_units() {
        let sectors = Step::caller(Program::Resize2fs);
        assert_eq!(sectors.expand(Some("dev"), None, 1024), Ok(None));
        let step = EXT_SHRINK[1];
        assert_eq!(
            step.expand(Some("dev"), None, 1024),
            Ok(Some(vec!["dev".to_owned(), "2s".to_owned()]))
        );
        assert_eq!(
            step.expand(Some("dev"), None, 1023),
            Err(ExpandError::Arithmetic(ArithmeticError::UnalignedBytes {
                bytes: 1023,
                unit: 512
            }))
        );
        assert_eq!(
            BTRFS_ONLINE_SHRINK.expand(Some("dev"), Some("/mnt"), 231_936),
            Ok(Some(vec![
                "filesystem".to_owned(),
                "resize".to_owned(),
                "231936".to_owned(),
                "/mnt".to_owned()
            ]))
        );
        assert_eq!(
            Arg::Kilobytes.render_size(4095),
            Err(ArithmeticError::UnalignedBytes {
                bytes: 4095,
                unit: 1024
            })
        );
    }

    #[test]
    fn size_readback_descriptors_match_the_family_contract() {
        assert_eq!(
            profile(ContentKind::Filesystem(FsKind::Ext)).size_readback,
            SizeReadback::Probe {
                program: Program::Dumpe2fs,
                flags: &["-h"],
                parse: SizeParse::ExtGeometry,
                target: ProbeTarget::Device,
            }
        );
        assert_eq!(
            profile(ContentKind::Filesystem(FsKind::Xfs)).size_readback,
            SizeReadback::Probe {
                program: Program::XfsGrowfs,
                flags: &["-n"],
                parse: SizeParse::XfsDataGeometry,
                target: ProbeTarget::MountPoint,
            }
        );
        assert_eq!(
            profile(ContentKind::Filesystem(FsKind::F2fs)).size_readback,
            F2FS_SIZE_READ
        );
        assert!(
            profile(ContentKind::Lvm2Pv)
                .size_readback
                .reason()
                .is_some()
        );
    }

    #[test]
    fn label_readback_descriptors_match_the_family_contract() {
        let ext = profile(ContentKind::Filesystem(FsKind::Ext)).label_readback;
        assert_eq!(
            ext,
            LabelReadback::Verified {
                program: Program::Tune2fs,
                flags: &["-l"],
                parse: LabelParse::ExtVolumeName,
            }
        );
        let swap = profile(ContentKind::Swap).label_readback;
        assert_eq!(
            swap,
            LabelReadback::Verified {
                program: Program::Swaplabel,
                flags: &[],
                parse: LabelParse::SwapLabelLine,
            }
        );
        let vfat = profile(ContentKind::Filesystem(FsKind::Vfat)).label_readback;
        assert_eq!(
            vfat,
            LabelReadback::Verified {
                program: Program::Fatlabel,
                flags: &[],
                parse: LabelParse::RawLine,
            }
        );
        assert!(profile(ContentKind::Luks).label_readback.reason().is_some());
    }

    #[test]
    fn every_content_kind_registers_the_blkid_type_probe() {
        for content in ContentKind::ALL.into_iter().chain([ContentKind::Unknown]) {
            let readback = profile(content).type_readback;
            assert_eq!(
                readback.verified(),
                Some((
                    Program::Blkid,
                    &["-p", "-o", "value", "-s", "TYPE", "--"][..]
                )),
                "{} 缺少内容类型回读探针",
                content.as_str()
            );
        }
        let (program, args) = CONTENT_TYPE_READ
            .expand("/dev/loop0")
            .expect("合法设备可展开")
            .expect("探针已登记");
        assert_eq!(program, Program::Blkid);
        assert_eq!(
            args,
            vec!["-p", "-o", "value", "-s", "TYPE", "--", "/dev/loop0"]
        );
        let (_, args) = CONTENT_TYPE_READ
            .expand("-evil")
            .expect("前导短横线应加前缀渲染")
            .expect("探针已登记");
        assert_eq!(args.last().map(String::as_str), Some("./-evil"));
        assert!(CONTENT_TYPE_READ.expand("").is_err());
    }

    #[test]
    fn every_mkfs_kind_has_a_read_back_type_token_that_matches_its_content() {
        for kind in [
            MkfsKind::Ext2,
            MkfsKind::Ext3,
            MkfsKind::Ext4,
            MkfsKind::Xfs,
            MkfsKind::Btrfs,
            MkfsKind::F2fs,
            MkfsKind::Vfat,
            MkfsKind::Exfat,
            MkfsKind::Ntfs,
            MkfsKind::Swap,
            MkfsKind::Lvm2Pv,
        ] {
            let token = kind.type_token();
            assert!(!token.is_empty());
            let profile = profile(kind.content());
            assert!(
                profile.type_readback.verified().is_some(),
                "{} 的建卷缺少内容类型回读",
                kind.as_str()
            );
            match kind.content().filesystem() {
                Some(family) => {
                    assert_eq!(
                        filesystem_from_type_token(token),
                        Some(family),
                        "{} 的写后类型标识不能被同一族识别表解析",
                        kind.as_str()
                    );
                }
                None => assert!(filesystem_from_type_token(token).is_none()),
            }
        }
        for (kind, token) in [
            (MkfsKind::Ext2, "ext2"),
            (MkfsKind::Ext3, "ext3"),
            (MkfsKind::Ext4, "ext4"),
            (MkfsKind::Xfs, "xfs"),
            (MkfsKind::Btrfs, "btrfs"),
            (MkfsKind::F2fs, "f2fs"),
            (MkfsKind::Vfat, "vfat"),
            (MkfsKind::Exfat, "exfat"),
            (MkfsKind::Ntfs, "ntfs"),
            (MkfsKind::Swap, "swap"),
            (MkfsKind::Lvm2Pv, "LVM2_member"),
        ] {
            assert_eq!(kind.type_token(), token);
        }
    }

    #[test]
    fn mkfs_programs_include_the_content_type_probe() {
        for kind in [
            MkfsKind::Ext2,
            MkfsKind::Ext3,
            MkfsKind::Ext4,
            MkfsKind::Xfs,
            MkfsKind::Btrfs,
            MkfsKind::F2fs,
            MkfsKind::Vfat,
            MkfsKind::Exfat,
            MkfsKind::Ntfs,
            MkfsKind::Swap,
            MkfsKind::Lvm2Pv,
        ] {
            assert!(
                mkfs_programs(kind, false).contains(&Program::Blkid),
                "{} 的建卷预检缺少内容类型回读程序",
                kind.as_str()
            );
            assert!(mkfs_programs(kind, true).contains(&Program::Blkid));
            match profile(kind.content()).label_readback.verified() {
                Some((reader, _, _)) => {
                    assert!(mkfs_programs(kind, true).contains(&reader));
                    assert!(!mkfs_programs(kind, false).contains(&reader));
                    let labeled = mkfs_programs(kind, true);
                    assert_eq!(
                        labeled.iter().filter(|program| **program == reader).count(),
                        1,
                        "label read-back program must be deduplicated"
                    );
                }
                None => {
                    assert_eq!(mkfs_programs(kind, true), mkfs_programs(kind, false));
                }
            }
        }
        assert!(lvm_grow_chain_programs(true).contains(&Program::Blkid));
        assert!(!lvm_grow_chain_programs(false).contains(&Program::Blkid));
        assert!(lvm_observation_programs(true, false).contains(&Program::Blkid));
        assert!(lvm_observation_programs(true, true).contains(&Program::Blkid));
    }

    #[test]
    fn check_exit_contracts_follow_the_registered_tool_semantics() {
        use CheckExitClass::{Clean, Problems, Refused, Unknown};
        assert_eq!(CheckExitContract::E2fsckBits.class(0), Clean);
        for code in [1, 2, 3, 4, 5, 6, 7] {
            assert_eq!(CheckExitContract::E2fsckBits.class(code), Problems);
        }
        assert_eq!(CheckExitContract::E2fsckBits.class(16), Refused);
        for code in [8, 32, 128] {
            assert_eq!(CheckExitContract::E2fsckBits.class(code), Unknown);
        }
        assert_eq!(CheckExitContract::FsckFat.class(0), Clean);
        assert_eq!(CheckExitContract::FsckFat.class(1), Problems);
        assert_eq!(CheckExitContract::FsckFat.class(2), Refused);
        assert_eq!(CheckExitContract::FsckFat.class(3), Unknown);
        assert_eq!(CheckExitContract::XfsRepairNoModify.class(0), Clean);
        assert_eq!(CheckExitContract::XfsRepairNoModify.class(1), Unknown);
        assert_eq!(CheckExitContract::XfsRepairNoModify.class(2), Refused);
        assert_eq!(CheckExitContract::ZeroClean.class(0), Clean);
        assert_eq!(CheckExitContract::ZeroClean.class(1), Unknown);
        assert_eq!(CheckExitContract::OutputOnly.class(0), Unknown);
        assert_eq!(CheckExitContract::OutputOnly.class(1), Unknown);
    }

    #[test]
    fn check_rules_never_use_progress_words_as_clean_terms() {
        for grammar in [
            CheckGrammar::E2fsck,
            CheckGrammar::XfsRepair,
            CheckGrammar::BtrfsCheck,
            CheckGrammar::NtfsFix,
            CheckGrammar::FsckVfat,
            CheckGrammar::FsckExfat,
        ] {
            let rules = check_rules(grammar);
            assert!(!rules.negations.is_empty(), "{grammar:?}");
            assert!(!rules.problems.is_empty(), "{grammar:?}");
            for forbidden in ["pass ", "checking", "phase ", "done", "found "] {
                assert!(
                    rules
                        .clean_final
                        .iter()
                        .all(|group| group.iter().all(|marker| *marker != forbidden)),
                    "{grammar:?} 把进度词 {forbidden:?} 当成干净终态"
                );
            }
            if grammar == CheckGrammar::NtfsFix {
                assert!(
                    !rules.clean_final.is_empty(),
                    "没有退出码契约的检查器必须有明确终态语法"
                );
            }
        }
        let none = check_rules(CheckGrammar::None);
        assert!(none.clean_final.is_empty());
        assert!(none.problems.is_empty());
        assert!(none.negations.is_empty());
    }
}
