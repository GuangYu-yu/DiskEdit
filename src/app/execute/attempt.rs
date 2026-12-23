//! 一次执行的尝试现场：状态机与写副作用暴露的单源推进，消费式产出终态结果。
//!
//! 执行器把记录持久化、写发出、写不确定、撤回证明与表提交记到 [`ExecutionAttempt`]，
//! 所有可变副作用阶段只存放在内部 `StateMachine` 一处。终结方法按值消费 `self`，
//! 类型上禁止二次终结，也不会产出"终态为成功却带失败"的组合。

use super::state::StateMachine;
use super::transaction::RecordWithdrawn;
use super::{AttemptTerminal, ExecError, FailureKind, Outcome, RecoveryResult, SettledRecovery};

pub(crate) use super::state::Exposure;

/// 一次执行的唯一推进点：可变阶段只有 `machine`，`plan_resumed` 是只读的计划事实。
pub(crate) struct ExecutionAttempt {
    machine: StateMachine,
    /// 确认计划在准入时已接受盘上未收尾记录：写前暴露的失败也必须按待恢复归档，
    /// 同时保留原始失败类别供报告定位。
    plan_resumed: bool,
}

impl ExecutionAttempt {
    /// 开始一次执行；记录会话随后按盘上既有记录与写入事实推进阶段。
    pub(crate) fn begin(plan: &crate::app::decide::ConfirmedPlan) -> Self {
        Self {
            machine: StateMachine::new(),
            plan_resumed: plan.resumed_scene(),
        }
    }

    /// 直接构造写通道的单元测试只需要初始现场。
    #[cfg(test)]
    pub(crate) fn for_test() -> Self {
        Self {
            machine: StateMachine::new(),
            plan_resumed: false,
        }
    }

    /// 派生的只读暴露视图（仅测试断言使用）。
    #[cfg(test)]
    pub(crate) fn exposure(&self) -> Exposure {
        self.machine.exposure()
    }

    /// 登记首个记录会话是否接手既有记录，并返回首会话结论供后续阶段判定续跑语义。
    pub(crate) fn note_record_session(&mut self, adopted: bool) -> bool {
        self.machine.note_first_session(adopted)
    }

    /// 盘上已经存在或可能存在本次写入/接手的记录：此后任何失败都不能再报"未写"。
    pub(crate) fn note_record_persisted(&mut self) {
        self.machine.mark_record_durable();
    }

    /// 目标写入已经发出（外部工具/来宾启动、写通道写入、归档动作）。
    pub(crate) fn note_write_issued(&mut self) {
        self.machine.mark_write_issued();
    }

    /// 目标写入结果不确定：后续失败按待恢复报告。
    pub(crate) fn note_write_uncertain(&mut self) {
        self.machine.mark_write_uncertain();
    }

    /// 本次执行已成功提交分区表阶段（提交终态或阶段交接已落盘）；供内核视图未
    /// 同步时的 `CommittedUnsynced` 归档口径判定。
    pub(crate) fn note_table_committed(&mut self) {
        self.machine.mark_table_committed();
    }

    /// 凭记录会话的持久删除证明凭据撤回记录持久暴露。
    ///
    /// 迁移由状态机内部受控完成：只有仍处于"仅新建记录落盘、未发目标写、表未提交"
    /// 阶段才退回写前；已发写后传凭据也不会回退（release 与 debug 一致）。
    pub(crate) fn note_withdrawn(&mut self, _witness: RecordWithdrawn) {
        self.machine.withdraw_record();
    }

    /// 一次成功执行：提交终态并给出结果；`unsynced` 是内核视图未同步的原因。
    pub(crate) fn completed(self, unsynced: Option<String>) -> Outcome {
        match unsynced {
            None => Outcome::from_terminal(AttemptTerminal::Completed),
            Some(reason) => Outcome::from_terminal(AttemptTerminal::CommittedUnsynced { reason }),
        }
    }

