//! 判定层：把请求与事实快照变成只读报告、可执行计划或一条拒绝。
//!
//! 判定只做纯计算，不读盘、不运行外部程序。计划在这里成形并被摘要绑定，
//! 执行层只接受已确认的计划值。
//!
//! 模块按归属分三组：[`command`] 负责具体命令的规划，[`plan`] 持有计划、步骤、
//! 身份与摘要值，[`admission`] 负责恢复、回放、释放与只读检查的准入。报告值
//! 单独放在 [`report_value`]，避免与 `app::report` 的渲染层同名。

pub mod admission;
pub mod command;
pub mod plan;
pub mod report_value;

use crate::app::observe::{PriorRecord, PriorState};

/// 已有记录对写命令的准入结论。
pub(crate) enum PriorAdmission {
    /// 没有记录，可以开始新事务。
    Fresh,
    /// 未收尾记录；只有与产它的原计划一致才能续跑。
    Resume(PriorRecord),
    /// 不可续跑，附拒绝原因。
    Refused(Refusal),
}

/// 普通写命令对已有记录的唯一分类。
///
/// 终态记录即使尚未删除，也必须先经恢复入口清理，不能被新事务覆盖；未收尾记录
/// 交调用方核对是否就是同一条计划。
pub(crate) fn prior_admission(prior: &PriorState, path: impl Fn() -> String) -> PriorAdmission {
    match prior {
        PriorState::Absent => PriorAdmission::Fresh,
        PriorState::Unreadable { why } => {
            if why.foreign {
                PriorAdmission::Refused(Refusal::RecordForeign {
                    why: "format: the record magic is not the current record format, so the \
                          record is foreign and was not decoded — keep it for manual inspection; \
                          no write may adopt or overwrite it; `diskedit release` archives it as \
                          `record.<N>.abandoned` without `--discard-replay` to clear the active slot"
                        .to_owned(),
                })
            } else {
                PriorAdmission::Refused(Refusal::RecordUnreadable {
                    path: path(),
                    why: why.message.clone(),
                })
            }
        }
        PriorState::Present(record) if !record.pending => {
            PriorAdmission::Refused(Refusal::RecordConflict { path: path() })
        }
        PriorState::Present(record) => PriorAdmission::Resume(record.clone()),
    }
}

/// 普通写命令对已有计划的准入规则。
///
/// `pending` 记录只允许摘要相同的原计划续跑；其余记录先收尾。分类与期限由
/// [`prior_admission`] 统一给出。
pub(crate) fn prior_target_matches(
    record: &PriorRecord,
    expected_identity: Option<Fingerprint>,
) -> bool {
    // 来源标记参与比较：设备事实与声明名不能互认，声明名必须逐字节相同。
    expected_identity.is_some_and(|expected| expected.matches(record.target))
}

/// 无写步骤可构造时，已有记录不能被 `Unchanged` 掩盖。
///
/// `Absent` 才允许 no-op；`Unreadable` 保留读取成因，`Present` 无论 pending 还是
/// 终态都走普通写计划的分类。pending 记录即使摘要恰好相同也返回冲突：没有当前
/// 步骤可执行，就没有合法的自动收尾动作。
pub(crate) fn existing_record_blocks_noop(
    prior: &PriorState,
    identity: Option<Fingerprint>,
    path: impl Fn() -> String,
) -> Option<Decision> {
    if matches!(prior, PriorState::Absent) {
        return None;
    }
    let digest = match prior {
        PriorState::Present(record) => record.plan_digest,
        PriorState::Unreadable { .. } => [0; 32],
        PriorState::Absent => return None,
    };
    match admit_prior_plan(prior, digest, identity, &path) {
        Ok(_) => Some(Decision::Refuse(Refusal::RecordConflict { path: path() })),
        Err(refusal) => Some(Decision::Refuse(refusal)),
    }
}

/// 返回 `true` 当且仅当 pending 记录的目标、摘要与阶段关系全部匹配并被本次计划接管。
pub(crate) fn admit_prior_plan(
    prior: &PriorState,
    request_digest: [u8; 32],
    expected_identity: Option<Fingerprint>,
    path: impl Fn() -> String,
) -> Result<bool, Refusal> {
    admit_prior_plan_with_stage(prior, request_digest, expected_identity, None, None, path)
}

