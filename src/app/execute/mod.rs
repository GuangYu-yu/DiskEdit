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
pub use write::WriteChannel;

use std::path::Path;

use crate::app::decide::{ConfirmedPlan, StepKind};
use crate::app::observe::RecoverMode;
use crate::platform::{Platform, PlatformError};

/// 执行一份已确认的计划：按计划形态挑选唯一执行器。
///
/// 形态判定集中在 [`shape`]，优先级就是那里的判定次序；调用方只交出计划。
pub fn run(platform: &dyn Platform, target: &Path, plan: &ConfirmedPlan) -> Outcome {
    match shape(plan) {
        Shape::Recover(RecoverMode::Release { .. }) => release::run(platform, target, plan),
        Shape::Recover(RecoverMode::Undo | RecoverMode::ReplayTableOnly) => {
            undo::run(platform, target, plan)
        }
        Shape::PvOnline => resize::run_pv_online(platform, plan),
        Shape::OnlineTable => resize::run_online(platform, plan),
        Shape::Online => filesystem::run_online(platform, plan),
        Shape::FilesystemOrLvmTable => resize::run(platform, target, plan),
        Shape::Filesystem => filesystem::run(platform, target, plan),
        Shape::Lvm => lvm::run(platform, target, plan),
        Shape::Relocation => relocate::run(platform, target, plan),
        Shape::Table => table::run(platform, target, plan),
    }
}

/// 计划形态：一份计划只会落到其中一种，由 [`shape`] 按优先级判出。
enum Shape {
    /// 恢复记录；回滚与表区回放共用一条回放通路，放弃不写目标字节。
    Recover(RecoverMode),
    /// 在线 PV 几何。
    PvOnline,
    /// 已挂载分区的几何调整。
    OnlineTable,
    /// 已挂载分区上的文件系统调整。
    Online,
    /// 文件系统链或 PV 链带表写。
    FilesystemOrLvmTable,
    /// 只动文件系统。
    Filesystem,
    /// 只动 PV 链。
    Lvm,
    /// 分区搬迁。
    Relocation,
    /// 只写表。
    Table,
}

fn shape(plan: &ConfirmedPlan) -> Shape {
    let steps = plan.steps();
    let has = |matched: fn(&StepKind) -> bool| steps.iter().any(|step| matched(&step.kind));
    if let Some(mode) = steps.iter().find_map(|step| step.kind.recovery_mode()) {
        return Shape::Recover(mode);
    }
    let filesystem = has(|kind| {
        matches!(
            kind,
            StepKind::MakeFilesystem { .. }
                | StepKind::GrowFilesystem { .. }
                | StepKind::ShrinkFilesystem { .. }
                | StepKind::RebuildSwap { .. }
                | StepKind::SetProperty { .. }
        )
    });
    let table = has(|kind| matches!(kind, StepKind::WriteTable { .. }));
    let online = has(|kind| {
        matches!(
            kind,
            StepKind::GrowFilesystemOnline { .. } | StepKind::ShrinkFilesystemOnline { .. }
        )
    });
    let lvm = has(|kind| {
        matches!(
            kind,
            StepKind::LvmPvShrink { .. } | StepKind::LvmGrowChain { .. }
        )
    });
    // 在线 PV 几何：表写 + 按分区同步内核视图 + PV 链，内核视图步是它区别于离线链的标志。
    let pv_online = lvm && has(|kind| matches!(kind, StepKind::RefreshKernelView { .. }));
    let relocation = has(|kind| {
        matches!(
            kind,
            StepKind::MovePartition { .. } | StepKind::CopyPartition { .. }
        )
    });
    if pv_online {
        // PV 被占用但未挂载：写表、同步内核视图、再让 PV 吸收新空间。
        Shape::PvOnline
    } else if online && table {
        // 已挂载分区的几何调整：表、内核视图与文件系统三步按固定次序执行。
        Shape::OnlineTable
    } else if online {
        Shape::Online
    } else if (filesystem || lvm) && table {
        Shape::FilesystemOrLvmTable
    } else if filesystem {
        Shape::Filesystem
    } else if lvm {
        Shape::Lvm
    } else if relocation {
        Shape::Relocation
    } else {
        Shape::Table
    }
}

/// 持锁后重探身份，判断计划指向的是否仍是当前目标。
///
/// 观测能自证设备事实时按事实比对；观测自证不了（或压根给不出）时，只有受控声明
/// 身份接受，其余按已变拒绝。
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
    /// 故障注入：模拟写入中途被打断。
    Injected(String),
}

impl ExecError {
    pub fn may_have_written(&self) -> bool {
        matches!(self, Self::WriteUncertain(_))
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
            | Self::IdentityChanged(why)
            | Self::Unsupported(why)
            | Self::Occupied(why)
            | Self::UsageUnknown(why)
            | Self::InvalidPlan(why)
            | Self::Io(why)
            | Self::WriteUncertain(why)
            | Self::Postcondition(why)
            | Self::Injected(why) => f.write_str(why),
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
    let kind = classify(&error);
    if touched || kind == FailureKind::NeedsRecovery {
        return Outcome::needs_recovery(error.to_string());
    }
    Outcome::unwritten(kind, error.to_string())
}

fn classify(error: &ExecError) -> FailureKind {
    match error {
        ExecError::Unsupported(_) => FailureKind::Unsupported,
        ExecError::Record(_)
        | ExecError::IdentityChanged(_)
        | ExecError::InvalidPlan(_)
        | ExecError::Occupied(_)
        | ExecError::UsageUnknown(_) => FailureKind::Refused,
        ExecError::Platform(_) | ExecError::Io(_) => FailureKind::FailedBeforeWrite,
        ExecError::WriteUncertain(_) => FailureKind::NeedsRecovery,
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
}
