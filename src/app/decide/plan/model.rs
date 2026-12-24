//! 已判定的计划：有序步骤、摘要与目标身份。
//!
//! 写目标的计划必须携带可写身份（设备事实或受控声明名）；只读计划不带身份。构造时
//! 计算摘要，步骤在摘要生成后保持不变，确认阶段只做比对。

use diskedit_core::fingerprint::Fingerprint;
use diskedit_core::table::TableSnapshot;

use super::binding::RecordBinding;
use super::identity::WriteIdentity;

use super::super::{OccupancySnapshot, Refusal};
use super::digest::plan_digest;
use super::step::{Step, StepKind};
use crate::app::observe::RecoverMode;

/// 步骤所属的执行器类别；一位代表一类。
mod group {
    pub(super) const TABLE: u8 = 1 << 0;
    pub(super) const KERNEL: u8 = 1 << 1;
    pub(super) const DATA: u8 = 1 << 2;
    pub(super) const FILESYSTEM: u8 = 1 << 3;
    pub(super) const RECOVERY: u8 = 1 << 4;
    pub(super) const LVM: u8 = 1 << 5;
}

/// 执行 shape 白名单使用的步骤类别；与 [`StepKind`] 的变体一一对应。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StepClass {
    Inspect,
    Check,
    ListRecords,
    VerifyRecord,
    ScanRecords,
    WriteTable,
    SetProperty,
    MakeFilesystem,
    GrowFilesystem,
    ShrinkFilesystem,
    RebuildSwap,
    GrowFilesystemOnline,
    ShrinkFilesystemOnline,
    LvmPvShrink,
    LvmGrowChain,
    CopyPartition,
    MovePartition,
    RefreshKernelView,
    RecoverRecords,
}

impl StepClass {
    const DATA: &'static [Self] = &[Self::CopyPartition, Self::MovePartition];
    const OFFLINE_FS: &'static [Self] = &[
        Self::SetProperty,
        Self::MakeFilesystem,
        Self::GrowFilesystem,
        Self::ShrinkFilesystem,
        Self::RebuildSwap,
    ];
    const ONLINE_FS: &'static [Self] = &[Self::GrowFilesystemOnline, Self::ShrinkFilesystemOnline];
    const LVM: &'static [Self] = &[Self::LvmPvShrink, Self::LvmGrowChain];

    fn of(kind: &StepKind) -> Self {
        match kind {
            StepKind::Inspect => Self::Inspect,
            StepKind::Check { .. } => Self::Check,
            StepKind::ListRecords => Self::ListRecords,
            StepKind::VerifyRecord { .. } => Self::VerifyRecord,
            StepKind::ScanRecords => Self::ScanRecords,
            StepKind::WriteTable { .. } => Self::WriteTable,
            StepKind::SetProperty { .. } => Self::SetProperty,
            StepKind::MakeFilesystem { .. } => Self::MakeFilesystem,
            StepKind::GrowFilesystem { .. } => Self::GrowFilesystem,
            StepKind::ShrinkFilesystem { .. } => Self::ShrinkFilesystem,
            StepKind::RebuildSwap { .. } => Self::RebuildSwap,
            StepKind::GrowFilesystemOnline { .. } => Self::GrowFilesystemOnline,
            StepKind::ShrinkFilesystemOnline { .. } => Self::ShrinkFilesystemOnline,
            StepKind::LvmPvShrink { .. } => Self::LvmPvShrink,
            StepKind::LvmGrowChain { .. } => Self::LvmGrowChain,
            StepKind::CopyPartition { .. } => Self::CopyPartition,
            StepKind::MovePartition { .. } => Self::MovePartition,
            StepKind::RefreshKernelView { .. } => Self::RefreshKernelView,
            StepKind::RecoverRecords { .. } => Self::RecoverRecords,
        }
    }

    const fn is_read_only(self) -> bool {
        matches!(
            self,
            Self::Inspect
                | Self::Check
                | Self::ListRecords
                | Self::VerifyRecord
                | Self::ScanRecords
        )
    }
}

/// 判定层选定的执行分派形态。
///
/// 每个 [`ShapeContract`] 只绑定一个值；执行层直接匹配确认计划携带的值，步骤种类
/// 不参与分派推断。新增执行器时必须同时扩展合同与这个穷举类型。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ExecutionShape {
    ReadOnly,
    Table,
    Relocation,
    OfflineGrow,
    OfflineShrink,
    OnlineTable,
    Online,
    PvOnline,
    Filesystem,
    LvmShrink,
    LvmGrow,
    Recovery(RecoverMode),
}

/// 某一步相对表写或内核视图同步的次序要求。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Relative {
    /// 与该类步骤没有次序约束；该类不存在时同样成立。
    Any,
    /// 本步必须排在该类步骤之前。
    Before,
    /// 本步必须排在该类步骤之后。
    After,
}

/// 由步骤种类穷举得到的名称、执行器类别与持久化次序。
struct StepRule {
    name: &'static str,
    groups: u8,
    table: Relative,
    kernel: Relative,
    filesystem: Relative,
    lvm: Relative,
}

/// 每一类步骤的唯一次序表。
///
/// 表提交前必须完成让旧边界仍可安全读取的动作：离线/在线收缩、PV 收缩与数据搬移。
/// 表提交并同步内核视图之后才做使用新边界的扩容与 swap 重建。`MakeFilesystem`、
/// `SetProperty` 现有命令只生成单步计划；若与表写同现，分派器把它们放在表阶段之后，
/// 因此这里也要求表先提交。
fn step_rule(kind: &StepKind) -> StepRule {
    use Relative::{After, Any, Before};
    let rule = |name, groups, table, kernel, filesystem, lvm| StepRule {
        name,
        groups,
        table,
        kernel,
        filesystem,
        lvm,
    };
    match kind {
        StepKind::Inspect => rule("Inspect", 0, Any, Any, Any, Any),
        StepKind::Check { .. } => rule("Check", 0, Any, Any, Any, Any),
        StepKind::ListRecords => rule("ListRecords", 0, Any, Any, Any, Any),
        StepKind::VerifyRecord { .. } => rule("VerifyRecord", 0, Any, Any, Any, Any),
        StepKind::ScanRecords => rule("ScanRecords", 0, Any, Any, Any, Any),
        StepKind::WriteTable { .. } => rule("WriteTable", group::TABLE, Any, Before, Any, Any),
        StepKind::SetProperty { .. } => {
            rule("SetProperty", group::FILESYSTEM, After, Any, Any, Before)
        }
        StepKind::MakeFilesystem { .. } => {
            rule("MakeFilesystem", group::FILESYSTEM, After, Any, Any, Before)
        }
        StepKind::GrowFilesystem { .. } => rule(
            "GrowFilesystem",
            group::FILESYSTEM,
            After,
            After,
            Any,
            Before,
        ),
        StepKind::ShrinkFilesystem { .. } => rule(
            "ShrinkFilesystem",
            group::FILESYSTEM,
            Before,
            Any,
            Any,
            After,
        ),
        StepKind::RebuildSwap { .. } => {
            rule("RebuildSwap", group::FILESYSTEM, After, Any, Any, Before)
        }
        StepKind::GrowFilesystemOnline { .. } => rule(
            "GrowFilesystemOnline",
            group::FILESYSTEM,
            After,
            After,
            Any,
            Any,
        ),
        StepKind::ShrinkFilesystemOnline { .. } => rule(
            "ShrinkFilesystemOnline",
            group::FILESYSTEM,
            Before,
            Before,
            Any,
            Any,
        ),
        StepKind::LvmPvShrink { .. } => rule("LvmPvShrink", group::LVM, Before, Any, Before, Any),
        // 离线扩容是 WriteTable → GrowFilesystem → LvmGrowChain，没有内核视图步；
        // 在线 PV 是 WriteTable → RefreshKernelView → LvmGrowChain。After 只约束
        // 计划中实际存在的表/内核/文件系统步骤，因此两条链都成立。
        StepKind::LvmGrowChain { .. } => rule("LvmGrowChain", group::LVM, After, After, After, Any),
        StepKind::CopyPartition { .. } => rule("CopyPartition", group::DATA, Before, Any, Any, Any),
        StepKind::MovePartition { .. } => rule("MovePartition", group::DATA, Before, Any, Any, Any),
        StepKind::RefreshKernelView { .. } => {
            rule("RefreshKernelView", group::KERNEL, After, Any, Any, Any)
        }
        StepKind::RecoverRecords { .. } => {
            rule("RecoverRecords", group::RECOVERY, Any, Any, Any, Any)
        }
    }
}

