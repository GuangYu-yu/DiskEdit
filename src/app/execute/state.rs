//! 执行状态机：一次执行的唯一可变阶段与报告终态视图。
//!
//! 阶段只由内部状态机的全函数方法推进（无 `debug_assert`、无吞错的 `Result`）；
//! 字段不公开，调用方无法拼出一个"看起来已提交"的状态。报告终态与退出码由消费式
//! 终结方法产出的 `Outcome` 决定。

/// 一次执行报告结果所处的终态或归档状态。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExecutionState {
    /// 未写目标字节且没有留下可证明落盘的本次记录（或新建记录已证明撤回）。
    Unwritten,
    /// 记录或原像已落盘，尚未发目标写。
    Armed,
    /// 目标写入完成、记录已提交、内核视图已同步（或恢复动作已按记录结算）。
    Committed,
    /// 分区表写入已提交（提交终态或阶段交接已落盘），但内核视图未同步。
    CommittedUnsynced,
    /// 目标写入已按记录原像回滚。
    RolledBack,
    /// 事务未收尾且盘上留有本次落盘或接手的记录，或目标写已发出/不确定，需要恢复。
    NeedsRecovery,
}

impl ExecutionState {
    /// 是否需要一个确定的恢复动作。
    pub const fn needs_recovery(self) -> bool {
        matches!(self, Self::Armed | Self::NeedsRecovery)
    }
}

/// 未终结执行的唯一内部阶段；`table_committed` 记录在阶段值内，不另存平行字段。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Stage {
    BeforeWrite,
    RecordDurable { table_committed: bool },
    WriteIssued { table_committed: bool },
    WriteUncertain { table_committed: bool },
}

impl Stage {
    fn table_committed(self) -> bool {
        match self {
            Self::BeforeWrite => false,
            Self::RecordDurable { table_committed }
            | Self::WriteIssued { table_committed }
            | Self::WriteUncertain { table_committed } => table_committed,
        }
    }

    fn with_table_committed(self, committed: bool) -> Self {
        match self {
            Self::BeforeWrite if committed => Self::RecordDurable {
                table_committed: true,
            },
            Self::BeforeWrite => Self::BeforeWrite,
            Self::RecordDurable { .. } => Self::RecordDurable {
                table_committed: committed,
            },
            Self::WriteIssued { .. } => Self::WriteIssued {
                table_committed: committed,
            },
            Self::WriteUncertain { .. } => Self::WriteUncertain {
                table_committed: committed,
            },
        }
    }
}

/// 目标写入与记录副作用可能已经达到的阶段；顺序即级别。
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Exposure {
    /// 没有可证明落盘的本次记录，也未发出目标写。
    BeforeWrite,
    /// 盘上已有本次落盘或接手的未终结记录，但尚未发出目标写入。
    RecordDurable,
    /// 目标写入或外部工具/来宾已发出（含归档动作）。
    WriteIssued,
    /// 写入或外部动作调用结果不确定，无法证明副作用未发生。
    WriteUncertain,
}

impl Exposure {
    fn stage(self, table_committed: bool) -> Stage {
        match self {
            Self::BeforeWrite if table_committed => Stage::RecordDurable {
                table_committed: true,
            },
            Self::BeforeWrite => Stage::BeforeWrite,
            Self::RecordDurable => Stage::RecordDurable { table_committed },
            Self::WriteIssued => Stage::WriteIssued { table_committed },
            Self::WriteUncertain => Stage::WriteUncertain { table_committed },
        }
    }
}

/// 一次执行的唯一可变状态现场；字段私有，所有迁移都是全函数。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct StateMachine {
    stage: Stage,
    /// 本尝试第一个记录会话在 prepare 时是否接手了盘上既有记录；只认首个会话，
    /// 供需要区分"本进程新交接记录"与"开局续跑记录"的后续阶段读取。
    first_session_adopted: Option<bool>,
}

impl Default for StateMachine {
    fn default() -> Self {
        Self::new()
    }
}

impl StateMachine {
    pub(crate) const fn new() -> Self {
        Self {
            stage: Stage::BeforeWrite,
            first_session_adopted: None,
        }
    }

    /// 派生的只读暴露视图；不单独存储。
    pub(crate) fn exposure(&self) -> Exposure {
        match self.stage {
            Stage::BeforeWrite => Exposure::BeforeWrite,
            Stage::RecordDurable { .. } => Exposure::RecordDurable,
            Stage::WriteIssued { .. } => Exposure::WriteIssued,
            Stage::WriteUncertain { .. } => Exposure::WriteUncertain,
        }
    }

    pub(crate) fn table_committed(&self) -> bool {
        self.stage.table_committed()
    }

    /// 登记并返回首个记录会话是否接手既有记录；后续会话的调用返回同一首会话事实。
    pub(crate) fn note_first_session(&mut self, adopted: bool) -> bool {
        *self.first_session_adopted.get_or_insert(adopted)
    }