    /// 一次失败的普通执行：按状态机唯一阶段与失败类别归档终态（按值消费）。
    pub(crate) fn fail(self, error: ExecError) -> Outcome {
        self.fail_terminal(error, false)
    }

    fn fail_terminal(&self, error: ExecError, for_recovery: bool) -> Outcome {
        let kind = classify(&error);
        let reason = error.to_string();
        let exposure = self.machine.exposure();
        if let ExecError::KernelUnsynced(_) = &error {
            if self.machine.table_committed() {
                return Outcome::from_terminal(AttemptTerminal::CommittedUnsynced {
                    reason: format!(
                        "the partition table was committed by this execution; {reason}"
                    ),
                });
            }
            if exposure != Exposure::BeforeWrite {
                return Outcome::from_terminal(AttemptTerminal::NeedsRecovery {
                    failure: FailureKind::NeedsRecovery,
                    reason: format!("{reason}; follow the existing recovery record"),
                    with_recovery_state: for_recovery,
                });
            }
            return self.unwritten_terminal(kind, reason, for_recovery);
        }
        if exposure != Exposure::BeforeWrite || kind == FailureKind::NeedsRecovery {
            return Outcome::from_terminal(AttemptTerminal::NeedsRecovery {
                failure: FailureKind::NeedsRecovery,
                reason,
                with_recovery_state: for_recovery,
            });
        }
        self.unwritten_terminal(kind, reason, for_recovery)
    }

    fn unwritten_terminal(&self, kind: FailureKind, reason: String, for_recovery: bool) -> Outcome {
        if self.plan_resumed {
            return Outcome::from_terminal(AttemptTerminal::NeedsRecovery {
                failure: kind,
                reason,
                with_recovery_state: for_recovery,
            });
        }
        Outcome::from_terminal(AttemptTerminal::Unwritten {
            failure: kind,
            reason,
        })
    }

    /// 恢复执行失败的归档：未触及盘面且记录被替换/并发出现时报告 Changed，
    /// 其余按普通失败归档；需要恢复时附带 [`RecoveryResult::NeedsRecovery`]。
    pub(crate) fn fail_recovery(self, error: ExecError) -> Outcome {
        if self.machine.exposure() == Exposure::BeforeWrite
            && matches!(
                error,
                ExecError::RecordChanged(_) | ExecError::RecordConcurrent(_)
            )
        {
            return Outcome::from_terminal(AttemptTerminal::UnwrittenRefusal {
                reason: error.to_string(),
                recovery: RecoveryResult::Changed,
            });
        }
        self.fail_terminal(error, true)
    }

    /// 恢复动作已完成（回滚/回放/归档/早已提交）的归档；参数为封闭的已结算四态。
    pub(crate) fn settled_recovery(self, settled: SettledRecovery) -> Outcome {
        Outcome::from_terminal(AttemptTerminal::Settled(settled))
    }

    /// 确认之后记录不存在：没有执行任何动作。
    pub(crate) fn recovery_absent(self, reason: impl Into<String>) -> Outcome {
        Outcome::from_terminal(AttemptTerminal::RecoveryAbsent {
            reason: reason.into(),
        })
    }
}

/// 把执行错误归档为失败类别；报告层据此选退出码。
fn classify(error: &ExecError) -> FailureKind {
    match error {
        ExecError::Unsupported(_) => FailureKind::Unsupported,
        ExecError::Record(_)
        | ExecError::RecordChanged(_)
        | ExecError::KernelUnsynced(_)
        | ExecError::IdentityChanged(_)
        | ExecError::InvalidPlan(_)
        | ExecError::Occupied(_)
        | ExecError::UsageUnknown(_) => FailureKind::Refused,
        ExecError::Platform(crate::platform::PlatformError::RecordStateUncertain { .. })
        | ExecError::RecordConcurrent(_) => FailureKind::NeedsRecovery,
        ExecError::Platform(_) | ExecError::Io(_) => FailureKind::FailedBeforeWrite,
        ExecError::WriteUncertain(_) => FailureKind::NeedsRecovery,
        ExecError::WithContext { primary, .. } => classify(primary),
        ExecError::Postcondition(_) | ExecError::Injected(_) => FailureKind::Internal,
    }
}

