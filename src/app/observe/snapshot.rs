//! 事实快照：一次打开、一次身份与记录探测；完整快照另含分区表与占用。
//!
//! 判定层只消费快照；快照之后目标如何变化与判定无关。读失败如实向上报，不折叠
//! 成"没有表"或"没有记录"。不同命令只采集自己需要的事实：`records *` 不读分区表，
//! 只有 `layout`/`check` 需要完整视图。

use std::path::PathBuf;

use diskedit_core::fingerprint::{Fingerprint, Strength};
use diskedit_core::geometry::SectorSize;

use crate::platform::{
    MountControl, Occupancy, OccupancyProbe, PartitionMount, PlatformError, PlatformResult,
    RecordStore, TargetIo, TargetKind,
};

use super::records::{self, RecordState};
use super::table::{self, TableView};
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

/// 一个分区的使用事实；语义按目标形态分开，只有 `Device` 才谈挂载与 swap。
///
/// 各项都可能采集失败，统一用 [`Probe`] 表达；任一项 `Unknown` 都由判定层拒绝。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PartitionUsageFacts {
    /// 有独立设备节点的分区：挂载、活动 swap、设备占用三项都要确定空闲。
    Device {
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
            Self::Device { number, .. } | Self::ImageContent { number, .. } => *number,
        }
    }

    /// 挂载事实；镜像分区没有设备节点，返回 `None`。
    pub fn mount(&self) -> Option<&Probe<PartitionMount>> {
        match self {
            Self::Device { mount, .. } => Some(mount),
            Self::ImageContent { .. } => None,
        }
    }

    /// 活动 swap 事实；镜像分区没有独立 swap，返回 `None`。
    pub fn swap_active(&self) -> Option<&Probe<bool>> {
        match self {
            Self::Device { swap_active, .. } => Some(swap_active),
            Self::ImageContent { .. } => None,
        }
    }

    pub fn occupancy(&self) -> &Probe<Occupancy> {
        match self {
            Self::Device { occupancy, .. } | Self::ImageContent { occupancy, .. } => occupancy,
        }
    }
}

/// 采集一个分区的使用事实；任何一项读不到都留下 `Unknown`，不折成"没有"。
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
    let occupancy = Probe::from_result(
        platform
            .partition_device(disk, number)
            .and_then(|device| platform.occupancy(&device)),
        "the partition usage",
    );
    PartitionUsageFacts::Device {
        number,
        mount,
        swap_active,
        occupancy,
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

/// 写命令影响的分区使用事实：设备形态逐项采集，镜像按分区起点读内容。
///
/// 镜像按内容类型分流由平台决定：当前只有 btrfs 分区会被真正识别，其余按 `Idle`
/// 记录——即"没有核过内容"，不是"核过且空闲"。`TargetKind::Other` 没有分区级事实。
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
}

impl From<PlatformError> for CaptureError {
    fn from(error: PlatformError) -> Self {
        Self::Platform(error)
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
        }
    }
}

/// 目标的基本事实。
#[derive(Clone, Debug)]
pub struct TargetFacts {
    /// 用户给出的路径原文。
    pub display: String,
    pub path: PathBuf,
    pub bytes: u64,
    pub kind: TargetKind,
    /// 容器逻辑块大小；普通文件没有内核值时为 512。
    pub sector_size: u64,
    /// 目标自身证明的稳定身份；读不到或等级不足时为 `None`。
    pub identity: Option<Fingerprint>,
}

/// 一次完整观察的结果：`layout` 与 `check` 消费。
#[derive(Clone, Debug)]
pub struct Snapshot {
    pub target: TargetFacts,
    pub table: TableView,
    pub record: RecordState,
    pub occupancy: Occupancy,
}

impl Snapshot {
    /// 快照的逻辑块大小：表命中时用表的值，否则用容器的值。
    pub fn sector_size(&self) -> u64 {
        self.table.sector_size().unwrap_or(self.target.sector_size)
    }
}

