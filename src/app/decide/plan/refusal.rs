//! 拒绝成因的闭集与各自固定的下一步文案。
//!
//! 每个成因只有一条文案，新增变体不写文案就编译失败。退出码不在这里产生，
//! 由报告层按成因分类统一映射。

use diskedit_core::fs::Program;

/// 一次判定为什么拒绝。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Refusal {
    /// 写命令缺少确认旗标。
    ConfirmationRequired,
    /// 目标身份读不到或等级不足。
    IdentityUnprovable { why: String },
    /// 目标与计划所指不是同一个对象。
    IdentityChanged,
    /// 计划摘要与步骤不符，内部不一致。
    PlanDigestMismatch,
    /// 计划为空，没有任何可执行步骤。
    PlanEmpty,
    /// 计划里有多个 LVM 步骤，收缩链与增长链会互相改写元数据。
    PlanMultipleLvmSteps,
    /// 计划里重复出现同一步骤，执行时会重复写同一区间。
    PlanDuplicateStep,
    /// 写目标字节的步骤没有声明区间，计划说不清要写到哪里。
    PlanWriteStepWithoutRegion,
    /// 步骤次序违反该种类的持久化依赖；`before` 是必须先执行的步骤，`after` 是被提前的步骤。
    PlanStepOrder {
        before: &'static str,
        after: &'static str,
    },
    /// 同一表写步骤内的写段相交，或段字节数与声明区间长度不一致。
    PlanInvalidTableSegments { why: String },
    /// 一份计划里有多个数据搬移/复制步骤；每条记录只携带一个数据源与进度游标。
    PlanMultipleDataSteps,
    /// 一份计划里有多个表写步骤；执行器只提交一张整表。
    PlanMultipleTableSteps,
    /// 一份计划里有多个内核视图同步步骤；执行器只按一个分区的新几何同步。
    PlanMultipleKernelSteps,
    /// 一份计划里有多个文件系统/内容动作；执行器只执行其中第一个。
    PlanMultipleFilesystemSteps,
    /// 一份计划里有多个恢复记录动作；恢复模式与记录选择只能有一个。
    PlanMultipleRecoverySteps,
    /// 多个数据步骤声明的目标区间相交。
    PlanDataTargetOverlap { first: String, second: String },
    /// 数据搬移与文件系统/PV 收缩同现：收缩必须先于表提交，而搬移只在扩容链中成立。
    PlanRelocationWithShrink,
    /// 步骤之间缺少必需的伴随步骤，或混有分派器不会执行的执行器类别。
    PlanIncompatibleSteps { why: String },
    /// 占用状态未知，不能证明目标空闲。
    OccupancyUnknown { why: String },
    /// 目标被占用。
    Occupied { evidence: String },
    /// 判定所需的事实未知。
    FactUnknown { what: String },
    /// 目标几何未知或超出可构造范围。
    GeometryUnknown { why: String },
    /// 目标上没有可用分区表。
    TableMissing,
    /// 在线形态只扩容，不收窄文件系统。
    OnlineShrink { why: String },
    /// 分区表损坏。
    TableDamaged { why: String },
    /// 该形态需要 GPT 分区表。
    GptRequired { what: String },
    /// 指定的记录不存在。
    RecordNotFound { token: String },
    /// 记录的锚定目录无法打开。
    RecordStoreMissing { path: String },
    /// 目标自身给不出记录目录的键。
    RecordDirectoryUnresolved { target: String },
    /// 指定的分区不存在。
    PartitionMissing { number: u32 },
    /// 新分区与既有分区重叠。
    PartitionOverlap { number: u32 },
    /// 目标区间放不下请求的大小。
    CapacityInsufficient { needed: u64, available: u64 },
    /// 分区内容类别未知。
    FilesystemUnknown { number: u32 },
    /// 分区里有可识别的内容，但没有可供该操作作用的文件系统。
    NoFilesystem { number: u32, what: String },
    /// 该内容类别不支持该操作。
    ContentUnsupported { what: String, why: String },
    /// 内容属性不能按请求写入：目标形态或请求形式不在能力内（拒绝，而非不支持）。
    PropertyRefused { why: String },
    /// 所需的文件系统最小尺寸无法证明。
    MinimumSizeUnknown { number: u32, why: String },
    /// 请求的大小小于文件系统可收缩到的最小尺寸。
    BelowMinimumSize {
        number: u32,
        minimum: u64,
        requested: u64,
    },
    /// 所需外部程序不可用。
    ToolMissing { program: Program },
    /// 当前平台不提供外部程序。
    PlatformCannotRunTools { why: String },
    /// 参数取值超出允许范围。
    ArgumentOutOfRange { what: String },
    /// 新建分区没有显式给出类型；工具不提供默认类型。
    PartitionTypeRequired { command: &'static str },
    /// 目标是块设备上的分区节点，写命令只接受整盘或镜像。
    PartitionNodeTarget { command: String, target: String },
    /// 目标容量装不下要新建的表。
    TargetTooSmall { why: String },
    /// 目标表区已有数据，覆盖需要显式旗标。
    TableOccupied { probe: String, regions: String },
    /// 保护 MBR 的 SizeInLBA 比两个合法取值都大，拒绝自动修复。
    PmbrInconsistent { why: String },
    /// 记录文件存在但无法读取或解码。
    RecordUnreadable { path: String, why: String },
    /// 记录不可用，且现场给不出可命名的文件路径（例如目标身份无法建立）。
    RecordUnavailable { why: String },
    /// 当前格式标识的记录结构损坏：截断、校验不符或帧/载荷不符合本格式。
    RecordDamaged { why: String },
    /// 记录属于另一个目标，或使用非当前格式标识的外来格式。
    RecordForeign { why: String },
    /// 目标上有一条针对别的工作的未收尾记录。
    RecordConflict { path: String },
    /// 记录恢复不能按请求执行：外来记录、载荷不可回滚、或放弃会丢掉可回放区间。
    RecoveryRefused { why: String },
    /// 表编辑本身不能成立；原因来自纯核的编辑判据。
    TableEdit { why: String },
    /// LVM 链的只读查询失败：设备/报表读不出来，本次尚未写目标字节。
    LvmFailed { why: String },
    /// 命令自身的准入拒绝同时盘上存在未收尾恢复记录：保留原成因与退出码，并附带记录恢复指引。
    WithRecordContext {
        primary: Box<Refusal>,
        path: String,
        resume_hint: String,
    },
}

