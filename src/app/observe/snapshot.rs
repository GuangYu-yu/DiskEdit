//! 事实快照：一次打开、一次身份与记录探测；完整快照另含分区表与并存表问题。
//!
//! 判定层只消费快照；快照之后目标如何变化与判定无关。读失败如实向上报，不折叠
//! 成"没有表"或"没有记录"。不同命令只采集自己需要的事实：`records list`/`verify`
//! 不读分区表，`records show` 另聚合分区使用事实，`layout`/`check` 读取表视图。

use std::path::PathBuf;

use diskedit_core::fingerprint::{Fingerprint, Strength};

use crate::platform::{
    MountControl, Occupancy, OccupancyProbe, PartitionMount, PlatformError, PlatformResult,
    RecordStore, TargetIo, TargetKind,
};
use std::io::ErrorKind;

use super::geometry::GeometryContext;
use super::records::{self, RecordState};
use super::table::{self, CoexistingTableIssue, ObserveError, TableView};
use super::{Command, Request};

/// 一项"采集可能失败"的事实。
///
/// `Known` 是确实探到的值；`Unknown` 是没探到——读失败、平台不支持、跨命名空间读不到都
/// 落在它上面。禁止再用 `Option` 同时表示"确实没有"和"没查到"：前者是 `Known`，后者是
/// `Unknown`，判定层据此只放行 `Known(空闲)`。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Probe<T> {
    /// 已探到的事实。
    Known(T),
    /// 没探到，附原因。
    Unknown { why: String },
}

impl<T> Probe<T> {
    /// 确实探到的事实。
    pub fn known(value: T) -> Self {
        Self::Known(value)
    }

    /// 没探到的事实。
    pub fn unknown(why: impl Into<String>) -> Self {
        Self::Unknown { why: why.into() }
    }

    /// 把端口调用的结果转成三态；失败不折叠成"没有"。
    pub fn from_result(result: PlatformResult<T>, what: &str) -> Self {
        match result {
            Ok(value) => Self::Known(value),
            Err(error) => Self::Unknown {
                why: format!("{what} could not be probed: {error}"),
            },
        }
    }
}

/// 一个分区的使用事实；语义按目标形态分开，只有设备形态才谈挂载与 swap。
///
/// 各项都可能采集失败，统一用 [`Probe`] 表达；准入只接受明确空闲的必需事实。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PartitionUsageFacts {
    /// 已定位设备节点的分区：挂载、活动 swap、设备占用三项都要确定空闲。
    Device {
        number: u32,
        mount: Probe<PartitionMount>,
        swap_active: Probe<bool>,
        occupancy: Probe<Occupancy>,
    },
    /// 设备节点确认不存在：仍须由 sysfs/proc 等来源证明未挂载、不是活动 swap，
    /// 并通过内核分区拓扑证明 holders 与内容成员关系为空闲。
    DeviceNodeAbsent {
        number: u32,
        mount: Probe<PartitionMount>,
        swap_active: Probe<bool>,
        occupancy: Probe<Occupancy>,
    },
    /// 镜像里的分区：没有设备节点与独立挂载，只按偏移核内容占用。
    ImageContent {
        number: u32,
        offset: u64,
        occupancy: Probe<Occupancy>,
    },
}

impl PartitionUsageFacts {
    pub fn number(&self) -> u32 {
        match self {
            Self::Device { number, .. }
            | Self::DeviceNodeAbsent { number, .. }
            | Self::ImageContent { number, .. } => *number,
        }
    }

    /// 挂载事实；镜像分区没有设备节点，返回 `None`。
    pub fn mount(&self) -> Option<&Probe<PartitionMount>> {
        match self {
            Self::Device { mount, .. } | Self::DeviceNodeAbsent { mount, .. } => Some(mount),
            Self::ImageContent { .. } => None,
        }
    }

    /// 活动 swap 事实；镜像分区没有独立 swap，返回 `None`。
    pub fn swap_active(&self) -> Option<&Probe<bool>> {
        match self {
            Self::Device { swap_active, .. } | Self::DeviceNodeAbsent { swap_active, .. } => {
                Some(swap_active)
            }
            Self::ImageContent { .. } => None,
        }
    }

    pub fn occupancy(&self) -> Option<&Probe<Occupancy>> {
        match self {
            Self::Device { occupancy, .. }
            | Self::DeviceNodeAbsent { occupancy, .. }
            | Self::ImageContent { occupancy, .. } => Some(occupancy),
        }
    }
}

/// 采集一个分区的使用事实；必需项读不到都留下 `Unknown`，不折成"没有"。
/// 只有平台保留为 [`ErrorKind::NotFound`] 的设备节点缺失单独归类；其它设备
/// 定位失败仍是 `Device` 上的占用未知。
pub fn capture_partition_usage<P: MountControl + OccupancyProbe + ?Sized>(
    platform: &P,
    disk: &std::path::Path,
    number: u32,
) -> PartitionUsageFacts {
    let mount = Probe::from_result(
        platform.partition_mount(disk, number),
        "the partition mount state",
    );
    let swap_active = Probe::from_result(
        platform.swap_active(disk, number),
        "the partition swap state",
    );
    match platform.partition_device(disk, number) {
        Ok(device) => {
            let occupancy = Probe::from_result(platform.occupancy(&device), "the partition usage");
            PartitionUsageFacts::Device {
                number,
                mount,
                swap_active,
                occupancy,
            }
        }
        Err(error) if error.kind() == Some(ErrorKind::NotFound) => {
            let occupancy = Probe::from_result(
                platform.partition_occupancy(disk, number),
                "the partition usage",
            );
            PartitionUsageFacts::DeviceNodeAbsent {
                number,
                mount,
                swap_active,
                occupancy,
            }
        }
        Err(error) => PartitionUsageFacts::Device {
            number,
            mount,
            swap_active,
            occupancy: Probe::unknown(format!("the partition usage could not be probed: {error}")),
        },
    }
}

/// 采集镜像里分区的使用事实：没有设备节点与独立挂载，只按分区起始字节读内容。
///
/// 镜像里的分区要被挂载或作为 swap 使用，必须先把镜像绑成 loop；整镜像的占用
/// 判定覆盖了这条路径，所以这里不产生挂载与 swap 事实。
pub fn capture_partition_content<P: OccupancyProbe + ?Sized>(
    platform: &P,
    image: &std::path::Path,
    number: u32,
    offset: u64,
) -> PartitionUsageFacts {
    let occupancy = Probe::from_result(
        platform.content_occupancy_at(image, offset),
        "the partition content usage",
    );
    PartitionUsageFacts::ImageContent {
        number,
        offset,
        occupancy,
    }
}

/// 写命令影响的分区使用事实：块设备逐项采集，镜像按分区起点读内容。
/// 镜像的内容占用探测覆盖多设备 btrfs 成员与不可读超级块；未识别为 btrfs
/// 只表示该内容探针没有发现成员证据，整镜像的 loop、挂载与 swap 检查仍另行执行。
/// `TargetKind::Other` 没有分区级事实。
pub fn capture_affected_partition<P: MountControl + OccupancyProbe + ?Sized>(
    platform: &P,
    target: &TargetFacts,
    number: u32,
    base_bytes: u64,
) -> Option<PartitionUsageFacts> {
    match target.kind {
        TargetKind::BlockDevice => Some(capture_partition_usage(platform, &target.path, number)),
        TargetKind::File => Some(capture_partition_content(
            platform,
            &target.path,
            number,
            base_bytes,
        )),
        TargetKind::Other => None,
    }
}

/// 快照采集失败。
#[derive(Debug)]
pub enum CaptureError {
    /// 宿主端口失败。
    Platform(PlatformError),
    /// 请求没有目标。
    NoTarget,
    /// 目标装不下一个 512 字节扇区，无法开始读分区表。
    TooSmall { bytes: u64 },
    /// 读取目标字节失败。
    Unreadable { why: String },
    /// 身份无法解析。
    Identity(PlatformError),
    /// 内核回报的逻辑扇区尺寸不在允许集合内：几何无法确定，按能力不支持处理。
    UnsupportedSector { bytes: u64 },
    /// 用户声明的身份名不适用于这个目标：它自身已能证明身份，或不是块设备。
    DeclaredIdentityNotApplicable,
    /// 内核没有回报逻辑扇区尺寸，请求也没有声明：没有可信值。
    SectorSizeUnknown,
    /// `--sector-size` 只命名镜像的扇区尺寸；块设备的逻辑扇区由内核给出。
    SectorSizeOnBlockDevice,
    /// 多个候选扇区产生互相矛盾的表几何：需要显式 `--sector-size` 或人工检查。
    AmbiguousSector { candidates: Vec<u64> },
}

impl From<PlatformError> for CaptureError {
    fn from(error: PlatformError) -> Self {
        Self::Platform(error)
    }
}

