//! 计划步骤：步骤种类、访问级别与涉及的字节区间。
//!
//! 访问级别由步骤种类唯一决定，不单独传入，避免声明与实际作用不符。

use std::path::PathBuf;

use diskedit_core::fs::{
    ContentKind, FsKind, FsLabel, MkfsKind, Program, Verb, catalog, filesystem_resize_programs,
    label_programs, lvm_grow_chain_programs, lvm_shrink_programs, mkfs_programs,
    online_filesystem_programs, swap_rebuild_programs, uuid_programs,
};
use diskedit_core::geometry::{ArithmeticError, SectorSize, bytes_to_sectors_exact, units};
use diskedit_core::region::Region;

use crate::app::decide::Refusal;
use crate::app::observe::{CarrierStatus, ContentProperty, RecoverMode, TableFormat};

/// 步骤对目标的影响方式。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Access {
    /// 只读，不改变目标与外部状态。
    ReadOnly,
    /// 写目标字节。
    WritesTarget,
    /// 改变目标之外的状态，例如内核分区视图或记录目录；也包含回写区间来自
    /// 记录而非计划的恢复步骤。
    WritesExternalState,
}

impl Access {
    /// 该影响方式是否改写目标字节。
    ///
    /// 只有 [`Access::WritesTarget`] 落在目标字节上；外部状态与只读都不写目标。
    /// “写目标”在此处是唯一判据，计划校验与摘要都从这里派生，共用同一份分类。
    pub const fn writes_target_bytes(self) -> bool {
        matches!(self, Self::WritesTarget)
    }
}

/// 一段完整的表写入：区间与要落盘的字节。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TableSegment {
    pub region: Region,
    pub bytes: Vec<u8>,
}

/// 整表写入的来源。
///
/// 建表与表编辑共用同一条写路径与同一种写段，但记录必须能区分二者：只有 `new`
/// 自己的未收尾记录允许被下一次 `new` 续跑，其他命令的表记录不能被接管。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TableWriteIntent {
    /// 在一张空表上建立新表。
    Create,
    /// 在已有表上增删改分区。
    Edit,
}

impl TableWriteIntent {
    /// 记录意图帧里的标签；续跑按它区分记录来源。
    pub const fn record_tag(self) -> &'static [u8] {
        match self {
            Self::Create => diskedit_core::record::CREATE_TABLE_INTENT,
            Self::Edit => diskedit_core::record::WRITE_TABLE_INTENT,
        }
    }
}

/// 内容属性要写的值。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PropertyValue {
    /// 已经按 `set` 通道准入的卷标。
    Label(FsLabel),
    /// 明确的 UUID 文本。
    Text(String),
    /// 让目标生成新的 UUID（ntfs 的 serial 只有这一种可写形式）。
    Generate,
}

/// LVM 扩容链要扩展的目标 LV 路径与绝对目标字节数。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LvGrowTarget {
    pub path: String,
    pub target_bytes: u64,
}

