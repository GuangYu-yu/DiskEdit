//! 退出码常量与执行、诊断、拒绝映射。
//!
//! 七个值；判定顺序固定，命中即停。执行终态与拒绝成因各自映射到同一组常量。
//! observe 的采集与记录扫描错误由 cli 组合根映射，但只能使用这里的码值常量。

use crate::app::decide::Refusal;
use crate::app::execute::diagnose::DiagnoseResult;
use crate::app::execute::{ExecutionState, FailureKind, Outcome, RecoveryResult};

/// 成功：未写目标且未建记录，或记录已清理且视图已同步，或完整回滚并归档。
pub const SUCCESS: u8 = 0;
/// 写目标字节前的不变量破坏或内部错误。
pub const INTERNAL: u8 = 1;
/// 用法与解析错误。
pub const USAGE: u8 = 2;
/// 请求被拒、记录损坏、证据指向外来或损坏；`check` 发现问题、被拒绝、中断或未能形成可信结论时也返回此码。
pub const REFUSED: u8 = 3;
/// 目标字节与记录条目均未发生持久改动的 I/O/环境故障；包括只读记录扫描的读取或目录枚举失败。
pub const ENVIRONMENT: u8 = 4;
/// 部分完成、待恢复，或持久状态已达成但内核视图未同步。
pub const PARTIAL: u8 = 5;
/// 能力不支持。
pub const UNSUPPORTED: u8 = 6;

/// 不依赖具体业务错误的进程级出口。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CliExit {
    Success,
    Internal,
    Usage,
    Unsupported,
}

/// 帮助、版本、用法与报告拼装等进程级分支的唯一映射。
pub fn exit_of_process(status: CliExit) -> u8 {
    match status {
        CliExit::Success => SUCCESS,
        CliExit::Internal => INTERNAL,
        CliExit::Usage => USAGE,
        CliExit::Unsupported => UNSUPPORTED,
    }
}

/// 成功终态：写入完成，或目标写入已按记录原像完整回滚。
pub fn is_success_state(state: ExecutionState) -> bool {
    matches!(
        state,
        ExecutionState::Committed | ExecutionState::RolledBack
    )
}

/// 恢复动作结果到退出码的穷举映射。
pub fn exit_of_recovery(result: RecoveryResult) -> u8 {
    match result {
        RecoveryResult::RolledBack
        | RecoveryResult::Replayed
        | RecoveryResult::Released { .. }
        | RecoveryResult::AlreadyCommitted => SUCCESS,
        RecoveryResult::Absent | RecoveryResult::Changed => REFUSED,
        RecoveryResult::NeedsRecovery => PARTIAL,
    }
}

/// 一次执行结果对应的退出码。
pub fn exit_of(outcome: &Outcome) -> u8 {
    if let Some(result) = outcome.recovery() {
        return exit_of_recovery(result);
    }
    match outcome.state() {
        // report-contract: RC-ROLLBACK-SUCCESS
        state if is_success_state(state) => SUCCESS,
        ExecutionState::CommittedUnsynced | ExecutionState::NeedsRecovery => PARTIAL,
        ExecutionState::Armed => PARTIAL,
        ExecutionState::Unwritten => match outcome.failure() {
            Some(FailureKind::Refused) => REFUSED,
            Some(FailureKind::Unsupported) => UNSUPPORTED,
            Some(FailureKind::FailedBeforeWrite) => ENVIRONMENT,
            Some(FailureKind::NeedsRecovery) => PARTIAL,
            Some(FailureKind::Internal) | None => INTERNAL,
        },
        ExecutionState::Committed | ExecutionState::RolledBack => SUCCESS,
    }
}

/// `check` 的工具结论到进程码：工具未完成或没有可信结论仍为 3。
pub fn exit_of_diagnose(result: &DiagnoseResult) -> u8 {
    match result {
        DiagnoseResult::Clean { .. } => SUCCESS,
        DiagnoseResult::Problems { .. }
        | DiagnoseResult::Refused { .. }
        | DiagnoseResult::CheckUnavailable { .. } => REFUSED,
        DiagnoseResult::Missing { .. } => UNSUPPORTED,
    }
}

/// 检查输出走 stdout 还是 stderr，仅由是否成功决定。
pub fn is_success(code: u8) -> bool {
    code == SUCCESS
}