impl Refusal {
    /// 下一步文案；附带记录上下文时同时给出记录恢复指引与原成因的下一步。
    pub fn next_step(&self) -> String {
        match self {
            Self::ConfirmationRequired => "rerun with --yes after confirmation".to_owned(),
            Self::IdentityUnprovable { .. } => {
                "confirm the target is a whole block device, a partition, or an image file, then retry".to_owned()
            }
            Self::IdentityChanged => "target changed after planning; rerun to observe it again".to_owned(),
            Self::PlanDigestMismatch => "plan mismatch; abandon this run and regenerate the plan".to_owned(),
            Self::PlanEmpty => "regenerate the plan with at least one executable step".to_owned(),
            Self::PlanMultipleLvmSteps => "regenerate the plan with a single LVM step".to_owned(),
            Self::PlanDuplicateStep => "regenerate the plan without repeating a step".to_owned(),
            Self::PlanWriteStepWithoutRegion => {
                "regenerate the plan with the region each target-write step covers".to_owned()
            }
            Self::PlanStepOrder { .. } => {
                "regenerate the plan in the order required by its filesystem, table and kernel stages".to_owned()
            }
            Self::PlanInvalidTableSegments { .. } => {
                "regenerate the table write with disjoint segments whose bytes match their regions".to_owned()
            }
            Self::PlanMultipleDataSteps => {
                "move or copy one partition at a time, then rerun the command".to_owned()
            }
            Self::PlanMultipleTableSteps
            | Self::PlanMultipleKernelSteps
            | Self::PlanMultipleFilesystemSteps
            | Self::PlanMultipleRecoverySteps => "regenerate the plan with one action of that kind".to_owned(),
            Self::PlanDataTargetOverlap { .. } => {
                "regenerate the plan with non-overlapping data destinations".to_owned()
            }
            Self::PlanRelocationWithShrink => {
                "shrink without relocation, or move the blocking partition first and rerun the grow".to_owned()
            }
            Self::PlanIncompatibleSteps { .. } => {
                "regenerate the plan through one command so its stages belong to the same execution path".to_owned()
            }
            Self::OccupancyUnknown { .. } => {
                "unmount or release the usage first, then inspect the usage source and retry".to_owned()
            }
            Self::Occupied { .. } => {
                "unmount or release the usage first, then retry; read-only commands can be used directly".to_owned()
            }
            Self::FactUnknown { .. } => {
                "provide the missing probe conditions and rerun; unknown facts are never treated as defaults".to_owned()
            }
            Self::GeometryUnknown { .. } => {
                "confirm the target logical block size and capacity, then retry".to_owned()
            }
            Self::TableMissing => {
                "create a partition table first, or point the command at a target that already has one".to_owned()
            }
            Self::OnlineShrink { .. } => {
                "use resize to shrink the partition and filesystem together".to_owned()
            }
            Self::TableDamaged { .. } => {
                "inspect the evidence with read-only commands; for an unfinished record left by \
                 this tool, run `diskedit records show` then `diskedit undo` or `diskedit replay`; \
                 otherwise leave the table unchanged".to_owned()
            }
            Self::GptRequired { .. } => {
                "use a target whose partition table is GPT, or drop the flag that needs it".to_owned()
            }
            Self::RecordNotFound { .. } => {
                "list the records for this target and use one of the reported identifiers".to_owned()
            }
            Self::RecordStoreMissing { .. } => {
                "let a writing command create the anchor directory first, or inspect the target on the host that owns it".to_owned()
            }
            Self::RecordDirectoryUnresolved { .. } => {
                "give --alias NAME for a block device without a readable WWN, EUI or serial, or address an image".to_owned()
            }
            Self::PartitionMissing { .. } => {
                "confirm the partition number with a listing command first".to_owned()
            }
            Self::PartitionOverlap { .. } => {
                "adjust the start and end so they do not overlap existing partitions".to_owned()
            }
            Self::CapacityInsufficient { .. } => "shrink the requested size or use a larger target".to_owned(),
            Self::FilesystemUnknown { .. } => {
                "identify the partition content kind first, then choose the matching operation".to_owned()
            }
            Self::NoFilesystem { .. } => {
                "create a filesystem in the partition first, or use a command that matches its content".to_owned()
            }
            Self::ContentUnsupported { .. } => {
                "use an operation or external tool supported by this content kind".to_owned()
            }
            Self::PropertyRefused { .. } => {
                "use the filesystem's own utility for this content, or change the request".to_owned()
            }
            Self::MinimumSizeUnknown { .. } => {
                "confirm the filesystem minimum size before shrinking".to_owned()
            }
            Self::BelowMinimumSize { .. } => {
                "raise the target size above the filesystem minimum size".to_owned()
            }
            Self::ToolMissing { .. } => "install the required external program and retry".to_owned(),
            Self::PlatformCannotRunTools { .. } => {
                "retry on a platform that provides the required external programs".to_owned()
            }
            Self::ArgumentOutOfRange { .. } => {
                "fix the argument according to the valid range in the help".to_owned()
            }
            Self::PartitionTypeRequired { .. } => {
                "rerun add with --type-guid GUID for GPT or --type-guid 0xNN for MBR".to_owned()
            }
            Self::PartitionNodeTarget { .. } => {
                "point the command at the whole disk or the image, not at a partition node".to_owned()
            }
            Self::TargetTooSmall { .. } => {
                "use a larger target, a smaller sector size, or the other table format".to_owned()
            }
            Self::TableOccupied { .. } => {
                "rerun with --overwrite-data after confirming those bytes may be replaced".to_owned()
            }
            Self::PmbrInconsistent { .. } => {
                "inspect the protective MBR on the owning host; automatic repair is refused".to_owned()
            }
            Self::RecordUnreadable { .. } | Self::RecordUnavailable { .. } => {
                "inspect the record site; recover or remove it before writing again".to_owned()
            }
            Self::RecordDamaged { .. } | Self::RecordForeign { .. } => {
                "keep the record file for manual inspection; nothing may write to this target until then".to_owned()
            }
            Self::RecordConflict { .. } => {
                "finish or abandon the existing record with `diskedit undo`, `diskedit replay` or `diskedit release` before starting a different plan".to_owned()
            }
            Self::RecoveryRefused { .. } => {
                "follow the specific recovery guidance in the error before writing".to_owned()
            }
            Self::TableEdit { .. } => {
                "inspect the current table and adjust the request so the edit can be placed".to_owned()
            }
            Self::LvmFailed { .. } => "inspect the LVM state with pvs/vgs/lvs, then retry".to_owned(),
            Self::WithRecordContext {
                primary,
                resume_hint,
                ..
            } => format!(
                "{resume_hint}; after handling that record: {}",
                primary.next_step()
            ),
        }
    }

