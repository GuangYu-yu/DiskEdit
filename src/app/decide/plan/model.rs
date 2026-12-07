//! 已判定的计划：有序步骤、摘要与目标身份。
//!
//! 写目标的计划必须携带可写身份（设备事实或受控声明名）；只读计划不带身份。构造时
//! 计算摘要，之后不再改动步骤，确认阶段只做比对。

use diskedit_core::fingerprint::Fingerprint;

use super::identity::WriteIdentity;

use super::super::OccupancySnapshot;
use super::digest::plan_digest;
use super::step::Step;

/// 计划期读到的受影响分区几何。
///
/// 执行层在首个写目标字节的步骤前重读分区表，逐个核对这些分区的起点与长度；
/// 任一不符即拒绝。只记录观察到的现状，不记录计划写后的目标值。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PartitionGeometry {
    pub number: u32,
    pub start_lba: u64,
    pub sectors: u64,
}

/// 一份有序计划。
#[derive(Clone, Debug)]
pub struct Plan {
    steps: Vec<Step>,
    digest: [u8; 32],
    identity: Option<Fingerprint>,
    /// 跨次重跑稳定的请求摘要；没有时为 `None`，记录退回使用完整摘要。
    request: Option<[u8; 32]>,
    /// 计划期的占用现场；`None` 表示这份计划没有采集占用（不适用），
    /// 与探测读不出的 [`crate::platform::Occupancy::Unknown`] 不同。
    occupancy: Option<OccupancySnapshot>,
    /// 计划期整张分区表的摘要；执行端在首个写步骤前重算并比对。`None` 表示这份
    /// 计划不涉及表内容（例如恢复流程），执行端不会凭它放行文件系统写入。
    stamp: Option<[u8; 32]>,
    /// 计划期受影响分区的起点与长度；执行端重读分区表后逐项比对。
    geometry: Vec<PartitionGeometry>,
}

impl Plan {
    /// 构造会写目标的计划；身份必须是可写计划身份（设备事实或受控声明名）。
    ///
    /// 整表摘要由判定层在构造期一并给出，执行端据此在首个写步骤前拒绝已被改写的
    /// 目标。没有摘要的写计划只有 [`Self::recover_write`] 一个出口（D6）。
    pub fn write(
        steps: Vec<Step>,
        identity: impl Into<WriteIdentity>,
        stamp: [u8; 32],
    ) -> Result<Self, super::super::Refusal> {
        Self::build(steps, identity, Some(stamp))
    }

    /// 构造以恢复记录为凭据的写计划（D6 豁免）。
    ///
    /// 回滚与表区回放的写入凭据是记录链本身：帧摘要与前像核对已在写入路径完成，
    /// 再要求一份计划期整表摘要就是第二份表示。除此之外的写计划必须走
    /// [`Self::write`] 携带摘要。
    pub fn recover_write(
        steps: Vec<Step>,
        identity: impl Into<WriteIdentity>,
    ) -> Result<Self, super::super::Refusal> {
        Self::build(steps, identity, None)
    }

    fn build(
        steps: Vec<Step>,
        identity: impl Into<WriteIdentity>,
        stamp: Option<[u8; 32]>,
    ) -> Result<Self, super::super::Refusal> {
        validate_steps(&steps)?;
        let identity = identity.into().inner();
        let digest = plan_digest(Some(identity), &steps);
        Ok(Self {
            steps,
            digest,
            identity: Some(identity),
            request: None,
            occupancy: None,
            stamp,
            geometry: Vec::new(),
        })
    }

    /// 构造只读计划。
    pub fn read_only(steps: Vec<Step>) -> Self {
        let digest = plan_digest(None, &steps);
        Self {
            steps,
            digest,
            identity: None,
            request: None,
            occupancy: None,
            stamp: None,
            geometry: Vec::new(),
        }
    }

