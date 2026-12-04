//! `replay` 的判定：补完已搬移作业的表区写入。
//!
//! 与 `undo` 同一条恢复通路；差别只在三处：数据区步骤不再触发拒绝（表区补完
//! 语义），执行器写的是记录里的写后字节而不是原像，缺记录的文案说"nothing to
//! replay"。

use crate::app::observe::{Command, RecoverMode, RecoverSnapshot, Request};

use super::super::{Decision, Refusal};
use super::undo;

/// 判定 `replay` 的一次调用。
pub fn decide(snapshot: &RecoverSnapshot, request: &Request) -> Decision {
    let Command::Replay = request.command() else {
        return Decision::Refuse(Refusal::RecoveryRefused {
            why: "replay reached with a different command".to_owned(),
        });
    };
    undo::rollback_entry(snapshot, RecoverMode::ReplayTableOnly, "replay")
}