/// 内层恢复执行器返回给 `run` 单点终结的非终态结果（终态由 `run` 的 `attempt` 消费产出）。
#[derive(Debug)]
pub(crate) enum RecoveryCompletion {
    Settled(SettledRecovery),
    Absent(String),
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use diskedit_core::evidence::{Observation, Source};
    use diskedit_core::region::Region;
    use diskedit_core::table::TableSnapshot;

    use super::*;
    use crate::app::decide::ExecutionShape;
    use crate::app::decide::plan::step::TableSegment;
    use crate::app::decide::{
        ConfirmedPlan, GeometryExpectation, OccupancyScope, OccupancySnapshot, Plan, Step,
        StepKind, TableWriteIntent, WriteContext, confirm,
    };
    use crate::app::execute::ExecutionState;
    use crate::app::execute::transaction::DiscardOutcome;
    use crate::app::execute::transaction::RecordSession;
    use crate::app::observe::TableFormat;
    use crate::app::report::exit;
    use crate::platform::testing::{FakePlatform, IDENTITY};
    use crate::platform::{Occupancy, PlatformError};

    fn fresh_plan() -> ConfirmedPlan {
        ConfirmedPlan::for_test(ExecutionShape::Table, Vec::new())
    }

    fn resumed_plan() -> ConfirmedPlan {
        let region = Region::sized(0, 512).expect("表区");
        let before = vec![0x11u8; 512];
        let snapshot = TableSnapshot::from_parts(vec![region], &[&before]);
        let step = Step::new(
            StepKind::WriteTable {
                format: TableFormat::Mbr,
                intent: TableWriteIntent::Edit,
                segment_size: 512,
                stamp: snapshot.digest(),
                segments: vec![TableSegment {
                    region,
                    bytes: vec![0x22u8; 512],
                }],
            },
            vec![region],
        );
        let context = WriteContext::new(
            snapshot,
            OccupancySnapshot {
                scope: OccupancyScope::Target,
                occupancy: Occupancy::Idle,
                partition: None,
                extra_partitions: Vec::new(),
            },
            GeometryExpectation::NotApplicable(512),
        );
        let mut plan = Plan::write(vec![step], IDENTITY.try_strong().expect("强身份"), context)
            .expect("计划可构造");
        plan.mark_resumed_scene(b"existing-record");
        confirm(
            plan,
            true,
            &Observation::known(IDENTITY, Source::new("test")),
        )
        .expect("计划可确认")
    }

    fn real_withdrawn_witness() -> RecordWithdrawn {
        let platform = FakePlatform::default();
        let mut attempt = ExecutionAttempt::for_test();
        let mut session =
            RecordSession::prepare(&platform, IDENTITY, 1 << 20, &mut attempt).expect("准备会话");
        session
            .begin_irreversible(&mut attempt, [0x77; 32], b"unstarted-step")
            .expect("写入意图记录");
        match session.discard_unstarted().expect("撤回新建记录") {
            DiscardOutcome::Withdrawn(witness) => witness,
            other @ (DiscardOutcome::KeptExisting | DiscardOutcome::NotPersisted) => {
                panic!("期望撤回凭据，实际 {other:?}")
            }
        }
    }

    fn assert_consistent(outcome: &Outcome) {
        let code = exit::exit_of(outcome);
        if exit::is_success_state(outcome.state()) {
            assert_eq!(
                outcome.failure(),
                None,
                "成功报告状态不得携带失败：{outcome:?}"
            );
        }
        if code == exit::SUCCESS {
            assert!(
                outcome.failure().is_none(),
                "exit 0 不得带失败：{outcome:?}"
            );
            if let Some(recovery) = outcome.recovery() {
                assert!(
                    matches!(
                        recovery,
                        RecoveryResult::RolledBack
                            | RecoveryResult::Replayed
                            | RecoveryResult::Released { .. }
                            | RecoveryResult::AlreadyCommitted
                    ),
                    "exit 0 的 recovery 字段必须是已结算成功：{outcome:?}"
                );
            } else {
                assert!(exit::is_success_state(outcome.state()));
            }
        } else {
            assert!(!outcome.succeeded(), "非零退出不得 succeeded：{outcome:?}");
            assert!(
                !exit::is_success_state(outcome.state()),
                "非零退出不得是 is_success_state：{outcome:?}"
            );
        }
    }

