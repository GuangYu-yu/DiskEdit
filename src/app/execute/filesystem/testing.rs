//! 文件系统执行层共用的测试替身与样例输出。

use crate::platform::{ToolOutcome, ToolRun};

/// 只回答外部工具调用的平台替身；其余端口不应被调用。
pub(super) type Probe = crate::platform::testing::FakePlatform;

/// 尺寸探针的样例输出：块数与块大小两行。
pub(super) fn geometry(blocks: u64, size: u64) -> String {
    format!("Block count: {blocks}\nBlock size: {size}\n")
}

/// 一次带输出的外部工具调用。
pub(super) fn tool_run(outcome: ToolOutcome, stdout: &str) -> ToolRun {
    ToolRun {
        outcome,
        stdout: stdout.to_owned(),
        stderr: String::new(),
    }
}

/// 空成功输出。
pub(super) fn ok_run() -> ToolRun {
    tool_run(ToolOutcome::Succeeded, "")
}

/// 带 stderr 的失败输出。
pub(super) fn fail_run() -> ToolRun {
    ToolRun {
        outcome: ToolOutcome::Failed(1),
        stdout: String::new(),
        stderr: "device busy".to_owned(),
    }
}
