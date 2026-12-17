//! 确认：把计划与其摘要、目标身份绑定后交给执行层。
//!
//! 只有 [`confirm`] 能产出 [`ConfirmedPlan`]；执行层只接受该类型。

use diskedit_core::evidence::Observation;
use diskedit_core::fingerprint::Fingerprint;

use super::binding::RecordBinding;
use super::model::{ExecutionShape, Plan, WriteContext};
use super::refusal::Refusal;
use super::step::Step;

/// 已确认、可执行的计划。
///
/// 只能由 [`confirm`] 产出；不实现 `Clone`，一份确认不会复制成两份可执行副本。
#[derive(Debug)]
pub struct ConfirmedPlan {
    steps: Vec<Step>,
    request: [u8; 32],
    /// 跨阶段续跑时记录体允许出现的原完整计划摘要；`None` 表示普通完整计划。
    record_original: Option<[u8; 32]>,
    /// 本计划所属完整操作的请求摘要；普通计划等于 `request`，续跑时为原值。
    full_request: [u8; 32],
    /// 已核对的阶段附件摘要；与 `record_original` 同时存在。
    stage_resume: Option<[u8; 32]>,
    identity: Fingerprint,
    shape: ExecutionShape,
    context: Option<WriteContext>,
    resize_binding: Option<Vec<u8>>,
    resumed_scene: bool,
    record_binding: Option<RecordBinding>,
}

impl ConfirmedPlan {
    pub fn steps(&self) -> &[Step] {
        &self.steps
    }

    /// 记录的比对值：跨次重跑稳定的请求摘要。
    pub fn request_digest(&self) -> [u8; 32] {
        self.request
    }

    /// 记录体允许的摘要集合：当前步骤摘要，以及经判定层核对的原完整计划摘要。
    ///
    /// 执行层只在复用已有记录时接受其中任一值；新记录体仍使用 [`Self::request_digest`]，
    /// 不会把原完整摘要写成当前剩余步骤的摘要。
    pub(crate) fn accepted_record_digests(&self) -> Vec<[u8; 32]> {
        let mut digests = vec![self.request];
        if let Some(original) = self.record_original
            && original != self.request
        {
            digests.push(original);
        }
        digests
    }

    /// 经判定层授权的原完整计划摘要；普通计划为 `None`。
    pub(crate) fn record_original_digest(&self) -> Option<[u8; 32]> {
        self.record_original
    }

    /// 当前剩余步骤经判定层核对的阶段摘要；普通计划为 `None`。
    pub(crate) fn stage_resume_digest(&self) -> Option<[u8; 32]> {
        self.stage_resume
    }

    /// 某个内容阶段步骤子序列的请求摘要，并把它编码进既有 intent 字节。
    ///
    /// 完整 resize 计划的记录体仍绑定完整摘要；其 FS/PV 意图帧从第一次建立起就
    /// 携带该单个步骤的摘要，供表提交后的剩余阶段核对。步骤下标由执行器的唯一
    /// 内容步骤检查给出；核对失败按无效计划返回，不只依赖调试断言。
    pub(crate) fn bound_stage_intent(
        &self,
        step_index: usize,
        base: &[u8],
    ) -> Result<Vec<u8>, String> {
        let step = self.steps.get(step_index).ok_or_else(|| {
            format!("the content step index {step_index} is outside the confirmed plan")
        })?;
        let digest = super::digest::stage_request_digest(self.identity, std::slice::from_ref(step));
        if let Some(resume) = self.stage_resume
            && resume != digest
        {
            return Err(
                "the confirmed stage resume digest does not bind the requested step".to_owned(),
            );
        }
        let old_bytes =
            if let crate::app::decide::StepKind::LvmGrowChain { old_bytes, .. } = &step.kind {
                *old_bytes
            } else {
                0
            };
        Ok(crate::app::recovery::bind_stage_intent_parts(
            base,
            digest,
            self.full_request,
            old_bytes,
        ))
    }

    pub fn identity(&self) -> Fingerprint {
        self.identity
    }

    /// 判定层留下的写前现场；记录链恢复计划可只带占用现场。
    pub fn context(&self) -> Option<&WriteContext> {
        self.context.as_ref()
    }

    pub(crate) fn shape(&self) -> ExecutionShape {
        self.shape
    }

    /// 首次判定绑定的 `resize` 阶段意图帧；执行层把它写进首个记录并在表提交后保留。
    pub(crate) fn resize_binding(&self) -> Option<&[u8]> {
        self.resize_binding.as_deref()
    }

    pub(crate) fn resumed_scene(&self) -> bool {
        self.resumed_scene
    }

    /// 确认时绑定的记录字节、身份与解析区间。
    pub(crate) fn record_binding(&self) -> Option<&RecordBinding> {
        self.record_binding.as_ref()
    }

    /// 执行器守卫测试的输入；生产确认值只能由 [`confirm`] 产出。
    #[cfg(test)]
    pub(crate) fn for_test(shape: ExecutionShape, steps: Vec<Step>) -> Self {
        Self {
            steps,
            request: [0; 32],
            record_original: None,
            full_request: [0; 32],
            stage_resume: None,
            identity: Fingerprint::strong([0x42; 32]),
            shape,
            context: None,
            resize_binding: None,
            resumed_scene: false,
            record_binding: None,
        }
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
    let observed = match current {
        Observation::Known { value, .. } => *value,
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
    let request = plan.request_digest();
    let record_original = plan.record_original_digest();
    let resumed_scene = plan.resumed_scene();
    let resize_binding = plan.resize_binding().map(<[u8]>::to_vec);
    let record_binding = plan.record_binding().cloned();
    Ok(ConfirmedPlan {
        steps: plan.steps().to_vec(),
        request,
        record_original,
        full_request: record_original.unwrap_or(request),
        stage_resume: plan.stage_resume_digest(),
        identity: planned,
        shape: plan.shape(),
        context: plan.context().cloned(),
        resize_binding,
        resumed_scene,
        record_binding,
    })
}