    #[test]
    fn before_write_failures_map_to_unwritten_and_exact_exit_codes() {
        for (error, failure, code) in [
            (
                ExecError::Platform(PlatformError::io(
                    Path::new("disk"),
                    std::io::Error::from(std::io::ErrorKind::Other),
                )),
                FailureKind::FailedBeforeWrite,
                exit::ENVIRONMENT,
            ),
            (
                ExecError::Unsupported("no backend".to_owned()),
                FailureKind::Unsupported,
                exit::UNSUPPORTED,
            ),
            (
                ExecError::Record("bad record".to_owned()),
                FailureKind::Refused,
                exit::REFUSED,
            ),
            (
                ExecError::Postcondition("mismatch".to_owned()),
                FailureKind::Internal,
                exit::INTERNAL,
            ),
        ] {
            let attempt = ExecutionAttempt::begin(&fresh_plan());
            let outcome = attempt.fail(error);
            assert_eq!(outcome.state(), ExecutionState::Unwritten);
            assert_eq!(outcome.failure(), Some(failure));
            assert_eq!(exit::exit_of(&outcome), code);
            assert_consistent(&outcome);
        }
    }

    #[test]
    fn record_persisted_or_write_issued_failures_report_needs_recovery() {
        for advance in [
            |a: &mut ExecutionAttempt| a.note_record_persisted(),
            |a: &mut ExecutionAttempt| a.note_write_issued(),
            |a: &mut ExecutionAttempt| a.note_write_uncertain(),
        ] {
            let mut attempt = ExecutionAttempt::begin(&fresh_plan());
            advance(&mut attempt);
            let outcome = attempt.fail(ExecError::Unsupported("late refusal".to_owned()));
            assert_eq!(outcome.state(), ExecutionState::NeedsRecovery);
            assert_eq!(outcome.failure(), Some(FailureKind::NeedsRecovery));
            assert_eq!(exit::exit_of(&outcome), exit::PARTIAL);
            assert_consistent(&outcome);
        }
    }

    #[test]
    fn withdrawal_uses_real_witness_and_cannot_rewind_after_write_issued() {
        // 仅记录落盘：真实凭据允许退回写前，按启动前失败报未写。
        let mut attempt = ExecutionAttempt::begin(&fresh_plan());
        attempt.note_record_persisted();
        attempt.note_withdrawn(real_withdrawn_witness());
        assert_eq!(attempt.exposure(), Exposure::BeforeWrite);
        let outcome = attempt.fail(ExecError::Platform(PlatformError::not_applicable(
            "no exec",
        )));
        assert_eq!(outcome.state(), ExecutionState::Unwritten);
        assert_eq!(exit::exit_of(&outcome), exit::ENVIRONMENT);
        assert_consistent(&outcome);

        // 已发目标写：即使传入真实撤回凭据也不得退回写前（release 同样不回退）。
        let mut attempt = ExecutionAttempt::begin(&fresh_plan());
        attempt.note_record_persisted();
        attempt.note_write_issued();
        attempt.note_withdrawn(real_withdrawn_witness());
        assert_eq!(attempt.exposure(), Exposure::WriteIssued);
        let outcome = attempt.fail(ExecError::Platform(PlatformError::not_applicable(
            "no exec",
        )));
        assert_eq!(outcome.state(), ExecutionState::NeedsRecovery);
        assert_eq!(exit::exit_of(&outcome), exit::PARTIAL);
        assert_consistent(&outcome);

        // 表已提交：不得退回到未写。
        let mut attempt = ExecutionAttempt::begin(&fresh_plan());
        attempt.note_record_persisted();
        attempt.note_table_committed();
        attempt.note_withdrawn(real_withdrawn_witness());
        assert_eq!(attempt.exposure(), Exposure::RecordDurable);
        assert_consistent(&attempt.fail(ExecError::Io("late".to_owned())));
    }

