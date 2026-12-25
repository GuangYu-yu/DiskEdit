//! 平台无关策略：GPT 保护区与类型引导、`/proc` 命名空间与进程枚举权限、loop 承载回退判定。

pub mod gpt;
pub mod loop_backing;
pub mod procfs;