    /// 构造落盘由外部工具或内核接口承担的计划。
    ///
    /// 这类计划同样要求确认与可写身份：外部工具会改动目标字节或目标之外的
    /// 外部状态。
    pub fn external(
        steps: Vec<Step>,
        identity: impl Into<WriteIdentity>,
    ) -> Result<Self, super::super::Refusal> {
        validate_steps(&steps)?;
        let identity = identity.into().inner();
        let digest = plan_digest(Some(identity), &steps);
        Ok(Self {
            steps,
            digest,
            identity: Some(identity),
            request: None,
            occupancy: None,
            stamp: None,
            geometry: Vec::new(),
        })
    }

    /// 绑定跨次稳定的请求摘要；记录用它判断能否续跑。
    pub fn with_request_digest(mut self, request: [u8; 32]) -> Self {
        self.request = Some(request);
        self
    }

    /// 绑定计划期的占用现场；执行层在写表前据此比对。
    pub fn with_occupancy(mut self, occupancy: OccupancySnapshot) -> Self {
        self.occupancy = Some(occupancy);
        self
    }

    /// 绑定计划期受影响分区的几何；执行层重读分区表后逐项比对。
    pub fn with_geometry(mut self, geometry: Vec<PartitionGeometry>) -> Self {
        self.geometry = geometry;
        self
    }

    pub fn steps(&self) -> &[Step] {
        &self.steps
    }

    pub fn digest(&self) -> [u8; 32] {
        self.digest
    }

    /// 记录的比对值：优先请求摘要，否则完整计划摘要。
    pub fn request_digest(&self) -> [u8; 32] {
        self.request.unwrap_or(self.digest)
    }

    pub fn identity(&self) -> Option<Fingerprint> {
        self.identity
    }

    /// 计划期的占用现场；`None` 表示这份计划不涉及占用比对。
    pub fn occupancy(&self) -> Option<&OccupancySnapshot> {
        self.occupancy.as_ref()
    }

    /// 计划期的整表摘要；`None` 表示这份计划不要求比对表内容。
    pub fn stamp(&self) -> Option<[u8; 32]> {
        self.stamp
    }

    /// 计划期受影响分区的几何；空表示这份计划没有可核对的分区表几何。
    pub fn geometry(&self) -> &[PartitionGeometry] {
        &self.geometry
    }

    /// 是否包含写目标字节的步骤。
    ///
    /// 恢复步骤按记录回写、访问方式记为外部状态，但它们声明的区间就是要写的
    /// 目标区间，因此也计入。
    pub fn writes_target(&self) -> bool {
        self.steps
            .iter()
            .any(|step| step.access().writes_target_bytes() || !step.regions.is_empty())
    }

    /// 摘要是否与当前步骤一致。
    pub fn digest_is_current(&self) -> bool {
        plan_digest(self.identity, &self.steps) == self.digest
    }
}

