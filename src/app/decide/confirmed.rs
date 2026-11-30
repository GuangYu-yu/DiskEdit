//! 确认：把计划与其摘要、目标身份绑定后交给执行层。
//!
//! 只有 [`confirm`] 能产出 [`ConfirmedPlan`]；执行层只接受该类型。

use diskedit_core::evidence::{Generation, Observation, Source};
use diskedit_core::fingerprint::Fingerprint;

use super::OccupancySnapshot;
use super::plan::{PartitionGeometry, Plan};
use super::refusal::Refusal;
use super::step::Step;

/// 已确认、可执行的计划。
///
/// 只能由 [`confirm`] 产出；不实现 `Clone`，一份确认不会复制成两份可执行副本。
#[derive(Debug, PartialEq, Eq)]
pub struct ConfirmedPlan {
    steps: Vec<Step>,
    digest: [u8; 32],
    request_digest: [u8; 32],
    identity: Fingerprint,
    /// 确认时身份观测的来源与代次；执行层据此判断重验观测是否落在同一序列上。
    identity_source: Source,
    identity_generation: Generation,
    occupancy: Option<OccupancySnapshot>,
    stamp: Option<[u8; 32]>,
    geometry: Vec<PartitionGeometry>,
}

impl ConfirmedPlan {
    pub fn steps(&self) -> &[Step] {
        &self.steps
    }

    pub fn digest(&self) -> [u8; 32] {
        self.digest
    }

    /// 记录的比对值：跨次重跑稳定的请求摘要。
    pub fn request_digest(&self) -> [u8; 32] {
        self.request_digest
    }

    pub fn identity(&self) -> Fingerprint {
        self.identity
    }

    /// 确认时身份观测的来源；执行层重验时核对来源语义。
    pub fn identity_source(&self) -> Source {
        self.identity_source
    }

    /// 确认时身份观测的代次；执行期重探所得代次不得早于它。
    pub fn identity_generation(&self) -> Generation {
        self.identity_generation
    }

    /// 判定层留下的占用现场；`None` 表示这份计划不涉及占用比对。
    pub fn occupancy(&self) -> Option<&OccupancySnapshot> {
        self.occupancy.as_ref()
    }

    /// 计划期的整表摘要；`None` 表示这份计划不要求比对表内容。
    pub fn stamp(&self) -> Option<[u8; 32]> {
        self.stamp
    }

    /// 计划期受影响分区的几何；空表示没有可核对的分区表几何。
    pub fn geometry(&self) -> &[PartitionGeometry] {
        &self.geometry
    }
}

/// 校验确认旗标、目标身份与计划摘要。
pub fn confirm(
    plan: Plan,
    confirmed: bool,
    current: &Observation<Fingerprint>,
) -> Result<ConfirmedPlan, Refusal> {
    if !confirmed {
        return Err(Refusal::ConfirmationRequired);
    }
    if !plan.digest_is_current() {
        return Err(Refusal::PlanDigestMismatch);
    }
    let planned = plan.identity().ok_or_else(|| Refusal::IdentityUnprovable {
        why: "a read-only plan cannot be confirmed as a write plan".to_owned(),
    })?;
    let (observed, source, generation) = match current {
        Observation::Known {
            value,
            source,
            generation,
        } => (*value, *source, *generation),
        Observation::Unknown { why } => {
            return Err(Refusal::IdentityUnprovable { why: why.clone() });
        }
        Observation::NotApplicable { why } => {
            return Err(Refusal::IdentityUnprovable { why: why.clone() });
        }
    };
    if !planned.matches(observed) {
        return Err(Refusal::IdentityChanged);
    }
    Ok(ConfirmedPlan {
        steps: plan.steps().to_vec(),
        digest: plan.digest(),
        request_digest: plan.request_digest(),
        identity: planned,
        identity_source: source,
        identity_generation: generation,
        occupancy: plan.occupancy().cloned(),
        stamp: plan.stamp(),
        geometry: plan.geometry().to_vec(),
    })
}