impl From<ObserveError> for CaptureError {
    fn from(error: ObserveError) -> Self {
        match error {
            ObserveError::Platform(error) => Self::Unreadable {
                why: error.to_string(),
            },
            ObserveError::AmbiguousSector { candidates } => Self::AmbiguousSector { candidates },
        }
    }
}

impl std::fmt::Display for CaptureError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Platform(error) => write!(f, "{error}"),
            Self::NoTarget => f.write_str("the command needs a target"),
            Self::TooSmall { bytes } => {
                write!(
                    f,
                    "the target holds {bytes} bytes, less than one 512-byte sector"
                )
            }
            Self::Unreadable { why } => f.write_str(why),
            Self::Identity(error) => write!(f, "{error}"),
            Self::UnsupportedSector { bytes } => write!(
                f,
                "the target's sector size {bytes} is outside the supported set (512..=65536, powers of two)"
            ),
            Self::SectorSizeUnknown => f.write_str(
                "the target does not report a logical sector size and none was declared; \
                 pass --sector-size",
            ),
            Self::DeclaredIdentityNotApplicable => f.write_str(
                "--alias applies only to block devices with no readable WWN, EUI or repeatable \
                 serial; images and identified devices are addressed by their own identity",
            ),
            Self::SectorSizeOnBlockDevice => f.write_str(
                "--sector-size applies to image files only; a block device's logical sector size \
                 is reported by the kernel (BLKSSZGET) and cannot be overridden",
            ),
            Self::AmbiguousSector { candidates } => {
                let list = candidates
                    .iter()
                    .map(u64::to_string)
                    .collect::<Vec<_>>()
                    .join(", ");
                write!(
                    f,
                    "the partition table geometry is ambiguous across candidate sector sizes ({list} bytes); \
                     pass --sector-size with the target's logical sector size or inspect the image manually"
                )
            }
        }
    }
}

/// 写命令复用打开句柄上的分区拓扑结论；缺失说明采集入口没有执行必需的探测。
pub(crate) fn opened_partition_node(target: &TargetFacts) -> Result<bool, CaptureError> {
    target
        .is_partition_node
        .ok_or_else(|| CaptureError::Unreadable {
            why: "the opened target's partition topology was not probed".to_owned(),
        })
}

/// 目标的基本事实。
#[derive(Clone, Debug)]
pub struct TargetFacts {
    /// 用户给出的路径原文。
    pub display: String,
    pub path: PathBuf,
    pub bytes: u64,
    pub kind: TargetKind,
    /// 一次观察内唯一的扇区几何：有效扇区、来源、表扇区与候选集合。
    pub geometry: GeometryContext,
    /// 目标自身证明的稳定身份；读不到或等级不足时为 `None`。
    pub identity: Option<Fingerprint>,
    /// 本次打开句柄上的分区拓扑结论；只读布局/记录入口未请求时为 `None`。
    pub is_partition_node: Option<bool>,
}

impl TargetFacts {
    /// 本次观察的统一有效扇区大小。
    pub fn sector_size(&self) -> u64 {
        self.geometry.sector_size()
    }
}

/// 一次完整观察的结果：`layout` 与 `check` 消费。
#[derive(Clone, Debug)]
pub struct Snapshot {
    pub target: TargetFacts,
    pub table: TableView,
    pub record: RecordState,
    /// 主表视图之外同时观察到的另一表族损伤或读故障。
    pub coexisting_issues: Vec<CoexistingTableIssue>,
}

impl Snapshot {
    /// 快照的统一逻辑块大小；表命中时已在几何上下文中回写为表扇区。
    pub fn sector_size(&self) -> u64 {
        self.target.sector_size()
    }
}

/// `records show` 消费的现场：目标、记录、整目标占用与分区使用事实。
#[derive(Clone, Debug)]
pub struct RecordSiteSnapshot {
    pub target: TargetFacts,
    pub record: RecordState,
    pub occupancy: Occupancy,
    /// 分区使用事实集合；表或内核分区枚举不完整时为 `Unknown`。
    pub partition_usage: Probe<Vec<PartitionUsageFacts>>,
}

/// `records *` 消费的现场：目标与记录。
#[derive(Clone, Debug)]
pub struct RecordSnapshot {
    pub target: TargetFacts,
    pub record: RecordState,
}

/// `undo`/`replay`/`release` 消费的现场：目标、记录、占用，以及目标是否为分区节点。
#[derive(Clone, Debug)]
pub struct RecoverSnapshot {
    pub target: TargetFacts,
    pub record: RecordState,
    pub occupancy: Occupancy,
    /// 目标上各分区的使用事实；表读不出时为 [`Probe::Unknown`]。
    ///
    /// 回写整表会经过每个表项，判定层据此拒绝任一在用分区；`release` 只归档记录，
    /// 不消费这份事实。
    pub partition_usage: Probe<Vec<PartitionUsageFacts>>,
    /// 目标是块设备上的分区节点：回放整盘记录会写错位置。
    pub is_partition_node: bool,
}

/// 采集完整快照（`layout`、`check`）；不探测无消费者的整盘占用，避免占用读失败阻断只读表视图。
pub fn capture<P: TargetIo + RecordStore + ?Sized>(
    platform: &P,
    request: &Request,
) -> Result<Snapshot, CaptureError> {
    let target = open_target(platform, request)?;
    let handle = platform.open_target_read_only(&target.path)?;
    if handle.len() < 512 {
        return Err(CaptureError::TooSmall {
            bytes: handle.len(),
        });
    }
    let observed = table::observe(handle.as_ref(), &target.geometry)?;
    let target = TargetFacts {
        geometry: observed.geometry,
        ..target
    };
    let record = record_state(platform, &target)?;
    Ok(Snapshot {
        target,
        table: observed.view,
        record,
        coexisting_issues: observed.coexisting_issues,
    })
}

/// 采集 `records show` 的现场：目标、记录、整目标占用与分区使用事实。
pub fn capture_record_site<P: TargetIo + RecordStore + OccupancyProbe + MountControl + ?Sized>(
    platform: &P,
    request: &Request,
) -> Result<RecordSiteSnapshot, CaptureError> {
    let target = open_target(platform, request)?;
    let record = record_state(platform, &target)?;
    let occupancy = platform.occupancy(&target.path)?;
    let (target, partition_usage) = partition_facts(platform, target);
    Ok(RecordSiteSnapshot {
        target,
        record,
        occupancy,
        partition_usage,
    })
}

/// 采集 `records *` 的现场：目标与记录。
pub fn capture_records<P: TargetIo + RecordStore + ?Sized>(
    platform: &P,
    request: &Request,
) -> Result<RecordSnapshot, CaptureError> {
    let target = open_target(platform, request)?;
    let record = record_state(platform, &target)?;
    Ok(RecordSnapshot { target, record })
}

/// 采集恢复命令的现场：先定位记录，再探测占用与分区事实。
pub fn capture_recover<P: TargetIo + RecordStore + OccupancyProbe + MountControl + ?Sized>(
    platform: &P,
    request: &Request,
) -> Result<RecoverSnapshot, CaptureError> {
    let target = open_target(platform, request)?;
    let is_partition_node = opened_partition_node(&target)?;
    let record = record_state(platform, &target)?;
    let occupancy = platform.occupancy(&target.path)?;
    let (target, partition_usage) = partition_facts(platform, target);
    Ok(RecoverSnapshot {
        target,
        record,
        occupancy,
        partition_usage,
        is_partition_node,
    })
}

/// 目标上每个分区的使用事实；表读不出时如实报 `Unknown`，不折成"没有分区"。
///
/// 门禁观察与文件系统命令一样只消费 `TargetFacts` 的统一几何上下文，并把它观察到
/// 的表扇区回写进目标事实，后续消费者直接读取同一几何上下文。
fn partition_facts<P: TargetIo + OccupancyProbe + MountControl + ?Sized>(
    platform: &P,
    mut target: TargetFacts,
) -> (TargetFacts, Probe<Vec<PartitionUsageFacts>>) {
    let handle = match platform.open_target_read_only(&target.path) {
        Ok(handle) => handle,
        Err(error) => {
            return (
                target,
                Probe::unknown(format!("the partition table could not be opened: {error}")),
            );
        }
    };
    let observed = match table::observe(handle.as_ref(), &target.geometry) {
        Ok(observed) => observed,
        Err(error) => {
            return (
                target,
                Probe::unknown(format!("the partition table could not be read: {error}")),
            );
        }
    };
    let usage = partition_facts_for_view(platform, &target, &observed.view);
    target.geometry = observed.geometry;
    (target, usage)
}

