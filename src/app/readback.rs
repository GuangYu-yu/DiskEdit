//! 内容类型回读：用档案登记的类型探针从目标读出单一类型标识。
//!
//! 程序、固定旗标与读取方式都来自纯核档案；本模块只展开命令、运行探针并
//! 要求输出是唯一的类型标识，不归并或猜测未知取值。

use std::fmt;
use std::path::Path;

use crate::platform::{TOOL_DEADLINE, ToolRunner};
use diskedit_core::fs::{OperandError, Program, TypeReadback, path_operand};

/// 一次内容类型回读失败的原因。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReadbackError {
    /// 档案没有登记该内容的类型回读探针。
    NoProbe(&'static str),
    /// 目标路径或探针操作数不能安全地作为参数使用。
    Operand(String),
    /// 探针程序在当前平台不可用。
    ToolMissing { program: Program, name: String },
    /// 探针运行失败或输出不是单一类型标识。
    Failed(String),
}

impl fmt::Display for ReadbackError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoProbe(reason) => write!(
                formatter,
                "no content-type read-back probe is registered: {reason}"
            ),
            Self::Operand(reason) => write!(formatter, "{reason}"),
            Self::ToolMissing { name, .. } => {
                write!(
                    formatter,
                    "{name} is not available to read back the content type"
                )
            }
            Self::Failed(reason) => write!(formatter, "{reason}"),
        }
    }
}

impl std::error::Error for ReadbackError {}

/// 准备一次类型回读命令：登记的程序、固定旗标与经校验的目标设备。
pub fn prepare(
    readback: TypeReadback,
    device: &Path,
) -> Result<(Program, Vec<String>), ReadbackError> {
    let Some(reason) = readback.reason() else {
        let device = path_operand(device)
            .map_err(|error: OperandError| ReadbackError::Operand(error.to_string()))?;
        let (program, args) = readback
            .expand(&device)
            .map_err(|error| ReadbackError::Operand(error.to_string()))?
            .expect("已确认类型回读探针存在");
        return Ok((program, args));
    };
    Err(ReadbackError::NoProbe(reason))
}

/// 运行已准备的类型回读命令，返回去掉首尾空白后的单一类型标识。
pub fn run<P: ToolRunner + ?Sized>(
    platform: &P,
    program: Program,
    args: &[String],
) -> Result<String, ReadbackError> {
    let name = platform.tool_name(program);
    if !platform.tool_available(program) {
        return Err(ReadbackError::ToolMissing {
            program,
            name: name.to_owned(),
        });
    }
    let outcome = match platform.run(program, args, TOOL_DEADLINE) {
        crate::platform::Launched::Started(outcome) => outcome,
        crate::platform::Launched::Unstarted(error) => {
            return Err(ReadbackError::Failed(format!(
                "could not start {name}: {error}"
            )));
        }
    };
    if !outcome.succeeded() {
        return Err(ReadbackError::Failed(format!(
            "{name} {}: {}",
            outcome.outcome_text(),
            outcome.stderr.trim()
        )));
    }
    let token = outcome.stdout.trim();
    if token.is_empty()
        || token
            .chars()
            .any(|character| character.is_whitespace() || character.is_control())
    {
        return Err(ReadbackError::Failed(format!(
            "{name} did not print a single content-type token: {:?}",
            outcome.stdout
        )));
    }
    Ok(token.to_owned())
}

/// 准备并按档案登记的回读方式读取目标内容类型标识。
pub fn probe<P: ToolRunner + ?Sized>(
    platform: &P,
    readback: TypeReadback,
    device: &Path,
) -> Result<String, ReadbackError> {
    let (program, args) = prepare(readback, device)?;
    run(platform, program, &args)
}