/// 一步做什么。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StepKind {
    /// 渲染只读信息。
    Inspect,
    /// 检查一个分区。
    Check { partition: u32 },
    /// 列出活跃与隔离的记录。
    ListRecords,
    /// 校验一条记录。
    VerifyRecord { token: String },
    /// 扫描记录目录。
    ScanRecords,
    /// 写出完整分区表。
    WriteTable {
        format: TableFormat,
        /// 这次写表是建表还是表编辑；一并进入计划摘要与记录意图。
        intent: TableWriteIntent,
        segment_size: u64,
        /// 写前表区摘要；取样区间保存在计划的写前现场中，执行端按同一顺序重读。
        stamp: [u8; 32],
        /// 按落盘顺序排列的写段；`regions` 是本步声明的全部区间。
        segments: Vec<TableSegment>,
    },
    /// 修改分区内部的文件系统属性（卷标或 UUID）。
    ///
    /// 卷标只能携带已准入的 [`FsLabel`]；UUID 为明确文本，或让目标自己生成新的 UUID。
    /// 后者是目标自带的生成能力，计划里保留这个意图而不是先造一个随机值，重跑才稳定。
    SetProperty {
        partition: u32,
        property: ContentProperty,
        value: PropertyValue,
        /// 内容属性作用的内容类型。
        content: ContentKind,
    },
    /// 在分区上建卷。
    MakeFilesystem {
        partition: u32,
        filesystem: MkfsKind,
        label: Option<FsLabel>,
    },
    /// 扩展文件系统到指定字节数。
    GrowFilesystem {
        partition: u32,
        filesystem: FsKind,
        bytes: u64,
    },
    /// 收缩文件系统到指定字节数。
    ShrinkFilesystem {
        partition: u32,
        filesystem: FsKind,
        bytes: u64,
    },
    /// 按新尺寸重建 swap 区域，保留旧首部的 UUID 与卷标。
    ///
    /// swap 没有原地 resize：分区表落位之后，新尺寸只有重建才生效。
    RebuildSwap {
        partition: u32,
        /// 分区起点的字节偏移，用于读取旧首部与镜像经 loop 绑定的偏移。
        start_bytes: u64,
        /// 重建后的分区字节数。
        bytes: u64,
    },
    /// 在已挂载的文件系统上扩容到所在分区的容量。
    ///
    /// 不写分区表、不登记原像、不卸载用户挂载；由在线执行器运行该族的在线工具。
    GrowFilesystemOnline {
        mount_point: PathBuf,
        device: PathBuf,
        disk: PathBuf,
        partition: u32,
        filesystem: FsKind,
        bytes: u64,
    },
    /// 在已挂载的文件系统上缩容到指定字节数。
    ///
    /// 只用于支持在线收缩的族（btrfs）；必须在写表与调整内核视图之前执行，
    /// 否则分区先缩、文件系统后缩会让内核看到越界。
    ShrinkFilesystemOnline {
        mount_point: PathBuf,
        device: PathBuf,
        disk: PathBuf,
        partition: u32,
        filesystem: FsKind,
        bytes: u64,
    },
    /// 缩容前把 LVM2 PV 的元数据缩到指定字节数。
    ///
    /// 必须在写表之前执行：PV 元数据先让出尾部，表再缩到同一处。
    LvmPvShrink {
        partition: u32,
        /// 分区起点的字节偏移，用于镜像经 loop 绑定的偏移。
        start_bytes: u64,
        /// 缩后的分区字节数。
        bytes: u64,
    },
    /// 扩容后让 PV 吸收新增空间，并按需扩展目标 LV 与其文件系统。
    LvmGrowChain {
        partition: u32,
        start_bytes: u64,
        old_bytes: u64,
        new_bytes: u64,
        /// 需要扩展 LV 时携带目标路径与判定层算出的绝对目标字节数；为 `None` 时只扩 PV。
        /// 执行层按该目标状态收敛，不从当前 LV 尺寸反推。
        lv_target: Option<LvGrowTarget>,
    },
    /// 把源分区内容复制到给定的目标区间。
    CopyPartition {
        source: u32,
        source_lba: u64,
        start_lba: u64,
        sectors: u64,
        chunk: u64,
        /// 源内容已识别为 NTFS：副本主备引导扇区里的 `HiddenSectors` 改成目标起点。
        ntfs_hidden: bool,
    },
    /// 平移一个分区的内容。
    MovePartition {
        partition: u32,
        source_lba: u64,
        offset_sectors: i64,
        chunk: u64,
        /// 目标内容已识别为 NTFS：平移后修正主备引导扇区里的 `HiddenSectors`。
        ntfs_hidden: bool,
    },
    /// 让内核按新的起点与长度调整一个已存在分区（`BLKPG_RESIZE_PARTITION`）。
    ///
    /// 用于已挂载分区：整盘重读在分区被占用时返回 `EBUSY`，只能按分区增量调整。
    RefreshKernelView {
        disk: PathBuf,
        partition: u32,
        start_bytes: u64,
        bytes: u64,
    },
    /// 处理记录：回滚、重放或归档。
    RecoverRecords { mode: RecoverMode },
}