/// 数据步的目标区间：Move 取最后一段（命令构造只声明目标，部分测试同时声明源与目标），
/// Copy 只声明目标。
fn data_target(
    step: &StepKind,
    regions: &[diskedit_core::region::Region],
) -> Option<diskedit_core::region::Region> {
    match step {
        StepKind::MovePartition { .. } => regions.last().copied(),
        StepKind::CopyPartition { .. } => regions.first().copied(),
        StepKind::Inspect
        | StepKind::Check { .. }
        | StepKind::ListRecords
        | StepKind::VerifyRecord { .. }
        | StepKind::ScanRecords
        | StepKind::WriteTable { .. }
        | StepKind::SetProperty { .. }
        | StepKind::MakeFilesystem { .. }
        | StepKind::GrowFilesystem { .. }
        | StepKind::ShrinkFilesystem { .. }
        | StepKind::RebuildSwap { .. }
        | StepKind::GrowFilesystemOnline { .. }
        | StepKind::ShrinkFilesystemOnline { .. }
        | StepKind::LvmPvShrink { .. }
        | StepKind::LvmGrowChain { .. }
        | StepKind::RefreshKernelView { .. }
        | StepKind::RecoverRecords { .. } => None,
    }
}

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

/// 写计划在判定时采集的现场；三项都是执行端重验的输入，不参与计划摘要。
///
/// 快照缺失不能用空值表示：没有占用结论、表摘要或几何口径时，命令不得构造写计划。
#[derive(Clone, Debug)]
pub struct WriteContext {
    /// 表区摘要及其取样区间；无法取样时显式说明。
    stamp: TableStamp,
    /// 计划期的整目标与受影响分区占用。
    occupancy: OccupancySnapshot,
    /// 写前要核对的分区表几何口径。
    geometry: GeometryExpectation,
}

impl WriteContext {
    pub fn new(
        stamp: TableSnapshot,
        occupancy: OccupancySnapshot,
        geometry: GeometryExpectation,
    ) -> Self {
        Self {
            stamp: TableStamp::Sampled(stamp),
            occupancy,
            geometry,
        }
    }

    /// 目标确实无法提供表区取样；原因随计划保留，执行端按无效计划拒绝而不是跳过。
    pub fn unavailable_stamp(
        why: impl Into<String>,
        occupancy: OccupancySnapshot,
        geometry: GeometryExpectation,
    ) -> Self {
        Self {
            stamp: TableStamp::Unavailable(why.into()),
            occupancy,
            geometry,
        }
    }

    pub fn stamp(&self) -> &TableStamp {
        &self.stamp
    }

    pub fn occupancy(&self) -> &OccupancySnapshot {
        &self.occupancy
    }

    pub fn geometry(&self) -> &GeometryExpectation {
        &self.geometry
    }
}

/// 写计划持有的表摘要；`Unavailable` 是显式的无法取证状态，不是放行。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TableStamp {
    Sampled(TableSnapshot),
    Unavailable(String),
}

/// 写前分区表几何的适用口径。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GeometryExpectation {
    /// 已有表：按计划采集时的逻辑扇区逐项核对编号、起点与长度。
    Compare(u64, Vec<PartitionGeometry>),
    /// 建表或空表新增首个分区：没有旧分区项几何可比；表摘要仍须保持不变。
    NewTable(u64),
    /// superfloppy、整盘内容或在线挂载点：写的是分区内容，不涉及表项几何。
    NotApplicable(u64),
    /// 内容步骤续跑：计划内只含内容步骤，不含表写步骤，扇区大小与几何列表均非空。
    /// 内容步闸（`step_index` 为 `Some`）跳过计划表摘要并逐项核对当前表几何；
    /// 表级闸（`step_index` 为 `None`）仍核对表摘要。
    TableAlreadySatisfied(u64, Vec<PartitionGeometry>),
}

impl GeometryExpectation {
    /// 判定时解析出的逻辑扇区大小；内容分区换算与工具区间都消费这一份值。
    pub fn sector_size(&self) -> u64 {
        match self {
            Self::Compare(sector_size, _)
            | Self::NewTable(sector_size)
            | Self::NotApplicable(sector_size)
            | Self::TableAlreadySatisfied(sector_size, _) => *sector_size,
        }
    }
}

/// 一份有序计划。
#[derive(Clone, Debug)]
pub struct Plan {
    steps: Vec<Step>,
    digest: [u8; 32],
    identity: Option<Fingerprint>,
    shape: ExecutionShape,
    /// 剩余阶段所接管记录的原完整计划请求摘要。它只用于记录体绑定，绝不覆盖
    /// [`Self::request_digest`]；`None` 表示本计划就是记录体所绑定的完整计划。
    record_original: Option<[u8; 32]>,
    /// 已由判定层核对的剩余步骤摘要；执行层据此要求记录意图携带同一附件。
    /// 普通完整计划为 `None`，但其内容阶段首次建立记录时仍会写入步骤摘要。
    stage_resume: Option<[u8; 32]>,
    /// 普通写计划的现场快照；只读、外部动作与记录链恢复计划没有这份凭据。
    context: Option<WriteContext>,
    /// 跨阶段 `resize` 意图绑定帧；随首个记录一起持久化，供表提交后同 `argv` 续跑。
    resize_binding: Option<Vec<u8>>,
    /// 准入已接受同一目标、摘要与阶段关系的未收尾记录。只由准入成功后设置。
    resumed_scene: bool,
    /// 判定时记录字节、身份与解析区间的绑定；记录链恢复计划与续跑写计划必带。
    record_binding: Option<RecordBinding>,
}

impl Plan {
    /// 构造会写目标的计划；身份必须是可写计划身份（设备事实或受控声明名）。
    ///
    /// 整表摘要由判定层在构造期一并给出，执行端据此在首个写步骤前拒绝已被改写的
    /// 目标。没有摘要的写计划只有 [`Self::recover_write`] 一个出口。
    pub fn write(
        steps: Vec<Step>,
        identity: impl Into<WriteIdentity>,
        context: WriteContext,
    ) -> Result<Self, super::super::Refusal> {
        let plan = Self::build(steps, identity, Some(context))?;
        if matches!(plan.shape, ExecutionShape::Recovery(_)) {
            return Err(Refusal::PlanIncompatibleSteps {
                why: "a record-chain recovery plan must use a record-chain recovery constructor, \
                      not Plan::write"
                    .to_owned(),
            });
        }
        Ok(plan)
    }

    /// 构造表已到位后的剩余内容阶段计划。
    ///
    /// `original_digest` 是记录体里的原完整计划摘要，`stage_digest` 是当前剩余
    /// 步骤按同一算法算出的请求摘要。调用方必须已经从记录意图中解析出相同的
    /// `stage_digest` 并核对目标、pending 与最近不可逆意图；这里只保存这组受限
    /// 关系，绝不改变 [`Self::request_digest`]。CLI 没有设置这两个字段的入口。
    pub(in crate::app::decide) fn write_stage_resume(
        steps: Vec<Step>,
        identity: impl Into<WriteIdentity>,
        context: WriteContext,
        original_digest: [u8; 32],
        stage_digest: [u8; 32],
    ) -> Result<Self, super::super::Refusal> {
        let mut plan = Self::build(steps, identity, Some(context))?;
        if plan.request_digest() != stage_digest {
            return Err(Refusal::PlanIncompatibleSteps {
                why: "the stage resume digest does not match the requested steps".to_owned(),
            });
        }
        plan.record_original = Some(original_digest);
        plan.stage_resume = Some(stage_digest);
        Ok(plan)
    }

    /// 构造以恢复记录为凭据的写计划。
    ///
    /// 回滚与表区回放的写入凭据是记录链本身：帧摘要与前像核对已在写入路径完成，
    /// 再要求一份计划期整表摘要就是第二份表示。除此之外的写计划必须走
    /// [`Self::write`] 携带摘要。
    pub fn recover_write(
        steps: Vec<Step>,
        identity: impl Into<WriteIdentity>,
        binding: RecordBinding,
    ) -> Result<Self, super::super::Refusal> {
        Self::build(steps, identity, None)?.bind_record(binding)
    }

    /// 构造不写目标字节的记录链外部计划（放弃、清理已提交记录）。
    pub(crate) fn recover_external(
        steps: Vec<Step>,
        identity: impl Into<WriteIdentity>,
        binding: RecordBinding,
    ) -> Result<Self, super::super::Refusal> {
        Self::build(steps, identity, None)?.bind_record(binding)
    }

    fn bind_record(mut self, binding: RecordBinding) -> Result<Self, super::super::Refusal> {
        if !matches!(self.shape, ExecutionShape::Recovery(_)) {
            return Err(Refusal::PlanIncompatibleSteps {
                why: "a record binding is only accepted on a recovery plan".to_owned(),
            });
        }
        if !self
            .identity
            .is_some_and(|identity| identity.matches(binding.identity()))
        {
            return Err(Refusal::IdentityChanged);
        }
        self.record_binding = Some(binding);
        Ok(self)
    }

