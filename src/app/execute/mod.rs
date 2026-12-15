//! 执行层的基础类型：状态机、写入令牌与唯一写通道。
//!
//! 执行只接收已确认的计划与独占句柄；写入必须先有记录原像，再经唯一写通道落到
//! 声明区间内。具体步骤的执行器分布在各子模块，这里只固定所有写路径共用的
//! 约束。

pub mod diagnose;
pub mod digest;
pub mod filesystem;
pub mod lvm;
pub mod postcondition;
pub mod preflight;
pub mod release;
pub mod relocate;
pub mod resize;
pub mod state;
pub mod table;
pub mod token;
pub mod transaction;
pub mod undo;
pub mod write;

pub use state::{ExecutionState, StateMachine, TransitionError};
pub use token::Recorded;
pub(crate) use write::TargetDurable;
pub use write::WriteChannel;

use std::path::Path;

use crate::app::decide::{ConfirmedPlan, ExecutionShape, StepKind};
use crate::app::observe::RecoverMode;
use crate::platform::{Platform, PlatformError};

/// 执行一份已确认的计划：直接分派判定层在计划构造时选定的唯一形态。
pub fn run(platform: &dyn Platform, target: &Path, plan: &ConfirmedPlan) -> Outcome {
    let mut outcome = match plan.shape() {
        ExecutionShape::Recovery(RecoverMode::Release { .. }) => {
            release::run(platform, target, plan)
        }
        ExecutionShape::Recovery(RecoverMode::Undo | RecoverMode::ReplayTableOnly) => {
            undo::run(platform, target, plan)
        }
        ExecutionShape::PvOnline => resize::run_pv_online(platform, plan),
        ExecutionShape::OnlineTable => resize::run_online(platform, plan),
        ExecutionShape::Online => filesystem::run_online(platform, plan),
        ExecutionShape::OfflineGrow | ExecutionShape::OfflineShrink => {
            resize::run(platform, target, plan)
        }
        ExecutionShape::Filesystem => filesystem::run(platform, target, plan),
        ExecutionShape::LvmShrink | ExecutionShape::LvmGrow => lvm::run(platform, target, plan),
        ExecutionShape::Relocation => relocate::run(platform, target, plan),
        ExecutionShape::Table => table::run(platform, target, plan),
        ExecutionShape::ReadOnly => failure(
            ExecError::InvalidPlan(
                "a read-only plan cannot be dispatched to a write executor".to_owned(),
            ),
            false,
        ),
    };
    if plan.resumed_scene() && outcome.state() == ExecutionState::Unwritten {
        // 只改变“是否可能已写”的终态；原始失败类别与原因仍用于诊断。
        outcome.state = ExecutionState::NeedsRecovery;
    }
    outcome
}

/// 执行器从确认计划中取唯一一类步骤前的计数检查。
///
/// 计划构造处已经拒绝同类多步；确认值不可变，因此这里是第二道边界。返回的下标
/// 供记录令牌使用，调用方必须在打开目标、准备记录或运行工具之前调用。
pub(crate) fn single_step_index(
    plan: &ConfirmedPlan,
    what: &str,
    matches: impl Fn(&StepKind) -> bool,
) -> Result<usize, (ExecError, bool)> {
    at_most_one_step(plan, what, matches)?.ok_or_else(|| {
        (
            ExecError::InvalidPlan(format!("the plan has no {what} step")),
            false,
        )
    })
}

/// 同一执行器类别至多一步；没有该类步骤时返回 `None`。
pub(crate) fn at_most_one_step(
    plan: &ConfirmedPlan,
    what: &str,
    matches: impl Fn(&StepKind) -> bool,
) -> Result<Option<usize>, (ExecError, bool)> {
    let mut found = plan
        .steps()
        .iter()
        .enumerate()
        .filter(|(_, step)| matches(&step.kind));
    let Some((index, _)) = found.next() else {
        return Ok(None);
    };
    if found.next().is_some() {
        return Err((
            ExecError::InvalidPlan(format!(
                "the plan carries more than one {what} step; only the first would be executed, so none was run"
            )),
            false,
        ));
    }
    Ok(Some(index))
}