impl StepKind {
    /// 计划摘要里的类型码：一型一码，新增变体必须在此取一个未用过的值。
    ///
    /// 编码与「码值即类型」的唯一出处；摘要按码区分计划，两型共码会让两份不同
    /// 的计划得到同一摘要。
    pub const fn tag(&self) -> u8 {
        match self {
            Self::Inspect => 1,
            Self::Check { .. } => 2,
            Self::ListRecords => 3,
            Self::VerifyRecord { .. } => 4,
            Self::ScanRecords => 5,
            Self::WriteTable { .. } => 6,
            Self::SetProperty { .. } => 10,
            Self::MakeFilesystem { .. } => 11,
            Self::GrowFilesystem { .. } => 12,
            Self::ShrinkFilesystem { .. } => 13,
            Self::CopyPartition { .. } => 14,
            Self::MovePartition { .. } => 15,
            Self::RefreshKernelView { .. } => 16,
            Self::RecoverRecords { .. } => 17,
            Self::GrowFilesystemOnline { .. } => 18,
            Self::LvmPvShrink { .. } => 19,
            Self::ShrinkFilesystemOnline { .. } => 20,
            Self::RebuildSwap { .. } => 21,
            Self::LvmGrowChain { .. } => 22,
        }
    }

    /// 是否属于 LVM 链步骤；一份计划至多一个 LVM 步骤。
    pub const fn is_lvm(&self) -> bool {
        matches!(self, Self::LvmPvShrink { .. } | Self::LvmGrowChain { .. })
    }

    /// 数据搬移或复制步骤读取的源分区。
    pub const fn relocation_source(&self) -> Option<u32> {
        match self {
            Self::CopyPartition { source, .. }
            | Self::MovePartition {
                partition: source, ..
            } => Some(*source),
            Self::Inspect
            | Self::Check { .. }
            | Self::ListRecords
            | Self::VerifyRecord { .. }
            | Self::ScanRecords
            | Self::WriteTable { .. }
            | Self::SetProperty { .. }
            | Self::MakeFilesystem { .. }
            | Self::GrowFilesystem { .. }
            | Self::ShrinkFilesystem { .. }
            | Self::RebuildSwap { .. }
            | Self::GrowFilesystemOnline { .. }
            | Self::ShrinkFilesystemOnline { .. }
            | Self::LvmPvShrink { .. }
            | Self::LvmGrowChain { .. }
            | Self::RefreshKernelView { .. }
            | Self::RecoverRecords { .. } => None,
        }
    }

    /// 恢复步骤携带的恢复模式；其它步骤不参与恢复分派。
    pub const fn recovery_mode(&self) -> Option<RecoverMode> {
        match self {
            Self::RecoverRecords { mode } => Some(*mode),
            Self::Inspect
            | Self::Check { .. }
            | Self::ListRecords
            | Self::VerifyRecord { .. }
            | Self::ScanRecords
            | Self::WriteTable { .. }
            | Self::SetProperty { .. }
            | Self::MakeFilesystem { .. }
            | Self::GrowFilesystem { .. }
            | Self::ShrinkFilesystem { .. }
            | Self::RebuildSwap { .. }
            | Self::GrowFilesystemOnline { .. }
            | Self::ShrinkFilesystemOnline { .. }
            | Self::LvmPvShrink { .. }
            | Self::LvmGrowChain { .. }
            | Self::CopyPartition { .. }
            | Self::MovePartition { .. }
            | Self::RefreshKernelView { .. } => None,
        }
    }

    /// 在线文件系统步骤承载的整盘路径；其它步骤没有。
    pub fn online_disk(&self) -> Option<&std::path::Path> {
        match self {
            Self::GrowFilesystemOnline { disk, .. } | Self::ShrinkFilesystemOnline { disk, .. } => {
                Some(disk.as_path())
            }
            Self::Inspect
            | Self::Check { .. }
            | Self::ListRecords
            | Self::VerifyRecord { .. }
            | Self::ScanRecords
            | Self::WriteTable { .. }
            | Self::SetProperty { .. }
            | Self::MakeFilesystem { .. }
            | Self::GrowFilesystem { .. }
            | Self::ShrinkFilesystem { .. }
            | Self::RebuildSwap { .. }
            | Self::LvmPvShrink { .. }
            | Self::LvmGrowChain { .. }
            | Self::CopyPartition { .. }
            | Self::MovePartition { .. }
            | Self::RefreshKernelView { .. }
            | Self::RecoverRecords { .. } => None,
        }
    }