/// 规范化内核分区号码列表：排序并拒绝 0 号与重复号码，返回升序的非零号码序列。
///
/// 快照采集与写前复核共用这一判据，不把重复号合并成一个看似合法的集合。
pub(crate) fn normalized_partition_numbers(
    numbers: impl IntoIterator<Item = u32>,
) -> Result<Vec<u32>, String> {
    let mut sorted: Vec<u32> = numbers.into_iter().collect();
    sorted.sort_unstable();
    let mut previous = None;
    for number in &sorted {
        if *number == 0 {
            return Err(
                "the kernel reported illegal partition number 0; the partition set is invalid"
                    .to_owned(),
            );
        }
        if previous == Some(*number) {
            return Err(format!(
                "the kernel reported partition number {number} more than once; the enumeration \
                 is invalid"
            ));
        }
        previous = Some(*number);
    }
    Ok(sorted)
}

/// 按表项采集，并核对内核实际子分区全集。
///
/// 块设备即使拥有看似完整的表视图，也必须枚举内核：旧表被擦改后，内核仍可能保留
/// 旧分区。枚举或补采不完整时整体 Unknown。镜像没有独立的内核子分区，只在表损坏
/// 或可能漏项时 Unknown；有效表维持原有结论。
pub(super) fn partition_facts_for_view<P: OccupancyProbe + MountControl + ?Sized>(
    platform: &P,
    target: &TargetFacts,
    view: &TableView,
) -> Probe<Vec<PartitionUsageFacts>> {
    let mut facts = Vec::new();
    let mut known_numbers = std::collections::BTreeSet::new();
    for partition in view.partitions() {
        known_numbers.insert(partition.number);
        if let Some(usage) =
            capture_affected_partition(platform, target, partition.number, partition.base_bytes)
        {
            facts.push(usage);
        }
    }
    if target.kind != TargetKind::BlockDevice {
        if table_may_have_hidden_entries(view) {
            return Probe::unknown(
                "the partition table is damaged or incomplete and an image has no independently \
                 enumerable kernel child partitions; absence of in-use partitions cannot be proven",
            );
        }
        return Probe::Known(facts);
    }

    let kernel_numbers = match platform.kernel_partitions(&target.path) {
        Ok(numbers) => numbers,
        Err(error) => {
            return Probe::unknown(format!(
                "the kernel's actual child partitions could not be enumerated completely: {error}"
            ));
        }
    };
    let kernel_numbers = match normalized_partition_numbers(kernel_numbers) {
        Ok(numbers) => numbers,
        Err(why) => return Probe::unknown(why),
    };

    for number in kernel_numbers {
        if known_numbers.contains(&number) {
            continue;
        }
        // kernel_partition 同时读取 start 与 size；任一失败都不能用表中不存在的偏移猜。
        let start = match platform.kernel_partition(&target.path, number) {
            Ok(Some((start, _len))) => start,
            Ok(None) => {
                return Probe::unknown(format!(
                    "kernel partition #{number} disappeared before its geometry could be read; \
                     the partition set cannot be proven complete"
                ));
            }
            Err(error) => {
                return Probe::unknown(format!(
                    "kernel partition #{number} was enumerated but its start or size could not \
                     be read: {error}"
                ));
            }
        };
        if let Some(usage) = capture_affected_partition(platform, target, number, start) {
            facts.push(usage);
        }
    }
    Probe::Known(facts)
}

/// 表格解析是否可能漏掉仍存在的条目。`Damaged`、MBR damage、GPT 条目尺寸异常
/// 与另一副本中经验证的未采纳非空条目，都可能让当前视图不完整；镜像无法借助
/// 内核枚举补齐，只能整体 Unknown。主副本头不可解析但备份自洽时，已完整认证的
/// 备份条目集可给出 Known 占用事实供只读报告与恢复判断，普通表写仍由 `write_blocker`
/// 对主副本不可读失败关闭。
pub(super) fn table_may_have_hidden_entries(view: &TableView) -> bool {
    match view {
        TableView::Mbr(view) => view.damage.is_some(),
        TableView::Damaged { .. } => true,
        TableView::Gpt(view) => {
            view.readiness.has_unsupported_entry_size() || view.unadopted_entries
        }
        TableView::None => false,
    }
}

/// 打开目标并解析身份；`--alias` 的适用性在这里判定一次。
pub(crate) fn open_target<P: TargetIo + ?Sized>(
    platform: &P,
    request: &Request,
) -> Result<TargetFacts, CaptureError> {
    let spec = request.target_spec().ok_or(CaptureError::NoTarget)?;
    let declared = request.alias();
    let sector_override = GeometryContext::requested_override(request);
    // 覆盖值只命名镜像：块设备上先于打开拒绝，盘被占用时也报拒绝而不是打开失败。
    if overrides_block_sector(platform.path_kind(&spec.path), sector_override) {
        return Err(CaptureError::SectorSizeOnBlockDevice);
    }
    // 探测失败是读故障，不能折成"没有身份"：那会让 `--alias` 变成兜底。
    let strong = probe_identity(platform, &spec.path)?;
    check_shape(platform, &spec.path)?;
    // `records list`/`verify` 在打开目标之前先判 `--alias` 的适用性，因此目标
    // 不存在时也报用法错误而不是拒绝。
    let early = matches!(
        request.command(),
        Command::RecordsList { .. } | Command::RecordsVerify { .. }
    );
    if early && alias_not_applicable(platform.path_kind(&spec.path), declared, strong) {
        return Err(CaptureError::DeclaredIdentityNotApplicable);
    }
    let strict_partition_topology = !matches!(
        request.command(),
        Command::Layout { .. }
            | Command::RecordsList { .. }
            | Command::RecordsVerify { .. }
            | Command::RecordsShow
    );
    open_with_identity(
        platform,
        &spec.path,
        declared,
        sector_override,
        strong,
        strict_partition_topology,
    )
}

/// 打开一个已经定位好的路径（挂载点形态的整盘）：与 [`open_target`] 同一套规则。
pub(super) fn open_path<P: TargetIo + ?Sized>(
    platform: &P,
    path: &std::path::Path,
    declared: Option<&str>,
    sector_override: Option<u64>,
) -> Result<TargetFacts, CaptureError> {
    if overrides_block_sector(platform.path_kind(path), sector_override) {
        return Err(CaptureError::SectorSizeOnBlockDevice);
    }
    let strong = probe_identity(platform, path)?;
    check_shape(platform, path)?;
    open_with_identity(platform, path, declared, sector_override, strong, true)
}

/// 探测目标自身证明的身份：只有 Strong 等级构成身份，不可用等级返回 `None`。
///
/// 探测失败以 `Err` 返回，调用方不得把它折成"没有身份"——否则声明名会变成读故障
/// 的兜底。身份的唯一判定入口是这里，确认阶段同样复用它。
pub(crate) fn probe_identity<P: TargetIo + ?Sized>(
    platform: &P,
    path: &std::path::Path,
) -> PlatformResult<Option<Fingerprint>> {
    let fingerprint = platform.identity(path)?;
    Ok((fingerprint.strength() == Strength::Strong).then_some(fingerprint))
}

/// 目标形态由端口探测结果给出，"打开是否成功"不参与推断：目录在有的宿主上能只读
/// 打开、在别的宿主上打开即失败，两种结果不该给出不同的退出码。这条判定放在身份
/// 探测之后：目标不存在时先报打开失败，而不是"形态不认识"。
fn check_shape<P: TargetIo + ?Sized>(
    platform: &P,
    path: &std::path::Path,
) -> Result<(), CaptureError> {
    if platform.path_kind(path) == TargetKind::Other {
        return Err(CaptureError::Unreadable {
            why: "the target is neither a regular file nor a block device".to_owned(),
        });
    }
    Ok(())
}

/// `--alias` 只命名自身证明不了身份的目标。
fn alias_not_applicable(
    kind: TargetKind,
    declared: Option<&str>,
    strong: Option<Fingerprint>,
) -> bool {
    declared.is_some() && !(kind.is_block_device() && strong.is_none())
}

/// 身份已探测后的打开与判定：形态、`--alias` 适用性、扇区尺寸都在这里收口。
fn open_with_identity<P: TargetIo + ?Sized>(
    platform: &P,
    path: &std::path::Path,
    declared: Option<&str>,
    sector_override: Option<u64>,
    strong: Option<Fingerprint>,
    strict_partition_topology: bool,
) -> Result<TargetFacts, CaptureError> {
    let handle = platform.open_target_read_only(path)?;
    let kind = handle.kind();
    // 消费分区节点守卫的观察必须得到确定答案；读取/拓扑失败直接中止，不能在旧
    // 布尔快照字段里变成 false。纯记录与布局读取不需要这项写前拓扑事实。
    let is_partition_node = strict_partition_topology
        .then(|| platform.partition_node_probe_handle(handle.as_ref()))
        .transpose()?;
    if overrides_block_sector(kind, sector_override) {
        return Err(CaptureError::SectorSizeOnBlockDevice);
    }
    if alias_not_applicable(kind, declared, strong) {
        return Err(CaptureError::DeclaredIdentityNotApplicable);
    }
    // 声明名只在自动身份不可得时生效；它与自动身份走同一个记录键空间。
    let identity = declared.map(Fingerprint::declared).or(strong);
    // 扇区解析只在几何上下文里发生：显式请求优先于镜像回退，块设备必须由内核
    // 报告，集合外的值按能力不支持拒绝。
    let geometry = GeometryContext::resolve_override(handle.as_ref(), sector_override)?;
    Ok(TargetFacts {
        display: path.display().to_string(),
        path: path.to_path_buf(),
        bytes: handle.len(),
        kind,
        geometry,
        identity,
        is_partition_node,
    })
}