    /// 确认计划携带的记录绑定。
    pub(crate) fn record_binding(&self) -> Option<&RecordBinding> {
        self.record_binding.as_ref()
    }

    fn build(
        steps: Vec<Step>,
        identity: impl Into<WriteIdentity>,
        context: Option<WriteContext>,
    ) -> Result<Self, super::super::Refusal> {
        let sector_size = context
            .as_ref()
            .map(|context| context.geometry().sector_size());
        let shape = validate_steps(&steps, sector_size)?;
        if shape == ExecutionShape::ReadOnly {
            return Err(Refusal::PlanIncompatibleSteps {
                why: "a write constructor requires at least one executable step; \
                      use Plan::read_only for read-only steps"
                    .to_owned(),
            });
        }
        if let Some(WriteContext {
            geometry: GeometryExpectation::Compare(sector_size, geometry),
            ..
        }) = &context
        {
            if *sector_size == 0 {
                return Err(Refusal::GeometryUnknown {
                    why: "a compared geometry snapshot has no logical sector size".to_owned(),
                });
            }
            if geometry.is_empty() {
                return Err(Refusal::GeometryUnknown {
                    why: "a compared geometry snapshot contains no partition".to_owned(),
                });
            }
        }
        if let Some(WriteContext {
            geometry: GeometryExpectation::TableAlreadySatisfied(sector_size, geometry),
            ..
        }) = &context
        {
            if *sector_size == 0 {
                return Err(Refusal::GeometryUnknown {
                    why: "a satisfied-table geometry snapshot has no logical sector size"
                        .to_owned(),
                });
            }
            if geometry.is_empty() {
                return Err(Refusal::GeometryUnknown {
                    why: "a satisfied-table geometry snapshot contains no partition".to_owned(),
                });
            }
            if steps
                .iter()
                .any(|step| matches!(step.kind, StepKind::WriteTable { .. }))
            {
                return Err(Refusal::PlanIncompatibleSteps {
                    why: "a plan whose table is already satisfied cannot carry a table write step"
                        .to_owned(),
                });
            }
        }
        let identity = identity.into().inner();
        let digest = plan_digest(Some(identity), &steps);
        Ok(Self {
            steps,
            digest,
            identity: Some(identity),
            shape,
            record_original: None,
            stage_resume: None,
            context,
            resize_binding: None,
            resumed_scene: false,
            record_binding: None,
        })
    }

    /// 构造只读计划。
    pub fn read_only(steps: Vec<Step>) -> Self {
        let digest = plan_digest(None, &steps);
        Self {
            steps,
            digest,
            identity: None,
            shape: ExecutionShape::ReadOnly,
            record_original: None,
            stage_resume: None,
            context: None,
            resize_binding: None,
            resumed_scene: false,
            record_binding: None,
        }
    }

    /// 绑定跨阶段意图帧；只由 `resize` 判定在完整计划的最终准入后调用。
    pub(crate) fn set_resize_binding(&mut self, binding: Vec<u8>) {
        self.resize_binding = Some(binding);
    }

    /// 随本计划记录一起持久化的 `resize` 阶段意图绑定。
    pub(crate) fn resize_binding(&self) -> Option<&[u8]> {
        self.resize_binding.as_deref()
    }

    pub fn steps(&self) -> &[Step] {
        &self.steps
    }

    pub(crate) fn shape(&self) -> ExecutionShape {
        self.shape
    }

    /// 当前步骤子序列的请求摘要，不包含会被数据步骤改变的写前取样。
    ///
    /// 它始终由当前身份与步骤计算，任何续跑关系都不能覆盖。完整计划与剩余阶段
    /// 的差异由记录体原摘要和意图附件分别授权。
    pub fn request_digest(&self) -> [u8; 32] {
        super::digest::request_digest(self.identity, &self.steps)
    }

    /// 剩余阶段所接管记录的原完整计划请求摘要。
    pub(crate) fn record_original_digest(&self) -> Option<[u8; 32]> {
        self.record_original
    }

    /// 判定层已经核对过的阶段摘要；仅跨阶段续跑的剩余计划返回 `Some`。
    pub(crate) fn stage_resume_digest(&self) -> Option<[u8; 32]> {
        self.stage_resume
    }

    /// 准入已接受未收尾记录；执行出口据此保守归档任何早期失败。
    pub(crate) fn resumed_scene(&self) -> bool {
        self.resumed_scene
    }

    /// 只由普通写计划的 prior 准入在目标、摘要与阶段关系全部匹配后调用。
    ///
    /// 同时把判定时看到的记录字节与解析区间绑定进计划，执行层持锁续跑前必须核对
    /// 同一份记录。
    pub(in crate::app) fn mark_resumed_scene(&mut self, record_bytes: &[u8]) {
        self.resumed_scene = true;
        if let Some(identity) = self.identity {
            self.record_binding = Some(RecordBinding::for_record(identity, record_bytes));
        }
    }

    pub fn identity(&self) -> Option<Fingerprint> {
        self.identity
    }

    /// 带锁前占用现场的记录链恢复计划；表摘要与旧表几何由记录前像取代。
    pub fn recover_write_with_occupancy(
        steps: Vec<Step>,
        identity: impl Into<WriteIdentity>,
        occupancy: OccupancySnapshot,
        binding: RecordBinding,
    ) -> Result<Self, super::super::Refusal> {
        let mut plan = Self::recover_write(steps, identity, binding)?;
        plan.context = Some(WriteContext::unavailable_stamp(
            "recovery writes are authorized by the record chain",
            occupancy,
            GeometryExpectation::NotApplicable(0),
        ));
        Ok(plan)
    }