    /// 该步骤执行时会调用的全部外部程序（按步骤内的先后去重）。
    ///
    /// 程序集合从步骤种类与档案表派生：能力步骤取对应档案行的步骤程序与写后回读
    /// 探针，挂载点模板补齐框架挂载/卸载程序，属性步骤同时包含写程序与回读程序。
    /// 新增步骤种类必须在此给出结论，否则穷尽匹配无法编译。
    pub fn required_programs(&self) -> Vec<Program> {
        match self {
            Self::SetProperty {
                property,
                value,
                content,
                ..
            } => match property {
                ContentProperty::Label => label_programs(*content),
                ContentProperty::Uuid => {
                    uuid_programs(*content, matches!(value, PropertyValue::Generate))
                }
            },
            Self::MakeFilesystem {
                filesystem, label, ..
            } => mkfs_programs(*filesystem, label.is_some()),
            Self::GrowFilesystem { filesystem, .. } => {
                filesystem_resize_programs(*filesystem, Verb::Grow)
            }
            Self::ShrinkFilesystem { filesystem, .. } => {
                filesystem_resize_programs(*filesystem, Verb::Shrink)
            }
            Self::GrowFilesystemOnline { filesystem, .. } => {
                online_filesystem_programs(*filesystem, false)
            }
            Self::ShrinkFilesystemOnline { filesystem, .. } => {
                online_filesystem_programs(*filesystem, true)
            }
            Self::RebuildSwap { .. } => swap_rebuild_programs(),
            Self::LvmPvShrink { .. } => lvm_shrink_programs(),
            Self::LvmGrowChain { lv_target, .. } => lvm_grow_chain_programs(lv_target.is_some()),
            Self::Inspect
            | Self::Check { .. }
            | Self::ListRecords
            | Self::VerifyRecord { .. }
            | Self::ScanRecords
            | Self::WriteTable { .. }
            | Self::CopyPartition { .. }
            | Self::MovePartition { .. }
            | Self::RefreshKernelView { .. }
            | Self::RecoverRecords { .. } => Vec::new(),
        }
    }

    /// 该步骤的影响方式。
    pub const fn access(&self) -> Access {
        match self {
            Self::Inspect
            | Self::Check { .. }
            | Self::ListRecords
            | Self::VerifyRecord { .. }
            | Self::ScanRecords => Access::ReadOnly,
            // 内核视图只改外部视图，不碰目标字节。恢复步骤的回写区间来自记录，
            // 计划期声明不出来，同样按外部状态处理；执行时再按记录回写。
            Self::RefreshKernelView { .. } | Self::RecoverRecords { .. } => {
                Access::WritesExternalState
            }
            // 在线扩缩由文件系统工具改写挂载分区上的字节，仍属于写目标。
            Self::GrowFilesystemOnline { .. }
            | Self::ShrinkFilesystemOnline { .. }
            | Self::WriteTable { .. }
            | Self::SetProperty { .. }
            | Self::MakeFilesystem { .. }
            | Self::GrowFilesystem { .. }
            | Self::ShrinkFilesystem { .. }
            | Self::RebuildSwap { .. }
            | Self::CopyPartition { .. }
            | Self::LvmPvShrink { .. }
            | Self::LvmGrowChain { .. }
            | Self::MovePartition { .. } => Access::WritesTarget,
        }
    }
}

fn tool_available(tools: &[(Program, bool)], program: Program) -> bool {
    tools.iter().any(|(known, ok)| *known == program && *ok)
}