/// 报告前缀是否对应能力不支持。
pub fn is_unsupported(code: u8) -> bool {
    code == UNSUPPORTED
}

/// 用法错误使用普通命令前缀。
pub fn is_usage(code: u8) -> bool {
    code == USAGE
}

/// 部分完成需要打印恢复指引。
pub fn is_partial(code: u8) -> bool {
    code == PARTIAL
}

/// 执行失败前缀：策略拒绝用 `refused`，其余用 `error`。
pub fn failure_prefix(code: u8) -> &'static str {
    if code == REFUSED { "refused" } else { "error" }
}

/// 一次拒绝对应的退出码。
pub fn exit_of_refusal(refusal: &Refusal) -> u8 {
    match refusal {
        Refusal::ConfirmationRequired | Refusal::ArgumentOutOfRange { .. } => USAGE,
        Refusal::PlanDigestMismatch
        | Refusal::PlanEmpty
        | Refusal::PlanMultipleLvmSteps
        | Refusal::PlanDuplicateStep
        | Refusal::PlanWriteStepWithoutRegion
        | Refusal::PlanStepOrder { .. }
        | Refusal::PlanInvalidTableSegments { .. }
        | Refusal::PlanMultipleDataSteps
        | Refusal::PlanMultipleTableSteps
        | Refusal::PlanMultipleKernelSteps
        | Refusal::PlanMultipleFilesystemSteps
        | Refusal::PlanMultipleRecoverySteps
        | Refusal::PlanDataTargetOverlap { .. }
        | Refusal::PlanRelocationWithShrink
        | Refusal::PlanIncompatibleSteps { .. } => INTERNAL,
        Refusal::IdentityUnprovable { .. }
        | Refusal::GeometryUnknown { .. }
        | Refusal::ContentUnsupported { .. }
        | Refusal::ToolMissing { .. }
        | Refusal::PlatformCannotRunTools { .. } => UNSUPPORTED,
        Refusal::LvmFailed { .. } => ENVIRONMENT,
        Refusal::IdentityChanged
        | Refusal::OccupancyUnknown { .. }
        | Refusal::Occupied { .. }
        | Refusal::FactUnknown { .. }
        | Refusal::TableMissing
        | Refusal::TableDamaged { .. }
        | Refusal::GptRequired { .. }
        | Refusal::RecordNotFound { .. }
        | Refusal::RecordStoreMissing { .. }
        | Refusal::RecordDirectoryUnresolved { .. }
        | Refusal::OnlineShrink { .. }
        | Refusal::PartitionMissing { .. }
        | Refusal::PartitionOverlap { .. }
        | Refusal::CapacityInsufficient { .. }
        | Refusal::FilesystemUnknown { .. }
        | Refusal::NoFilesystem { .. }
        | Refusal::PropertyRefused { .. }
        | Refusal::MinimumSizeUnknown { .. }
        | Refusal::BelowMinimumSize { .. }
        | Refusal::PartitionNodeTarget { .. }
        | Refusal::TargetTooSmall { .. }
        | Refusal::TableOccupied { .. }
        | Refusal::PmbrInconsistent { .. }
        | Refusal::RecordUnreadable { .. }
        | Refusal::RecordUnavailable { .. }
        | Refusal::RecordDamaged { .. }
        | Refusal::RecordForeign { .. }
        | Refusal::RecordConflict { .. }
        | Refusal::RecoveryRefused { .. }
        | Refusal::TableEdit { .. }
        | Refusal::PartitionTypeRequired { .. } => REFUSED,
    }
}

#[cfg(test)]
mod tests {
    use diskedit_core::fs::ProgramKind;

    use super::*;

    #[test]
    fn every_recovery_result_has_one_code() {
        for (result, expected) in [
            (RecoveryResult::RolledBack, SUCCESS),
            (RecoveryResult::Replayed, SUCCESS),
            (
                RecoveryResult::Released {
                    discard_replay: false,
                },
                SUCCESS,
            ),
            (
                RecoveryResult::Released {
                    discard_replay: true,
                },
                SUCCESS,
            ),
            (RecoveryResult::AlreadyCommitted, SUCCESS),
            (RecoveryResult::Absent, REFUSED),
            (RecoveryResult::Changed, REFUSED),
            (RecoveryResult::NeedsRecovery, PARTIAL),
        ] {
            assert_eq!(exit_of_recovery(result), expected, "{result:?}");
        }
        assert_eq!(exit_of(&Outcome::recovery_absent("gone")), REFUSED);
        assert_eq!(exit_of(&Outcome::recovery_changed("changed")), REFUSED);
        assert_eq!(exit_of(&Outcome::replayed()), SUCCESS);
        assert_eq!(exit_of(&Outcome::released(true)), SUCCESS);
    }

