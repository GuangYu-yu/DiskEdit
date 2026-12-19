//! 应用层：命令行、观察、判定、执行、报告，以及共享的 LVM 与恢复领域。
//!
//! 层间不是一条线性链，而是有方向的 DAG；唯一允许的跨层依赖清单见
//! [`ALLOWED_APP_EDGES`]，由 `tests/layer_direction.rs` 逐条核对。未列出的
//! 方向一律禁止。`execute → decide` 只允许引用计划值与数据类型，不调用判定
//! 函数；恢复记录的共享准入放在 [`recovery`]，由判定与执行共同调用。

/// 应用层允许的跨模块依赖：`(调用方, 可直接引用的兄弟模块)`。
///
/// 这是层间方向的唯一清单；文档、结构守卫与新增模块都以它为准。`lvm`、
/// `recovery` 与 `readback` 是共享领域模块，不属于 observe/decide/execute
/// 的任何一层。它不属于公开 API，只供 `tests/layer_direction.rs` 与结构守卫读取。
#[doc(hidden)]
pub const ALLOWED_APP_EDGES: &[(&str, &[&str])] = &[
    ("cli", &["report", "execute", "decide", "observe"]),
    ("report", &["execute", "decide"]),
    (
        "execute",
        &["decide", "observe", "lvm", "recovery", "readback"],
    ),
    ("decide", &["observe", "lvm", "recovery"]),
    ("observe", &["lvm"]),
    ("lvm", &["readback"]),
    ("recovery", &[]),
    ("readback", &[]),
];

use std::ffi::OsString;

pub mod cli;
pub mod decide;
pub mod execute;
pub mod lvm;
pub mod observe;
pub mod readback;
pub mod recovery;
pub mod report;

/// 运行一次进程调用，返回退出码。
pub fn run(args: impl IntoIterator<Item = OsString>) -> u8 {
    cli::dispatch(args)
}