/// 在线扩容在宿主侧是否就绪：本地在线工具可用，或已校验的 VM 载体可用且宿主
/// 拥有该族的独立只读回读探针。
///
/// 载体只执行扩容工具；宿主仍必须自己读回几何。载体未配置、校验失败或宿主
/// 缺少回读探针都如实拒绝，不退回"没有工具也能继续"。
pub fn online_grow_host_refusal(
    filesystem: FsKind,
    tools: &[(Program, bool)],
    carrier: &CarrierStatus,
) -> Option<Refusal> {
    let content = ContentKind::Filesystem(filesystem);
    let step = diskedit_core::fs::online_grow(content).step()?;
    if tool_available(tools, step.program) {
        return None;
    }
    let probe = catalog::profile(content)
        .size_readback
        .probe()
        .map(|(program, _, _, _)| program);
    match carrier {
        CarrierStatus::Available => match probe {
            Some(program) if tool_available(tools, program) => None,
            Some(program) => Some(Refusal::ToolMissing { program }),
            None => Some(Refusal::ContentUnsupported {
                what: format!("resize {} online", filesystem.as_str()),
                why: "the host has no read-back size probe to independently verify the VM \
                      carrier's grow"
                    .to_owned(),
            }),
        },
        CarrierStatus::Rejected(why) => Some(Refusal::PlatformCannotRunTools {
            why: format!(
                "{:?} is not available locally and the VM carrier bundle was rejected: {why}",
                step.program
            ),
        }),
        CarrierStatus::Absent => Some(Refusal::ToolMissing {
            program: step.program,
        }),
    }
}

/// 单个步骤在宿主上必须可用的程序。
///
/// 在线扩容已决定交给 VM 载体时，扩容工具由 guest 提供，宿主只保留独立回读
/// 探针；其余步骤的宿主需求与 [`StepKind::required_programs`] 相同。
pub fn host_required_programs(
    kind: &StepKind,
    tools: &[(Program, bool)],
    carrier: &CarrierStatus,
) -> Vec<Program> {
    if let StepKind::GrowFilesystemOnline { filesystem, .. } = kind {
        let content = ContentKind::Filesystem(*filesystem);
        if let Some(program) = diskedit_core::fs::online_grow(content)
            .step()
            .map(|step| step.program)
            && !tool_available(tools, program)
            && matches!(carrier, CarrierStatus::Available)
            && online_grow_host_refusal(*filesystem, tools, carrier).is_none()
        {
            return kind
                .required_programs()
                .into_iter()
                .filter(|candidate| *candidate != program)
                .collect();
        }
    }
    kind.required_programs()
}

/// 计划步骤需要的程序里第一个未在观察结果中确认可用的。
///
/// 观察结果缺少某项程序记录也按不可用处理：写前不能把“没有确认过”当成“可用”。
pub fn missing_step_program(steps: &[Step], tools: &[(Program, bool)]) -> Option<Program> {
    for step in steps {
        for program in step.kind.required_programs() {
            if !tool_available(tools, program) {
                return Some(program);
            }
        }
    }
    None
}

/// 与 [`missing_step_program`] 相同，但按宿主载体状态核减线上步骤的宿主工具需求。
pub fn missing_step_program_with_carrier(
    steps: &[Step],
    tools: &[(Program, bool)],
    carrier: &CarrierStatus,
) -> Option<Program> {
    for step in steps {
        for program in host_required_programs(&step.kind, tools, carrier) {
            if !tool_available(tools, program) {
                return Some(program);
            }
        }
    }
    None
}

/// 内容步骤授权使用的分区对象与字节区间。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ContentGeometry {
    pub partition: u32,
    pub start: u64,
    pub len: u64,
    /// 表提交后的扩容、swap 重建或在线 grow：内核必须已经暴露这个新长度。
    pub grows_into_table: bool,
}

/// 一个计划步骤。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Step {
    pub kind: StepKind,
    pub regions: Vec<Region>,
}

impl Step {
    pub fn new(kind: StepKind, regions: Vec<Region>) -> Self {
        Self { kind, regions }
    }

    pub fn access(&self) -> Access {
        self.kind.access()
    }