/// 不写目标字节的记录清理：声明身份仍可按受控记录目录核对。
pub(crate) fn identity_still_matches<P: crate::platform::TargetIo + ?Sized>(
    platform: &P,
    target: &std::path::Path,
    planned: diskedit_core::fingerprint::Fingerprint,
) -> bool {
    planned.accepts(platform.identity(target).ok())
}

/// 执行期错误；报告层按变体给出退出码。
#[derive(Debug)]
pub enum ExecError {
    /// 平台端口报错。
    Platform(PlatformError),
    /// 记录不可用或不匹配。
    Record(String),
    /// 表已到达授权几何，但内核分区视图尚未同步；内容工具不得启动。
    KernelUnsynced(String),
    /// 目标身份在持锁后发生变化。
    IdentityChanged(String),
    /// 本平台不提供所需能力。
    Unsupported(String),
    /// 目标正在被使用（挂载、swap 或成员关系），拒绝而不是按"不支持"处理。
    Occupied(String),
    /// 占用读不出来：无法证明安全，按拒绝处理，与判定层 `OccupancyUnknown` 一致。
    UsageUnknown(String),
    /// 计划内部不自洽，例如区间未被声明。
    InvalidPlan(String),
    /// 目标读写失败。
    Io(String),
    /// 底层写调用已经发出，无法确认部分字节是否落盘。
    WriteUncertain(String),
    /// 回读结果与写入不一致。
    Postcondition(String),
    /// 主错误之外还有需要保留的后续错误；分类以主错误为准。
    WithContext {
        primary: Box<ExecError>,
        context: String,
    },
    /// 故障注入：模拟写入中途被打断。
    Injected(String),
}

impl ExecError {
    pub fn may_have_written(&self) -> bool {
        match self {
            Self::WriteUncertain(_) => true,
            Self::WithContext { primary, .. } => primary.may_have_written(),
            Self::Platform(_)
            | Self::Record(_)
            | Self::KernelUnsynced(_)
            | Self::IdentityChanged(_)
            | Self::Unsupported(_)
            | Self::Occupied(_)
            | Self::UsageUnknown(_)
            | Self::InvalidPlan(_)
            | Self::Io(_)
            | Self::Postcondition(_)
            | Self::Injected(_) => false,
        }
    }
}

impl From<PlatformError> for ExecError {
    fn from(error: PlatformError) -> Self {
        Self::Platform(error)
    }
}

impl std::fmt::Display for ExecError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Platform(error) => write!(f, "{error}"),
            Self::Record(why)
            | Self::KernelUnsynced(why)
            | Self::IdentityChanged(why)
            | Self::Unsupported(why)
            | Self::Occupied(why)
            | Self::UsageUnknown(why)
            | Self::InvalidPlan(why)
            | Self::Io(why)
            | Self::WriteUncertain(why)
            | Self::Postcondition(why)
            | Self::Injected(why) => f.write_str(why),
            Self::WithContext { primary, context } => write!(f, "{primary}; {context}"),
        }
    }
}

/// 未完成时的失败类别；报告层据此选退出码。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FailureKind {
    /// 拒绝：身份、记录或前置条件不成立。
    Refused,
    /// 本机不支持所需能力。
    Unsupported,
    /// 已进入执行但目标字节未改变的环境失败。
    FailedBeforeWrite,
    /// 写了目标字节而事务未收尾。
    NeedsRecovery,
    /// 内部错误。
    Internal,
}

/// 把执行错误归档为可报告的终态。
///
/// 碰过目标字节、或错误本身无法确认写是否已经发出，都按待恢复报告；其余按
/// [`classify`] 的类别报告未写。所有步骤执行器共用这一份归档，避免同一底层错误
/// 在不同命令下给出不同结论。
pub(super) fn failure(error: ExecError, touched: bool) -> Outcome {
    failure_with_committed_table(error, touched, false)
}