    #[test]
    fn every_unwritten_failure_has_one_code() {
        for (failure, expected) in [
            (FailureKind::Refused, REFUSED),
            (FailureKind::Unsupported, UNSUPPORTED),
            (FailureKind::FailedBeforeWrite, ENVIRONMENT),
            (FailureKind::NeedsRecovery, PARTIAL),
            (FailureKind::Internal, INTERNAL),
        ] {
            let outcome = Outcome::for_test(ExecutionState::Unwritten, Some(failure), None);
            assert_eq!(exit_of(&outcome), expected, "{failure:?}");
        }
    }

    #[test]
    fn success_and_partial_states_are_fixed() {
        for (state, expected) in [
            (ExecutionState::Committed, SUCCESS),
            (ExecutionState::RolledBack, SUCCESS),
            (ExecutionState::CommittedUnsynced, PARTIAL),
            (ExecutionState::NeedsRecovery, PARTIAL),
        ] {
            let outcome = Outcome::for_test(state, None, None);
            assert_eq!(exit_of(&outcome), expected, "{state:?}");
        }
    }

    #[test]
    fn success_states_cover_committed_and_rolled_back_only() {
        assert!(is_success_state(ExecutionState::Committed));
        assert!(is_success_state(ExecutionState::RolledBack));
        for state in [
            ExecutionState::CommittedUnsynced,
            ExecutionState::NeedsRecovery,
            ExecutionState::Armed,
            ExecutionState::Unwritten,
        ] {
            assert!(!is_success_state(state), "{state:?}");
        }
    }

    #[test]
    fn an_armed_state_is_partial_not_success() {
        let outcome = Outcome::for_test(ExecutionState::Armed, None, None);
        assert_eq!(exit_of(&outcome), PARTIAL, "持锁待执行不得报成功");
        assert_ne!(exit_of(&outcome), SUCCESS);
    }

    #[test]
    fn check_unavailable_keeps_code_three_without_becoming_problems() {
        for result in [
            DiagnoseResult::CheckUnavailable {
                message: "checker ended without a conclusion".to_owned(),
            },
            DiagnoseResult::Refused {
                message: "target is mounted".to_owned(),
            },
            DiagnoseResult::Problems {
                message: "corruption".to_owned(),
            },
        ] {
            assert_eq!(exit_of_diagnose(&result), 3);
            assert_eq!(exit_of_diagnose(&result), REFUSED);
        }
        assert_eq!(
            exit_of_diagnose(&DiagnoseResult::Clean {
                message: "clean".to_owned()
            }),
            0
        );
        assert_eq!(
            exit_of_diagnose(&DiagnoseResult::Clean {
                message: "clean".to_owned()
            }),
            SUCCESS
        );
        assert_eq!(
            exit_of_diagnose(&DiagnoseResult::Missing {
                message: "missing".to_owned()
            }),
            6
        );
        assert_eq!(
            exit_of_diagnose(&DiagnoseResult::Missing {
                message: "missing".to_owned()
            }),
            UNSUPPORTED
        );
    }

    #[test]
    fn refusal_codes_follow_the_baseline_classes() {
        assert_eq!(exit_of_refusal(&Refusal::ConfirmationRequired), USAGE);
        assert_eq!(exit_of_refusal(&Refusal::PlanDigestMismatch), INTERNAL);
        assert_eq!(
            exit_of_refusal(&Refusal::ToolMissing {
                program: diskedit_core::fs::Program::from_kind(ProgramKind::E2fsck)
            }),
            UNSUPPORTED
        );
        assert_eq!(
            exit_of_refusal(&Refusal::PartitionMissing { number: 3 }),
            REFUSED
        );
        assert_eq!(
            exit_of_refusal(&Refusal::PartitionTypeRequired { command: "add" }),
            REFUSED
        );
    }
}