    /// 解释内容步骤的唯一设备区间，并核对步骤显式尺寸与声明区域一致。
    ///
    /// `GrowFilesystem`/LVM 扩容的 `bytes/new_bytes` 是新分区长度；收缩步骤的
    /// `bytes` 是内容目标，设备仍覆盖表前旧区间，因此只采用声明区域长度。
    /// 返回 `None` 表示该步骤不经过 FS/PV 内容设备。
    pub fn content_geometry(&self) -> Option<Result<ContentGeometry, String>> {
        let region = self.regions.first().copied();
        let (partition, start, grows_into_table, explicit) = match &self.kind {
            StepKind::MakeFilesystem { partition, .. }
            | StepKind::SetProperty { partition, .. } => (*partition, None, false, None),
            StepKind::GrowFilesystem {
                partition, bytes, ..
            } => (*partition, None, true, Some(*bytes)),
            StepKind::ShrinkFilesystem { partition, .. } => (*partition, None, false, None),
            StepKind::RebuildSwap {
                partition,
                start_bytes,
                bytes,
            } => (*partition, Some(*start_bytes), true, Some(*bytes)),
            StepKind::GrowFilesystemOnline {
                partition, bytes, ..
            } => (*partition, None, true, Some(*bytes)),
            StepKind::ShrinkFilesystemOnline { partition, .. } => (*partition, None, false, None),
            StepKind::LvmPvShrink {
                partition,
                start_bytes,
                ..
            } => (*partition, Some(*start_bytes), false, None),
            StepKind::LvmGrowChain {
                partition,
                start_bytes,
                new_bytes,
                ..
            } => (*partition, Some(*start_bytes), true, Some(*new_bytes)),
            StepKind::Inspect
            | StepKind::Check { .. }
            | StepKind::ListRecords
            | StepKind::VerifyRecord { .. }
            | StepKind::ScanRecords
            | StepKind::WriteTable { .. }
            | StepKind::CopyPartition { .. }
            | StepKind::MovePartition { .. }
            | StepKind::RefreshKernelView { .. }
            | StepKind::RecoverRecords { .. } => return None,
        };
        Some((|| {
            let region = region.ok_or_else(|| {
                "the content step declares no authorized device region".to_owned()
            })?;
            if let Some(start) = start
                && start != region.start()
            {
                return Err(format!(
                    "partition {partition} step starts at {start} but its declared region starts at {}",
                    region.start()
                ));
            }
            if let Some(bytes) = explicit
                && bytes != region.len()
            {
                return Err(format!(
                    "partition {partition} step authorizes {bytes} bytes but its declared region is {} bytes",
                    region.len()
                ));
            }
            Ok(ContentGeometry {
                partition,
                start: region.start(),
                len: region.len(),
                grows_into_table,
            })
        })())
    }
}

/// 一次搬移的带符号位移（扇区）。
///
/// 只能由新旧起点导出：表示不了（超出 `i64`）或没有位移都返回 `None`，调用方
/// 拒绝，不把差值截断成边界值。目标块由源块加该位移得到。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Displacement {
    shift: i64,
}

impl Displacement {
    /// 新旧起点之差。
    pub fn between(old_start: u64, new_start: u64) -> Option<Self> {
        let shift = i64::try_from(i128::from(new_start) - i128::from(old_start)).ok()?;
        if shift == 0 {
            return None;
        }
        Some(Self { shift })
    }

    /// 带符号的扇区数。
    pub const fn sectors(self) -> i64 {
        self.shift
    }

    /// 目标区间是否与源区间相交：位移量小于长度即自重叠。
    pub fn overlaps(self, sectors: u64) -> bool {
        self.shift.unsigned_abs() < sectors
    }
}

/// 字节精确换算成扇区；余数、零扇区与非法扇区尺寸都拒绝。
pub fn sectors_exact(bytes: u64, sector_size: u64) -> Result<u64, ArithmeticError> {
    SectorSize::new(sector_size)?;
    bytes_to_sectors_exact(bytes, sector_size)
}