/// 仅在本次执行的表阶段真实提交成功后置位。记录摘要、续跑授权和
/// `TableAlreadySatisfied` 都不能证明此前曾提交过含 WriteTable 的操作。
pub(super) fn failure_with_committed_table(
    error: ExecError,
    touched: bool,
    table_committed: bool,
) -> Outcome {
    let kind = classify(&error);
    if matches!(error, ExecError::KernelUnsynced(_)) {
        let message = error.to_string();
        if table_committed {
            return Outcome::committed_unsynced(format!(
                "the partition table was committed by this execution; {message}"
            ));
        }
        if touched {
            // continued=true 的接手记录或任何已写不确定性都只允许按现有记录
            // 恢复；不能猜测此前是否有表提交，更不能声称已证明。
            return Outcome::needs_recovery(format!(
                "{message}; follow the existing recovery record"
            ));
        }
        return Outcome::unwritten(kind, message);
    }
    if touched || kind == FailureKind::NeedsRecovery {
        return Outcome::needs_recovery(error.to_string());
    }
    Outcome::unwritten(kind, error.to_string())
}

fn classify(error: &ExecError) -> FailureKind {
    match error {
        ExecError::Unsupported(_) => FailureKind::Unsupported,
        ExecError::Record(_)
        | ExecError::KernelUnsynced(_)
        | ExecError::IdentityChanged(_)
        | ExecError::InvalidPlan(_)
        | ExecError::Occupied(_)
        | ExecError::UsageUnknown(_) => FailureKind::Refused,
        ExecError::Platform(PlatformError::RecordStateUncertain { .. }) => {
            FailureKind::NeedsRecovery
        }
        ExecError::Platform(_) | ExecError::Io(_) => FailureKind::FailedBeforeWrite,
        ExecError::WriteUncertain(_) => FailureKind::NeedsRecovery,
        ExecError::WithContext { primary, .. } => classify(primary),
        ExecError::Postcondition(_) | ExecError::Injected(_) => FailureKind::Internal,
    }
}

/// 一次执行的结果。
///
/// 字段私有且只能经状态机方法产出，调用方无法拼出一个"看起来已提交"的结果。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Outcome {
    state: ExecutionState,
    failure: Option<FailureKind>,
    reason: Option<String>,
}

impl Outcome {
    fn new(state: ExecutionState, failure: Option<FailureKind>, reason: Option<String>) -> Self {
        Self {
            state,
            failure,
            reason,
        }
    }

    /// 退出码映射的测试可以构造状态组合；生产入口只能使用下方的具名构造器。
    #[cfg(test)]
    pub(crate) fn for_test(
        state: ExecutionState,
        failure: Option<FailureKind>,
        reason: Option<String>,
    ) -> Self {
        Self::new(state, failure, reason)
    }

    /// 完成且无保留。
    pub fn completed() -> Self {
        Self::new(ExecutionState::Committed, None, None)
    }

    /// 未写目标字节的失败。
    pub fn unwritten(failure: FailureKind, reason: impl Into<String>) -> Self {
        Self::new(
            ExecutionState::Unwritten,
            Some(failure),
            Some(reason.into()),
        )
    }

    /// 已写目标字节而事务未收尾。
    pub fn needs_recovery(reason: impl Into<String>) -> Self {
        Self::new(
            ExecutionState::NeedsRecovery,
            Some(FailureKind::NeedsRecovery),
            Some(reason.into()),
        )
    }

    /// 写入完成但内核视图未同步。
    pub fn committed_unsynced(reason: impl Into<String>) -> Self {
        Self::new(
            ExecutionState::CommittedUnsynced,
            Some(FailureKind::NeedsRecovery),
            Some(reason.into()),
        )
    }

    /// 目标写入已按记录原像回滚。
    pub fn rolled_back() -> Self {
        Self::new(ExecutionState::RolledBack, None, None)
    }