    #[test]
    fn plan_resumed_early_failure_is_needs_recovery_but_keeps_cause_and_exit_five() {
        let plan = resumed_plan();
        assert!(plan.resumed_scene());
        let attempt = ExecutionAttempt::begin(&plan);
        let outcome = attempt.fail(ExecError::Unsupported("no local tool".to_owned()));
        assert_eq!(outcome.state(), ExecutionState::NeedsRecovery);
        assert_eq!(outcome.failure(), Some(FailureKind::Unsupported));
        assert_eq!(outcome.reason(), Some("no local tool"));
        assert_eq!(exit::exit_of(&outcome), exit::PARTIAL);
        assert_consistent(&outcome);
    }

    #[test]
    fn kernel_unsynced_classification_follows_table_commit_fact_and_docs() {
        // 本次确实提交表 + 内核未同步 -> CommittedUnsynced。
        let mut attempt = ExecutionAttempt::begin(&fresh_plan());
        attempt.note_write_issued();
        attempt.note_table_committed();
        let outcome = attempt.fail(ExecError::KernelUnsynced("geometry stale".to_owned()));
        assert_eq!(outcome.state(), ExecutionState::CommittedUnsynced);
        assert_eq!(outcome.failure(), Some(FailureKind::NeedsRecovery));
        assert!(
            outcome
                .reason()
                .is_some_and(|r| r.contains("committed by this execution"))
        );
        assert_eq!(exit::exit_of(&outcome), exit::PARTIAL);
        assert_consistent(&outcome);

        // 本次未证明提交表但已有记录 -> NeedsRecovery 且不声称已提交表。
        let mut attempt = ExecutionAttempt::begin(&fresh_plan());
        attempt.note_record_persisted();
        let outcome = attempt.fail(ExecError::KernelUnsynced("geometry stale".to_owned()));
        assert_eq!(outcome.state(), ExecutionState::NeedsRecovery);
        let reason = outcome.reason().expect("原因");
        assert!(
            reason.contains("follow the existing recovery record"),
            "{reason}"
        );
        assert!(!reason.contains("committed by this execution"), "{reason}");
        assert_eq!(exit::exit_of(&outcome), exit::PARTIAL);
        assert_consistent(&outcome);

        // 本次既未提交表也未留记录 -> 按未写拒绝（Refused 3）。
        let outcome = ExecutionAttempt::begin(&fresh_plan())
            .fail(ExecError::KernelUnsynced("geometry stale".to_owned()));
        assert_eq!(outcome.state(), ExecutionState::Unwritten);
        assert_eq!(outcome.failure(), Some(FailureKind::Refused));
        assert_eq!(exit::exit_of(&outcome), exit::REFUSED);
        assert_consistent(&outcome);
    }