/// 普通计划只接受记录体摘要等于当前请求摘要。
///
/// `stage_digest` 为 `Some` 时表示当前是表已提交后的剩余阶段：记录体必须是调用
/// 方从同一授权关系取得的 `original_digest`，且最近一条阶段意图（含非不可逆占位）
/// 必须携带当前步骤摘要附件。附件缺失的记录、附件/原摘要不符以及目标不符都按
/// 冲突拒绝；这里没有“任意 prior_digest 覆盖”，也不接受调用方任意指定一个原摘要。
#[doc(hidden)]
pub fn admit_prior_plan_with_stage(
    prior: &PriorState,
    request_digest: [u8; 32],
    expected_identity: Option<Fingerprint>,
    original_digest: Option<[u8; 32]>,
    stage_digest: Option<[u8; 32]>,
    path: impl Fn() -> String,
) -> Result<bool, Refusal> {
    match prior_admission(prior, &path) {
        PriorAdmission::Fresh => Ok(false),
        PriorAdmission::Resume(record) => {
            let target_matches = prior_target_matches(&record, expected_identity);
            let digest_matches = match (original_digest, stage_digest) {
                (Some(original), Some(stage)) => {
                    stage == request_digest
                        && record.plan_digest == original
                        && crate::app::recovery::recorded_stage_digest(record.intent.as_deref())
                            == Some(stage)
                        && crate::app::recovery::recorded_stage_original(record.intent.as_deref())
                            == Some(original)
                }
                // 只有普通完整计划允许走记录体摘要相等；剩余阶段调用方必须
                // 同时提供原摘要与阶段摘要，缺任一项都不能降级成宽松比较。
                _ => {
                    original_digest.is_none()
                        && stage_digest.is_none()
                        && record.plan_digest == request_digest
                }
            };
            if target_matches && digest_matches {
                Ok(true)
            } else {
                Err(Refusal::RecordConflict { path: path() })
            }
        }
        PriorAdmission::Refused(refusal) => Err(refusal),
    }
}

/// 把写命令自身的拒绝与盘上已有恢复记录的准入事实合并成一条不遮蔽记录的结论。
///
/// `prior` 由调用方对同一份已采集快照调用 [`prior_admission`] 求得，本函数只做纯组合，
/// 不再读盘或重采快照。记录本身不可读、外来或冲突时优先报告记录拒绝；盘上存在
/// 未收尾记录且命令自身拒绝不是记录类拒绝时，保留原拒绝成因与退出码并附上记录恢复指引。
pub(crate) fn with_prior_record_context(
    prior: PriorAdmission,
    record_bytes: Option<&[u8]>,
    target_bytes: u64,
    path: &str,
    decision: Decision,
) -> Decision {
    match prior {
        PriorAdmission::Fresh => decision,
        PriorAdmission::Refused(refusal) => match decision {
            Decision::Refuse(inner) if is_record_refusal(&inner) => Decision::Refuse(inner),
            Decision::Refuse(_)
            | Decision::Report { .. }
            | Decision::Execute { .. }
            | Decision::Unchanged { .. } => Decision::Refuse(refusal),
        },
        PriorAdmission::Resume(record) => match decision {
            Decision::Refuse(refusal) if !is_record_refusal(&refusal) => {
                let hint = cursor_resume_hint(&record, record_bytes, target_bytes);
                Decision::Refuse(Refusal::WithRecordContext {
                    primary: Box::new(refusal),
                    path: path.to_owned(),
                    resume_hint: hint.to_owned(),
                })
            }
            Decision::Refuse(_)
            | Decision::Report { .. }
            | Decision::Execute { .. }
            | Decision::Unchanged { .. } => decision,
        },
    }
}

fn is_record_refusal(refusal: &Refusal) -> bool {
    matches!(
        refusal,
        Refusal::RecordNotFound { .. }
            | Refusal::RecordStoreMissing { .. }
            | Refusal::RecordDirectoryUnresolved { .. }
            | Refusal::RecordUnreadable { .. }
            | Refusal::RecordUnavailable { .. }
            | Refusal::RecordDamaged { .. }
            | Refusal::RecordForeign { .. }
            | Refusal::RecordConflict { .. }
            | Refusal::RecoveryRefused { .. }
            | Refusal::WithRecordContext { .. }
    )
}