/// 写出前的步骤集合自洽检查：空集合、重复步骤与缺失区间都不是一份可执行计划。
///
/// 空计划会让确认与记录都成立却无事可做；同一步骤出现两次会在执行时重复写同一
/// 区间；会改写目标字节的步骤不声明区间，计划就说不清这一步要写到哪里。三者都
/// 在计划成形处拒绝。是否“改写目标字节”只由 `Access::writes_target_bytes` 判定，
/// 这里不再维护第二份变体清单。
fn validate_steps(steps: &[Step]) -> Result<(), super::super::Refusal> {
    if steps.is_empty() {
        return Err(super::super::Refusal::PlanEmpty);
    }
    // 一份计划至多一个 LVM 步骤：PV 缩链与 PV 增长链互斥，两个一起排会在锁内
    // 互相改对方刚动过的元数据。
    let lvm_count = steps.iter().filter(|step| step.kind.is_lvm()).count();
    if lvm_count > 1 {
        return Err(super::super::Refusal::PlanMultipleLvmSteps);
    }
    for (index, step) in steps.iter().enumerate() {
        if steps[..index].contains(step) {
            return Err(super::super::Refusal::PlanDuplicateStep);
        }
        if step.access().writes_target_bytes() && step.regions.is_empty() {
            return Err(super::super::Refusal::PlanWriteStepWithoutRegion);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use diskedit_core::fingerprint::StrongFingerprint;
    use diskedit_core::region::Region;

    use super::super::step::StepKind;
    use super::*;
    use crate::app::decide::Refusal;
    use crate::app::decide::plan::identity::DeclaredIdentity;

    fn identity() -> StrongFingerprint {
        Fingerprint::strong([0x21; 32])
            .try_strong()
            .expect("设备事实指纹可收窄")
    }

    #[test]
    fn unusable_fingerprint_cannot_narrow_to_a_write_identity() {
        // 不可用等级既收窄不出 Attested，也包装不成 Declared。
        let unusable = Fingerprint::unusable([0x11; 32]);
        assert!(unusable.try_strong().is_none());
        assert!(DeclaredIdentity::from_declared(unusable).is_none());
    }

    fn write_step() -> Step {
        Step::new(
            StepKind::VerifyRecord {
                token: "abc".to_owned(),
            },
            vec![Region::sized(0, 512).expect("区间")],
        )
    }

    #[test]
    fn an_empty_plan_is_refused_before_it_can_be_confirmed() {
        assert!(matches!(
            Plan::write(Vec::new(), identity(), [0; 32]),
            Err(Refusal::PlanEmpty)
        ));
        assert!(matches!(
            Plan::external(Vec::new(), identity()),
            Err(Refusal::PlanEmpty)
        ));
    }

    #[test]
    fn a_repeated_step_is_refused() {
        let step = write_step();
        assert!(matches!(
            Plan::write(vec![step.clone(), step], identity(), [0; 32]),
            Err(Refusal::PlanDuplicateStep)
        ));
    }

    fn lvm_shrink_step(region: Region) -> Step {
        Step::new(
            StepKind::LvmPvShrink {
                partition: 1,
                start_bytes: 0,
                bytes: 1024,
            },
            vec![region],
        )
    }

    #[test]
    fn a_plan_carries_at_most_one_lvm_step() {
        let region = Region::sized(0, 512).expect("区间");
        let grow = Step::new(
            StepKind::LvmGrowChain {
                partition: 1,
                start_bytes: 0,
                old_bytes: 512,
                new_bytes: 1024,
                grow_lv: false,
                lv: None,
            },
            vec![region],
        );
        assert!(matches!(
            Plan::write(vec![lvm_shrink_step(region), grow], identity(), [0; 32]),
            Err(Refusal::PlanMultipleLvmSteps)
        ));
    }

    #[test]
    fn a_write_step_without_a_region_is_refused_with_its_own_cause() {
        let step = Step::new(
            StepKind::GrowFilesystem {
                partition: 1,
                filesystem: diskedit_core::fs::FsKind::Ext,
                bytes: 512,
            },
            Vec::new(),
        );
        assert!(matches!(
            Plan::write(vec![step], identity(), [0; 32]),
            Err(Refusal::PlanWriteStepWithoutRegion)
        ));
    }

    #[test]
    fn a_distinct_step_set_is_accepted() {
        let first = write_step();
        let second = Step::new(StepKind::Inspect, Vec::new());
        let plan = Plan::write(vec![first, second], identity(), [0x5a; 32])
            .expect("互不相同的步骤可成计划");
        assert_eq!(plan.stamp(), Some([0x5a; 32]));
        assert_eq!(plan.steps().len(), 2);
    }

    #[test]
    fn only_the_record_chain_constructor_omits_the_table_stamp() {
        // D6：写计划默认携带整表摘要；恢复写计划是唯一豁免，凭据在记录链。
        let step = write_step();
        let planned = Plan::write(vec![step.clone()], identity(), [0x11; 32]).expect("写计划");
        assert_eq!(planned.stamp(), Some([0x11; 32]));
        let recovered = Plan::recover_write(vec![step], identity()).expect("恢复写计划");
        assert_eq!(recovered.stamp(), None);
    }
}