    /// 记录可能或已经落盘：只把低于 `RecordDurable` 的暴露抬到 `RecordDurable`，
    /// 已发出的目标写或写不确定绝不降级。
    pub(crate) fn mark_record_durable(&mut self) {
        if self.exposure() < Exposure::RecordDurable {
            self.stage = Exposure::RecordDurable.stage(self.stage.table_committed());
        }
    }

    /// 目标写入或外部动作已发出：单调抬升到 `WriteIssued`（`WriteUncertain` 保持更高）。
    pub(crate) fn mark_write_issued(&mut self) {
        if self.exposure() < Exposure::WriteIssued {
            self.stage = Exposure::WriteIssued.stage(self.stage.table_committed());
        }
    }

    pub(crate) fn mark_write_uncertain(&mut self) {
        self.stage = Exposure::WriteUncertain.stage(self.stage.table_committed());
    }

    pub(crate) fn mark_table_committed(&mut self) {
        self.stage = self.stage.with_table_committed(true);
    }

    /// 受控撤回：只在"仅本会话新建记录落盘、未发目标写、表未提交"阶段回到写前；
    /// 其余阶段一律保持不变，因此已写后不可能退回未写。
    pub(crate) fn withdraw_record(&mut self) {
        if self.stage
            == (Stage::RecordDurable {
                table_committed: false,
            })
        {
            self.stage = Stage::BeforeWrite;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exposure_advances_monotonically_and_never_downgrades() {
        let mut machine = StateMachine::new();
        assert_eq!(machine.exposure(), Exposure::BeforeWrite);
        machine.mark_record_durable();
        assert_eq!(machine.exposure(), Exposure::RecordDurable);
        machine.mark_write_issued();
        assert_eq!(machine.exposure(), Exposure::WriteIssued);
        machine.mark_record_durable();
        assert_eq!(
            machine.exposure(),
            Exposure::WriteIssued,
            "写发出后记录落盘不得把暴露降回仅记录"
        );
        machine.mark_write_issued();
        assert_eq!(machine.exposure(), Exposure::WriteIssued, "幂等写发出");
        machine.mark_write_uncertain();
        assert_eq!(machine.exposure(), Exposure::WriteUncertain);
        machine.mark_write_issued();
        machine.mark_record_durable();
        assert_eq!(
            machine.exposure(),
            Exposure::WriteUncertain,
            "写不确定后低级别标记不得降级"
        );
    }

    #[test]
    fn withdraw_record_only_rewinds_record_durable_without_table_commit() {
        let mut machine = StateMachine::new();
        machine.withdraw_record();
        assert_eq!(machine.exposure(), Exposure::BeforeWrite);

        machine.mark_record_durable();
        machine.withdraw_record();
        assert_eq!(
            machine.exposure(),
            Exposure::BeforeWrite,
            "仅记录落盘可撤回"
        );

        for setup in [
            |m: &mut StateMachine| {
                m.mark_record_durable();
                m.mark_table_committed();
            },
            |m: &mut StateMachine| m.mark_write_issued(),
            |m: &mut StateMachine| m.mark_write_uncertain(),
        ] {
            let mut m = StateMachine::new();
            m.mark_record_durable();
            setup(&mut m);
            let before = m.exposure();
            m.withdraw_record();
            assert_eq!(m.exposure(), before, "已表提交或已发写后不得撤回为未写");
        }
    }

    #[test]
    fn table_committed_fact_travels_inside_the_single_stage() {
        let mut machine = StateMachine::new();
        assert!(!machine.table_committed());
        machine.mark_table_committed();
        assert!(machine.table_committed());
        machine.mark_write_uncertain();
        assert!(machine.table_committed());
        assert_eq!(machine.exposure(), Exposure::WriteUncertain);
    }

    #[test]
    fn first_session_adoption_is_fixed_once_and_returned_to_later_sessions() {
        let mut machine = StateMachine::new();
        assert!(machine.note_first_session(true));
        assert!(
            machine.note_first_session(false),
            "后续阶段必须仍读到首会话的接手结论"
        );
        let mut fresh_first = StateMachine::new();
        assert!(!fresh_first.note_first_session(false));
        assert!(
            !fresh_first.note_first_session(true),
            "首会话新建记录时后续接手交接记录不算开局续跑"
        );
    }

    #[test]
    fn execution_state_needs_recovery_table_is_explicit() {
        for (state, recovery) in [
            (ExecutionState::Unwritten, false),
            (ExecutionState::Armed, true),
            (ExecutionState::Committed, false),
            (ExecutionState::CommittedUnsynced, false),
            (ExecutionState::RolledBack, false),
            (ExecutionState::NeedsRecovery, true),
        ] {
            assert_eq!(state.needs_recovery(), recovery, "needs_recovery {state:?}");
        }
    }
}