/// `records show` 消费的现场：目标、记录与占用，不含分区表。
#[derive(Clone, Debug)]
pub struct RecordSiteSnapshot {
    pub target: TargetFacts,
    pub record: RecordState,
    pub occupancy: Occupancy,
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

/// 采集完整快照（`layout`、`check`）。
pub fn capture<P: TargetIo + RecordStore + OccupancyProbe + ?Sized>(
    platform: &P,
    request: &Request,
) -> Result<Snapshot, CaptureError> {
    let target = open_target(platform, request)?;
    let handle = platform.open_target_read_only(&target.path)?;
    let sector_size = handle
        .resolved_sector_size()
        .or(request.sector_size())
        .ok_or(CaptureError::SectorSizeUnknown)?;
    if handle.len() < 512 {
        return Err(CaptureError::TooSmall {
            bytes: handle.len(),
        });
    }
    let table = table::observe(handle.as_ref(), request.sector_size(), handle.sector_size())
        .map_err(|error| CaptureError::Unreadable {
            why: error.to_string(),
        })?;
    let record = record_state(platform, &target)?;
    let occupancy = platform.occupancy(&target.path)?;
    Ok(Snapshot {
        target: TargetFacts {
            sector_size,
            ..target
        },
        table,
        record,
        occupancy,
    })
}

/// 采集 `records show` 的现场：目标、记录与占用。
pub fn capture_record_site<P: TargetIo + RecordStore + OccupancyProbe + ?Sized>(
    platform: &P,
    request: &Request,
) -> Result<RecordSiteSnapshot, CaptureError> {
    let target = open_target(platform, request)?;
    let record = record_state(platform, &target)?;
    let occupancy = platform.occupancy(&target.path)?;
    Ok(RecordSiteSnapshot {
        target,
        record,
        occupancy,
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
    let is_partition_node = platform.is_partition_node(&target.path);
    let record = record_state(platform, &target)?;
    let occupancy = platform.occupancy(&target.path)?;
    let partition_usage = partition_facts(platform, &target);
    Ok(RecoverSnapshot {
        target,
        record,
        occupancy,
        partition_usage,
        is_partition_node,
    })
}

/// 目标上每个分区的使用事实；表读不出时如实报 `Unknown`，不折成"没有分区"。
fn partition_facts<P: TargetIo + OccupancyProbe + MountControl + ?Sized>(
    platform: &P,
    target: &TargetFacts,
) -> Probe<Vec<PartitionUsageFacts>> {
    let handle = match platform.open_target_read_only(&target.path) {
        Ok(handle) => handle,
        Err(error) => {
            return Probe::unknown(format!("the partition table could not be opened: {error}"));
        }
    };
    let view = match table::observe(handle.as_ref(), None, handle.sector_size()) {
        Ok(view) => view,
        Err(error) => {
            return Probe::unknown(format!("the partition table could not be read: {error}"));
        }
    };
    Probe::Known(
        view.partitions()
            .iter()
            .filter_map(|partition| {
                capture_affected_partition(platform, target, partition.number, partition.base_bytes)
            })
            .collect(),
    )
}

/// 打开目标并解析身份；`--alias` 的适用性在这里判定一次。
pub(crate) fn open_target<P: TargetIo + ?Sized>(
    platform: &P,
    request: &Request,
) -> Result<TargetFacts, CaptureError> {
    let spec = request.target_spec().ok_or(CaptureError::NoTarget)?;
    let declared = request.alias();
    // 覆盖值只命名镜像：块设备上先于打开拒绝，盘被占用时也报拒绝而不是打开失败。
    if overrides_block_sector(platform.path_kind(&spec.path), request.sector_size()) {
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
    open_with_identity(
        platform,
        &spec.path,
        declared,
        request.sector_size(),
        strong,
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
    open_with_identity(platform, path, declared, sector_override, strong)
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

/// 目标形态由端口探一次，之后不再靠"打开是否成功"推断：目录在有的宿主上能只读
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
) -> Result<TargetFacts, CaptureError> {
    let handle = platform.open_target_read_only(path)?;
    let kind = handle.kind();
    if overrides_block_sector(kind, sector_override) {
        return Err(CaptureError::SectorSizeOnBlockDevice);
    }
    if alias_not_applicable(kind, declared, strong) {
        return Err(CaptureError::DeclaredIdentityNotApplicable);
    }
    // 声明名只在自动身份不可得时生效；它与自动身份走同一个记录键空间。
    let identity = declared.map(Fingerprint::declared).or(strong);
    // 内核回报的逻辑扇区尺寸先过允许集合：集合外的值（520/524/528 等）会让全部
    // LBA 换算失去依据，按能力不支持拒绝，而不是静默当作 512。块设备读不出扇区
    // 尺寸时没有任何可信值，同样拒绝；只有镜像按固定块大小回退。
    let sector_size = match handle.resolved_sector_size().or(sector_override) {
        None => return Err(CaptureError::SectorSizeUnknown),
        Some(bytes) => SectorSize::new(bytes)
            .map(SectorSize::bytes)
            .map_err(|_| CaptureError::UnsupportedSector { bytes })?,
    };
    Ok(TargetFacts {
        display: path.display().to_string(),
        path: path.to_path_buf(),
        bytes: handle.len(),
        kind,
        sector_size,
        identity,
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
    use crate::app::observe::TargetSpec;
    use crate::platform::UnsupportedPlatform;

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
}