/// 游标可续搬移记录沿用统一的恢复分类与重跑指引；其他未收尾记录指引先看 `records show`。
fn cursor_resume_hint(
    record: &PriorRecord,
    record_bytes: Option<&[u8]>,
    target_bytes: u64,
) -> &'static str {
    if !record.table_preimage
        && record.target.try_strong().is_some()
        && let Some(bytes) = record_bytes
    {
        let disposition = diskedit_core::record::recover(
            bytes,
            diskedit_core::record::RecoveryExpectation::new(record.target, target_bytes),
        );
        if matches!(
            diskedit_core::record::recovery_class(&disposition),
            diskedit_core::record::RecoveryClass::RelocationResume { has_cursor: true }
        ) {
            return admission::undo::RELOCATION_CURSOR_RESUME_GUIDANCE;
        }
    }
    "run `diskedit records show` first and follow the recovery guidance for the record before retrying"
}

pub(crate) use plan::ExecutionShape;
pub use plan::confirmed::{ConfirmedPlan, confirm};
pub use plan::identity::{DeclaredIdentity, WriteIdentity};
pub use plan::refusal::Refusal;
pub use plan::step::{Access, LvGrowTarget, PropertyValue, Step, StepKind, TableWriteIntent};
pub use plan::{GeometryExpectation, Plan, RecordBinding, WriteContext};
pub use report_value::Report;

use diskedit_core::fingerprint::Fingerprint;
use diskedit_core::region::{Region, RegionError};

#[cfg(test)]
mod tests;

use crate::app::observe::PartitionUsageFacts;
use crate::platform::Occupancy;

/// 1 MiB 的字节数。
pub(crate) const MIB: u64 = 1024 * 1024;

/// 由字节起点与长度构造区间。
///
/// 判定层只消费观察层给出的表项几何；越界的表项在这里转成结构化拒绝，而不是
/// panic。这是判定层唯一的区间构造入口，所有调用点共用同一份映射。
pub(crate) fn region_of_span(start: u64, len: u64) -> Result<Region, Refusal> {
    Region::sized(start, len).map_err(|error| match error {
        RegionError::Overflow { .. } => Refusal::GeometryUnknown {
            why: "the region end overflows the byte offset".to_owned(),
        },
        RegionError::Inverted { .. } => Refusal::GeometryUnknown {
            why: "the region start exceeds its end".to_owned(),
        },
    })
}

/// 未给出 `--chunk` 时搬移/复制内容的块大小。
pub(crate) const DEFAULT_CHUNK: u64 = 4 << 20;

/// 把观测指纹收窄成可构造写计划的身份。
///
/// 设备事实指纹收窄成 [`WriteIdentity::Attested`]；观测路径已核对为"块设备且无事实
/// 身份、给了别名"的声明名包装成 [`WriteIdentity::Declared`]；不可用等级与读不出的
/// 身份在这里拒绝，类型上构造不出写计划。
pub(crate) fn write_identity(identity: Fingerprint) -> Result<WriteIdentity, Refusal> {
    if let Some(attested) = identity.try_strong() {
        return Ok(WriteIdentity::Attested(attested));
    }
    if let Some(declared) = DeclaredIdentity::from_declared(identity) {
        return Ok(WriteIdentity::Declared(declared));
    }
    Err(Refusal::IdentityUnprovable {
        why: "target identity is insufficient for the plan".to_owned(),
    })
}

/// 计划期读到的一次占用现场。
///
/// `scope` 说明占用结论是按哪个对象探测的；`occupancy` 是当时的结论，其中
/// [`Occupancy::Unknown`] 表示读不出，不是空闲。涉及单个分区时另记该分区的使用
/// 事实（设备形态带挂载与 swap，镜像形态只带内容），未涉及单个分区时为 `None`。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OccupancySnapshot {
    pub scope: OccupancyScope,
    pub occupancy: Occupancy,
    pub partition: Option<PartitionUsageFacts>,
    pub extra_partitions: Vec<PartitionUsageFacts>,
}

/// 计划期占用结论的探测对象。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OccupancyScope {
    /// 目标本身（整盘或镜像）。
    Target,
    /// 目标本身，按 LVM 收尾的占用判定：DM 栈持有的 loop 不算占用。
    TargetLvm,
    /// 目标本身优先；其结论为空闲时取该分区的设备节点（PV 的分区级持有者）。
    TargetThenPartition { number: u32 },
}

/// 一次判定的结果。
#[derive(Clone, Debug)]
pub enum Decision {
    /// 只读命令的报告与审计计划。
    Report { plan: Plan, report: Report },
    /// 会改变目标或外部状态的计划，执行前需确认。
    Execute {
        plan: Plan,
        /// 成功后的唯一一句人读摘要。
        note: String,
    },
    /// 请求已经是目标状态，无需写入。
    Unchanged { note: String },
    /// 拒绝，并带上固定成因。
    Refuse(Refusal),
}