    pub fn state(&self) -> ExecutionState {
        self.state
    }

    pub fn failure(&self) -> Option<FailureKind> {
        self.failure
    }

    pub fn reason(&self) -> Option<&str> {
        self.reason.as_deref()
    }

    pub fn succeeded(&self) -> bool {
        self.state == ExecutionState::Committed
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::decide::Step;

    #[test]
    fn unwritten_outcomes_carry_their_failure() {
        let outcome = Outcome::unwritten(FailureKind::Refused, "no");
        assert_eq!(outcome.state(), ExecutionState::Unwritten);
        assert_eq!(outcome.failure(), Some(FailureKind::Refused));
        assert_eq!(outcome.reason(), Some("no"));
        assert!(!outcome.succeeded());
    }

    #[test]
    fn recovery_outcomes_are_not_success() {
        let outcome = Outcome::needs_recovery("interrupted");
        assert_eq!(outcome.state(), ExecutionState::NeedsRecovery);
        assert!(!outcome.succeeded());
    }

    #[test]
    fn completed_is_the_only_success() {
        assert!(Outcome::completed().succeeded());
        assert!(!Outcome::committed_unsynced("unsynced").succeeded());
    }

    #[test]
    fn a_read_only_shape_is_refused_instead_of_reporting_success() {
        let plan = ConfirmedPlan::for_test(ExecutionShape::ReadOnly, Vec::new());
        let platform = crate::platform::testing::FakePlatform::with_target(Vec::new());
        let outcome = run(&platform, Path::new("memory"), &plan);
        assert_eq!(outcome.state(), ExecutionState::Unwritten);
        assert_eq!(outcome.failure(), Some(FailureKind::Refused));
        assert!(
            outcome
                .reason()
                .is_some_and(|why| why.contains("read-only"))
        );
    }

    fn table_step(region: diskedit_core::region::Region) -> Step {
        Step::new(
            StepKind::WriteTable {
                format: crate::app::observe::TableFormat::Mbr,
                intent: crate::app::decide::TableWriteIntent::Edit,
                segment_size: 512,
                stamp: [0; 32],
                segments: vec![crate::app::decide::plan::step::TableSegment {
                    region,
                    bytes: vec![0; 512],
                }],
            },
            vec![region],
        )
    }

    fn copy_step(start_lba: u64) -> Step {
        Step::new(
            StepKind::CopyPartition {
                source: 1,
                source_lba: 100,
                start_lba,
                sectors: 1,
                chunk: 512,
            },
            vec![diskedit_core::region::Region::sized(start_lba * 512, 512).expect("复制区间")],
        )
    }

    #[test]
    fn duplicate_table_and_data_steps_are_refused_before_any_open_or_write() {
        let region = diskedit_core::region::Region::sized(0, 512).expect("表区间");
        let table = table_step(region);
        let cases = [
            (
                ExecutionShape::Table,
                vec![table.clone(), table_step(region)],
            ),
            (
                ExecutionShape::Relocation,
                vec![copy_step(200), copy_step(300), table],
            ),
        ];
        for (shape, steps) in cases {
            let plan = ConfirmedPlan::for_test(shape, steps);
            let initial = vec![0xa5; 4096];
            let platform = crate::platform::testing::FakePlatform::with_target(initial.clone());
            let outcome = run(&platform, Path::new("memory"), &plan);
            assert_eq!(outcome.state(), ExecutionState::Unwritten);
            assert_eq!(outcome.failure(), Some(FailureKind::Refused));
            assert!(
                outcome
                    .reason()
                    .is_some_and(|why| why.contains("more than one"))
            );
            assert_eq!(
                platform
                    .target
                    .as_ref()
                    .expect("内存目标")
                    .lock()
                    .unwrap()
                    .as_slice(),
                initial,
                "计数拒绝不得改动目标字节"
            );
            assert!(
                platform.files.lock().unwrap().is_empty(),
                "计数拒绝不得创建恢复记录"
            );
        }
    }
}
