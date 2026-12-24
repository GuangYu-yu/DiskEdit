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
    exit_of_parts(outcome.recovery(), outcome.state(), outcome.failure())
}

/// 纯映射：恢复结果、终态状态与失败类别到进程退出码；不依赖 `Outcome` 构造。
fn exit_of_parts(
    recovery: Option<RecoveryResult>,
    state: ExecutionState,
    failure: Option<FailureKind>,
) -> u8 {
    if let Some(result) = recovery {
        return exit_of_recovery(result);
    }
    match state {
        // report-contract: RC-ROLLBACK-SUCCESS
        ExecutionState::Committed | ExecutionState::RolledBack => SUCCESS,
        ExecutionState::CommittedUnsynced
        | ExecutionState::NeedsRecovery
        | ExecutionState::Armed => PARTIAL,
        ExecutionState::Unwritten => match failure {
            Some(FailureKind::Refused) => REFUSED,
            Some(FailureKind::Unsupported) => UNSUPPORTED,
            Some(FailureKind::FailedBeforeWrite) => ENVIRONMENT,
            Some(FailureKind::NeedsRecovery) => PARTIAL,
            Some(FailureKind::Internal) | None => INTERNAL,
        },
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
        Refusal::WithRecordContext { primary, .. } => exit_of_refusal(primary),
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
    use crate::app::execute::ExecutionAttempt;
    use crate::app::execute::{ExecError, SettledRecovery};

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
            assert_eq!(
                exit_of_parts(
                    Some(result),
                    ExecutionState::Unwritten,
                    Some(FailureKind::Refused)
                ),
                expected
            );
        }
        let absent = ExecutionAttempt::for_test().recovery_absent("gone");
        assert_eq!(exit_of(&absent), REFUSED);
        let settled =
            ExecutionAttempt::for_test().settled_recovery(SettledRecovery::AlreadyCommitted);
        assert_eq!(exit_of(&settled), SUCCESS);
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
            assert_eq!(
                exit_of_parts(None, ExecutionState::Unwritten, Some(failure)),
                expected,
                "{failure:?}"
            );
        }
        assert_eq!(
            exit_of_parts(None, ExecutionState::Unwritten, None),
            INTERNAL
        );
    }

    #[test]
    fn success_and_partial_states_are_fixed() {
        for (state, failure, expected) in [
            (ExecutionState::Committed, None, SUCCESS),
            (ExecutionState::RolledBack, None, SUCCESS),
            (
                ExecutionState::CommittedUnsynced,
                Some(FailureKind::NeedsRecovery),
                PARTIAL,
            ),
            (
                ExecutionState::NeedsRecovery,
                Some(FailureKind::NeedsRecovery),
                PARTIAL,
            ),
            (ExecutionState::Armed, None, PARTIAL),
        ] {
            assert_eq!(exit_of_parts(None, state, failure), expected, "{state:?}");
        }
    }

    #[test]
    fn real_attempt_outcomes_agree_with_pure_mapping_and_never_mix_success_with_failure() {
        let mut issued = ExecutionAttempt::for_test();
        issued.note_write_issued();
        let outcomes = [
            ExecutionAttempt::for_test().completed(None),
            ExecutionAttempt::for_test().completed(Some("unsynced".to_owned())),
            ExecutionAttempt::for_test().fail(ExecError::Record("refuse".to_owned())),
            ExecutionAttempt::for_test().fail(ExecError::Unsupported("no".to_owned())),
            issued.fail(ExecError::Io("io".to_owned())),
            ExecutionAttempt::for_test().settled_recovery(SettledRecovery::Released {
                discard_replay: true,
            }),
            ExecutionAttempt::for_test().recovery_absent("gone"),
        ];
        for outcome in &outcomes {
            assert_eq!(
                exit_of(outcome),
                exit_of_parts(outcome.recovery(), outcome.state(), outcome.failure())
            );
            if exit_of(outcome) == SUCCESS {
                assert!(outcome.failure().is_none());
            } else {
                assert!(!is_success_state(outcome.state()));
            }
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