    /// 普通写计划的现场快照；未带占用现场的恢复、外部动作与只读计划为 `None`。
    pub fn context(&self) -> Option<&WriteContext> {
        self.context.as_ref()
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

/// 写出前的步骤集合自洽检查。
///
/// 空计划、重复步骤、缺失区间、同类单例、次序、表段几何与数据目标重叠都在计划
/// 成形处拒绝。是否“改写目标字节”只由 `Access::writes_target_bytes` 判定；
/// 类别与次序由 [`step_rule`] 的穷举 match 唯一给出。
pub(crate) fn validate_steps(
    steps: &[Step],
    sector_size: Option<u64>,
) -> Result<ExecutionShape, Refusal> {
    if steps.is_empty() {
        return Err(Refusal::PlanEmpty);
    }
    let rules: Vec<StepRule> = steps.iter().map(|step| step_rule(&step.kind)).collect();
    for (index, step) in steps.iter().enumerate() {
        if steps[..index].contains(step) {
            return Err(Refusal::PlanDuplicateStep);
        }
    }
    // 先区分“多个数据步”和“多个数据步还指向同一目标”，让相交几何有自己的成因。
    validate_data_targets(steps, sector_size)?;
    for (group, multiple) in [
        (group::LVM, Refusal::PlanMultipleLvmSteps),
        (group::DATA, Refusal::PlanMultipleDataSteps),
        (group::TABLE, Refusal::PlanMultipleTableSteps),
        (group::KERNEL, Refusal::PlanMultipleKernelSteps),
        (group::FILESYSTEM, Refusal::PlanMultipleFilesystemSteps),
        (group::RECOVERY, Refusal::PlanMultipleRecoverySteps),
    ] {
        if rules.iter().filter(|rule| rule.groups & group != 0).count() > 1 {
            return Err(multiple);
        }
    }
    if rules.iter().any(|rule| rule.groups & group::DATA != 0)
        && steps.iter().any(|step| {
            matches!(
                step.kind,
                StepKind::ShrinkFilesystem { .. } | StepKind::ShrinkFilesystemOnline { .. }
            ) || matches!(step.kind, StepKind::LvmPvShrink { .. })
        })
    {
        return Err(Refusal::PlanRelocationWithShrink);
    }
    let shape = validate_execution_shape(steps)?;
    let table_index = singleton_index(&rules, group::TABLE);
    let kernel_index = singleton_index(&rules, group::KERNEL);
    let filesystem_index = singleton_index(&rules, group::FILESYSTEM);
    let lvm_index = singleton_index(&rules, group::LVM);
    for (index, (step, rule)) in steps.iter().zip(&rules).enumerate() {
        if step.access().writes_target_bytes() && step.regions.is_empty() {
            return Err(Refusal::PlanWriteStepWithoutRegion);
        }
        check_relative(index, rule.name, rule.table, table_index, "WriteTable")?;
        check_relative(
            index,
            rule.name,
            rule.kernel,
            kernel_index,
            "RefreshKernelView",
        )?;
        let filesystem_name = filesystem_index.map(|other| rules[other].name);
        let lvm_name = lvm_index.map(|other| rules[other].name);
        check_relative(
            index,
            rule.name,
            rule.filesystem,
            filesystem_index,
            filesystem_name.unwrap_or("filesystem action"),
        )?;
        check_relative(
            index,
            rule.name,
            rule.lvm,
            lvm_index,
            lvm_name.unwrap_or("LVM action"),
        )?;
        // 次序先于几何解释：调用方拿错位步骤组合时仍得到明确的 order 拒绝。
        if let Some(geometry) = step.content_geometry() {
            geometry.map_err(|why| Refusal::PlanIncompatibleSteps {
                why: format!("invalid content geometry: {why}"),
            })?;
        }
        if let StepKind::WriteTable {
            segment_size,
            segments,
            ..
        } = &step.kind
        {
            validate_table_segments(*segment_size, segments, &step.regions)?;
        }
    }
    Ok(shape)
}

/// 执行 shape 的步骤配额与必需项。`limits` 未列出的类别不允许出现；只有纯只读
/// 计划整体进入 `READ_ONLY_SHAPE`，只读步骤不能附着在任何写 shape 上。
struct ShapeContract {
    shape: ExecutionShape,
    name: &'static str,
    limits: &'static [(StepClass, usize)],
    required: &'static [StepClass],
    required_one_of: &'static [StepClass],
}

impl ShapeContract {
    fn allows(&self, class: StepClass) -> Option<usize> {
        self.limits
            .iter()
            .find_map(|(allowed, limit)| (*allowed == class).then_some(*limit))
    }

    fn allows_count(&self, class: StepClass, count: usize) -> bool {
        self.allows(class).is_some_and(|limit| count <= limit)
    }

    fn describe(&self) -> String {
        let mut allowed = Vec::new();
        for (class, limit) in self.limits {
            allowed.push(format!("{class:?}≤{limit}"));
        }
        allowed.join(", ")
    }
}

const READ_ONLY_SHAPE: ShapeContract = ShapeContract {
    shape: ExecutionShape::ReadOnly,
    name: "read-only",
    limits: &[
        (StepClass::Inspect, usize::MAX),
        (StepClass::Check, usize::MAX),
        (StepClass::ListRecords, usize::MAX),
        (StepClass::VerifyRecord, usize::MAX),
        (StepClass::ScanRecords, usize::MAX),
    ],
    required: &[],
    required_one_of: &[],
};
const TABLE_SHAPE: ShapeContract = ShapeContract {
    shape: ExecutionShape::Table,
    name: "table",
    limits: &[(StepClass::WriteTable, 1)],
    required: &[StepClass::WriteTable],
    required_one_of: &[],
};
const RELOCATION_SHAPE: ShapeContract = ShapeContract {
    shape: ExecutionShape::Relocation,
    name: "relocation",
    limits: &[
        (StepClass::WriteTable, 1),
        (StepClass::CopyPartition, 1),
        (StepClass::MovePartition, 1),
    ],
    required: &[StepClass::WriteTable],
    required_one_of: StepClass::DATA,
};
const RESIZE_OFFLINE_GROW_SHAPE: ShapeContract = ShapeContract {
    shape: ExecutionShape::OfflineGrow,
    name: "offline grow",
    limits: &[
        (StepClass::WriteTable, 1),
        (StepClass::CopyPartition, 1),
        (StepClass::MovePartition, 1),
        (StepClass::SetProperty, 1),
        (StepClass::MakeFilesystem, 1),
        (StepClass::GrowFilesystem, 1),
        (StepClass::RebuildSwap, 1),
        (StepClass::LvmGrowChain, 1),
    ],
    required: &[StepClass::WriteTable],
    required_one_of: &[
        StepClass::SetProperty,
        StepClass::MakeFilesystem,
        StepClass::GrowFilesystem,
        StepClass::RebuildSwap,
        StepClass::LvmGrowChain,
    ],
};
const RESIZE_OFFLINE_SHRINK_SHAPE: ShapeContract = ShapeContract {
    shape: ExecutionShape::OfflineShrink,
    name: "offline shrink",
    // 收缩执行器在表提交前依次运行 LVM 与文件系统阶段；表后动作和数据搬移
    // 都不能进入这份集合，否则实际执行次序会违反各步骤的安全边界。
    limits: &[
        (StepClass::WriteTable, 1),
        (StepClass::ShrinkFilesystem, 1),
        (StepClass::LvmPvShrink, 1),
    ],
    required: &[StepClass::WriteTable],
    required_one_of: &[StepClass::ShrinkFilesystem, StepClass::LvmPvShrink],
};
const ONLINE_TABLE_SHAPE: ShapeContract = ShapeContract {
    shape: ExecutionShape::OnlineTable,
    name: "online table",
    limits: &[
        (StepClass::WriteTable, 1),
        (StepClass::RefreshKernelView, 1),
        (StepClass::GrowFilesystemOnline, 1),
        (StepClass::ShrinkFilesystemOnline, 1),
    ],
    required: &[StepClass::WriteTable, StepClass::RefreshKernelView],
    required_one_of: StepClass::ONLINE_FS,
};
const ONLINE_SHAPE: ShapeContract = ShapeContract {
    shape: ExecutionShape::Online,
    name: "online filesystem",
    limits: &[
        (StepClass::GrowFilesystemOnline, 1),
        (StepClass::ShrinkFilesystemOnline, 1),
    ],
    required: &[],
    required_one_of: StepClass::ONLINE_FS,
};
const PV_ONLINE_SHAPE: ShapeContract = ShapeContract {
    shape: ExecutionShape::PvOnline,
    name: "online PV",
    limits: &[
        (StepClass::WriteTable, 1),
        (StepClass::RefreshKernelView, 1),
        (StepClass::LvmGrowChain, 1),
    ],
    required: &[
        StepClass::WriteTable,
        StepClass::RefreshKernelView,
        StepClass::LvmGrowChain,
    ],
    required_one_of: &[],
};
const FILESYSTEM_SHAPE: ShapeContract = ShapeContract {
    shape: ExecutionShape::Filesystem,
    name: "filesystem",
    limits: &[
        (StepClass::SetProperty, 1),
        (StepClass::MakeFilesystem, 1),
        (StepClass::GrowFilesystem, 1),
        (StepClass::ShrinkFilesystem, 1),
        (StepClass::RebuildSwap, 1),
    ],
    required: &[],
    required_one_of: StepClass::OFFLINE_FS,
};
const LVM_SHRINK_SHAPE: ShapeContract = ShapeContract {
    shape: ExecutionShape::LvmShrink,
    name: "LVM PV shrink",
    limits: &[(StepClass::LvmPvShrink, 1)],
    required: &[StepClass::LvmPvShrink],
    required_one_of: &[],
};
const LVM_GROW_SHAPE: ShapeContract = ShapeContract {
    shape: ExecutionShape::LvmGrow,
    name: "LVM grow chain",
    limits: &[(StepClass::LvmGrowChain, 1)],
    required: &[StepClass::LvmGrowChain],
    required_one_of: &[],
};
const RECOVERY_LIMITS: &[(StepClass, usize)] = &[(StepClass::RecoverRecords, 1)];
const RECOVERY_REQUIRED: &[StepClass] = &[StepClass::RecoverRecords];
const RECOVERY_UNDO_SHAPE: ShapeContract = ShapeContract {
    shape: ExecutionShape::Recovery(RecoverMode::Undo),
    name: "recovery undo",
    limits: RECOVERY_LIMITS,
    required: RECOVERY_REQUIRED,
    required_one_of: &[],
};
const RECOVERY_REPLAY_SHAPE: ShapeContract = ShapeContract {
    shape: ExecutionShape::Recovery(RecoverMode::ReplayTableOnly),
    name: "recovery replay",
    limits: RECOVERY_LIMITS,
    required: RECOVERY_REQUIRED,
    required_one_of: &[],
};
const RECOVERY_RELEASE_SHAPE: ShapeContract = ShapeContract {
    shape: ExecutionShape::Recovery(RecoverMode::Release {
        discard_replay: false,
    }),
    name: "recovery release",
    limits: RECOVERY_LIMITS,
    required: RECOVERY_REQUIRED,
    required_one_of: &[],
};
const RECOVERY_RELEASE_DISCARD_SHAPE: ShapeContract = ShapeContract {
    shape: ExecutionShape::Recovery(RecoverMode::Release {
        discard_replay: true,
    }),
    name: "recovery release and discard replay",
    limits: RECOVERY_LIMITS,
    required: RECOVERY_REQUIRED,
    required_one_of: &[],
};

/// 选定唯一执行 shape，并逐类核对步骤种类与数量。
///
/// 分派器只执行 shape 对应的阶段；未列出的步骤不能以“附带步骤”进入计划。
/// 表、内核视图与 LVM 的组合是 shape 的判别条件，次序仍由 [`step_rule`] 检查。
fn validate_execution_shape(steps: &[Step]) -> Result<ExecutionShape, Refusal> {
    let classes: Vec<StepClass> = steps.iter().map(|step| StepClass::of(&step.kind)).collect();
    let count = |class: StepClass| {
        classes
            .iter()
            .filter(|candidate| **candidate == class)
            .count()
    };
    let has_any = |allowed: &[StepClass]| allowed.iter().any(|class| count(*class) > 0);
    let has_table = count(StepClass::WriteTable) > 0;
    let has_kernel = count(StepClass::RefreshKernelView) > 0;
    let has_data = has_any(StepClass::DATA);
    let has_offline_fs = has_any(StepClass::OFFLINE_FS);
    let has_online_fs = has_any(StepClass::ONLINE_FS);
    let has_lvm = has_any(StepClass::LVM);
    let has_recovery = count(StepClass::RecoverRecords) > 0;
    let has_executable_step = classes.iter().any(|class| !class.is_read_only());

    let contract = if has_recovery {
        match steps.iter().find_map(|step| step.kind.recovery_mode()) {
            Some(RecoverMode::Undo) => &RECOVERY_UNDO_SHAPE,
            Some(RecoverMode::ReplayTableOnly) => &RECOVERY_REPLAY_SHAPE,
            Some(RecoverMode::Release { discard_replay }) => {
                if discard_replay {
                    &RECOVERY_RELEASE_DISCARD_SHAPE
                } else {
                    &RECOVERY_RELEASE_SHAPE
                }
            }
            None => unreachable!("has_recovery 已确认存在恢复步骤"),
        }
    } else if !has_executable_step {
        &READ_ONLY_SHAPE
    } else if has_kernel && has_lvm {
        &PV_ONLINE_SHAPE
    } else if has_online_fs && has_table {
        &ONLINE_TABLE_SHAPE
    } else if has_online_fs {
        &ONLINE_SHAPE
    } else if has_table
        && (count(StepClass::LvmPvShrink) > 0 || count(StepClass::ShrinkFilesystem) > 0)
    {
        &RESIZE_OFFLINE_SHRINK_SHAPE
    } else if (has_offline_fs || has_lvm) && has_table {
        &RESIZE_OFFLINE_GROW_SHAPE
    } else if has_offline_fs {
        &FILESYSTEM_SHAPE
    } else if has_lvm {
        if count(StepClass::LvmPvShrink) > 0 {
            &LVM_SHRINK_SHAPE
        } else {
            &LVM_GROW_SHAPE
        }
    } else if has_data {
        &RELOCATION_SHAPE
    } else {
        &TABLE_SHAPE
    };

    let names = || {
        steps
            .iter()
            .map(|step| step_rule(&step.kind).name)
            .collect::<Vec<_>>()
            .join(", ")
    };
    let reject = |why: String| {
        Err(Refusal::PlanIncompatibleSteps {
            why: format!(
                "{} executor accepts {}; plan contains [{}]: {why}",
                contract.name,
                contract.describe(),
                names()
            ),
        })
    };

    if has_recovery && steps.len() != 1 {
        return reject("a recovery action must be the only step".to_owned());
    }
    for class in &classes {
        let occurrences = count(*class);
        if !contract.allows_count(*class, occurrences) {
            return reject(format!(
                "{class:?} occurs {occurrences} times or is not consumed by this executor"
            ));
        }
    }

    for class in contract.required {
        if count(*class) != 1 {
            return reject(format!("{class:?} is required exactly once"));
        }
    }
    if !contract.required_one_of.is_empty() && !has_any(contract.required_one_of) {
        return reject(format!("one of {:?} is required", contract.required_one_of));
    }
    Ok(contract.shape)
}

/// 组内唯一一步的下标；该组不存在或有多步时返回 `None`，多步已在上方拒绝。
fn singleton_index(rules: &[StepRule], group: u8) -> Option<usize> {
    let mut found = rules
        .iter()
        .enumerate()
        .filter(|(_, rule)| rule.groups & group != 0)
        .map(|(index, _)| index);
    let index = found.next()?;
    if found.next().is_some() {
        return None;
    }
    Some(index)
}

/// 按次序列检查本步与另一类唯一步骤的先后。
fn check_relative(
    index: usize,
    name: &'static str,
    requirement: Relative,
    other: Option<usize>,
    other_name: &'static str,
) -> Result<(), Refusal> {
    let Some(other) = other else {
        return Ok(());
    };
    let (before, after) = match requirement {
        Relative::Any => return Ok(()),
        Relative::Before if index < other => return Ok(()),
        Relative::After if index > other => return Ok(()),
        Relative::Before => (name, other_name),
        Relative::After => (other_name, name),
    };
    Err(Refusal::PlanStepOrder { before, after })
}

/// 同一表写步骤内的段必须与载荷等长、非空、按扇区整倍、两两不相交，且全部落在
/// 声明区间的并集内；声明区间可以比实际写段更大，也可以彼此重叠。相邻写段允许。
fn validate_table_segments(
    segment_size: u64,
    segments: &[super::step::TableSegment],
    declared: &[diskedit_core::region::Region],
) -> Result<(), Refusal> {
    if segments.is_empty() {
        return Err(Refusal::PlanInvalidTableSegments {
            why: "a table write requires at least one actual segment".to_owned(),
        });
    }
    if segment_size == 0 {
        return Err(Refusal::PlanInvalidTableSegments {
            why: "a table write requires a non-zero segment size".to_owned(),
        });
    }
    for segment in segments {
        if segment.region.is_empty() {
            return Err(Refusal::PlanInvalidTableSegments {
                why: format!(
                    "table segment [{}, {}) is empty",
                    segment.region.start(),
                    segment.region.end()
                ),
            });
        }
        let expected = usize::try_from(segment.region.len()).map_err(|_| {
            Refusal::PlanInvalidTableSegments {
                why: format!(
                    "region [{}, {}) does not fit in memory",
                    segment.region.start(),
                    segment.region.end()
                ),
            }
        })?;
        if segment.bytes.len() != expected {
            return Err(Refusal::PlanInvalidTableSegments {
                why: format!(
                    "region [{}, {}) is {} bytes but its payload is {} bytes",
                    segment.region.start(),
                    segment.region.end(),
                    segment.region.len(),
                    segment.bytes.len()
                ),
            });
        }
    }
    let declared = diskedit_core::region::RegionSet::from_regions(declared.iter().copied());
    for (index, segment) in segments.iter().enumerate() {
        for other in &segments[..index] {
            if segment.region.overlaps(other.region) {
                return Err(Refusal::PlanInvalidTableSegments {
                    why: format!(
                        "regions [{}, {}) and [{}, {}) overlap",
                        segment.region.start(),
                        segment.region.end(),
                        other.region.start(),
                        other.region.end()
                    ),
                });
            }
        }
        if !covered_by_union(segment.region, declared.regions()) {
            return Err(Refusal::PlanInvalidTableSegments {
                why: format!(
                    "segment [{}, {}) is not covered by the declared regions",
                    segment.region.start(),
                    segment.region.end()
                ),
            });
        }
    }
    Ok(())
}

/// 合并后的声明区间按起点排序且两两分离；沿 segment 起点扫描即可发现空隙。
fn covered_by_union(
    segment: diskedit_core::region::Region,
    declared: &[diskedit_core::region::Region],
) -> bool {
    if segment.is_empty() {
        return true;
    }
    let mut covered_through = segment.start();
    for region in declared {
        if region.end() <= covered_through {
            continue;
        }
        if region.start() > covered_through {
            return false;
        }
        covered_through = region.end();
        if covered_through >= segment.end() {
            return true;
        }
    }
    false
}

/// 数据步的声明字段（源、起点、长度或位移）必须与它声明的目标区间属于同一
/// 次搬移/复制；多个数据步的目标不得相交。
fn validate_data_targets(steps: &[Step], sector_size: Option<u64>) -> Result<(), Refusal> {
    let mut targets: Vec<(&str, diskedit_core::region::Region)> = Vec::new();
    for step in steps {
        let name = step_rule(&step.kind).name;
        let Some(region) = data_target(&step.kind, &step.regions) else {
            continue;
        };
        let sector = sector_size.filter(|sector| *sector != 0).ok_or_else(|| {
            Refusal::PlanIncompatibleSteps {
                why: format!("{name} requires a known non-zero sector size for its declared range"),
            }
        })?;
        let invalid = |why: String| Refusal::PlanIncompatibleSteps {
            why: format!("{name} geometry is inconsistent: {why}"),
        };
        match &step.kind {
            StepKind::CopyPartition {
                source_lba,
                start_lba,
                sectors,
                ..
            } => {
                if step.regions.len() != 1 {
                    return Err(invalid(format!(
                        "copy declares {} regions; exactly one target region is allowed",
                        step.regions.len()
                    )));
                }
                if *sectors == 0 {
                    return Err(invalid("copy declares zero sectors".to_owned()));
                }
                let expected_start = start_lba
                    .checked_mul(sector)
                    .ok_or_else(|| invalid("copy target start overflows".to_owned()))?;
                let expected_len = sectors
                    .checked_mul(sector)
                    .ok_or_else(|| invalid("copy length overflows".to_owned()))?;
                if region.start() != expected_start || region.len() != expected_len {
                    return Err(invalid(format!(
                        "declared target [{}, {}) does not match start_lba {start_lba} and {sectors} sectors of {sector} bytes (source_lba {source_lba})",
                        region.start(),
                        region.end()
                    )));
                }
            }
            StepKind::MovePartition {
                source_lba,
                offset_sectors,
                ..
            } => {
                if !matches!(step.regions.len(), 1 | 2) {
                    return Err(invalid(format!(
                        "move declares {} regions; only the target or source+target are allowed",
                        step.regions.len()
                    )));
                }
                if *offset_sectors == 0 {
                    return Err(invalid(
                        "move declares a zero displacement; a no-op is not a data step".to_owned(),
                    ));
                }
                let target_lba = i128::from(*source_lba) + i128::from(*offset_sectors);
                let target_lba = u64::try_from(target_lba)
                    .map_err(|_| invalid("move target LBA is negative or overflows".to_owned()))?;
                let expected_start = target_lba
                    .checked_mul(sector)
                    .ok_or_else(|| invalid("move target start overflows".to_owned()))?;
                if region.start() != expected_start {
                    return Err(invalid(format!(
                        "declared target starts at {} but source_lba {source_lba} plus displacement {offset_sectors} lands at {expected_start}",
                        region.start()
                    )));
                }
                if region.len() % sector != 0 {
                    return Err(invalid(format!(
                        "declared target length {} is not a whole multiple of the {sector}-byte sector",
                        region.len()
                    )));
                }
                if let [source_region, _] = step.regions.as_slice() {
                    let expected_source = source_lba
                        .checked_mul(sector)
                        .ok_or_else(|| invalid("move source start overflows".to_owned()))?;
                    if source_region.start() != expected_source
                        || source_region.len() != region.len()
                    {
                        return Err(invalid(format!(
                            "declared source [{}, {}) does not match source_lba {source_lba} and the target length {}",
                            source_region.start(),
                            source_region.end(),
                            region.len()
                        )));
                    }
                }
            }
            StepKind::Inspect
            | StepKind::Check { .. }
            | StepKind::ListRecords
            | StepKind::VerifyRecord { .. }
            | StepKind::ScanRecords
            | StepKind::WriteTable { .. }
            | StepKind::SetProperty { .. }
            | StepKind::MakeFilesystem { .. }
            | StepKind::GrowFilesystem { .. }
            | StepKind::ShrinkFilesystem { .. }
            | StepKind::RebuildSwap { .. }
            | StepKind::GrowFilesystemOnline { .. }
            | StepKind::ShrinkFilesystemOnline { .. }
            | StepKind::LvmPvShrink { .. }
            | StepKind::LvmGrowChain { .. }
            | StepKind::RefreshKernelView { .. }
            | StepKind::RecoverRecords { .. } => {}
        }
        for (other_name, other) in &targets {
            if region.overlaps(*other) {
                return Err(Refusal::PlanDataTargetOverlap {
                    first: (*other_name).to_owned(),
                    second: name.to_owned(),
                });
            }
        }
        targets.push((name, region));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use diskedit_core::fingerprint::StrongFingerprint;
    use diskedit_core::region::Region;

    use super::super::step::StepKind;
    use super::*;
    use crate::app::decide::plan::identity::DeclaredIdentity;
    use crate::app::decide::{OccupancyScope, Refusal};

    fn identity() -> StrongFingerprint {
        Fingerprint::strong([0x21; 32])
            .try_strong()
            .expect("设备事实指纹可收窄")
    }

    fn test_binding() -> RecordBinding {
        RecordBinding::new(identity().inner(), b"record", Vec::new())
    }

    fn test_snapshot() -> TableSnapshot {
        TableSnapshot::from_digest([0; 32], vec![Region::sized(0, 512).expect("表区")])
    }

    fn test_context() -> WriteContext {
        WriteContext::new(
            test_snapshot(),
            OccupancySnapshot {
                scope: OccupancyScope::Target,
                occupancy: crate::platform::Occupancy::Idle,
                partition: None,
                extra_partitions: Vec::new(),
            },
            GeometryExpectation::NotApplicable(512),
        )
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
            Plan::write(Vec::new(), identity(), test_context()),
            Err(Refusal::PlanEmpty)
        ));
        assert!(matches!(
            Plan::write(Vec::new(), identity(), test_context()),
            Err(Refusal::PlanEmpty)
        ));
    }

    #[test]
    fn a_repeated_step_is_refused() {
        let step = write_step();
        assert!(matches!(
            Plan::write(vec![step.clone(), step], identity(), test_context()),
            Err(Refusal::PlanDuplicateStep)
        ));
    }

    fn lvm_shrink_step(region: Region) -> Step {
        Step::new(
            StepKind::LvmPvShrink {
                partition: 1,
                start_bytes: region.start(),
                bytes: 1024,
            },
            vec![region],
        )
    }

    fn lvm_grow_step(region: Region) -> Step {
        Step::new(
            StepKind::LvmGrowChain {
                partition: 1,
                start_bytes: region.start(),
                old_bytes: 0,
                new_bytes: region.len(),
                lv_target: None,
            },
            vec![region],
        )
    }

    fn shrink_step() -> Step {
        let region = Region::sized(4096, 512).expect("文件系统区间");
        Step::new(
            StepKind::ShrinkFilesystem {
                partition: 1,
                filesystem: diskedit_core::fs::FsKind::Ext,
                bytes: 512,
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
                start_bytes: region.start(),
                old_bytes: 0,
                new_bytes: region.len(),
                lv_target: None,
            },
            vec![region],
        );
        assert!(matches!(
            Plan::write(
                vec![lvm_shrink_step(region), grow],
                identity(),
                test_context()
            ),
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
            Plan::write(vec![step], identity(), test_context()),
            Err(Refusal::PlanWriteStepWithoutRegion)
        ));
    }

    #[test]
    fn a_distinct_step_set_is_accepted() {
        let first = Step::new(StepKind::Check { partition: 1 }, Vec::new());
        let second = Step::new(StepKind::Inspect, Vec::new());
        let plan = Plan::read_only(vec![first, second]);
        assert_eq!(plan.steps().len(), 2);

        let table = table_step(Region::sized(0, 512).expect("表区间"), vec![0; 512]);
        let plan = Plan::write(vec![table], identity(), test_context()).expect("表写计划");
        assert_eq!(
            plan.context().expect("写上下文").stamp(),
            &TableStamp::Sampled(test_snapshot())
        );
    }

    fn table_step(region: Region, bytes: Vec<u8>) -> Step {
        Step::new(
            StepKind::WriteTable {
                format: crate::app::observe::TableFormat::Gpt,
                intent: super::super::step::TableWriteIntent::Edit,
                segment_size: 512,
                stamp: [0; 32],
                segments: vec![super::super::step::TableSegment { region, bytes }],
            },
            vec![region],
        )
    }

    fn grow_step() -> Step {
        let region = Region::sized(4096, 512).expect("文件系统区间");
        Step::new(
            StepKind::GrowFilesystem {
                partition: 1,
                filesystem: diskedit_core::fs::FsKind::Ext,
                bytes: 512,
            },
            vec![region],
        )
    }

    #[test]
    fn a_grow_before_the_table_is_refused_at_construction() {
        let table = table_step(Region::sized(0, 512).expect("表区间"), vec![0; 512]);
        assert!(matches!(
            Plan::write(vec![grow_step(), table], identity(), test_context()),
            Err(Refusal::PlanStepOrder {
                before: "WriteTable",
                after: "GrowFilesystem"
            })
        ));
    }

    #[test]
    fn a_shrink_after_the_table_is_refused_at_construction() {
        let region = Region::sized(4096, 512).expect("文件系统区间");
        let shrink = Step::new(
            StepKind::ShrinkFilesystem {
                partition: 1,
                filesystem: diskedit_core::fs::FsKind::Ext,
                bytes: 512,
            },
            vec![region],
        );
        let table = table_step(Region::sized(0, 512).expect("表区间"), vec![0; 512]);
        assert!(matches!(
            Plan::write(vec![table, shrink], identity(), test_context()),
            Err(Refusal::PlanStepOrder {
                before: "ShrinkFilesystem",
                after: "WriteTable"
            })
        ));
    }

    #[test]
    fn offline_lvm_and_filesystem_steps_follow_executor_phase_order() {
        let table = || table_step(Region::sized(0, 512).expect("表区间"), vec![0; 512]);
        let pv_region = || Region::sized(8192, 512).expect("PV 区间");

        Plan::write(
            vec![table(), grow_step(), lvm_grow_step(pv_region())],
            identity(),
            test_context(),
        )
        .expect("扩容依次执行 Table → GrowFilesystem → LvmGrowChain");

        let error = Plan::write(
            vec![table(), lvm_grow_step(pv_region()), grow_step()],
            identity(),
            test_context(),
        )
        .expect_err("LVM 增长链先于文件系统增长会使计划顺序与执行阶段相反");
        assert!(matches!(error, Refusal::PlanStepOrder { .. }), "{error:?}");

        Plan::write(
            vec![lvm_shrink_step(pv_region()), shrink_step(), table()],
            identity(),
            test_context(),
        )
        .expect("收缩依次执行 LvmPvShrink → ShrinkFilesystem → Table");

        let error = Plan::write(
            vec![shrink_step(), lvm_shrink_step(pv_region()), table()],
            identity(),
            test_context(),
        )
        .expect_err("先缩文件系统再缩 PV 与执行器的 LVM→FS 顺序相反");
        assert!(matches!(error, Refusal::PlanStepOrder { .. }), "{error:?}");
    }

    #[test]
    fn pv_online_order_does_not_require_a_filesystem_step() {
        let region = Region::sized(0, 512).expect("表区间");
        let table = table_step(region, vec![0; 512]);
        let refresh = Step::new(
            StepKind::RefreshKernelView {
                disk: std::path::PathBuf::from("/dev/sda"),
                partition: 1,
                start_bytes: 0,
                bytes: 512,
            },
            Vec::new(),
        );
        Plan::write(
            vec![table, refresh, lvm_grow_step(region)],
            identity(),
            test_context(),
        )
        .expect("在线 PV 的 Table → Kernel → LVM 链没有 FS 步骤也成立");
    }

    #[test]
    fn write_constructors_refuse_a_read_only_shape() {
        let inspect = || Step::new(StepKind::Inspect, Vec::new());
        let check = || Step::new(StepKind::Check { partition: 1 }, Vec::new());
        assert!(matches!(
            Plan::write(vec![inspect()], identity(), test_context()),
            Err(Refusal::PlanIncompatibleSteps { .. })
        ));
        assert!(matches!(
            Plan::write(vec![check()], identity(), test_context()),
            Err(Refusal::PlanIncompatibleSteps { .. })
        ));
        assert!(matches!(
            Plan::recover_write(vec![inspect()], identity(), test_binding()),
            Err(Refusal::PlanIncompatibleSteps { .. })
        ));
        assert_eq!(
            Plan::read_only(vec![inspect(), check()]).shape(),
            ExecutionShape::ReadOnly
        );
    }

    #[test]
    fn an_empty_table_write_has_no_actual_segment() {
        let declared = Region::sized(0, 512).expect("声明区间");
        let step = Step::new(
            StepKind::WriteTable {
                format: crate::app::observe::TableFormat::Gpt,
                intent: super::super::step::TableWriteIntent::Edit,
                segment_size: 512,
                stamp: [0; 32],
                segments: Vec::new(),
            },
            vec![declared],
        );
        assert!(matches!(
            Plan::write(vec![step], identity(), test_context()),
            Err(Refusal::PlanInvalidTableSegments { .. })
        ));
    }

    #[test]
    fn table_segments_may_not_overlap_or_misstate_their_length() {
        let first = Region::sized(0, 512).expect("第一段");
        let overlapping = Region::sized(256, 512).expect("相交段");
        let step = Step::new(
            StepKind::WriteTable {
                format: crate::app::observe::TableFormat::Gpt,
                intent: super::super::step::TableWriteIntent::Edit,
                segment_size: 512,
                stamp: [0; 32],
                segments: vec![
                    super::super::step::TableSegment {
                        region: first,
                        bytes: vec![0; 512],
                    },
                    super::super::step::TableSegment {
                        region: overlapping,
                        bytes: vec![0; 512],
                    },
                ],
            },
            vec![first, overlapping],
        );
        assert!(matches!(
            Plan::write(vec![step], identity(), test_context()),
            Err(Refusal::PlanInvalidTableSegments { .. })
        ));

        let short = table_step(first, vec![0; 511]);
        assert!(matches!(
            Plan::write(vec![short], identity(), test_context()),
            Err(Refusal::PlanInvalidTableSegments { .. })
        ));
    }

    #[test]
    fn a_legal_grow_chain_with_table_then_filesystem_is_accepted() {
        let table = table_step(Region::sized(0, 512).expect("表区间"), vec![0; 512]);
        let plan = Plan::write(vec![table, grow_step()], identity(), test_context())
            .expect("扩容先写表再扩文件系统");
        assert_eq!(plan.steps().len(), 2);
    }

    fn copy_step(start_lba: u64, source_lba: u64) -> Step {
        let region = Region::sized(start_lba * 512, 4 * 512).expect("复制目标区间");
        Step::new(
            StepKind::CopyPartition {
                source: 1,
                source_lba,
                start_lba,
                sectors: 4,
                chunk: 512,
                ntfs_hidden: false,
            },
            vec![region],
        )
    }

    #[test]
    fn multiple_data_steps_with_overlapping_targets_are_refused_at_construction() {
        let first = copy_step(100, 20);
        let second = copy_step(101, 30);
        assert!(matches!(
            Plan::write(vec![first, second], identity(), test_context()),
            Err(Refusal::PlanDataTargetOverlap { .. })
        ));
    }

    #[test]
    fn multiple_data_steps_with_disjoint_targets_are_still_one_record_scope() {
        let first = copy_step(100, 20);
        let second = copy_step(200, 40);
        assert!(matches!(
            Plan::write(vec![first, second], identity(), test_context()),
            Err(Refusal::PlanMultipleDataSteps)
        ));
    }

    #[test]
    fn a_copy_before_the_table_is_the_accepted_relocation_order() {
        let data = copy_step(100, 20);
        let table = table_step(Region::sized(0, 512).expect("表区间"), vec![0; 512]);
        let plan = Plan::write(vec![data, table], identity(), test_context())
            .expect("先复制数据再提交表是合法顺序");
        assert_eq!(plan.steps().len(), 2);
    }

    #[test]
    fn an_empty_compared_geometry_is_refused_instead_of_skipped() {
        let step = table_step(Region::sized(0, 512).expect("表区间"), vec![0; 512]);
        let context = WriteContext::new(
            test_snapshot(),
            OccupancySnapshot {
                scope: OccupancyScope::Target,
                occupancy: crate::platform::Occupancy::Idle,
                partition: None,
                extra_partitions: Vec::new(),
            },
            GeometryExpectation::Compare(512, Vec::new()),
        );
        assert!(matches!(
            Plan::write(vec![step], identity(), context),
            Err(Refusal::GeometryUnknown { .. })
        ));
    }

    #[test]
    fn every_execution_contract_reaches_plan_and_confirmed_plan_unchanged() {
        use diskedit_core::evidence::Source;

        let table = || table_step(Region::sized(0, 512).expect("表区间"), vec![0; 512]);
        let copy = || copy_step(100, 20);
        let shrink = || {
            Step::new(
                StepKind::ShrinkFilesystem {
                    partition: 1,
                    filesystem: diskedit_core::fs::FsKind::Ext,
                    bytes: 512,
                },
                vec![Region::sized(4096, 512).expect("文件系统区间")],
            )
        };
        let refresh = || {
            Step::new(
                StepKind::RefreshKernelView {
                    disk: std::path::PathBuf::from("/dev/sda"),
                    partition: 1,
                    start_bytes: 0,
                    bytes: 512,
                },
                Vec::new(),
            )
        };
        let online = |shrink: bool| {
            let kind = if shrink {
                StepKind::ShrinkFilesystemOnline {
                    mount_point: std::path::PathBuf::from("/mnt"),
                    device: std::path::PathBuf::from("/dev/sda1"),
                    disk: std::path::PathBuf::from("/dev/sda"),
                    partition: 1,
                    filesystem: diskedit_core::fs::FsKind::Btrfs,
                    bytes: 512,
                }
            } else {
                StepKind::GrowFilesystemOnline {
                    mount_point: std::path::PathBuf::from("/mnt"),
                    device: std::path::PathBuf::from("/dev/sda1"),
                    disk: std::path::PathBuf::from("/dev/sda"),
                    partition: 1,
                    filesystem: diskedit_core::fs::FsKind::Ext,
                    bytes: 512,
                }
            };
            Step::new(kind, vec![Region::sized(4096, 512).expect("在线区间")])
        };
        let lvm_grow = || {
            let region = Region::sized(4096, 512).expect("PV 区间");
            Step::new(
                StepKind::LvmGrowChain {
                    partition: 1,
                    start_bytes: region.start(),
                    old_bytes: 512,
                    new_bytes: region.len(),
                    lv_target: None,
                },
                vec![region],
            )
        };
        let lvm_shrink = || lvm_shrink_step(Region::sized(4096, 512).expect("PV 区间"));
        let recovery = |mode| Step::new(StepKind::RecoverRecords { mode }, Vec::new());

        let assert_shape = |steps: Vec<Step>, expected: ExecutionShape| {
            let has_recovery = steps
                .iter()
                .any(|step| matches!(step.kind, StepKind::RecoverRecords { .. }));
            let plan = if has_recovery {
                Plan::recover_write(steps, identity(), test_binding())
            } else {
                Plan::write(steps, identity(), test_context())
            }
            .expect("合法步骤组合可构造计划");
            assert_eq!(plan.shape(), expected, "Plan 的执行形态");
            assert_eq!(plan.clone().shape(), expected, "Clone 保留执行形态");
            let current = diskedit_core::evidence::Observation::known(
                Fingerprint::strong([0x21; 32]),
                Source::new("test"),
            );
            let confirmed =
                crate::app::decide::confirm(plan, true, &current).expect("可写计划可确认");
            assert_eq!(confirmed.shape(), expected, "确认时复制执行形态");
        };

        let inspect = Step::new(StepKind::Inspect, Vec::new());
        assert_eq!(
            Plan::read_only(vec![inspect]).shape(),
            ExecutionShape::ReadOnly
        );
        assert_shape(vec![table()], ExecutionShape::Table);
        assert_shape(vec![copy(), table()], ExecutionShape::Relocation);
        assert_shape(vec![table(), grow_step()], ExecutionShape::OfflineGrow);
        assert_shape(vec![shrink(), table()], ExecutionShape::OfflineShrink);
        assert_shape(
            vec![table(), refresh(), online(false)],
            ExecutionShape::OnlineTable,
        );
        assert_shape(vec![online(true)], ExecutionShape::Online);
        assert_shape(
            vec![table(), refresh(), lvm_grow()],
            ExecutionShape::PvOnline,
        );
        assert_shape(vec![grow_step()], ExecutionShape::Filesystem);
        assert_shape(vec![lvm_shrink()], ExecutionShape::LvmShrink);
        assert_shape(vec![lvm_grow()], ExecutionShape::LvmGrow);
        for mode in [
            RecoverMode::Undo,
            RecoverMode::ReplayTableOnly,
            RecoverMode::Release {
                discard_replay: false,
            },
            RecoverMode::Release {
                discard_replay: true,
            },
        ] {
            let expected = match mode {
                RecoverMode::Undo => ExecutionShape::Recovery(RecoverMode::Undo),
                RecoverMode::ReplayTableOnly => {
                    ExecutionShape::Recovery(RecoverMode::ReplayTableOnly)
                }
                RecoverMode::Release { discard_replay } => {
                    ExecutionShape::Recovery(RecoverMode::Release { discard_replay })
                }
            };
            assert_shape(vec![recovery(mode)], expected);
        }
    }

    #[test]
    fn a_stage_resume_authorization_never_overrides_the_current_request_digest() {
        let original_digest = [0x5a; 32];
        let steps = vec![grow_step()];
        let stage_digest = super::super::digest::request_digest(Some(identity().inner()), &steps);
        let resumed = Plan::write_stage_resume(
            steps,
            identity(),
            test_context(),
            original_digest,
            stage_digest,
        )
        .expect("剩余内容步骤可成计划");
        assert_ne!(stage_digest, original_digest);
        assert_eq!(resumed.request_digest(), stage_digest);
        assert_eq!(resumed.record_original_digest(), Some(original_digest));
        assert!(resumed.digest_is_current());

        let current_observation = diskedit_core::evidence::Observation::known(
            Fingerprint::strong([0x21; 32]),
            diskedit_core::evidence::Source::new("test"),
        );
        let confirmed = crate::app::decide::confirm(resumed, true, &current_observation)
            .expect("确认保留独立的当前摘要与原记录摘要关系");
        assert_eq!(confirmed.request_digest(), stage_digest);
        assert_eq!(
            confirmed.accepted_record_digests(),
            vec![stage_digest, original_digest]
        );
        assert_eq!(confirmed.stage_resume_digest(), Some(stage_digest));
    }

    #[test]
    fn a_stage_resume_with_a_mismatched_digest_is_refused_at_runtime() {
        let steps = vec![grow_step()];
        let original_digest = [0x5a; 32];
        let wrong_stage = [0x99; 32];
        let refusal = Plan::write_stage_resume(
            steps,
            identity(),
            test_context(),
            original_digest,
            wrong_stage,
        )
        .expect_err("阶段摘要与步骤不一致时必须在构造期返回拒绝，而不是只靠 debug_assert");
        assert!(
            matches!(refusal, Refusal::PlanIncompatibleSteps { .. }),
            "实际拒绝：{refusal:?}"
        );
    }

    #[test]
    fn only_the_record_chain_constructor_omits_the_table_stamp() {
        // 写计划默认携带整表摘要；恢复写计划是唯一豁免，凭据在记录链。
        let step = table_step(Region::sized(0, 512).expect("表区间"), vec![0; 512]);
        let planned = Plan::write(vec![step], identity(), test_context()).expect("写计划");
        assert!(matches!(
            planned.context().expect("写上下文").stamp(),
            TableStamp::Sampled(_)
        ));
        let recovery = Step::new(
            StepKind::RecoverRecords {
                mode: RecoverMode::Undo,
            },
            vec![Region::sized(0, 512).expect("表区间")],
        );
        let recovered =
            Plan::recover_write(vec![recovery], identity(), test_binding()).expect("恢复写计划");
        assert!(recovered.context().is_none());
    }

    fn satisfied_context(sector_size: u64, geometry: Vec<PartitionGeometry>) -> WriteContext {
        WriteContext::new(
            test_snapshot(),
            OccupancySnapshot {
                scope: OccupancyScope::Target,
                occupancy: crate::platform::Occupancy::Idle,
                partition: None,
                extra_partitions: Vec::new(),
            },
            GeometryExpectation::TableAlreadySatisfied(sector_size, geometry),
        )
    }

    #[test]
    fn table_already_satisfied_refuses_table_steps_and_invalid_geometry() {
        let geometry = vec![PartitionGeometry {
            number: 1,
            start_lba: 8,
            sectors: 1,
        }];
        let write_table = table_step(Region::sized(0, 512).expect("表区"), vec![0; 512]);

        let table_plan = Plan::write(
            vec![write_table.clone()],
            identity(),
            satisfied_context(512, geometry.clone()),
        );
        assert!(
            table_plan.is_err(),
            "TableAlreadySatisfied must not admit a WriteTable step"
        );

        let stage_digest = crate::app::decide::plan::digest::stage_request_digest(
            identity().inner(),
            std::slice::from_ref(&write_table),
        );
        let stage_table_plan = Plan::write_stage_resume(
            vec![write_table],
            identity(),
            satisfied_context(512, geometry.clone()),
            [0x31; 32],
            stage_digest,
        );
        assert!(
            stage_table_plan.is_err(),
            "write_stage_resume must reject WriteTable with TableAlreadySatisfied"
        );

        assert!(
            Plan::write(
                vec![grow_step()],
                identity(),
                satisfied_context(0, geometry.clone()),
            )
            .is_err(),
            "TableAlreadySatisfied sector size zero must be refused"
        );
        assert!(
            Plan::write(
                vec![grow_step()],
                identity(),
                satisfied_context(512, Vec::new()),
            )
            .is_err(),
            "TableAlreadySatisfied empty geometry must be refused"
        );
        let content_step = grow_step();
        let stage_digest = crate::app::decide::plan::digest::stage_request_digest(
            identity().inner(),
            std::slice::from_ref(&content_step),
        );
        assert!(
            Plan::write_stage_resume(
                vec![content_step],
                identity(),
                satisfied_context(512, Vec::new()),
                [0x31; 32],
                stage_digest,
            )
            .is_err(),
            "write_stage_resume must refuse empty TableAlreadySatisfied geometry"
        );
    }

    #[test]
    fn table_already_satisfied_admits_single_content_step_with_geometry() {
        let geometry = vec![PartitionGeometry {
            number: 1,
            start_lba: 8,
            sectors: 1,
        }];
        assert!(
            Plan::write(
                vec![grow_step()],
                identity(),
                satisfied_context(512, geometry),
            )
            .is_ok(),
            "single content step with satisfied table geometry and non-zero sector remains valid"
        );
    }
}