/// `--sector-size` 只覆盖镜像的扇区尺寸。块设备的逻辑扇区由内核经 BLKSSZGET 给出，
/// 接受一个不生效的覆盖值会让用户以为扇区被改了。
fn overrides_block_sector(kind: TargetKind, declared: Option<u64>) -> bool {
    declared.is_some() && kind.is_block_device()
}

/// 按目标身份或声明名定位记录。
pub(crate) fn record_state<P: RecordStore + ?Sized>(
    platform: &P,
    target: &TargetFacts,
) -> Result<RecordState, CaptureError> {
    records::locate(platform, target.identity).map_err(CaptureError::from)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::decide::Decision;
    use crate::app::observe::TargetSpec;
    use crate::platform::{LoopBinding, PlatformRole, TargetHandle, UnsupportedPlatform};
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct PartitionProbe {
        device_error: Option<ErrorKind>,
        mount_error: bool,
        occupancy_calls: AtomicUsize,
        kernel_calls: AtomicUsize,
        kernel_geometry_calls: AtomicUsize,
        kernel_numbers: Option<Vec<u32>>,
        kernel_start: Option<(u64, u64)>,
        kernel_geometry_missing: bool,
        kernel_geometry_error: bool,
        partition_occupancy: std::sync::Mutex<Option<Occupancy>>,
    }

    impl PartitionProbe {
        fn new(device_error: Option<ErrorKind>, mount_error: bool) -> Self {
            Self {
                device_error,
                mount_error,
                occupancy_calls: AtomicUsize::new(0),
                kernel_calls: AtomicUsize::new(0),
                kernel_geometry_calls: AtomicUsize::new(0),
                // 未注入枚举就是明确的端口故障；需要成功空集的测试自行写 Some(vec![])。
                kernel_numbers: None,
                kernel_start: None,
                kernel_geometry_missing: false,
                kernel_geometry_error: false,
                partition_occupancy: std::sync::Mutex::new(None),
            }
        }

        fn with_partition_occupancy(self, occupancy: Occupancy) -> Self {
            *self
                .partition_occupancy
                .lock()
                .expect("partition occupancy lock") = Some(occupancy);
            self
        }
    }

    impl PlatformRole for PartitionProbe {}

    impl OccupancyProbe for PartitionProbe {
        fn occupancy(&self, _path: &Path) -> PlatformResult<Occupancy> {
            self.occupancy_calls.fetch_add(1, Ordering::SeqCst);
            Ok(Occupancy::Idle)
        }

        fn occupancy_attached_to(
            &self,
            path: &Path,
            _handle: &dyn TargetHandle,
            request: crate::platform::OccupancyRequest,
        ) -> PlatformResult<Occupancy> {
            match request {
                crate::platform::OccupancyRequest::Content { offset } => {
                    self.content_occupancy_at(path, offset)
                }
                crate::platform::OccupancyRequest::Target
                | crate::platform::OccupancyRequest::Lvm => self.occupancy(path),
            }
        }

        fn partition_occupancy(&self, _disk: &Path, _number: u32) -> PlatformResult<Occupancy> {
            // 未注入占用结论时明确拒绝，由调用方落成 Unknown；不能默认空闲放行写命令。
            self.partition_occupancy
                .lock()
                .expect("partition occupancy lock")
                .clone()
                .ok_or_else(|| {
                    PlatformError::not_supported(
                        "this test did not configure a partition occupancy probe",
                    )
                })
        }

        fn minimum_content_bytes(&self, _path: &Path) -> PlatformResult<Option<u64>> {
            Ok(None)
        }

        fn content_occupancy_at(&self, _path: &Path, _offset: u64) -> PlatformResult<Occupancy> {
            Ok(Occupancy::Idle)
        }
    }

    impl MountControl for PartitionProbe {
        fn filesystem_ready(&self, _path: &Path) -> bool {
            false
        }

        fn mount_facts(&self, _path: &Path) -> PlatformResult<crate::platform::MountFacts> {
            Err(PlatformError::not_supported("not probed"))
        }

        fn device_mount_point(&self, _device: &Path) -> PlatformResult<Option<std::path::PathBuf>> {
            Err(PlatformError::not_supported("not probed"))
        }

        fn verify_online_mount_device(
            &self,
            _facts: &crate::platform::MountedFacts,
            _disk_rdev: Option<u64>,
        ) -> PlatformResult<()> {
            Ok(())
        }

        fn partition_mount(&self, _disk: &Path, _partition: u32) -> PlatformResult<PartitionMount> {
            if self.mount_error {
                Err(PlatformError::io(
                    Path::new("/proc/self/mountinfo"),
                    std::io::Error::new(ErrorKind::PermissionDenied, "denied"),
                ))
            } else {
                Ok(PartitionMount::NotMounted)
            }
        }

        fn swap_active(&self, _disk: &Path, _partition: u32) -> PlatformResult<bool> {
            Ok(false)
        }

        fn resize_partition_live(
            &self,
            _disk: &Path,
            _partition: u32,
            _start_bytes: u64,
            _len_bytes: u64,
            _expected: Fingerprint,
        ) -> PlatformResult<()> {
            Err(PlatformError::not_supported("not probed"))
        }

        fn kernel_partition(
            &self,
            _disk: &Path,
            _partition: u32,
        ) -> PlatformResult<Option<(u64, u64)>> {
            self.kernel_geometry_calls.fetch_add(1, Ordering::SeqCst);
            if self.kernel_geometry_missing {
                return Ok(None);
            }
            if self.kernel_geometry_error {
                return Err(PlatformError::io(
                    Path::new("start"),
                    std::io::Error::new(ErrorKind::PermissionDenied, "denied"),
                ));
            }
            match self.kernel_start {
                Some(start) => Ok(Some(start)),
                None => Err(PlatformError::not_supported("kernel geometry not injected")),
            }
        }

        fn kernel_partitions(&self, _disk: &Path) -> PlatformResult<Vec<u32>> {
            self.kernel_calls.fetch_add(1, Ordering::SeqCst);
            match &self.kernel_numbers {
                Some(numbers) => Ok(numbers.clone()),
                None => Err(PlatformError::not_supported("enumeration not injected")),
            }
        }

        fn bind_loop(
            &self,
            _path: &Path,
            _offset: u64,
            _len: u64,
        ) -> crate::platform::Launched<crate::platform::LoopBindOutcome> {
            crate::platform::Launched::Unstarted(PlatformError::not_supported("not probed"))
        }

        fn release_loop(&self, _binding: LoopBinding) -> PlatformResult<()> {
            Err(PlatformError::not_supported("no loop was bound"))
        }

        fn verify_loop_binding(
            &self,
            _binding: &LoopBinding,
            _target: &Path,
            _expected_target: Fingerprint,
            _offset: u64,
            _len: u64,
        ) -> PlatformResult<()> {
            Err(PlatformError::not_supported("not probed"))
        }

        fn open_verified_partition(
            &self,
            _disk: &Path,
            _expected_disk_rdev: Option<u64>,
            _partition: u32,
            _start: u64,
            _len: u64,
        ) -> PlatformResult<PathBuf> {
            Err(PlatformError::not_supported("not probed"))
        }

        fn partition_device(&self, _disk: &Path, _number: u32) -> PlatformResult<PathBuf> {
            match self.device_error {
                Some(kind) => Err(PlatformError::io_with_kind(
                    Path::new("partition"),
                    kind,
                    "injected device lookup failure",
                )),
                None => Ok(PathBuf::from("/dev/sda1")),
            }
        }
    }

    #[test]
    fn only_a_not_found_partition_node_becomes_absent() {
        let missing = PartitionProbe::new(Some(ErrorKind::NotFound), false);
        let usage = capture_partition_usage(&missing, Path::new("/dev/sda"), 1);
        assert!(matches!(
            usage,
            PartitionUsageFacts::DeviceNodeAbsent { .. }
        ));
        assert_eq!(missing.occupancy_calls.load(Ordering::SeqCst), 0);

        let denied = PartitionProbe::new(Some(ErrorKind::PermissionDenied), false);
        let usage = capture_partition_usage(&denied, Path::new("/dev/sda"), 1);
        assert!(matches!(
            usage,
            PartitionUsageFacts::Device {
                occupancy: Probe::Unknown { .. },
                ..
            }
        ));
        assert_eq!(denied.occupancy_calls.load(Ordering::SeqCst), 0);
        assert!(matches!(
            crate::app::decide::admission::usage::admit_partition_usage(&usage),
            Some(crate::app::decide::admission::usage::UsageBlock::Unknown(_))
        ));

        let unreadable_mount = PartitionProbe::new(Some(ErrorKind::NotFound), true);
        let usage = capture_partition_usage(&unreadable_mount, Path::new("/dev/sda"), 1);
        let PartitionUsageFacts::DeviceNodeAbsent { mount, .. } = usage else {
            panic!("节点缺失应单独归类");
        };
        assert!(matches!(mount, Probe::Unknown { .. }));
    }

    #[test]
    fn an_absent_device_node_still_refuses_when_holders_are_occupied_or_unknown() {
        for (occupancy, occupied) in [
            (
                Occupancy::Used {
                    evidence: "held by dm-0".to_owned(),
                },
                true,
            ),
            (
                Occupancy::UsedByDeviceMapper {
                    evidence: "held by dm-0".to_owned(),
                },
                true,
            ),
            (
                Occupancy::Unknown {
                    why: "sysfs holders unreadable".to_owned(),
                },
                false,
            ),
        ] {
            let probe = PartitionProbe::new(Some(ErrorKind::NotFound), false)
                .with_partition_occupancy(occupancy);
            let usage = capture_partition_usage(&probe, Path::new("/dev/sda"), 1);
            let PartitionUsageFacts::DeviceNodeAbsent {
                occupancy: Probe::Known(_) | Probe::Unknown { .. },
                ..
            } = &usage
            else {
                panic!("节点缺失仍须带内核拓扑占用结论：{usage:?}");
            };
            let verdict = crate::app::decide::admission::usage::admit_partition_usage(&usage);
            assert!(
                verdict.is_some(),
                "节点缺失不得豁免 occupied/unknown：{usage:?}"
            );
            if occupied {
                assert!(matches!(
                    verdict,
                    Some(crate::app::decide::admission::usage::UsageBlock::Occupied(
                        _
                    )) | Some(crate::app::decide::admission::usage::UsageBlock::Unknown(_))
                ));
            } else {
                assert!(matches!(
                    verdict,
                    Some(crate::app::decide::admission::usage::UsageBlock::Unknown(_))
                ));
            }
        }
    }

    fn block_target() -> TargetFacts {
        TargetFacts {
            display: "disk".to_owned(),
            path: PathBuf::from("/dev/sda"),
            bytes: 4096,
            kind: TargetKind::BlockDevice,
            geometry: GeometryContext::fixed(
                512,
                crate::app::observe::geometry::SectorSource::PlatformReported,
            )
            .expect("测试扇区应合法"),
            identity: None,
            is_partition_node: Some(false),
        }
    }

    fn mbr_view(
        partitions: Vec<crate::app::observe::table::PartitionView>,
        damage: bool,
    ) -> TableView {
        TableView::Mbr(crate::app::observe::table::MbrView {
            sector_size: 512,
            partitions,
            damage: damage.then(|| "one invalid entry".to_owned()),
            stamp_regions: Vec::new(),
        })
    }

    fn gpt_view(entry_size_issue: bool, copies_diverge: bool, unadopted: bool) -> TableView {
        let mut issues = Vec::new();
        if entry_size_issue {
            issues.push(diskedit_core::table::gpt::HeaderIssue::EntrySizeNotMultiple { size: 130 });
        }
        if copies_diverge {
            issues.push(diskedit_core::table::gpt::HeaderIssue::CopiesDiverge);
        }
        let header = diskedit_core::table::GptHeader {
            revision: 0x0001_0000,
            primary_lba: 1,
            backup_lba: 4095,
            first_usable_lba: 34,
            last_usable_lba: 4062,
            disk_guid: diskedit_core::table::Guid::ZERO,
            partition_entry_lba: 2,
            number_of_partition_entries: 128,
            size_of_partition_entry: if entry_size_issue { 130 } else { 128 },
            header_size: 92,
            entry_array_crc32: 0,
        };
        let copy = diskedit_core::table::gpt::parse::GptCopy {
            header,
            entries: Vec::new(),
            issues: issues.clone(),
        };
        let pmbr = diskedit_core::policy::gpt::PmbrPlan::Keep;
        let readiness = diskedit_core::policy::gpt::GptReadiness::derive(&copy, &pmbr, 4095, 512);
        TableView::Gpt(crate::app::observe::table::GptView {
            sector_size: 512,
            disk_guid: String::new(),
            last_usable_lba: 4062,
            partitions: Vec::new(),
            reserved_damaged: false,
            issues,
            readiness,
            stamp_regions: Vec::new(),
            entry_arrays: [None, None],
            unadopted_entries: unadopted,
        })
    }

    fn table_partition(number: u32, base_bytes: u64) -> crate::app::observe::table::PartitionView {
        crate::app::observe::table::PartitionView {
            number,
            first_lba: base_bytes / 512,
            last_lba: base_bytes / 512,
            type_text: String::new(),
            name: String::new(),
            base_bytes,
            bytes: 512,
            content: diskedit_core::fs::ContentKind::Unknown,
        }
    }

    #[test]
    fn block_devices_always_require_complete_kernel_partition_enumeration() {
        let target = block_target();
        let intact = mbr_view(Vec::new(), false);
        let damaged = mbr_view(Vec::new(), true);

        for view in [&intact, &damaged, &TableView::None] {
            let probe = PartitionProbe::new(Some(ErrorKind::NotFound), false);
            assert!(
                matches!(
                    partition_facts_for_view(&probe, &target, view),
                    Probe::Unknown { .. }
                ),
                "即使表完整或为 None，内核枚举失败也必须 Unknown：{view:?}"
            );
            assert_eq!(probe.kernel_calls.load(Ordering::SeqCst), 1);
        }

        let mut empty = PartitionProbe::new(Some(ErrorKind::NotFound), false);
        empty.kernel_numbers = Some(Vec::new());
        assert!(
            matches!(
                partition_facts_for_view(&empty, &target, &intact),
                Probe::Known(partitions) if partitions.is_empty()
            ),
            "明确的内核空枚举才是已知空集合"
        );

        let mut image = target.clone();
        image.kind = TargetKind::File;
        image.path = PathBuf::from("disk.img");
        let probe = PartitionProbe::new(Some(ErrorKind::NotFound), false);
        let gpt_entry_size_issue = gpt_view(true, false, false);
        let gpt_divergent = gpt_view(false, true, true);
        let gpt_no_extra = gpt_view(false, false, false);
        for incomplete in [&damaged, &gpt_entry_size_issue, &gpt_divergent] {
            assert!(
                matches!(
                    partition_facts_for_view(&probe, &image, incomplete),
                    Probe::Unknown { .. }
                ),
                "镜像损坏表、GPT EntrySize 异常或主备分歧必须 Unknown：{incomplete:?}"
            );
        }
        assert_eq!(
            probe.kernel_calls.load(Ordering::SeqCst),
            0,
            "镜像不得调用内核子分区枚举"
        );
        assert!(
            matches!(
                partition_facts_for_view(&probe, &image, &gpt_no_extra),
                Probe::Known(partitions) if partitions.is_empty()
            ),
            "完整认证且没有额外项的 GPT 不依赖内核枚举"
        );
        assert_eq!(probe.kernel_calls.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn pmbr_refuse_does_not_mask_unsupported_entry_size_in_image_partition_probe() {
        let target = TargetFacts {
            kind: TargetKind::File,
            path: PathBuf::from("disk.img"),
            ..block_target()
        };
        for pmbr_error in [
            diskedit_core::policy::gpt::PmbrError::Inconsistent,
            diskedit_core::policy::gpt::PmbrError::NotNormalizable,
        ] {
            let issues =
                vec![diskedit_core::table::gpt::HeaderIssue::EntrySizeNotMultiple { size: 130 }];
            let header = diskedit_core::table::GptHeader {
                revision: 0x0001_0000,
                primary_lba: 1,
                backup_lba: 4095,
                first_usable_lba: 35,
                last_usable_lba: 4061,
                disk_guid: diskedit_core::table::Guid::ZERO,
                partition_entry_lba: 2,
                number_of_partition_entries: 128,
                size_of_partition_entry: 130,
                header_size: 92,
                entry_array_crc32: 0,
            };
            let copy = diskedit_core::table::gpt::parse::GptCopy {
                header,
                entries: Vec::new(),
                issues: issues.clone(),
            };
            for pmbr in [
                diskedit_core::policy::gpt::PmbrPlan::Refuse(pmbr_error),
                diskedit_core::policy::gpt::PmbrPlan::Keep,
            ] {
                let readiness =
                    diskedit_core::policy::gpt::GptReadiness::derive(&copy, &pmbr, 4095, 512);
                let view = TableView::Gpt(crate::app::observe::table::GptView {
                    sector_size: 512,
                    disk_guid: String::new(),
                    last_usable_lba: 4061,
                    partitions: Vec::new(),
                    reserved_damaged: false,
                    issues: issues.clone(),
                    readiness,
                    stamp_regions: Vec::new(),
                    entry_arrays: [None, None],
                    unadopted_entries: false,
                });
                assert!(table_may_have_hidden_entries(&view), "{pmbr:?}");
                let probe = PartitionProbe::new(Some(ErrorKind::NotFound), false);
                assert!(
                    matches!(
                        partition_facts_for_view(&probe, &target, &view),
                        Probe::Unknown { .. }
                    ),
                    "{pmbr:?}: 130-byte entry stride must keep image partition probe Unknown"
                );
            }
        }
    }

    #[test]
    fn kernel_only_partitions_are_supplemented_without_repeating_view_entries() {
        let target = block_target();
        let view = mbr_view(vec![table_partition(1, 2048 * 512)], false);
        let mut probe = PartitionProbe::new(Some(ErrorKind::NotFound), false);
        probe.kernel_numbers = Some(vec![7, 1]);
        probe.kernel_start = Some((1024 * 512, 2048 * 512));

        let Probe::Known(facts) = partition_facts_for_view(&probe, &target, &view) else {
            panic!("完整内核枚举应给出已知分区集合");
        };
        assert_eq!(
            facts
                .iter()
                .map(PartitionUsageFacts::number)
                .collect::<Vec<_>>(),
            vec![1, 7]
        );
        assert_eq!(
            probe.kernel_geometry_calls.load(Ordering::SeqCst),
            1,
            "视图已有的 1 号不得重复读取几何；只补采 7 号"
        );
    }

    #[test]
    fn incomplete_or_invalid_kernel_partition_facts_are_unknown() {
        let target = block_target();
        let view = TableView::None;

        let cases: Vec<(&str, Vec<u32>, bool, bool)> = vec![
            ("disappeared", vec![7], true, false),
            ("geometry read failure", vec![7], false, true),
            ("duplicate number", vec![7, 7], false, false),
            ("zero number", vec![0], false, false),
        ];
        for (why, numbers, missing, geometry_error) in cases {
            let mut probe = PartitionProbe::new(Some(ErrorKind::NotFound), false);
            probe.kernel_numbers = Some(numbers);
            probe.kernel_start = Some((1024 * 512, 2048 * 512));
            probe.kernel_geometry_missing = missing;
            probe.kernel_geometry_error = geometry_error;
            assert!(
                matches!(
                    partition_facts_for_view(&probe, &target, &view),
                    Probe::Unknown { .. }
                ),
                "{why} 不能被当成完整分区集合"
            );
        }
    }

    mod handle_probe {
        use super::*;

        struct MemoryHandle(Vec<u8>);
        impl TargetHandle for MemoryHandle {
            fn path(&self) -> &Path {
                Path::new("disk.img")
            }

            fn len(&self) -> u64 {
                self.0.len() as u64
            }

            fn kind(&self) -> TargetKind {
                TargetKind::File
            }

            fn raw_fd(&self) -> Option<i32> {
                None
            }

            fn sector_size(&self) -> Option<u64> {
                None
            }

            fn read_at(&self, offset: u64, buf: &mut [u8]) -> PlatformResult<usize> {
                let start = usize::try_from(offset).expect("test offset fits usize");
                let available = self.0.get(start..).unwrap_or_default();
                let count = available.len().min(buf.len());
                buf[..count].copy_from_slice(&available[..count]);
                Ok(count)
            }

            fn write_at(&mut self, _offset: u64, _buf: &[u8]) -> PlatformResult<usize> {
                Err(PlatformError::not_supported("read-only test handle"))
            }

            fn barrier(&mut self) -> PlatformResult<()> {
                Ok(())
            }

            fn refresh_partitions(&mut self) -> PlatformResult<()> {
                Ok(())
            }
        }

        struct HandleProbe {
            path_calls: AtomicUsize,
            handle_calls: AtomicUsize,
            strong_identity: bool,
        }
        impl PlatformRole for HandleProbe {}
        impl crate::platform::RecordStore for HandleProbe {
            fn state_root(&self) -> Option<PathBuf> {
                Some(PathBuf::from("/state"))
            }

            fn is_directory(&self, _path: &Path) -> bool {
                true
            }

            fn list_record_entries(
                &self,
                _root: &Path,
                _name: &str,
            ) -> crate::platform::PlatformResult<crate::platform::RecordListing> {
                unreachable!("target-scoped record capture does not scan roots")
            }

            fn read_record(
                &self,
                _path: &Path,
            ) -> crate::platform::PlatformResult<crate::platform::RecordEntry> {
                unreachable!("an identity-less target has no record directory to read")
            }

            fn write_record(
                &self,
                _path: &Path,
                _bytes: &[u8],
            ) -> crate::platform::PlatformResult<()> {
                unreachable!("read-only capture does not write records")
            }

            fn create_record(
                &self,
                _path: &Path,
                _bytes: &[u8],
            ) -> crate::platform::PlatformResult<()> {
                unreachable!("read-only capture does not create records")
            }

            fn remove_record(&self, _path: &Path) -> crate::platform::PlatformResult<()> {
                unreachable!("read-only capture does not remove records")
            }

            fn rename_record(
                &self,
                _from: &Path,
                _to: &Path,
            ) -> crate::platform::PlatformResult<()> {
                unreachable!("read-only capture does not rename records")
            }

            fn lock_state(
                &self,
                _path: &Path,
            ) -> crate::platform::PlatformResult<Box<dyn crate::platform::StateLock>> {
                unreachable!("read-only capture does not lock records")
            }
        }

        impl crate::platform::OccupancyProbe for HandleProbe {
            fn occupancy(
                &self,
                _path: &Path,
            ) -> crate::platform::PlatformResult<crate::platform::Occupancy> {
                Ok(crate::platform::Occupancy::Idle)
            }

            fn occupancy_attached_to(
                &self,
                _path: &Path,
                _handle: &dyn TargetHandle,
                _request: crate::platform::OccupancyRequest,
            ) -> crate::platform::PlatformResult<crate::platform::Occupancy> {
                Ok(crate::platform::Occupancy::Idle)
            }

            fn partition_occupancy(
                &self,
                _disk: &Path,
                _number: u32,
            ) -> crate::platform::PlatformResult<crate::platform::Occupancy> {
                Ok(crate::platform::Occupancy::Idle)
            }

            fn minimum_content_bytes(
                &self,
                _path: &Path,
            ) -> crate::platform::PlatformResult<Option<u64>> {
                Ok(None)
            }

            fn content_occupancy_at(
                &self,
                _path: &Path,
                _offset: u64,
            ) -> crate::platform::PlatformResult<crate::platform::Occupancy> {
                Ok(crate::platform::Occupancy::Idle)
            }
        }
        impl TargetIo for HandleProbe {
            fn open_target(&self, path: &Path) -> PlatformResult<Box<dyn TargetHandle>> {
                self.open_target_read_only(path)
            }

            fn open_target_read_only(&self, _path: &Path) -> PlatformResult<Box<dyn TargetHandle>> {
                Ok(Box::new(MemoryHandle(vec![0u8; 512])))
            }

            fn open_target_direct(&self, path: &Path) -> PlatformResult<Box<dyn TargetHandle>> {
                self.open_target(path)
            }

            fn path_kind(&self, _path: &Path) -> TargetKind {
                TargetKind::File
            }

            fn partition_node_probe(&self, _path: &Path) -> PlatformResult<bool> {
                self.path_calls.fetch_add(1, Ordering::SeqCst);
                Err(PlatformError::not_supported(
                    "path probing must not be repeated after opening",
                ))
            }

            fn partition_node_probe_handle(
                &self,
                _handle: &dyn TargetHandle,
            ) -> PlatformResult<bool> {
                self.handle_calls.fetch_add(1, Ordering::SeqCst);
                Ok(false)
            }

            fn identity(
                &self,
                _path: &Path,
            ) -> PlatformResult<diskedit_core::fingerprint::Fingerprint> {
                if self.strong_identity {
                    Ok(diskedit_core::fingerprint::Fingerprint::strong([0x33; 32]))
                } else {
                    Ok(diskedit_core::fingerprint::Fingerprint::unusable(
                        [0x33; 32],
                    ))
                }
            }

            fn compare_devices(
                &self,
                _target: &Path,
                _reported: &Path,
            ) -> crate::platform::DeviceMatch {
                crate::platform::DeviceMatch::Unknown("not compared".to_owned())
            }
        }

        impl MountControl for HandleProbe {
            fn filesystem_ready(&self, _path: &Path) -> bool {
                false
            }

            fn mount_facts(&self, _path: &Path) -> PlatformResult<crate::platform::MountFacts> {
                Err(PlatformError::not_supported("not supported"))
            }

            fn device_mount_point(&self, _device: &Path) -> PlatformResult<Option<PathBuf>> {
                Err(PlatformError::not_supported("not supported"))
            }

            fn verify_online_mount_device(
                &self,
                _facts: &crate::platform::MountedFacts,
                _disk_rdev: Option<u64>,
            ) -> PlatformResult<()> {
                Ok(())
            }

            fn partition_mount(
                &self,
                _disk: &Path,
                _partition: u32,
            ) -> PlatformResult<PartitionMount> {
                Ok(PartitionMount::NotMounted)
            }

            fn swap_active(&self, _disk: &Path, _partition: u32) -> PlatformResult<bool> {
                Ok(false)
            }

            fn resize_partition_live(
                &self,
                _disk: &Path,
                _partition: u32,
                _start_bytes: u64,
                _len_bytes: u64,
                _expected: diskedit_core::fingerprint::Fingerprint,
            ) -> PlatformResult<()> {
                Err(PlatformError::not_supported("not supported"))
            }

            fn kernel_partition(
                &self,
                _disk: &Path,
                _partition: u32,
            ) -> PlatformResult<Option<(u64, u64)>> {
                Ok(None)
            }

            fn kernel_partitions(&self, _disk: &Path) -> PlatformResult<Vec<u32>> {
                Ok(Vec::new())
            }

            fn bind_loop(
                &self,
                _path: &Path,
                _offset: u64,
                _len: u64,
            ) -> crate::platform::Launched<crate::platform::LoopBindOutcome> {
                crate::platform::Launched::Unstarted(PlatformError::not_supported("not supported"))
            }

            fn release_loop(&self, _binding: LoopBinding) -> PlatformResult<()> {
                Err(PlatformError::not_supported("no loop was bound"))
            }

            fn verify_loop_binding(
                &self,
                _binding: &LoopBinding,
                _target: &Path,
                _expected_target: diskedit_core::fingerprint::Fingerprint,
                _offset: u64,
                _len: u64,
            ) -> PlatformResult<()> {
                Err(PlatformError::not_supported("not supported"))
            }

            fn open_verified_partition(
                &self,
                _disk: &Path,
                _expected_disk_rdev: Option<u64>,
                _partition: u32,
                _start: u64,
                _len: u64,
            ) -> PlatformResult<PathBuf> {
                Err(PlatformError::not_supported("not supported"))
            }

            fn partition_device(&self, _disk: &Path, _number: u32) -> PlatformResult<PathBuf> {
                Err(PlatformError::not_supported("not supported"))
            }
        }

        #[test]
        fn opened_handle_topology_is_reused_without_a_second_path_probe() {
            let platform = HandleProbe {
                path_calls: AtomicUsize::new(0),
                handle_calls: AtomicUsize::new(0),
                strong_identity: true,
            };
            let request = Request::new(
                TargetSpec::new("disk.img", None),
                Command::Add(crate::app::observe::AddRequest {
                    size: 1,
                    start: None,
                    align: crate::app::observe::Alignment::Default,
                    part_number: None,
                    name: None,
                    type_guid: None,
                    dry_run: true,
                }),
            );
            let target = open_target(&platform, &request).expect("句柄拓扑探测应成功");
            assert_eq!(target.is_partition_node, Some(false));
            assert_eq!(platform.handle_calls.load(Ordering::SeqCst), 1);
            assert_eq!(platform.path_calls.load(Ordering::SeqCst), 0);
            assert!(!opened_partition_node(&target).expect("已有结论"));
        }

        #[test]
        fn identity_less_record_capture_reports_unavailable_or_unresolved_without_a_record_read() {
            let platform = HandleProbe {
                path_calls: AtomicUsize::new(0),
                handle_calls: AtomicUsize::new(0),
                strong_identity: false,
            };
            let target = TargetSpec::new("disk.img", None);
            let list = Request::new(target.clone(), Command::RecordsList { root: None });
            let snapshot = capture_records(&platform, &list).expect("记录采集本身应成功");
            assert!(snapshot.target.identity.is_none());
            assert_eq!(snapshot.record.directory, None);
            assert!(snapshot.record.bytes.is_none());
            let Decision::Refuse(crate::app::decide::Refusal::RecordUnavailable { why }) =
                crate::app::decide::plan::records::list(&snapshot, platform.state_root())
            else {
                panic!("无身份的 list 必须拒绝，实际：{snapshot:?}");
            };
            assert!(why.contains("identity"), "{why}");

            let verify = Request::new(
                target.clone(),
                Command::RecordsVerify {
                    token: "0".repeat(32),
                },
            );
            let snapshot = capture_records(&platform, &verify).expect("记录采集本身应成功");
            assert!(matches!(
                crate::app::decide::plan::records::verify(&snapshot, &"0".repeat(32)),
                Decision::Refuse(crate::app::decide::Refusal::RecordUnavailable { .. })
            ));

            let show = Request::new(target, Command::RecordsShow);
            let snapshot = capture_record_site(&platform, &show).expect("show 采集应成功");
            let Decision::Report { report, .. } =
                crate::app::decide::plan::records::show(&snapshot)
            else {
                panic!("无身份的 show 应给出 unresolved 报告");
            };
            let crate::app::decide::Report::Show(site) = report else {
                panic!("show 必须给出现场报告");
            };
            assert!(matches!(
                site.record,
                crate::app::decide::report_value::RecordVerdict::Unresolved { .. }
            ));
        }
    }

    #[test]
    fn a_probe_failure_with_an_alias_is_not_turned_into_an_identity() {
        // 身份探测读失败时，`--alias` 不能把"读不出来"填成一个已知身份：观察阶段
        // 必须让读故障上行。删掉探测失败的 `?`，这里会变成形态不认识的拒绝。
        let request = Request::new(
            TargetSpec::new("disk.img", None),
            Command::Layout { json: false },
        )
        .with_alias(Some("declared-name".to_owned()));
        let error = open_target(&UnsupportedPlatform, &request).expect_err("探测失败必须上行");
        assert!(
            matches!(error, CaptureError::Platform(_)),
            "探测失败应按端口故障上报，实际：{error}"
        );
        // 身份入口本身也把失败与"没有身份"分开：失败是 `Err`，不可用等级是 `None`。
        assert!(
            probe_identity(&UnsupportedPlatform, std::path::Path::new("disk.img")).is_err(),
            "探测失败不得折成没有身份"
        );
    }

    mod record_site_occupancy {
        use super::*;
        use crate::platform::testing::FakePlatform;
        use crate::platform::{PartitionMount, PlatformRole, RecordListing};

        struct BlockViewHandle(Box<dyn TargetHandle>);

        impl TargetHandle for BlockViewHandle {
            fn path(&self) -> &Path {
                self.0.path()
            }

            fn len(&self) -> u64 {
                self.0.len()
            }

            fn kind(&self) -> TargetKind {
                TargetKind::BlockDevice
            }

            fn raw_fd(&self) -> Option<i32> {
                None
            }

            fn sector_size(&self) -> Option<u64> {
                Some(512)
            }

            fn read_at(&self, offset: u64, buf: &mut [u8]) -> PlatformResult<usize> {
                self.0.read_at(offset, buf)
            }

            fn write_at(&mut self, _offset: u64, _buf: &[u8]) -> PlatformResult<usize> {
                Err(PlatformError::not_supported("read-only handle"))
            }

            fn barrier(&mut self) -> PlatformResult<()> {
                self.0.barrier()
            }

            fn refresh_partitions(&mut self) -> PlatformResult<()> {
                self.0.refresh_partitions()
            }
        }

        struct PartitionUserPlatform {
            inner: FakePlatform,
            mount_result: bool,
        }

        impl PlatformRole for PartitionUserPlatform {}

        impl RecordStore for PartitionUserPlatform {
            fn state_root(&self) -> Option<PathBuf> {
                self.inner.state_root()
            }

            fn is_directory(&self, _path: &Path) -> bool {
                true
            }

            fn list_record_entries(
                &self,
                root: &Path,
                name: &str,
            ) -> PlatformResult<RecordListing> {
                self.inner.list_record_entries(root, name)
            }

            fn read_record(&self, path: &Path) -> PlatformResult<crate::platform::RecordEntry> {
                self.inner.read_record(path)
            }

            fn write_record(&self, path: &Path, bytes: &[u8]) -> PlatformResult<()> {
                self.inner.write_record(path, bytes)
            }

            fn create_record(&self, path: &Path, bytes: &[u8]) -> PlatformResult<()> {
                self.inner.create_record(path, bytes)
            }

            fn remove_record(&self, path: &Path) -> PlatformResult<()> {
                self.inner.remove_record(path)
            }

            fn rename_record(&self, from: &Path, to: &Path) -> PlatformResult<()> {
                self.inner.rename_record(from, to)
            }

            fn lock_state(
                &self,
                path: &Path,
            ) -> PlatformResult<Box<dyn crate::platform::StateLock>> {
                self.inner.lock_state(path)
            }
        }

        impl TargetIo for PartitionUserPlatform {
            fn open_target(&self, path: &Path) -> PlatformResult<Box<dyn TargetHandle>> {
                self.open_target_read_only(path)
            }

            fn open_target_read_only(&self, path: &Path) -> PlatformResult<Box<dyn TargetHandle>> {
                let inner = self.inner.open_target_read_only(path)?;
                Ok(Box::new(BlockViewHandle(inner)))
            }

            fn open_target_direct(&self, path: &Path) -> PlatformResult<Box<dyn TargetHandle>> {
                self.open_target_read_only(path)
            }

            fn path_kind(&self, _path: &Path) -> TargetKind {
                TargetKind::BlockDevice
            }

            fn partition_node_probe(&self, path: &Path) -> PlatformResult<bool> {
                self.inner.partition_node_probe(path)
            }

            fn partition_node_probe_handle(
                &self,
                handle: &dyn TargetHandle,
            ) -> PlatformResult<bool> {
                self.inner.partition_node_probe_handle(handle)
            }

            fn identity(
                &self,
                path: &Path,
            ) -> PlatformResult<diskedit_core::fingerprint::Fingerprint> {
                self.inner.identity(path)
            }

            fn compare_devices(
                &self,
                target: &Path,
                reported: &Path,
            ) -> crate::platform::DeviceMatch {
                self.inner.compare_devices(target, reported)
            }
        }

        impl OccupancyProbe for PartitionUserPlatform {
            fn occupancy(&self, path: &Path) -> PlatformResult<Occupancy> {
                self.inner.occupancy(path)
            }

            fn occupancy_attached_to(
                &self,
                path: &Path,
                handle: &dyn TargetHandle,
                request: crate::platform::OccupancyRequest,
            ) -> PlatformResult<Occupancy> {
                self.inner.occupancy_attached_to(path, handle, request)
            }

            fn minimum_content_bytes(&self, _path: &Path) -> PlatformResult<Option<u64>> {
                Ok(None)
            }

            fn content_occupancy_at(
                &self,
                _path: &Path,
                _offset: u64,
            ) -> PlatformResult<Occupancy> {
                Ok(Occupancy::Idle)
            }

            fn partition_occupancy(&self, _disk: &Path, _number: u32) -> PlatformResult<Occupancy> {
                Ok(Occupancy::Idle)
            }
        }

        impl MountControl for PartitionUserPlatform {
            fn filesystem_ready(&self, _path: &Path) -> bool {
                false
            }

            fn mount_facts(&self, _path: &Path) -> PlatformResult<crate::platform::MountFacts> {
                Err(PlatformError::not_supported("not needed"))
            }

            fn device_mount_point(&self, _device: &Path) -> PlatformResult<Option<PathBuf>> {
                Err(PlatformError::not_supported("not needed"))
            }

            fn verify_online_mount_device(
                &self,
                _facts: &crate::platform::MountedFacts,
                _disk_rdev: Option<u64>,
            ) -> PlatformResult<()> {
                Ok(())
            }

            fn partition_mount(
                &self,
                _disk: &Path,
                _partition: u32,
            ) -> PlatformResult<PartitionMount> {
                if self.mount_result {
                    Ok(PartitionMount::Here {
                        mount_point: PathBuf::from("/mnt/part1"),
                    })
                } else {
                    Err(PlatformError::io(
                        Path::new("/proc/self/status"),
                        std::io::Error::other("PID namespace unreadable"),
                    ))
                }
            }

            fn swap_active(&self, _disk: &Path, _partition: u32) -> PlatformResult<bool> {
                Ok(false)
            }

            fn resize_partition_live(
                &self,
                _disk: &Path,
                _partition: u32,
                _start_bytes: u64,
                _len_bytes: u64,
                _expected: diskedit_core::fingerprint::Fingerprint,
            ) -> PlatformResult<()> {
                Err(PlatformError::not_supported("not needed"))
            }

            fn kernel_partition(
                &self,
                _disk: &Path,
                _partition: u32,
            ) -> PlatformResult<Option<(u64, u64)>> {
                Ok(Some((34 * 512, 100 * 512)))
            }

            fn kernel_partitions(&self, _disk: &Path) -> PlatformResult<Vec<u32>> {
                Ok(vec![1])
            }

            fn bind_loop(
                &self,
                _path: &Path,
                _offset: u64,
                _len: u64,
            ) -> crate::platform::Launched<crate::platform::LoopBindOutcome> {
                crate::platform::Launched::Unstarted(PlatformError::not_supported("no loop"))
            }

            fn release_loop(&self, _binding: LoopBinding) -> PlatformResult<()> {
                Err(PlatformError::not_supported("no loop was bound"))
            }

            fn verify_loop_binding(
                &self,
                _binding: &LoopBinding,
                _target: &Path,
                _expected_target: diskedit_core::fingerprint::Fingerprint,
                _offset: u64,
                _len: u64,
            ) -> PlatformResult<()> {
                Err(PlatformError::not_supported("no loop"))
            }

            fn open_verified_partition(
                &self,
                _disk: &Path,
                _expected_disk_rdev: Option<u64>,
                _partition: u32,
                _start: u64,
                _len: u64,
            ) -> PlatformResult<PathBuf> {
                Err(PlatformError::not_supported("no loop"))
            }

            fn partition_device(&self, _disk: &Path, _number: u32) -> PlatformResult<PathBuf> {
                Ok(PathBuf::from("/dev/sda1"))
            }
        }

        #[test]
        fn records_show_includes_partition_users_and_unknown_partition_facts() {
            let image = {
                let content = diskedit_core::table::create::gpt_content(
                    1 << 20,
                    512,
                    diskedit_core::table::Guid([7; 16]),
                )
                .expect("GPT 内容可生成");
                let layout = content.layout;
                let mut bytes = vec![0u8; 1 << 20];
                for segment in content.segments {
                    let start = segment.region.start() as usize;
                    let end = segment.region.end() as usize;
                    bytes[start..end].copy_from_slice(&segment.bytes);
                }
                let mut entries =
                    vec![diskedit_core::table::gpt::entries::PartitionEntry::EMPTY; 128];
                entries[0] = diskedit_core::table::edit::new_entry(
                    34,
                    133,
                    diskedit_core::table::Guid([0x0c; 16]),
                    diskedit_core::table::Guid([0x22; 16]),
                    "data",
                );
                let raw =
                    diskedit_core::table::gpt::entries::serialize_entries(&entries, 128, 128, 512)
                        .expect("条目数组可序列化");
                let array_crc = diskedit_core::table::gpt::write::array_crc(&raw);
                for array in [layout.primary_array(), layout.backup_array()] {
                    let start = array.start() as usize;
                    bytes[start..start + raw.len()].copy_from_slice(&raw);
                }
                for header_region in [layout.primary_header(), layout.backup_header()] {
                    let at = header_region.start() as usize;
                    bytes[at + 88..at + 92].copy_from_slice(&array_crc.to_le_bytes());
                    bytes[at + 16..at + 20].fill(0);
                    let crc = diskedit_core::table::crc32(&bytes[at..at + 92]);
                    bytes[at + 16..at + 20].copy_from_slice(&crc.to_le_bytes());
                }
                bytes
            };

            let mounted = PartitionUserPlatform {
                inner: FakePlatform::with_target(image.clone())
                    .with_occupancy(Occupancy::Idle)
                    .with_content_occupancy(Occupancy::Idle),
                mount_result: true,
            };
            let request = Request::new(TargetSpec::new("memory", None), Command::RecordsShow);
            let site = capture_record_site(&mounted, &request).expect("records show 现场可采集");
            let Decision::Report { report, .. } = crate::app::decide::plan::records::show(&site)
            else {
                panic!("records show 应给出报告：{site:?}");
            };
            let crate::app::decide::Report::Show(report) = report else {
                panic!("应为 Show 报告");
            };
            let text = crate::app::report::text::show(&report);
            assert!(
                text.contains("occupancy: used: partition #1 is mounted"),
                "{text}"
            );
            assert!(
                !text.contains("target is idle"),
                "分区 1 挂载时 records show 绝不能报 idle：{text}"
            );

            let unknown = PartitionUserPlatform {
                inner: FakePlatform::with_target(image)
                    .with_occupancy(Occupancy::Idle)
                    .with_content_occupancy(Occupancy::Idle),
                mount_result: false,
            };
            let site = capture_record_site(&unknown, &request).expect("未知现场仍可采集");
            let Decision::Report { report, .. } = crate::app::decide::plan::records::show(&site)
            else {
                panic!("records show 应给出报告");
            };
            let crate::app::decide::Report::Show(report) = report else {
                panic!("应为 Show 报告");
            };
            let text = crate::app::report::text::show(&report);
            assert!(text.contains("occupancy: undecidable:"), "{text}");
            assert!(
                text.contains("occupancy cannot be decided"),
                "未知占用不得落到 idle 判词：{text}"
            );
        }
    }
}