    /// 固定的一句话成因，供命令行报告使用。
    pub fn describe(&self) -> String {
        match self {
            Self::ConfirmationRequired => "this command writes and needs --yes".to_owned(),
            Self::IdentityUnprovable { why } => format!("target identity is unprovable: {why}"),
            Self::IdentityChanged => {
                "the target is not the object the plan was made for".to_owned()
            }
            Self::PlanDigestMismatch => {
                "the plan no longer matches its digest".to_owned()
            }
            Self::PlanEmpty => "the plan is empty: there is nothing to execute".to_owned(),
            Self::PlanMultipleLvmSteps => {
                "the plan carries more than one LVM step; PV shrink and grow chains must not run together"
                    .to_owned()
            }
            Self::PlanDuplicateStep => {
                "the plan repeats a step; executing it twice would write the same region twice"
                    .to_owned()
            }
            Self::PlanWriteStepWithoutRegion => {
                "a step that writes target bytes declares no region, so the plan cannot say where it writes"
                    .to_owned()
            }
            Self::PlanStepOrder { before, after } => format!(
                "plan step order is invalid: {before} must precede {after}"
            ),
            Self::PlanInvalidTableSegments { why } => {
                format!("the table write segments are invalid: {why}")
            }
            Self::PlanMultipleDataSteps => {
                "the plan carries more than one move/copy data step; each recovery record carries one data source and cursor"
                    .to_owned()
            }
            Self::PlanMultipleTableSteps => {
                "the plan carries more than one table write step; only the first would be committed"
                    .to_owned()
            }
            Self::PlanMultipleKernelSteps => {
                "the plan carries more than one kernel view step; only the first would be applied"
                    .to_owned()
            }
            Self::PlanMultipleFilesystemSteps => {
                "the plan carries more than one filesystem/content action; only the first would be executed"
                    .to_owned()
            }
            Self::PlanMultipleRecoverySteps => {
                "the plan carries more than one record recovery action; only the first mode would be used"
                    .to_owned()
            }
            Self::PlanDataTargetOverlap { first, second } => format!(
                "data step destinations overlap: {first} and {second}"
            ),
            Self::PlanRelocationWithShrink => {
                "the plan both relocates data and shrinks a filesystem or PV; relocation belongs to the grow chain"
                    .to_owned()
            }
            Self::PlanIncompatibleSteps { why } => {
                format!("the plan mixes steps that one execution path cannot run together: {why}")
            },
            Self::OccupancyUnknown { why } => format!("usage of the target is unknown: {why}"),
            Self::Occupied { evidence } => format!("the target is in use: {evidence}"),
            Self::FactUnknown { what } => format!("a required fact is unknown: {what}"),
            Self::GeometryUnknown { why } => format!("target geometry is unknown: {why}"),
            Self::TableMissing => "there is no usable partition table".to_owned(),
            Self::OnlineShrink { why } => format!("this form cannot shrink the filesystem: {why}"),
            Self::TableDamaged { why } => format!("the partition table is damaged: {why}"),
            Self::GptRequired { what } => what.clone(),
            Self::RecordNotFound { token } => format!("no recovery record has id {token}"),
            Self::RecordStoreMissing { path } => {
                format!("the anchor directory {path} cannot be opened")
            }
            Self::RecordDirectoryUnresolved { target } => {
                format!("{target} has no record directory — this target exposes no stable identity")
            }
            Self::PartitionMissing { number } => format!("partition {number} does not exist"),
            Self::PartitionOverlap { number } => {
                format!("partition {number} would overlap an existing partition")
            }
            Self::CapacityInsufficient { needed, available } => {
                format!("needed {needed} bytes but only {available} are available")
            }
            Self::FilesystemUnknown { number } => {
                format!("the content of partition {number} is not identified")
            }
            Self::NoFilesystem { number, what } => {
                format!("partition {number} holds {what}, which is not a filesystem to resize")
            }
            Self::ContentUnsupported { what, why } => format!("{what} is not supported: {why}"),
            Self::PropertyRefused { why } => why.clone(),
            Self::MinimumSizeUnknown { number, why } => {
                format!("the minimum size of partition {number} is unknown: {why}")
            }
            Self::BelowMinimumSize {
                number,
                minimum,
                requested,
            } => format!(
                "partition {number} cannot shrink below {minimum} bytes (requested {requested})"
            ),
            Self::ToolMissing { program } => format!("{program:?} is not available"),
            Self::PlatformCannotRunTools { why } => {
                format!("this platform cannot run external tools: {why}")
            }
            Self::ArgumentOutOfRange { what } => format!("argument out of range: {what}"),
            Self::PartitionTypeRequired { command } => format!(
                "{command} requires an explicit partition type: --type-guid GUID for GPT or --type-guid 0xNN for MBR"
            ),
            Self::PartitionNodeTarget { command, target } => {
                format!("{command} does not write a partition node: {target}")
            }
            Self::TargetTooSmall { why } => format!("the target is too small: {why}"),
            Self::TableOccupied { probe, regions } => format!(
                "the table sectors already hold data (probe={probe}); regions {regions} would be overwritten"
            ),
            Self::PmbrInconsistent { why } => {
                format!("the protective MBR is inconsistent: {why}")
            }
            Self::RecordUnreadable { path, why } => {
                format!("the record file {path} cannot be decoded: {why}")
            }
            Self::RecordUnavailable { why } => format!("the record is unavailable: {why}"),
            Self::RecordDamaged { why } | Self::RecordForeign { why } => why.clone(),
            Self::RecordConflict { path } => {
                format!("{path} holds an unfinished record for a different plan")
            }
            Self::RecoveryRefused { why } => why.clone(),
            Self::TableEdit { why } => format!("the table cannot take this change: {why}"),
            Self::LvmFailed { why } => format!("the LVM chain cannot proceed: {why}"),
            Self::WithRecordContext {
                primary, path, ..
            } => format!(
                "{}; an unfinished recovery record is present at {path}",
                primary.describe()
            ),
        }
    }
}