    #[test]
    fn completed_and_settled_and_absent_outcomes_are_consistent() {
        let done = ExecutionAttempt::begin(&fresh_plan()).completed(None);
        assert_eq!(done.state(), ExecutionState::Committed);
        assert_eq!(done.failure(), None);
        assert!(done.succeeded());
        assert_eq!(exit::exit_of(&done), exit::SUCCESS);
        assert_consistent(&done);

        let unsynced = ExecutionAttempt::begin(&fresh_plan())
            .completed(Some("kernel view not refreshed".to_owned()));
        assert_eq!(unsynced.state(), ExecutionState::CommittedUnsynced);
        assert_eq!(unsynced.failure(), Some(FailureKind::NeedsRecovery));
        assert!(!unsynced.succeeded());
        assert_eq!(exit::exit_of(&unsynced), exit::PARTIAL);
        assert_consistent(&unsynced);

        for (settled, state, recovery, code, succeeded) in [
            (
                SettledRecovery::RolledBack,
                ExecutionState::RolledBack,
                RecoveryResult::RolledBack,
                exit::SUCCESS,
                false,
            ),
            (
                SettledRecovery::Replayed,
                ExecutionState::Committed,
                RecoveryResult::Replayed,
                exit::SUCCESS,
                true,
            ),
            (
                SettledRecovery::Released {
                    discard_replay: false,
                },
                ExecutionState::Committed,
                RecoveryResult::Released {
                    discard_replay: false,
                },
                exit::SUCCESS,
                true,
            ),
            (
                SettledRecovery::AlreadyCommitted,
                ExecutionState::Committed,
                RecoveryResult::AlreadyCommitted,
                exit::SUCCESS,
                true,
            ),
        ] {
            let outcome = ExecutionAttempt::begin(&fresh_plan()).settled_recovery(settled);
            assert_eq!(outcome.state(), state);
            assert_eq!(outcome.failure(), None);
            assert_eq!(outcome.recovery(), Some(recovery));
            assert_eq!(exit::exit_of(&outcome), code);
            assert_eq!(outcome.succeeded(), succeeded);
            assert_consistent(&outcome);
        }

        let absent = ExecutionAttempt::begin(&fresh_plan()).recovery_absent("not executed: gone");
        assert_eq!(absent.state(), ExecutionState::Unwritten);
        assert_eq!(absent.failure(), Some(FailureKind::Refused));
        assert_eq!(absent.recovery(), Some(RecoveryResult::Absent));
        assert_eq!(exit::exit_of(&absent), exit::REFUSED);
        assert_consistent(&absent);
    }

    #[test]
    fn fail_recovery_keeps_changed_refusal_and_needs_recovery_split() {
        let changed = ExecutionAttempt::begin(&fresh_plan()).fail_recovery(
            ExecError::RecordChanged("changed after confirmation".to_owned()),
        );
        assert_eq!(changed.state(), ExecutionState::Unwritten);
        assert_eq!(changed.failure(), Some(FailureKind::Refused));
        assert_eq!(changed.recovery(), Some(RecoveryResult::Changed));
        assert_eq!(exit::exit_of(&changed), exit::REFUSED);
        assert_consistent(&changed);

        let mut attempt = ExecutionAttempt::begin(&fresh_plan());
        attempt.note_write_issued();
        let failed = attempt.fail_recovery(ExecError::Record("io".to_owned()));
        assert_eq!(failed.state(), ExecutionState::NeedsRecovery);
        assert_eq!(failed.failure(), Some(FailureKind::NeedsRecovery));
        assert_eq!(failed.recovery(), Some(RecoveryResult::NeedsRecovery));
        assert_eq!(exit::exit_of(&failed), exit::PARTIAL);
        assert_consistent(&failed);
    }

    #[test]
    fn recovery_changed_refusal_is_unwritten_even_for_marked_resumed_plan() {
        let outcome = ExecutionAttempt::begin(&resumed_plan())
            .fail_recovery(ExecError::RecordChanged("changed after confirm".to_owned()));
        assert_eq!(outcome.state(), ExecutionState::Unwritten, "{outcome:?}");
        assert_eq!(outcome.failure(), Some(FailureKind::Refused), "{outcome:?}");
        assert_eq!(
            outcome.recovery(),
            Some(RecoveryResult::Changed),
            "{outcome:?}"
        );
        assert_eq!(exit::exit_of(&outcome), exit::REFUSED, "{outcome:?}");
        assert_consistent(&outcome);
    }

    #[test]
    fn user_visible_reasons_never_embed_internal_debug_variants() {
        let outcome = ExecutionAttempt::begin(&fresh_plan())
            .fail_recovery(ExecError::RecordChanged("mismatch".to_owned()));
        let reason = outcome.reason().expect("原因").to_owned();
        assert!(!reason.contains("RecoveryResult"), "{reason}");
        assert!(!reason.contains("FailureKind"), "{reason}");
    }
}