/// 字节换算成扇区，向下取整；只用于明确允许丢弃尾余数的容器容量/对齐计算。
/// 扇区尺寸不在几何允许集合内即 `None`。
///
/// 换算与校验只有 core 一份；这里只把字节尺寸换成已校验的 [`SectorSize`]，
/// 不另写一套整除。
pub fn sectors_floor(bytes: u64, sector_size: u64) -> Option<u64> {
    let sector = SectorSize::new(sector_size).ok()?;
    Some(units::sectors_floor(bytes, sector))
}

/// 字节换算成扇区，向上取整：不足一个扇区也算一整个。
pub fn sectors_ceil(bytes: u64, sector_size: u64) -> Option<u64> {
    let sector = SectorSize::new(sector_size).ok()?;
    units::sectors_ceil(bytes, sector)
}

/// 扇区数换算成字节数；溢出或扇区尺寸非法即 `None`。
pub fn sectors_bytes(sectors: u64, sector_size: u64) -> Option<u64> {
    let sector = SectorSize::new(sector_size).ok()?;
    units::bytes_of_sectors(sectors, sector)
}

/// 起点 LBA 换算成字节偏移；溢出或扇区尺寸非法即 `None`。
pub fn lba_bytes(lba: u64, sector_size: u64) -> Option<u64> {
    let sector = SectorSize::new(sector_size).ok()?;
    sector.offset_of(lba)
}

/// 含两端的 LBA 区间有多少个扇区；区间倒置即 `None`。
pub fn span_sectors(start_lba: u64, end_lba: u64) -> Option<u64> {
    end_lba.checked_sub(start_lba)?.checked_add(1)
}

/// 含两端的 LBA 区间有多少字节；区间倒置或溢出即 `None`。
pub fn span_bytes(start_lba: u64, end_lba: u64, sector_size: u64) -> Option<u64> {
    sectors_bytes(span_sectors(start_lba, end_lba)?, sector_size)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn byte_and_sector_conversions_are_one_explicit_point() {
        // 非整倍：向下取整与向上取整都必须说得清，不能靠调用点各自截断。
        assert_eq!(sectors_floor(1000, 512), Some(1));
        assert_eq!(sectors_ceil(1000, 512), Some(2));
        assert_eq!(sectors_floor(1024, 512), Some(2));
        assert_eq!(sectors_bytes(2, 512), Some(1024));
        assert_eq!(span_sectors(10, 19), Some(10));
        assert_eq!(span_bytes(10, 19, 512), Some(5120));
        // 零扇区与集合外尺寸都无法换算：调用方必须拒绝，不能拿非法除数继续。
        assert_eq!(sectors_floor(1000, 0), None);
        assert_eq!(sectors_ceil(1000, 0), None);
        assert_eq!(sectors_bytes(1, 0), None);
        assert_eq!(sectors_floor(1000, 3), None);
        // 极值溢出即 `None`，不回绕。
        assert_eq!(sectors_bytes(u64::MAX, 512), None);
        assert_eq!(span_bytes(0, u64::MAX, 512), None);
        // 区间倒置不是"零长度"。
        assert_eq!(span_sectors(10, 9), None);
    }

    #[test]
    fn a_forward_displacement_is_positive_and_overlapping() {
        let displacement = Displacement::between(10, 25).expect("正向位移可表示");
        assert_eq!(displacement.sectors(), 15);
        // 位移 15 小于长度 100：源与目标重叠。
        assert!(displacement.overlaps(100));
        assert!(!displacement.overlaps(15));
    }

    #[test]
    fn a_backward_displacement_is_negative_and_overlapping() {
        let displacement = Displacement::between(25, 10).expect("负向位移可表示");
        assert_eq!(displacement.sectors(), -15);
        assert!(displacement.overlaps(100));
        assert!(!displacement.overlaps(15));
    }

    #[test]
    fn an_unrepresentable_or_zero_displacement_is_refused() {
        // 零位移不是搬移：调用方应给出"无需移动"而不是造一个空步骤。
        assert!(Displacement::between(7, 7).is_none());
        // 差值超出 `i64`：拒绝，不截断成 `i64::MAX`。
        assert!(Displacement::between(0, u64::MAX).is_none());
        assert!(Displacement::between(u64::MAX, 0).is_none());
    }
}
