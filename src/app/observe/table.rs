//! 分区表观察：按候选逻辑块大小读主/备 GPT 副本，回退 MBR。
//!
//! 镜像的容器扇区大小与表自身的逻辑块大小是两件事：GPT 条目 LBA 以表自身的大小
//! 计，MBR 条目以容器的大小计。这里把两者的换算各留在产生它的那一层。

use diskedit_core::fs::ContentKind;
use diskedit_core::region::{Region, RegionSet};
use diskedit_core::table::create::MBR_SECTOR_BYTES;
use diskedit_core::table::gpt::entries::PartitionEntry;
use diskedit_core::table::gpt::header::GptHeader;
use diskedit_core::table::gpt::parse::{GptArrayLayout, GptEvidence, HeaderIssue, classify};
use diskedit_core::table::mbr::extended::{ExtendedChain, ExtendedLogical, walk_extended};
use diskedit_core::table::mbr::primary::{self as mbr_primary, MbrEntry};
use diskedit_core::table::{Guid, MAX_ENTRIES, PRIMARY_HEADER_LBA, TableError};

use crate::platform::{PlatformError, PlatformResult, TargetHandle, probe};

use super::PartitionSelector;
use super::geometry::GeometryContext;

/// MBR 引导记录的字段与签名位于前 512 字节；分区 LBA 按容器的逻辑扇区换算。
const MBR_FORMAT_BYTES: u64 = MBR_SECTOR_BYTES as u64;

/// 一个分区在目标上的视图。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PartitionView {
    pub number: u32,
    pub first_lba: u64,
    pub last_lba: u64,
    pub type_text: String,
    pub name: String,
    /// 分区起点字节，供内容探测使用。
    pub base_bytes: u64,
    /// 分区字节数。
    pub bytes: u64,
    pub content: ContentKind,
}

/// GPT 视图。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GptView {
    pub sector_size: u64,
    pub disk_guid: String,
    pub last_usable_lba: u64,
    pub partitions: Vec<PartitionView>,
    /// 主 GPT 头 `header_size` 之后的保留字节非零：表仍可用，但头部有损伤，供诊断告警。
    pub reserved_damaged: bool,
    /// 主备副本与条目形状的附加问题。
    pub issues: Vec<HeaderIssue>,
    /// 选中副本是否需要修复（主备缺失、分歧或陈旧字段）；只读布局仍可展示。
    pub needs_repair: bool,
    /// 主保护 MBR、两份头及两份头实际描述的完整条目数组。
    pub stamp_regions: Vec<Region>,
    /// 两份头各自声明的条目数组；供后续编辑按当前副本重新采集。
    pub entry_arrays: [Option<Region>; 2],
    /// 未采纳副本确有额外条目，或其数组无法完整认证、不能排除额外条目。
    /// 镜像在任一情况下都不能把当前视图当成完整分区全集。
    pub unadopted_entries: bool,
}

/// 未采纳 GPT 副本的条目完整性结论；三态只在观察层内部使用。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum UnadoptedEntries {
    /// 所有可解析头声明的数组均已完整认证，且没有额外未覆盖的 LBA 占用区间。
    NoExtra,
    /// 至少一份完整认证的数组含有当前视图未覆盖的 LBA 占用区间。
    Extra,
    /// 至少一份可解析头声明的数组无法完整读取、解析或比较，不能排除额外项。
    Unknown,
}

impl UnadoptedEntries {
    fn merge(self, other: Self) -> Self {
        match (self, other) {
            (Self::Unknown, _) | (_, Self::Unknown) => Self::Unknown,
            (Self::Extra, _) | (_, Self::Extra) => Self::Extra,
            (Self::NoExtra, Self::NoExtra) => Self::NoExtra,
        }
    }

    /// 镜像是否可能漏掉表外分区；`Extra` 与 `Unknown` 都不能视为完整空集。
    pub fn may_hide_entries(self) -> bool {
        !matches!(self, Self::NoExtra)
    }
}

impl GptView {
    /// 不能通过当前写格式准入的几何问题；其余 state 由既有修复流程处理。
    pub fn write_blocker(&self) -> Option<HeaderIssue> {
        self.issues
            .iter()
            .copied()
            .find(|issue| matches!(issue, HeaderIssue::EntrySizeNotMultiple { .. }))
    }

    /// 未采纳副本带有当前视图未覆盖/无法认证的条目时拒绝写表。
    ///
    /// 仅元数据差异但 LBA 闭区间已被当前视图覆盖时 `unadopted_entries` 为假，仍由
    /// 修复流程合并；这里是“写回会丢弃未采纳分区”的硬边界。
    pub fn divergence_blocker(&self) -> Option<String> {
        self.unadopted_entries.then(|| {
            "the GPT copies disagree or an unadopted copy defines partition extents missing \
             from the current view; refusing to rewrite the table and drop unadopted partitions"
                .to_owned()
        })
    }
}

/// MBR 视图。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MbrView {
    pub sector_size: u64,
    pub partitions: Vec<PartitionView>,
    /// 已发现的主表或扩展链几何问题；分区列表仍保留可供只读报告的有效记录。
    pub damage: Option<String>,
    /// LBA0 与完整遍历实际读取的 EBR 扇区。
    pub stamp_regions: Vec<Region>,
}

/// 目标的表形态。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TableView {
    /// 没有可识别的分区表。
    None,
    Gpt(GptView),
    Mbr(MbrView),
    /// 存在表签名但两份副本都不可用。
    Damaged {
        sector_size: u64,
        why: String,
    },
}

impl TableView {
    /// 写命令必须拒绝的几何问题；`Damaged` 由调用方的前置分支单独处理。
    pub fn write_blocker(&self) -> Option<String> {
        match self {
            Self::Gpt(view) => view.divergence_blocker().or_else(|| {
                view.write_blocker()
                    .map(|issue| format!("GPT geometry cannot be written: {issue:?}"))
            }),
            Self::Mbr(view) => view.damage.clone(),
            Self::None | Self::Damaged { .. } => None,
        }
    }

    /// 未采纳副本带有当前视图漏掉的已定义分区区间时的统一写前拒绝原因。
    pub fn divergence_blocker(&self) -> Option<String> {
        match self {
            Self::Gpt(view) => view.divergence_blocker(),
            Self::Mbr(_) | Self::None | Self::Damaged { .. } => None,
        }
    }

    pub fn partitions(&self) -> &[PartitionView] {
        match self {
            Self::Gpt(view) => &view.partitions,
            Self::Mbr(view) => &view.partitions,
            Self::None | Self::Damaged { .. } => &[],
        }
    }

    pub fn sector_size(&self) -> Option<u64> {
        match self {
            Self::Gpt(view) => Some(view.sector_size),
            Self::Mbr(view) => Some(view.sector_size),
            Self::Damaged { sector_size, .. } => Some(*sector_size),
            Self::None => None,
        }
    }

    /// 已识别表实际覆盖的元数据区间；空表与损坏形态由建表布局另行确定。
    pub fn stamp_regions(&self) -> Option<&[Region]> {
        match self {
            Self::Gpt(view) => Some(&view.stamp_regions),
            Self::Mbr(view) => Some(&view.stamp_regions),
            Self::None | Self::Damaged { .. } => None,
        }
    }

    pub fn find(&self, number: u32) -> Option<&PartitionView> {
        self.partitions()
            .iter()
            .find(|partition| partition.number == number)
    }

    /// 把分区选择器落到具体分区；采样与判定共用这一条规则。
    ///
    /// `:last` 取末端 LBA 最靠后的可操作分区：GPT 是已定义条目中末端最靠后的
    /// 那个（同末端取编号靠后的条目），MBR 只看 1..=4 主槽并排除扩展容器与
    /// 0xEE 保护记录，不包含逻辑分区。纯保护 MBR 是 GPT 的占位，混合保护记录
    /// 的 MBR 会由采集层标为 damage 并从分区列表剔除。
    pub fn resolve_selector(&self, selector: PartitionSelector) -> Option<&PartitionView> {
        match selector {
            PartitionSelector::Number(number) => self.find(number),
            PartitionSelector::Last => match self {
                Self::Gpt(view) => view
                    .partitions
                    .iter()
                    .max_by_key(|partition| partition.last_lba),
                Self::Mbr(view) => {
                    let mut best: Option<&PartitionView> = None;
                    for partition in view
                        .partitions
                        .iter()
                        .filter(|partition| (1..=4).contains(&partition.number))
                    {
                        if best.is_none_or(|current| partition.last_lba > current.last_lba) {
                            best = Some(partition);
                        }
                    }
                    best
                }
                Self::None | Self::Damaged { .. } => None,
            },
        }
    }
}

/// 一次 GPT 读取的结论。
enum GptRead {
    Hit(GptView),
    Absent,
    Damaged(String),
}

/// 一次表观察的结果：表视图与据此更新后的唯一几何上下文。
#[derive(Clone, Debug)]
pub struct ObservedTable {
    pub view: TableView,
    pub geometry: GeometryContext,
}

/// 表观察失败：宿主读失败或候选扇区下几何无法唯一确定。
#[derive(Debug)]
pub enum ObserveError {
    Platform(PlatformError),
    /// 多个候选扇区产生互相矛盾的可用表几何，必须由显式 `--sector-size` 或人工检查裁定。
    AmbiguousSector {
        candidates: Vec<u64>,
    },
}

impl From<PlatformError> for ObserveError {
    fn from(error: PlatformError) -> Self {
        Self::Platform(error)
    }
}

impl std::fmt::Display for ObserveError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Platform(error) => write!(f, "{error}"),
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

struct CandidateRead {
    sector_size: u64,
    gpt: Result<GptRead, PlatformError>,
    mbr: Result<MbrRead, PlatformError>,
}

/// 按几何上下文的候选集合观察目标的表。
///
/// 平台报告或显式请求的权威候选一旦识别出 GPT 或可用 MBR 就直接采用；其余情况下
/// 枚举全部候选，只有唯一一致的标族几何才被接受。多个候选给出不同几何或 GPT 与
/// MBR 互相矛盾时返回 [`ObserveError::AmbiguousSector`]，不按首个候选静默解释。
pub fn observe(
    handle: &dyn TargetHandle,
    geometry: &GeometryContext,
) -> Result<ObservedTable, ObserveError> {
    let candidates = geometry.candidates();
    if candidates.is_empty() {
        return Ok(ObservedTable {
            view: TableView::None,
            geometry: geometry.clone(),
        });
    }
    let authoritative = geometry.authoritative_sector();
    let mut reads = Vec::with_capacity(candidates.len());
    for &sector_size in candidates {
        let gpt = read_gpt(handle, sector_size);
        let mbr = read_mbr(handle, sector_size);
        if authoritative == Some(sector_size) {
            if let Ok(GptRead::Hit(view)) = &gpt {
                return Ok(ObservedTable {
                    view: TableView::Gpt(view.clone()),
                    geometry: geometry.clone().observed(Some(sector_size), true),
                });
            }
            if let Ok(MbrRead::View(view)) = &mbr {
                return Ok(ObservedTable {
                    view: TableView::Mbr(view.clone()),
                    geometry: geometry.clone().observed(Some(sector_size), true),
                });
            }
        }
        reads.push(CandidateRead {
            sector_size,
            gpt,
            mbr,
        });
    }

    let mut gpt_hits: Vec<(u64, GptView)> = Vec::new();
    let mut gpt_damaged: Vec<(u64, String)> = Vec::new();
    let mut gpt_failures: Vec<(u64, PlatformError)> = Vec::new();
    let mut mbr_views: Vec<(u64, MbrView)> = Vec::new();
    let mut mbr_damaged: Vec<(u64, String)> = Vec::new();
    let mut authoritative_mbr_error: Option<PlatformError> = None;
    for read in reads {
        match read.gpt {
            Ok(GptRead::Hit(view)) => gpt_hits.push((read.sector_size, view)),
            Ok(GptRead::Absent) => {}
            Ok(GptRead::Damaged(why)) => gpt_damaged.push((read.sector_size, why)),
            Err(error) => gpt_failures.push((read.sector_size, error)),
        }
        match read.mbr {
            Ok(MbrRead::View(view)) => mbr_views.push((read.sector_size, view)),
            Ok(MbrRead::Absent) => {}
            Ok(MbrRead::Damaged(why)) => mbr_damaged.push((read.sector_size, why)),
            Err(error) if authoritative == Some(read.sector_size) => {
                authoritative_mbr_error = Some(error);
            }
            Err(_) => {}
        }
    }

    if gpt_hits.len() > 1 {
        return Err(ObserveError::AmbiguousSector {
            candidates: gpt_hits.iter().map(|(sector, _)| *sector).collect(),
        });
    }
    if let Some((sector, view)) = gpt_hits.pop() {
        if let Some((other, _)) = mbr_views.iter().find(|(candidate, mbr)| {
            *candidate != sector && mbr.damage.is_none() && !mbr.partitions.is_empty()
        }) {
            return Err(ObserveError::AmbiguousSector {
                candidates: vec![sector, *other],
            });
        }
        return Ok(ObservedTable {
            view: TableView::Gpt(view),
            geometry: geometry.clone().observed(Some(sector), true),
        });
    }

    let usable_mbr: Vec<&(u64, MbrView)> = mbr_views
        .iter()
        .filter(|(_, view)| view.damage.is_none() || !view.partitions.is_empty())
        .collect();
    let distinct = distinct_mbr_geometries(&usable_mbr);
    if distinct.len() > 1 {
        return Err(ObserveError::AmbiguousSector {
            candidates: usable_mbr.iter().map(|(sector, _)| *sector).collect(),
        });
    }
    if let Some((geometry_signature, _)) = distinct.first() {
        let empty = geometry_signature.0.is_none() && geometry_signature.1.is_empty();
        let chosen = if empty {
            usable_mbr
                .iter()
                .find(|(sector, _)| *sector == geometry.sector_size())
                .or_else(|| usable_mbr.first())
                .expect("至少有一个可用 MBR 候选")
        } else {
            usable_mbr.first().expect("至少有一个可用 MBR 候选")
        };
        let (sector, view) = (**chosen).clone();
        return Ok(ObservedTable {
            view: TableView::Mbr(view),
            geometry: geometry.clone().observed(Some(sector), !empty),
        });
    }

    if gpt_damaged.len() > 1 {
        return Err(ObserveError::AmbiguousSector {
            candidates: gpt_damaged.iter().map(|(sector, _)| *sector).collect(),
        });
    }
    if let Some((sector, why)) = mbr_damaged
        .iter()
        .find(|(sector, _)| *sector == geometry.sector_size())
        .or_else(|| mbr_damaged.first())
        .cloned()
    {
        return Ok(ObservedTable {
            view: TableView::Damaged {
                sector_size: sector,
                why,
            },
            geometry: geometry.clone().observed(Some(sector), false),
        });
    }
    if let Some((sector, why)) = gpt_damaged.pop() {
        return Ok(ObservedTable {
            view: TableView::Damaged {
                sector_size: sector,
                why,
            },
            geometry: geometry.clone().observed(Some(sector), true),
        });
    }
    // 所有候选只剩带 damage 且没有可列分区的 MBR 视图时，仍报告带损伤的 MBR
    // 现场（例如唯一记录起点为 0），而不是折叠成“没有表”。
    if let Some((sector, view)) = mbr_views
        .iter()
        .find(|(sector, _)| *sector == geometry.sector_size())
        .or_else(|| mbr_views.first())
    {
        return Ok(ObservedTable {
            view: TableView::Mbr(view.clone()),
            geometry: geometry.clone().observed(Some(*sector), false),
        });
    }
    if let Some(error) = authoritative_mbr_error {
        return Err(ObserveError::Platform(error));
    }
    if !gpt_failures.is_empty() {
        return Err(ObserveError::Platform(candidates_unreadable(
            handle,
            &gpt_failures,
        )));
    }
    Ok(ObservedTable {
        view: TableView::None,
        geometry: geometry.clone().observed(None, false),
    })
}

type MbrPartitionExtent = (u32, u64, u64, u64, String);
type MbrGeometrySignature = (Option<String>, Vec<MbrPartitionExtent>);

/// 不同 MBR 候选的几何签名；分区列表与损伤结论都参与比较，同一个候选扇区集合
/// 里“一边有损伤、一边没有”也是互相矛盾的几何，必须交显式扇区裁定。空表且无
/// 损伤的候选不因容器扇区不同被当成冲突。
fn distinct_mbr_geometries(views: &[&(u64, MbrView)]) -> Vec<(MbrGeometrySignature, u64)> {
    let mut distinct: Vec<(MbrGeometrySignature, u64)> = Vec::new();
    for (sector, view) in views {
        let signature = (
            view.damage.clone(),
            view.partitions
                .iter()
                .map(|partition| {
                    (
                        partition.number,
                        partition.first_lba,
                        partition.base_bytes,
                        partition.bytes,
                        partition.type_text.clone(),
                    )
                })
                .collect::<Vec<_>>(),
        );
        if !distinct.iter().any(|(known, _)| *known == signature) {
            distinct.push((signature, *sector));
        }
    }
    distinct
}

/// 全部候选都读取失败时的错误：逐个列出试过的候选与其失败原因。
fn candidates_unreadable(
    handle: &dyn TargetHandle,
    failures: &[(u64, PlatformError)],
) -> PlatformError {
    let tried = failures
        .iter()
        .map(|(sector_size, error)| format!("{sector_size}-byte sectors: {error}"))
        .collect::<Vec<_>>()
        .join("; ");
    PlatformError::io(
        handle.path(),
        std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("no GPT candidate could be read, tried {tried}"),
        ),
    )
}

/// LBA 到字节偏移；乘法回绕按结构化错误返回，不静默截断。
fn sector_offset(lba: u64, sector_size: u64) -> PlatformResult<u64> {
    lba.checked_mul(sector_size)
        .ok_or_else(|| PlatformError::parse("sector offset overflow"))
}

fn read_sector(handle: &dyn TargetHandle, lba: u64, sector_size: u64) -> PlatformResult<Vec<u8>> {
    let offset = sector_offset(lba, sector_size)?;
    let len = usize::try_from(sector_size)
        .map_err(|_| PlatformError::parse("sector size does not fit this platform"))?;
    let mut buffer = vec![0u8; len];
    read_exact(handle, offset, &mut buffer)?;
    Ok(buffer)
}

fn read_exact(handle: &dyn TargetHandle, offset: u64, buffer: &mut [u8]) -> PlatformResult<()> {
    let mut filled = 0;
    while filled < buffer.len() {
        let at = offset
            .checked_add(filled as u64)
            .ok_or_else(|| PlatformError::parse("read offset overflow"))?;
        let read = handle.read_at(at, &mut buffer[filled..])?;
        if read == 0 {
            return Err(PlatformError::io(
                handle.path(),
                std::io::Error::from(std::io::ErrorKind::UnexpectedEof),
            ));
        }
        filled += read;
    }
    Ok(())
}

/// 读一份 GPT；签名在场但不可用时给出原因。
fn read_gpt(handle: &dyn TargetHandle, sector_size: u64) -> PlatformResult<GptRead> {
    let last_lba = handle.len() / sector_size;
    if last_lba < 2 {
        return Ok(GptRead::Absent);
    }
    let last_lba = last_lba - 1;
    let header_bytes = read_sector(handle, PRIMARY_HEADER_LBA, sector_size)?;
    let primary_header = GptHeader::parse(&header_bytes).ok();
    // 每份副本的数组只由它自己的头决定。主头或主数组不可信时交出空数组，让
    // classify 判主副本损坏；不能在这里提前结束，否则完整备份永远没有机会被读取。
    let primary_array = read_declared_array(handle, primary_header.as_ref(), sector_size)?;
    let backup_header_offset = sector_offset(last_lba, sector_size)?;
    let sector_len = usize::try_from(sector_size)
        .map_err(|_| PlatformError::parse("sector size does not fit this platform"))?;
    let backup_header = read_backup(handle, backup_header_offset, sector_len)?;
    let backup_header_parsed = GptHeader::parse(&backup_header).ok();
    let backup_array = read_declared_array(handle, backup_header_parsed.as_ref(), sector_size)?;
    match classify(
        &header_bytes,
        &primary_array,
        &backup_header,
        &backup_array,
        last_lba,
        sector_size,
    ) {
        GptEvidence::Absent => Ok(GptRead::Absent),
        GptEvidence::Damaged(error) => Ok(GptRead::Damaged(format!("GPT: {error:?}"))),
        GptEvidence::Usable(copy) => {
            let (stamp_regions, entry_arrays) = gpt_stamp_regions(
                handle.len(),
                sector_size,
                last_lba,
                &copy.header,
                primary_header.as_ref(),
                &backup_header,
            )?;
            let mut partitions = Vec::new();
            for (index, entry) in copy
                .entries
                .iter()
                .enumerate()
                .filter(|(_, entry)| !entry.partition_type_guid.is_zero())
            {
                // 条目区间越出介质同样判为损坏：GPT 条目的 LBA 由盘面给出，
                // 不能作为读取偏移直接信任。
                let base = entry.starting_lba.saturating_mul(sector_size);
                let bytes = entry
                    .ending_lba
                    .saturating_sub(entry.starting_lba)
                    .saturating_add(1)
                    .saturating_mul(sector_size);
                if base.saturating_add(bytes) > handle.len() {
                    return Ok(GptRead::Damaged(format!(
                        "GPT entry {} claims bytes beyond the target",
                        index + 1
                    )));
                }
                partitions.push(gpt_partition(handle, sector_size, index, entry)?);
            }
            Ok(GptRead::Hit(GptView {
                sector_size,
                disk_guid: guid_text(copy.header.disk_guid),
                last_usable_lba: copy.header.last_usable_lba,
                partitions,
                reserved_damaged: reserved_damage(&header_bytes, copy.header.header_size),
                needs_repair: copy.state != diskedit_core::table::gpt::parse::GptState::Valid,
                issues: copy.issues,
                stamp_regions,
                entry_arrays,
                unadopted_entries: unadopted_entries(
                    &copy.entries,
                    primary_header.as_ref(),
                    &primary_array,
                    GptHeader::parse(&backup_header).ok().as_ref(),
                    &backup_array,
                )
                .may_hide_entries(),
            }))
        }
    }
}

/// 覆盖修复时实际会写的规范主/备数组，以及保护 MBR 与两份整扇区头。
///
/// `canonical` 来自 classify 选中的可用副本：编辑写段按它的条目形状和当前容器
/// 重新推导主数组 LBA2 与紧贴末扇区的备份数组，不能采信另一份损坏头声明的位置。
/// 返回的 `entry_arrays` 仍保留两份原始可解析头的观测位置，供编辑采集旧副本；
/// 越出介质的位置返回 `None`，由采集层按不可读副本处理，也不进入摘要区间。
fn gpt_stamp_regions(
    total_bytes: u64,
    sector_size: u64,
    last_lba: u64,
    canonical: &GptHeader,
    observed_primary: Option<&GptHeader>,
    backup: &[u8],
) -> PlatformResult<(Vec<Region>, [Option<Region>; 2])> {
    let layout = GptArrayLayout::for_table(canonical, last_lba, sector_size)
        .map_err(|_| PlatformError::parse("GPT repair layout is invalid"))?;
    let primary_array = lba_span_region(
        layout.primary_array_lba,
        layout.span,
        sector_size,
        "primary GPT array",
    )?;
    let backup_array = lba_span_region(
        layout.backup_array_lba,
        layout.span,
        sector_size,
        "backup GPT array",
    )?;
    let mut regions = vec![
        Region::sized(0, sector_size)
            .map_err(|_| PlatformError::parse("protective MBR region is invalid"))?,
        sector_region(PRIMARY_HEADER_LBA, sector_size)?,
        primary_array,
        backup_array,
        sector_region(last_lba, sector_size)?,
    ];

    let parsed_backup = GptHeader::parse(backup).ok();
    let observed = |header: &GptHeader| {
        gpt_array_region(header, sector_size)
            .ok()
            .filter(|region| region.end() <= total_bytes)
    };
    let entry_arrays = [
        observed_primary.and_then(observed),
        parsed_backup.as_ref().and_then(observed),
    ];
    // 上面的主/备数组是本次写回的 canonical 区间；这里再纳入两份头实际声明的
    // 数组，确保非 canonical 但可读的选中副本也完整进入摘要与编辑前重读。
    regions.extend(entry_arrays.into_iter().flatten());
    Ok((
        RegionSet::from_regions(regions).iter().collect(),
        entry_arrays,
    ))
}

/// 汇总两份可解析头对未采纳条目的结论。
///
/// 头本身不可解析（例如头 CRC 损坏或签名缺失）时没有可定位、可认证的声明数组，
/// 不据此制造 Unknown；这正是主副本损坏后仍可用完整备份修复的情形。头可解析而
/// 声明数组不能完整认证时则必须 Unknown，不能把“没读到”当成“没有额外项”。
fn unadopted_entries(
    adopted: &[PartitionEntry],
    primary: Option<&GptHeader>,
    primary_array: &[u8],
    backup: Option<&GptHeader>,
    backup_array: &[u8],
) -> UnadoptedEntries {
    let primary = primary.map_or(UnadoptedEntries::NoExtra, |header| {
        copy_unadopted_entries(header, primary_array, adopted)
    });
    let backup = backup.map_or(UnadoptedEntries::NoExtra, |header| {
        copy_unadopted_entries(header, backup_array, adopted)
    });
    primary.merge(backup)
}

fn copy_unadopted_entries(
    header: &GptHeader,
    array: &[u8],
    adopted: &[PartitionEntry],
) -> UnadoptedEntries {
    use UnadoptedEntries::{Extra, NoExtra, Unknown};

    let count = header.number_of_partition_entries;
    let entry_size = header.size_of_partition_entry;
    // 零计数在逻辑上不存在额外项；仍须让空载荷 CRC 与头声明相符。
    if count == 0 {
        return if diskedit_core::table::gpt::write::array_crc(&[]) == header.entry_array_crc32 {
            NoExtra
        } else {
            Unknown
        };
    }
    // 实现只能完整解析至多 MAX_ENTRIES 项。超过上限时，即使现有前 128 项为空，
    // 也不能证明被拒绝读取的后续项为空。
    if count > MAX_ENTRIES {
        return Unknown;
    }
    let logical = match (count as usize).checked_mul(entry_size as usize) {
        Some(logical) => logical,
        None => return Unknown,
    };
    if array.len() < logical
        || diskedit_core::table::gpt::write::array_crc(&array[..logical])
            != header.entry_array_crc32
    {
        return Unknown;
    }
    let Ok(entries) = diskedit_core::table::gpt::entries::parse_entries(array, count, entry_size)
    else {
        return Unknown;
    };
    // Extra 只表示“当前采纳视图遗漏了条目声明的 LBA 占用区间”，不是主备条目逐字节
    // 相等。名称、属性、类型 GUID、唯一 GUID 乃至尾部元数据分歧仍由 classify
    // 的 CopiesDiverge/needs_repair 保留修复语义；只要其 LBA 闭区间已被当前
    // 采纳条目覆盖，就不能据此把占用全集降为 Unknown。
    let adopted_ranges: Vec<(u64, u64)> = adopted
        .iter()
        .filter_map(diskedit_core::table::gpt::entries::occupies_range)
        .filter(|&(start, end)| start <= end)
        .collect();
    let mut adopted_ranges = adopted_ranges;
    adopted_ranges.sort_unstable_by_key(|&(start, end)| (start, end));

    if entries
        .iter()
        .filter_map(diskedit_core::table::gpt::entries::occupies_range)
        .any(|(start, end)| start > end || !closed_range_covered(start, end, &adopted_ranges))
    {
        Extra
    } else {
        NoExtra
    }
}

/// 判断闭区间 `[start, end]` 是否被已排序、可重叠的当前条目区间完整覆盖。
///
/// 只比较 LBA，不比较条目元数据；两份数组由同一次观察按同一逻辑扇区尺寸解析，
/// 因而不需要再乘一次 sector bytes。`u64::MAX` 末端用饱和推进处理，避免把合法
/// 的最大末端加一溢出后误判为未覆盖。
fn closed_range_covered(start: u64, end: u64, adopted: &[(u64, u64)]) -> bool {
    if start > end {
        return false;
    }
    let mut cursor = start;
    for &(covered_start, covered_end) in adopted {
        if covered_end < cursor {
            continue;
        }
        if covered_start > cursor {
            return false;
        }
        if covered_end >= end {
            return true;
        }
        cursor = match covered_end.checked_add(1) {
            Some(next) => next,
            None => return true,
        };
        if cursor > end {
            return true;
        }
    }
    false
}

fn gpt_array_region(header: &GptHeader, sector_size: u64) -> PlatformResult<Region> {
    let span = diskedit_core::table::gpt::parse::entry_array_span(
        header.number_of_partition_entries,
        header.size_of_partition_entry,
        sector_size,
    )
    .map_err(|_| PlatformError::parse("GPT entry array size is invalid"))?;
    lba_span_region(
        header.partition_entry_lba,
        span,
        sector_size,
        "GPT entry array",
    )
}

fn lba_span_region(
    lba: u64,
    span: u64,
    sector_size: u64,
    what: &'static str,
) -> PlatformResult<Region> {
    let start = lba
        .checked_mul(sector_size)
        .ok_or_else(|| PlatformError::parse(format!("{what} offset overflow")))?;
    let bytes = span
        .checked_mul(sector_size)
        .ok_or_else(|| PlatformError::parse(format!("{what} size overflow")))?;
    Region::sized(start, bytes)
        .map_err(|_| PlatformError::parse(format!("{what} region is invalid")))
}

fn sector_region(lba: u64, sector_size: u64) -> PlatformResult<Region> {
    let start = sector_offset(lba, sector_size)?;
    Region::sized(start, sector_size)
        .map_err(|_| PlatformError::parse("GPT header region is invalid"))
}

/// 主 GPT 头 `header_size` 之后的保留字节是否有非零：规范要求其余字节为零，
/// 非零说明头部被越界写过（不破坏 CRC 与解析，但值得在诊断里告警）。
fn reserved_damage(header: &[u8], header_size: u32) -> bool {
    let Ok(start) = usize::try_from(header_size) else {
        return false;
    };
    header
        .get(start..)
        .is_some_and(|rest| rest.iter().any(|&byte| byte != 0))
}

fn gpt_partition(
    handle: &dyn TargetHandle,
    sector_size: u64,
    index: usize,
    entry: &PartitionEntry,
) -> PlatformResult<PartitionView> {
    let first_lba = entry.starting_lba;
    let last_lba = entry.ending_lba;
    let bytes = last_lba
        .saturating_sub(first_lba)
        .saturating_add(1)
        .saturating_mul(sector_size);
    let base_bytes = first_lba.saturating_mul(sector_size);
    let content = probe::identify(handle, base_bytes, bytes)?;
    Ok(PartitionView {
        number: u32::try_from(index + 1)
            .expect("observed GPT entry count is bounded by MAX_ENTRIES"),
        first_lba,
        last_lba,
        type_text: guid_text(entry.partition_type_guid),
        name: entry.name.to_string_lossy(),
        base_bytes,
        bytes,
        content,
    })
}

fn read_bytes(handle: &dyn TargetHandle, offset: u64, len: usize) -> PlatformResult<Vec<u8>> {
    let mut buffer = vec![0u8; len];
    read_exact(handle, offset, &mut buffer)?;
    Ok(buffer)
}

/// 按一份已解析头读取它声明的完整数组。
///
/// 计数、步长、乘法或区间任何一项不可信都只让该副本得到空数组；分类器会把它
/// 判为损坏。这里不能按越界 LBA/长度发起读取，也不能拖垮另一份副本。
pub(super) fn read_declared_array(
    handle: &dyn TargetHandle,
    header: Option<&GptHeader>,
    sector_size: u64,
) -> PlatformResult<Vec<u8>> {
    let Some(header) = header else {
        return Ok(Vec::new());
    };
    if header.number_of_partition_entries == 0
        || header.number_of_partition_entries > MAX_ENTRIES
        || header.size_of_partition_entry < 128
    {
        return Ok(Vec::new());
    }
    let array_bytes = u64::from(header.number_of_partition_entries)
        .checked_mul(u64::from(header.size_of_partition_entry));
    let Some(array_bytes) = array_bytes else {
        return Ok(Vec::new());
    };
    let array_len = usize::try_from(array_bytes)
        .map_err(|_| PlatformError::parse("GPT entry array does not fit this platform"))?;
    let Ok(array_offset) = sector_offset(header.partition_entry_lba, sector_size) else {
        return Ok(Vec::new());
    };
    if array_offset
        .checked_add(array_bytes)
        .is_none_or(|end| end > handle.len())
    {
        return Ok(Vec::new());
    }
    read_bytes(handle, array_offset, array_len)
}

/// 读取 GPT 备份区；越出介质即表与介质不一致，按读失败拒绝而不是当成缺失。
///
/// 备份位置来自盘面头部：越界时返回错误，调用方不会把"读不到备份"误判成
/// "这张表没有备份"，也不会拿主副本继续改写一个自相矛盾的目标。
fn read_backup(handle: &dyn TargetHandle, offset: u64, len: usize) -> PlatformResult<Vec<u8>> {
    if offset.saturating_add(len as u64) > handle.len() {
        return Err(PlatformError::parse(format!(
            "backup GPT at bytes {offset}..{} lies beyond the {}-byte target",
            offset.saturating_add(len as u64),
            handle.len()
        )));
    }
    read_bytes(handle, offset, len)
}

/// MBR 读出的三种结局：无表、可用视图、表自认的分区越出介质。
enum MbrRead {
    /// 没有 MBR 签名，或目标装不下一个扇区。
    Absent,
    /// 可用视图。
    View(MbrView),
    /// 有签名，但某个条目声称的字节范围越出目标：表与介质不一致，不是读故障。
    Damaged(String),
}

fn read_mbr(handle: &dyn TargetHandle, sector_size: u64) -> PlatformResult<MbrRead> {
    // LBA0 的记录与签名只需要前 512 字节；连这个格式下界都没有时按无表处理。
    if handle.len() < MBR_FORMAT_BYTES || sector_size == 0 {
        return Ok(MbrRead::Absent);
    }
    let sector = read_bytes(handle, 0, MBR_SECTOR_BYTES)?;
    let mbr = match mbr_primary::parse(&sector) {
        Ok(mbr) => mbr,
        Err(TableError::MbrSignatureMissing) => return Ok(MbrRead::Absent),
        Err(error) => return Err(PlatformError::parse(format!("MBR: {error:?}"))),
    };
    let media_bytes = handle.len();
    let total_lba = diskedit_core::geometry::bytes_to_sectors_exact(media_bytes, sector_size)
        .map_err(|error| {
            PlatformError::parse(format!("MBR length is not sector-aligned: {error}"))
        })?;
    let mut primary_damage = mbr_primary::validate_entries(&mbr.entries, Some(total_lba))
        .err()
        .map(|error| error.to_string());
    if is_protective(&mbr) {
        // 正常保护性 MBR 只是 GPT 的占位；其自身几何损坏仍需显式报告。
        return match primary_damage {
            Some(why) => Ok(MbrRead::Damaged(why)),
            None => Ok(MbrRead::Damaged(
                "protective MBR is present but neither GPT copy has a readable signature"
                    .to_owned(),
            )),
        };
    }
    // 混合 0xEE 保护记录与其他条目的 MBR 无法作为正常分区表使用：保护记录不是
    // 可操作分区，也不能把整张表当作纯保护 MBR。
    if mbr
        .entries
        .iter()
        .any(|entry| !entry.is_empty() && entry.part_type == mbr_primary::TYPE_PROTECTIVE)
    {
        let why = "MBR mixes protective record type 0xEE with other entries; it cannot be \
                   treated as a normal partition table"
            .to_owned();
        primary_damage = Some(match primary_damage {
            Some(primary) => format!("{primary}; {why}"),
            None => why,
        });
    }
    let mut partitions = Vec::new();
    for (index, entry) in mbr.entries.iter().enumerate() {
        if entry.is_empty()
            || entry.is_extended()
            || entry.part_type == mbr_primary::TYPE_PROTECTIVE
        {
            continue;
        }
        // 损坏记录不参与内容探测；其余有效记录仍进入只读分区列表。
        if mbr_entry_damage(entry, total_lba).is_some() {
            continue;
        }
        let number = u32::try_from(index + 1)
            .map_err(|_| PlatformError::parse("MBR partition number overflows u32"))?;
        partitions.push(mbr_partition(handle, sector_size, number, *entry)?);
    }
    let extended_slots = mbr
        .entries
        .iter()
        .copied()
        .filter(|entry| !entry.is_empty() && entry.is_extended())
        .collect::<Vec<_>>();
    if extended_slots.len() > 1 {
        let why = "MBR primary table has more than one non-empty extended partition slot; \
                   only the first container can be enumerated, so the partition set is incomplete"
            .to_owned();
        primary_damage = Some(match primary_damage {
            Some(primary) => format!("{primary}; {why}"),
            None => why,
        });
    }
    let mut ebr_lbas = Vec::new();
    if primary_damage.is_none() && extended_slots.len() == 1 {
        let extended = extended_slots[0];
        let base = u64::from(extended.start_lba);
        let container_end = base.checked_add(u64::from(extended.size_lba));
        let end_bytes = container_end.and_then(|end| end.checked_mul(sector_size));
        let extended_damage = match container_end {
            Some(end) if end > base && end_bytes.is_some_and(|bytes| bytes <= media_bytes) => {
                match walk_extended(base, (base, end), |lba| {
                    let offset = sector_offset(lba, sector_size).map_err(|_| {
                        TableError::InvalidGeometry("logical sector offset overflow")
                    })?;
                    let record_end =
                        offset
                            .checked_add(MBR_FORMAT_BYTES)
                            .ok_or(TableError::InvalidGeometry(
                                "extended boot record offset overflow",
                            ))?;
                    if record_end > media_bytes {
                        return Err(TableError::InvalidGeometry(
                            "extended boot record lies beyond the target",
                        ));
                    }
                    let mut buffer = vec![0u8; MBR_SECTOR_BYTES];
                    read_exact(handle, offset, &mut buffer).map_err(|_| {
                        TableError::InvalidGeometry("cannot read extended boot record")
                    })?;
                    Ok(buffer)
                }) {
                    Ok(ExtendedChain {
                        logical,
                        ebr_lbas: found,
                    }) => {
                        ebr_lbas = found;
                        let mut logical_damage = None;
                        for (index, entry) in logical.into_iter().enumerate() {
                            let number = u32::try_from(index + 5).map_err(|_| {
                                PlatformError::parse("MBR partition number overflows u32")
                            })?;
                            if let Some(why) = logical_entry_damage(&entry, total_lba) {
                                logical_damage = Some(why);
                                break;
                            }
                            partitions.push(logical_partition(handle, sector_size, number, entry)?);
                        }
                        logical_damage
                    }
                    Err(error) => Some(format!("MBR extended chain: {error}")),
                }
            }
            _ => Some(
                "MBR extended container claims bytes beyond the target or has an invalid range"
                    .to_owned(),
            ),
        };
        if let Some(why) = extended_damage {
            primary_damage = Some(match primary_damage {
                Some(primary) => format!("{primary}; {why}"),
                None => why,
            });
        }
    }
    let format_len = sector_size.max(MBR_FORMAT_BYTES);
    let mut stamp_regions = vec![
        Region::sized(0, format_len)
            .map_err(|_| PlatformError::parse("MBR stamp region is invalid"))?,
    ];
    for lba in ebr_lbas {
        let start = sector_offset(lba, sector_size)?;
        stamp_regions.push(
            Region::sized(start, format_len)
                .map_err(|_| PlatformError::parse("EBR stamp region is invalid"))?,
        );
    }
    Ok(MbrRead::View(MbrView {
        sector_size,
        partitions,
        damage: primary_damage,
        stamp_regions: RegionSet::from_regions(stamp_regions).iter().collect(),
    }))
}

/// 单条 MBR 主记录是否不能安全读取内容；几何重叠由整表校验另行报告。
fn mbr_entry_damage(entry: &MbrEntry, total_lba: u64) -> Option<String> {
    mbr_range_damage(
        entry.part_type,
        u64::from(entry.start_lba),
        u64::from(entry.size_lba),
        total_lba,
    )
}

/// 逻辑项使用已经解析出的绝对起点，不能再经过主 MBR 的 u32 字段。
fn logical_entry_damage(entry: &ExtendedLogical, total_lba: u64) -> Option<String> {
    mbr_range_damage(
        entry.part_type,
        entry.start_lba,
        u64::from(entry.size_lba),
        total_lba,
    )
}

fn mbr_range_damage(part_type: u8, start: u64, sectors: u64, total_lba: u64) -> Option<String> {
    if start == 0 {
        return Some(format!(
            "MBR entry of type 0x{part_type:02X} starts at LBA 0, which is the table sector"
        ));
    }
    let Some(end) = start.checked_add(sectors) else {
        return Some(format!(
            "MBR entry of type 0x{part_type:02X} has an overflowing LBA range"
        ));
    };
    (sectors == 0 || end > total_lba).then(|| {
        format!(
            "MBR entry of type 0x{part_type:02X} claims LBA {}..{}, outside the {total_lba}-sector container",
            start,
            end.saturating_sub(1)
        )
    })
}

fn mbr_partition(
    handle: &dyn TargetHandle,
    sector_size: u64,
    number: u32,
    entry: MbrEntry,
) -> PlatformResult<PartitionView> {
    observed_mbr_partition(
        handle,
        sector_size,
        number,
        entry.part_type,
        u64::from(entry.start_lba),
        u64::from(entry.size_lba),
    )
}

fn logical_partition(
    handle: &dyn TargetHandle,
    sector_size: u64,
    number: u32,
    entry: ExtendedLogical,
) -> PlatformResult<PartitionView> {
    observed_mbr_partition(
        handle,
        sector_size,
        number,
        entry.part_type,
        entry.start_lba,
        u64::from(entry.size_lba),
    )
}

fn observed_mbr_partition(
    handle: &dyn TargetHandle,
    sector_size: u64,
    number: u32,
    part_type: u8,
    first_lba: u64,
    sectors: u64,
) -> PlatformResult<PartitionView> {
    let base_bytes = sector_offset(first_lba, sector_size)?;
    let bytes = sector_offset(sectors, sector_size)?;
    let last_lba = first_lba
        .checked_add(sectors)
        .and_then(|end| end.checked_sub(1))
        .ok_or_else(|| PlatformError::parse("MBR partition range overflow"))?;
    let content = probe::identify(handle, base_bytes, bytes)?;
    Ok(PartitionView {
        number,
        first_lba,
        last_lba,
        type_text: format!("0x{part_type:02X}"),
        name: String::new(),
        base_bytes,
        bytes,
        content,
    })
}

fn is_protective(mbr: &mbr_primary::Mbr) -> bool {
    // 空表不是保护性 MBR：零条目的 MBR 仍是可识别的 msdos 表。
    let mut protective = false;
    for entry in mbr.entries.iter().filter(|entry| !entry.is_empty()) {
        if entry.part_type != 0xEE {
            return false;
        }
        protective = true;
    }
    protective
}

/// GPT GUID 的规范文本：前三组按小端还原。
pub fn guid_text(guid: Guid) -> String {
    let b = guid.0;
    format!(
        "{:08X}-{:04X}-{:04X}-{:02X}{:02X}-{:02X}{:02X}{:02X}{:02X}{:02X}{:02X}",
        u32::from_le_bytes([b[0], b[1], b[2], b[3]]),
        u16::from_le_bytes([b[4], b[5]]),
        u16::from_le_bytes([b[6], b[7]]),
        b[8],
        b[9],
        b[10],
        b[11],
        b[12],
        b[13],
        b[14],
        b[15]
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use diskedit_core::table::mbr::primary::{MBR_ENTRY_BASE, MBR_ENTRY_BYTES};

    fn geometry_for(handle: &dyn TargetHandle, preferred: Option<u64>) -> GeometryContext {
        GeometryContext::resolve_override(handle, preferred).expect("测试几何应可解析")
    }

    fn observed_view(
        handle: &dyn TargetHandle,
        preferred: Option<u64>,
    ) -> Result<TableView, ObserveError> {
        observe(handle, &geometry_for(handle, preferred)).map(|observed| observed.view)
    }

    #[test]
    fn reserved_gpt_header_damage_is_detected() {
        let mut header = vec![0u8; 512];
        assert!(!reserved_damage(&header, 92), "全零保留区不算损伤");
        header[400] = 1;
        assert!(reserved_damage(&header, 92), "保留区非零应判损伤");
        // header_size 覆盖到的字节不参与保留区判断。
        header[400] = 0;
        assert!(!reserved_damage(&header, 512));
    }

    #[test]
    fn guid_renders_the_canonical_mixed_endian_form() {
        let guid = Guid([
            0x28, 0x73, 0x2a, 0xc1, 0x1f, 0xf8, 0xd2, 0x11, 0xba, 0x4b, 0x00, 0xa0, 0xc9, 0x3e,
            0xc9, 0x3b,
        ]);
        assert_eq!(guid_text(guid), "C12A7328-F81F-11D2-BA4B-00A0C93EC93B");
    }

    #[test]
    fn sector_offsets_reject_multiplication_overflow() {
        assert_eq!(sector_offset(2048, 512).expect("偏移可算"), 1 << 20);
        assert!(sector_offset(u64::MAX, 4096).is_err());
        assert!(sector_offset(u64::MAX / 2, 4096).is_err());
    }

    #[test]
    fn explicit_sector_has_no_fallback_candidates_and_image_default_enumerates_allowed_set() {
        fn handle(bytes: usize) -> Recording {
            Recording {
                bytes: vec![0u8; bytes],
                reads: std::cell::RefCell::new(Vec::new()),
            }
        }
        let explicit = handle(1 << 20);
        let geometry =
            GeometryContext::resolve_override(&explicit, Some(4096)).expect("显式几何应可解析");
        assert_eq!(geometry.candidates(), &[4096]);
        assert_eq!(geometry.sector_size(), 4096);
        assert_eq!(
            geometry.source(),
            crate::app::observe::SectorSource::ExplicitRequest
        );

        let fallback = handle(4096);
        let geometry =
            GeometryContext::resolve_override(&fallback, None).expect("镜像几何应可解析");
        assert_eq!(geometry.candidates(), &[512, 1024, 2048, 4096]);
        assert_eq!(
            geometry.source(),
            crate::app::observe::SectorSource::ImageDefault
        );
    }

    /// 只在主头扇区上有内容的句柄，记录每一次读取的偏移与长度。
    struct Recording {
        bytes: Vec<u8>,
        reads: std::cell::RefCell<Vec<(u64, usize)>>,
    }

    impl TargetHandle for Recording {
        fn path(&self) -> &std::path::Path {
            std::path::Path::new("<test gpt image>")
        }

        fn len(&self) -> u64 {
            self.bytes.len() as u64
        }

        fn kind(&self) -> crate::platform::TargetKind {
            crate::platform::TargetKind::File
        }

        fn raw_fd(&self) -> Option<i32> {
            None
        }

        fn sector_size(&self) -> Option<u64> {
            None
        }

        fn read_at(&self, offset: u64, buf: &mut [u8]) -> PlatformResult<usize> {
            self.reads.borrow_mut().push((offset, buf.len()));
            let start = offset as usize;
            let end = (start + buf.len()).min(self.bytes.len());
            let copied = end.saturating_sub(start);
            buf[..copied].copy_from_slice(&self.bytes[start..end]);
            Ok(copied)
        }

        fn write_at(&mut self, _offset: u64, _buf: &[u8]) -> PlatformResult<usize> {
            Err(PlatformError::not_supported("test handle is read-only"))
        }

        fn barrier(&mut self) -> PlatformResult<()> {
            Ok(())
        }

        fn refresh_partitions(&mut self) -> PlatformResult<()> {
            Ok(())
        }
    }

    /// 逻辑长度可超过 2^32 扇区的稀疏只读目标；除 MBR 与一个 EBR 外都读成零。
    struct SparseMbr {
        total_lba: u64,
        ebr_lba: u64,
        mbr: [u8; 512],
        ebr: [u8; 512],
    }

    impl TargetHandle for SparseMbr {
        fn path(&self) -> &std::path::Path {
            std::path::Path::new("<sparse mbr image>")
        }

        fn len(&self) -> u64 {
            self.total_lba * 512
        }

        fn kind(&self) -> crate::platform::TargetKind {
            crate::platform::TargetKind::File
        }

        fn raw_fd(&self) -> Option<i32> {
            None
        }

        fn sector_size(&self) -> Option<u64> {
            None
        }

        fn read_at(&self, offset: u64, buf: &mut [u8]) -> PlatformResult<usize> {
            let available = self.len().saturating_sub(offset).min(buf.len() as u64) as usize;
            buf.fill(0);
            for (lba, sector) in [(0, &self.mbr), (self.ebr_lba, &self.ebr)] {
                let special_start = lba * 512;
                let special_end = special_start + 512;
                let read_end = offset + available as u64;
                let start = offset.max(special_start);
                let end = read_end.min(special_end);
                if start < end {
                    let from_buffer = (start - offset) as usize;
                    let from_sector = (start - special_start) as usize;
                    let len = (end - start) as usize;
                    buf[from_buffer..from_buffer + len]
                        .copy_from_slice(&sector[from_sector..from_sector + len]);
                }
            }
            Ok(available)
        }

        fn write_at(&mut self, _offset: u64, _buf: &[u8]) -> PlatformResult<usize> {
            Err(PlatformError::not_supported("test handle is read-only"))
        }

        fn barrier(&mut self) -> PlatformResult<()> {
            Ok(())
        }

        fn refresh_partitions(&mut self) -> PlatformResult<()> {
            Ok(())
        }
    }

    fn mbr_image(records: &[(u8, u32, u32)], total_lba: u64) -> Recording {
        mbr_image_sector(records, total_lba, 512)
    }

    fn mbr_image_sector(records: &[(u8, u32, u32)], total_lba: u64, sector_size: u64) -> Recording {
        let mut image = vec![0u8; total_lba as usize * sector_size as usize];
        for (index, &(part_type, start, size)) in records.iter().enumerate() {
            let offset = MBR_ENTRY_BASE + index * MBR_ENTRY_BYTES;
            image[offset + 4] = part_type;
            image[offset + 8..offset + 12].copy_from_slice(&start.to_le_bytes());
            image[offset + 12..offset + 16].copy_from_slice(&size.to_le_bytes());
        }
        image[510] = 0x55;
        image[511] = 0xAA;
        Recording {
            bytes: image,
            reads: std::cell::RefCell::new(Vec::new()),
        }
    }

    #[test]
    fn mbr_out_of_range_damage_keeps_valid_partitions_visible() {
        let handle = mbr_image(&[(0x83, 2048, 16), (0x83, 8150, 100)], 8192);
        let MbrRead::View(view) = read_mbr(&handle, 512).expect("只读不应失败") else {
            panic!("越界记录应作为带 damage 的 MBR 视图");
        };
        assert!(
            view.damage
                .as_deref()
                .is_some_and(|why| why.contains("beyond")),
            "{view:?}"
        );
        assert_eq!(view.partitions.len(), 1);
        assert_eq!(view.partitions[0].number, 1);
    }

    #[test]
    fn mbr_overlap_damage_is_reported_without_dropping_the_view() {
        let handle = mbr_image(&[(0x83, 2048, 100), (0x83, 2100, 100)], 8192);
        let MbrRead::View(view) = read_mbr(&handle, 512).expect("只读不应失败") else {
            panic!("重叠记录应作为带 damage 的 MBR 视图");
        };
        assert!(
            view.damage
                .as_deref()
                .is_some_and(|why| why.contains("overlap")),
            "{view:?}"
        );
        assert_eq!(view.partitions.len(), 2);
    }

    #[test]
    fn mixed_protective_mbr_is_damaged_and_never_selected_or_edited_as_a_partition() {
        use crate::app::decide::command::edit::{delete, set};
        use crate::app::decide::{Decision, Refusal};
        use crate::app::observe::{
            Command, PartitionSelector, Request, SetKey, SetRequest, TargetSpec, capture_edit,
        };
        use crate::platform::testing::FakePlatform;
        use crate::platform::{Occupancy, TargetIo};

        let bytes = mbr_image(&[(0x83, 34, 100), (0xEE, 2048, 1024)], 8192).bytes;
        let platform = FakePlatform::with_target(bytes).with_content_occupancy(Occupancy::Idle);
        let handle = platform
            .open_target_read_only(std::path::Path::new("memory"))
            .expect("内存目标可打开");
        let observed = observed_view(handle.as_ref(), Some(512)).expect("观察不应失败");
        let TableView::Mbr(view) = observed else {
            panic!("混合保护 MBR 应得到带 damage 的 MBR 视图：{observed:?}");
        };
        let damage = view.damage.clone().expect("混合 0xEE 必须标记 damage");
        assert!(
            damage.contains("0xEE") && damage.contains("protective"),
            "damage 应指出混合 0xEE 保护记录：{damage}"
        );
        assert_eq!(view.partitions.len(), 1, "0xEE 保护记录不得进入分区列表");
        assert_eq!(view.partitions[0].number, 1);
        assert_eq!(view.partitions[0].type_text, "0x83");
        let table = TableView::Mbr(view);
        assert_eq!(
            table
                .resolve_selector(PartitionSelector::Last)
                .map(|partition| partition.number),
            Some(1),
            "0xEE 槽的末端更靠后，但 :last 必须落到可操作的 0x83 槽"
        );

        let set_request = Request::new(
            TargetSpec::new("memory", Some(PartitionSelector::Last)),
            Command::Set(SetRequest {
                partition: PartitionSelector::Last,
                key: SetKey::Type,
                value: "0x83".to_owned(),
                state: String::new(),
                random: false,
                type_guid: None,
            }),
        )
        .with_sector_size(Some(512))
        .with_confirmation(true);
        let snapshot = capture_edit(&platform, &set_request).expect("编辑现场应可采集");
        let Decision::Refuse(Refusal::TableDamaged { why }) = set(&snapshot, &set_request) else {
            panic!("混合保护 MBR 上的 set 必须被 TableDamaged 拒绝");
        };
        assert!(why.contains("0xEE"), "{why}");

        let delete_request = Request::new(
            TargetSpec::new("memory", Some(PartitionSelector::Last)),
            Command::Delete {
                partition: PartitionSelector::Last,
            },
        )
        .with_sector_size(Some(512))
        .with_confirmation(true);
        let snapshot = capture_edit(&platform, &delete_request).expect("编辑现场应可采集");
        let Decision::Refuse(Refusal::TableDamaged { why }) = delete(&snapshot, &delete_request)
        else {
            panic!("混合保护 MBR 上的 delete 必须被 TableDamaged 拒绝");
        };
        assert!(why.contains("0xEE"), "{why}");
    }

    #[test]
    fn mbr_lba_bytes_and_total_lba_follow_the_selected_sector_size() {
        for (sector_size, media_lba, expected_base, expected_bytes) in [
            (512, 8192, 34 * 512, 100 * 512),
            (4096, 2048, 34 * 4096, 100 * 4096),
        ] {
            let handle = mbr_image_sector(&[(0x83, 34, 100)], media_lba, sector_size);
            let MbrRead::View(view) = read_mbr(&handle, sector_size).expect("MBR 应可读取")
            else {
                panic!("应有 MBR 视图");
            };
            assert_eq!(view.sector_size, sector_size);
            assert_eq!(view.partitions[0].base_bytes, expected_base);
            assert_eq!(view.partitions[0].bytes, expected_bytes);
            assert_eq!(view.partitions[0].first_lba, 34);
            assert_eq!(view.partitions[0].last_lba, 133);
            assert_eq!(view.damage, None);
        }
    }

    #[test]
    fn observe_uses_the_preferred_sector_size_for_mbr() {
        let handle = mbr_image_sector(&[(0x83, 34, 100)], 2048, 4096);
        let view = observed_view(&handle, Some(4096)).expect("观察不应失败");
        let TableView::Mbr(view) = view else {
            panic!("应得到 MBR 视图，实际为 {view:?}");
        };
        assert_eq!(view.sector_size, 4096);
        assert_eq!(view.partitions[0].base_bytes, 34 * 4096);
        assert_eq!(view.partitions[0].bytes, 100 * 4096);
    }

    #[test]
    fn extended_chain_damage_marks_the_mbr_view_and_keeps_primary_partitions() {
        let mut handle = mbr_image_sector(&[(0x83, 34, 10), (0x0F, 100, 100)], 8192, 512);
        let ebr = ebr_with_data_start_zero();
        handle.bytes[100 * 512..101 * 512].copy_from_slice(&ebr);
        let MbrRead::View(view) = read_mbr(&handle, 512).expect("链损坏应形成视图 damage")
        else {
            panic!("不应把扩展链损坏升级为整张表不可读");
        };
        assert!(
            view.damage
                .as_deref()
                .is_some_and(|why| why.contains("overlaps the EBR")),
            "{view:?}"
        );
        assert_eq!(view.partitions.len(), 1);
        assert_eq!(view.partitions[0].number, 1);
        assert!(TableView::Mbr(view).write_blocker().is_some());
    }

    #[test]
    fn two_nonoverlapping_extended_primary_slots_make_the_mbr_incomplete() {
        let mut handle = mbr_image(&[(0x0F, 100, 100), (0x83, 300, 20), (0x05, 400, 100)], 8192);
        handle.bytes[100 * 512..101 * 512].copy_from_slice(&ebr_sector(63, 10));
        handle.bytes[400 * 512..401 * 512].copy_from_slice(&ebr_sector(63, 10));

        let MbrRead::View(view) = read_mbr(&handle, 512).expect("只读不应失败") else {
            panic!("多扩展槽应保留 MBR 视图并标记 damage");
        };
        assert!(
            view.damage
                .as_deref()
                .is_some_and(|why| why.contains("more than one")),
            "即使两个容器互不重叠也不得静默只遍历第一个：{view:?}"
        );
        assert_eq!(view.partitions.len(), 1, "普通数据槽仍如实报告");
        assert!(TableView::Mbr(view).write_blocker().is_some());
    }

    #[test]
    fn one_extended_primary_slot_remains_supported() {
        let mut handle = mbr_image(&[(0x0F, 100, 100), (0x83, 300, 20)], 8192);
        handle.bytes[100 * 512..101 * 512].copy_from_slice(&ebr_sector(63, 10));
        let MbrRead::View(view) = read_mbr(&handle, 512).expect("读取不应失败") else {
            panic!("应有 MBR 视图");
        };
        assert_eq!(view.damage, None, "单扩展槽不得误报：{view:?}");
        assert_eq!(view.partitions.len(), 2);
        assert_eq!(view.partitions[1].number, 5);
    }

    #[test]
    fn a_logical_partition_above_2_to_the_32_keeps_its_absolute_start() {
        let base = 100u32;
        let relative = 0xffff_fffa;
        let mut mbr = [0u8; 512];
        mbr[MBR_ENTRY_BASE + 4] = 0x0F;
        mbr[MBR_ENTRY_BASE + 8..MBR_ENTRY_BASE + 12].copy_from_slice(&base.to_le_bytes());
        mbr[MBR_ENTRY_BASE + 12..MBR_ENTRY_BASE + 16].copy_from_slice(&u32::MAX.to_le_bytes());
        mbr[510] = 0x55;
        mbr[511] = 0xAA;
        let handle = SparseMbr {
            total_lba: (1u64 << 32) + 4096,
            ebr_lba: u64::from(base),
            mbr,
            ebr: ebr_sector(relative, 5),
        };

        let MbrRead::View(view) = read_mbr(&handle, 512).expect("稀疏句柄应可读") else {
            panic!("应有 MBR 视图");
        };
        assert_eq!(view.damage, None, "绝对起点不得再压回 u32：{view:?}");
        assert_eq!(view.partitions.len(), 1);
        let expected = (1u64 << 32) + 94;
        assert_eq!(view.partitions[0].number, 5);
        assert_eq!(view.partitions[0].first_lba, expected);
        assert_eq!(view.partitions[0].last_lba, expected + 4);
        assert_eq!(view.partitions[0].base_bytes, expected * 512);
    }

    #[test]
    fn extended_ebr_offsets_and_logical_bytes_use_4k_sectors() {
        let mut handle = mbr_image_sector(&[(0x0F, 100, 100)], 2048, 4096);
        handle.bytes[100 * 4096..100 * 4096 + 512].copy_from_slice(&ebr_sector(63, 10));
        let MbrRead::View(view) = read_mbr(&handle, 4096).expect("4K 扩展链应可读取") else {
            panic!("应有 MBR 视图");
        };
        assert_eq!(view.damage, None);
        assert_eq!(view.partitions.len(), 1);
        assert_eq!(view.partitions[0].number, 5);
        assert_eq!(view.partitions[0].first_lba, 163);
        assert_eq!(view.partitions[0].base_bytes, 163 * 4096);
        assert_eq!(view.partitions[0].bytes, 10 * 4096);
    }

    #[test]
    fn read_mbr_still_needs_the_512_byte_format_floor_for_4k_candidates() {
        let handle = Recording {
            bytes: vec![0u8; 511],
            reads: std::cell::RefCell::new(Vec::new()),
        };
        assert!(matches!(read_mbr(&handle, 4096), Ok(MbrRead::Absent)));
    }

    fn ebr_with_data_start_zero() -> [u8; 512] {
        ebr_sector(0, 100)
    }

    fn ebr_sector(data_start: u32, data_size: u32) -> [u8; 512] {
        let mut sector = [0u8; 512];
        let offset = MBR_ENTRY_BASE;
        sector[offset + 4] = 0x83;
        sector[offset + 8..offset + 12].copy_from_slice(&data_start.to_le_bytes());
        sector[offset + 12..offset + 16].copy_from_slice(&data_size.to_le_bytes());
        sector[510] = 0x55;
        sector[511] = 0xAA;
        sector
    }

    fn gpt_image_with_default_layout() -> (Vec<u8>, diskedit_core::table::create::GptLayout) {
        gpt_image_with_total(1 << 20)
    }

    fn gpt_image_with_total(total: u64) -> (Vec<u8>, diskedit_core::table::create::GptLayout) {
        let content = diskedit_core::table::create::gpt_content(total, 512, Guid([7; 16]))
            .expect("测试 GPT 应可生成");
        let layout = content.layout;
        let mut image = vec![0u8; total as usize];
        for segment in content.segments {
            let start = segment.region.start() as usize;
            let end = segment.region.end() as usize;
            image[start..end].copy_from_slice(&segment.bytes);
        }
        (image, layout)
    }

    fn rewrite_declared_entry_lba(image: &mut [u8], header_offset: u64, lba: u64) {
        let at = header_offset as usize;
        image[at + 72..at + 80].copy_from_slice(&lba.to_le_bytes());
        repair_header_crc(image, at);
    }

    fn repair_header_crc(image: &mut [u8], at: usize) {
        let header_size =
            u32::from_le_bytes(image[at + 12..at + 16].try_into().expect("头长度")) as usize;
        image[at + 16..at + 20].fill(0);
        let crc = diskedit_core::table::crc32(&image[at..at + header_size]);
        image[at + 16..at + 20].copy_from_slice(&crc.to_le_bytes());
    }

    fn assert_default_repair_arrays_are_stamped(image: Vec<u8>, bad_primary: bool) {
        let (_, layout) = gpt_image_with_default_layout();
        let handle = Recording {
            bytes: image,
            reads: std::cell::RefCell::new(Vec::new()),
        };
        let GptRead::Hit(view) = read_gpt(&handle, 512).expect("GPT 应可读取") else {
            panic!("一份副本可用时应得到 GPT 视图");
        };
        let covered = RegionSet::from_regions(view.stamp_regions.clone());
        for region in layout.regions() {
            assert!(
                covered.covers(region),
                "修复写段 {region:?} 未被摘要完整覆盖：{:?}",
                view.stamp_regions
            );
        }
        let wrong = Region::sized(400 * 512, 128 * 128).expect("错误但可读取的观测数组");
        if bad_primary {
            assert_eq!(view.entry_arrays[0], Some(wrong));
        } else {
            assert_eq!(view.entry_arrays[1], Some(wrong));
        }
    }

    #[test]
    fn stamp_regions_use_canonical_backup_array_when_backup_header_location_is_bad() {
        let (mut image, layout) = gpt_image_with_default_layout();
        rewrite_declared_entry_lba(&mut image, layout.backup_header().start(), 400);
        assert_default_repair_arrays_are_stamped(image, false);
    }

    #[test]
    fn stamp_regions_use_canonical_primary_array_when_primary_header_location_is_bad() {
        let (mut image, _) = gpt_image_with_default_layout();
        rewrite_declared_entry_lba(&mut image, 512, 400);
        assert_default_repair_arrays_are_stamped(image, true);
    }

    #[test]
    fn a_noncanonical_primary_array_is_read_and_both_old_and_writeback_arrays_are_stamped() {
        let (mut image, layout) = gpt_image_with_total(16 << 20);
        let source = layout.primary_array();
        let observed_start = 40 * 512;
        let array_len = source.end() - source.start();
        image.copy_within(
            source.start() as usize..source.end() as usize,
            observed_start as usize,
        );
        let primary = layout.primary_header().start() as usize;
        image[primary + 40..primary + 48].copy_from_slice(&72u64.to_le_bytes());
        rewrite_declared_entry_lba(&mut image, primary as u64, 40);

        let handle = Recording {
            bytes: image,
            reads: std::cell::RefCell::new(Vec::new()),
        };
        let GptRead::Hit(view) = read_gpt(&handle, 512).expect("非 canonical 主数组应可读")
        else {
            panic!("应得到 GPT 视图");
        };
        let observed = Region::sized(observed_start, array_len).expect("观测数组区间");
        assert_eq!(view.entry_arrays[0], Some(observed));
        assert!(!view.unadopted_entries);

        let covered = RegionSet::from_regions(view.stamp_regions.clone());
        assert!(
            covered.covers(observed),
            "选中副本的实际数组必须进入摘要：{:?}",
            view.stamp_regions
        );
        assert!(
            covered.covers(source),
            "canonical 主数组写回段也必须进入摘要"
        );
        for region in layout.regions() {
            assert!(covered.covers(region), "修复写段 {region:?} 未被摘要覆盖");
        }
    }

    #[test]
    fn primary_missing_signature_still_observes_a_complete_backup() {
        let (mut image, layout) = gpt_image_with_default_layout();
        image[layout.primary_header().start() as usize
            ..layout.primary_header().start() as usize + 8]
            .fill(0);
        let handle = Recording {
            bytes: image,
            reads: std::cell::RefCell::new(Vec::new()),
        };

        let TableView::Gpt(view) = observed_view(&handle, Some(512)).expect("观察不应失败")
        else {
            panic!("主头缺少签名时仍须读取盘末备份，而不是返回 None");
        };
        assert!(
            view.issues
                .contains(&diskedit_core::table::gpt::HeaderIssue::PrimaryUnreadable),
            "备份修复视图必须保留主副本不可读事实：{:?}",
            view.issues
        );
        assert!(view.partitions.is_empty());
    }

    fn install_extra_backup_entry(
        image: &mut [u8],
        layout: &diskedit_core::table::create::GptLayout,
    ) {
        let array_start = layout.backup_array().start() as usize;
        image[array_start..array_start + 16].fill(0x11);
        image[array_start + 16..array_start + 32].fill(0x22);
        image[array_start + 32..array_start + 40].copy_from_slice(&2048u64.to_le_bytes());
        image[array_start + 40..array_start + 48].copy_from_slice(&4095u64.to_le_bytes());

        let header_start = layout.backup_header().start() as usize;
        let array_crc =
            diskedit_core::table::crc32(&image[array_start..array_start + (128 * 128) as usize]);
        image[header_start + 88..header_start + 92].copy_from_slice(&array_crc.to_le_bytes());
        repair_header_crc(image, header_start);
    }

    #[test]
    fn unadopted_entry_check_distinguishes_clean_empty_and_unknown() {
        let array = vec![0u8; MAX_ENTRIES as usize * 128];
        let mut header = GptHeader::parse(&{
            let (image, layout) = gpt_image_with_default_layout();
            image[layout.primary_header().start() as usize
                ..layout.primary_header().start() as usize + 512]
                .to_vec()
        })
        .expect("测试头可解析");
        header.entry_array_crc32 = diskedit_core::table::crc32(&array);

        assert_eq!(
            copy_unadopted_entries(&header, &array, &[]),
            UnadoptedEntries::NoExtra
        );
        assert_eq!(
            copy_unadopted_entries(&header, &array[..array.len() - 1], &[]),
            UnadoptedEntries::Unknown,
            "截断数组不能证明最后一项为空"
        );
        let mut bad_crc = array.clone();
        bad_crc[0] = 1;
        assert_eq!(
            copy_unadopted_entries(&header, &bad_crc, &[]),
            UnadoptedEntries::Unknown
        );

        header.number_of_partition_entries = MAX_ENTRIES + 1;
        assert_eq!(
            copy_unadopted_entries(&header, &array, &[]),
            UnadoptedEntries::Unknown,
            "超过解析上限的后续项不能被当成不存在"
        );

        assert_eq!(
            unadopted_entries(&[], None, &[], None, &[]),
            UnadoptedEntries::NoExtra,
            "头本身不可解析时不制造隐藏条目 Unknown"
        );
    }

    #[test]
    fn divergent_backup_entries_remain_visible_to_table_observation() {
        let (mut image, layout) = gpt_image_with_total(16 << 20);
        install_extra_backup_entry(&mut image, &layout);

        let handle = Recording {
            bytes: image,
            reads: std::cell::RefCell::new(Vec::new()),
        };
        let TableView::Gpt(view) = observed_view(&handle, Some(512)).expect("观察不应失败")
        else {
            panic!("主备头均可解析时应得到主视图");
        };
        assert!(
            view.issues
                .contains(&diskedit_core::table::gpt::HeaderIssue::CopiesDiverge),
            "必须保留主备条目分歧：{:?}",
            view.issues
        );
        assert!(view.partitions.is_empty(), "主视图仍只含主副本条目");
        assert!(view.unadopted_entries);
    }

    fn test_gpt_header() -> GptHeader {
        GptHeader::parse(&{
            let (image, layout) = gpt_image_with_default_layout();
            image[layout.primary_header().start() as usize
                ..layout.primary_header().start() as usize + 512]
                .to_vec()
        })
        .expect("测试头可解析")
    }

    fn certified_entry_array(
        header: &GptHeader,
        installed: &[PartitionEntry],
    ) -> (GptHeader, Vec<u8>) {
        assert!(installed.len() <= MAX_ENTRIES as usize);
        let mut entries = vec![PartitionEntry::EMPTY; MAX_ENTRIES as usize];
        entries[..installed.len()].clone_from_slice(installed);
        let raw = diskedit_core::table::gpt::entries::serialize_entries(
            &entries,
            header.number_of_partition_entries,
            header.size_of_partition_entry,
            512,
        )
        .expect("测试数组可序列化");
        let logical =
            header.number_of_partition_entries as usize * header.size_of_partition_entry as usize;
        let mut candidate = header.clone();
        candidate.entry_array_crc32 = diskedit_core::table::crc32(&raw[..logical]);
        (candidate, raw)
    }

    fn defined_entry(start: u64, end: u64) -> PartitionEntry {
        diskedit_core::table::edit::new_entry(
            start,
            end,
            Guid([0x83; 16]),
            Guid([0x11; 16]),
            "adopted",
        )
    }

    fn residual_entry(start: u64, end: u64) -> PartitionEntry {
        PartitionEntry {
            starting_lba: start,
            ending_lba: end,
            ..PartitionEntry::EMPTY
        }
    }

    #[test]
    fn unadopted_backup_residual_range_without_adopted_coverage_is_extra() {
        let residual = residual_entry(2048, 4095);
        assert!(!diskedit_core::table::gpt::entries::is_used(&residual));
        let (header, raw) = certified_entry_array(&test_gpt_header(), &[residual]);

        assert_eq!(
            unadopted_entries(&[], None, &[], Some(&header), &raw),
            UnadoptedEntries::Extra
        );
    }

    #[test]
    fn adopted_residual_range_covers_a_defined_candidate_with_the_same_extent() {
        let residual = residual_entry(2048, 4095);
        let (header, raw) = certified_entry_array(&test_gpt_header(), &[defined_entry(2048, 4095)]);

        assert_eq!(
            unadopted_entries(&[residual], None, &[], Some(&header), &raw),
            UnadoptedEntries::NoExtra
        );
    }

    #[test]
    fn same_lba_extents_with_different_metadata_are_not_extra_occupancy() {
        let header = test_gpt_header();
        let adopted = vec![defined_entry(2048, 4095)];

        for mutate in 0..4 {
            let mut divergent = adopted[0].clone();
            match mutate {
                0 => {
                    divergent.name =
                        diskedit_core::table::gpt::entries::PartitionName::from_str_lossy("renamed")
                }
                1 => divergent.attributes = 1 << 60,
                2 => divergent.partition_type_guid = Guid([0x0c; 16]),
                3 => divergent.unique_partition_guid = Guid([0x22; 16]),
                _ => unreachable!(),
            }
            let (header, raw) = certified_entry_array(&header, &[divergent]);
            assert_eq!(
                copy_unadopted_entries(&header, &raw, &adopted),
                UnadoptedEntries::NoExtra,
                "仅元数据分歧不是遗漏的占用区间（case {mutate}）"
            );
        }

        // 同 index 但移动后的区间不能被“忽略所有同 index 差异”吞掉。
        let (header, raw) = certified_entry_array(&header, &[defined_entry(5000, 7000)]);
        assert_eq!(
            copy_unadopted_entries(&header, &raw, &adopted),
            UnadoptedEntries::Extra,
            "当前视图未覆盖的移动区间仍是 Extra"
        );

        // 反向：未采纳副本的大区间若包含当前集合的空洞，不能因为每个当前条目
        // 都能在同 index 找到对应物就忽略；当前多个条目连续覆盖时才可证明完整。
        let adopted_split = vec![defined_entry(2048, 3000), defined_entry(3001, 4095)];
        let (header, raw) = certified_entry_array(&header, &[defined_entry(2048, 4095)]);
        assert_eq!(
            copy_unadopted_entries(&header, &raw, &adopted_split),
            UnadoptedEntries::NoExtra,
            "当前多个条目连续覆盖同一区间时没有遗漏"
        );
        let adopted_gapped = vec![defined_entry(2048, 3000), defined_entry(3002, 4095)];
        assert_eq!(
            copy_unadopted_entries(&header, &raw, &adopted_gapped),
            UnadoptedEntries::Extra,
            "当前集合未覆盖的 LBA 空洞仍是 Extra"
        );

        let adopted_prefix_missing = vec![defined_entry(2049, 4095)];
        assert_eq!(
            copy_unadopted_entries(&header, &raw, &adopted_prefix_missing),
            UnadoptedEntries::Extra,
            "候选区间起点未覆盖时不能因其余部分重叠而放行"
        );
        let adopted_suffix_missing = vec![defined_entry(2048, 3000)];
        assert_eq!(
            copy_unadopted_entries(&header, &raw, &adopted_suffix_missing),
            UnadoptedEntries::Extra,
            "只覆盖候选区间前缀时，剩余末端仍是 Extra"
        );

        let mut widened = header.clone();
        widened.size_of_partition_entry = 256;
        let mut tail_divergent = adopted[0].clone();
        tail_divergent.tail = vec![0xa5; 256 - diskedit_core::table::ENTRY_MIN_BYTES];
        let (header, raw) = certified_entry_array(&widened, &[tail_divergent]);
        assert_eq!(
            copy_unadopted_entries(&header, &raw, &adopted),
            UnadoptedEntries::NoExtra,
            "条目 tail 差异本身不是额外 LBA 占用"
        );
    }

    #[test]
    fn inverted_candidate_range_is_extra_even_when_adopted_has_the_same_lbas() {
        let mut inverted = defined_entry(4095, 2048);
        let adopted = vec![inverted.clone()];
        let (header, raw) = certified_entry_array(&test_gpt_header(), &[inverted.clone()]);
        assert_eq!(
            copy_unadopted_entries(&header, &raw, &adopted),
            UnadoptedEntries::Extra
        );

        inverted.partition_type_guid = Guid::ZERO;
        let (header, raw) = certified_entry_array(&header, &[inverted]);
        assert_eq!(
            copy_unadopted_entries(&header, &raw, &[]),
            UnadoptedEntries::Extra,
            "零类型残留的倒置区间仍须拒绝"
        );
    }

    #[test]
    fn geometrically_invalid_backup_with_valid_entries_still_counts_as_unadopted() {
        let (mut image, layout) = gpt_image_with_total(16 << 20);
        install_extra_backup_entry(&mut image, &layout);
        // 只破坏备份头的反向指针并重算头 CRC：数组 CRC 与条目仍完整可信。
        let backup = layout.backup_header().start() as usize;
        image[backup + 24..backup + 32].copy_from_slice(&1u64.to_le_bytes());
        repair_header_crc(&mut image, backup);
        let handle = Recording {
            bytes: image,
            reads: std::cell::RefCell::new(Vec::new()),
        };
        let TableView::Gpt(view) = observed_view(&handle, Some(512)).expect("主副本应可用")
        else {
            panic!("主副本应被选中");
        };
        assert!(view.issues.contains(&HeaderIssue::BackupUnreadable));
        assert!(
            view.unadopted_entries,
            "备份几何无效不等于其有效数组中的独有条目可以忽略"
        );
    }

    #[test]
    fn primary_copy_failures_fall_back_to_the_complete_backup_without_trusting_bad_geometry() {
        let cases: [&str; 3] = ["header-crc", "entry-count", "array-location"];
        for case in cases {
            let (mut image, layout) = gpt_image_with_default_layout();
            let primary = layout.primary_header().start() as usize;
            match case {
                "header-crc" => image[primary + 16] ^= 0xFF,
                "entry-count" => {
                    image[primary + 80..primary + 84]
                        .copy_from_slice(&(MAX_ENTRIES + 1).to_le_bytes());
                    repair_header_crc(&mut image, primary);
                }
                "array-location" => {
                    rewrite_declared_entry_lba(&mut image, primary as u64, u64::MAX - 1);
                }
                other => unreachable!("{other}"),
            }
            let handle = Recording {
                bytes: image,
                reads: std::cell::RefCell::new(Vec::new()),
            };
            let GptRead::Hit(view) = read_gpt(&handle, 512).expect("读取不应失败") else {
                panic!("{case}: 主副本局部损坏不得阻断完整备份");
            };
            assert!(
                view.issues.contains(&HeaderIssue::PrimaryUnreadable),
                "{case}: {view:?}"
            );
            assert_eq!(
                view.unadopted_entries,
                case != "header-crc",
                "{case}: 只有头本身不可解析才不单独制造 Unknown；可解析头的超限/不可读数组不能被当成无额外项"
            );
            let primary_array_offset = layout.primary_array().start();
            assert!(
                !handle
                    .reads
                    .borrow()
                    .iter()
                    .any(|(offset, len)| *offset == primary_array_offset
                        && *len == (MAX_ENTRIES as usize * 128)),
                "{case}: 不可信主数组不得按其几何读取：{:?}",
                handle.reads.borrow()
            );
        }
    }

    #[test]
    fn both_gpt_copies_damaged_are_not_a_usable_table() {
        let (mut image, layout) = gpt_image_with_default_layout();
        image[layout.primary_header().start() as usize + 16] ^= 0xFF;
        image[layout.backup_header().start() as usize + 16] ^= 0xFF;
        let handle = Recording {
            bytes: image,
            reads: std::cell::RefCell::new(Vec::new()),
        };
        assert!(matches!(read_gpt(&handle, 512), Ok(GptRead::Damaged(_))));

        let observed = observed_view(&handle, Some(512)).expect("读取本身不应失败");
        assert!(
            matches!(observed, TableView::Damaged { .. }),
            "保护 MBR 下双副本损坏必须是 Damaged：{observed:?}"
        );
    }

    #[test]
    fn missing_primary_signature_with_a_damaged_backup_is_not_none() {
        let (mut image, layout) = gpt_image_with_default_layout();
        image[layout.primary_header().start() as usize
            ..layout.primary_header().start() as usize + 8]
            .fill(0);
        image[layout.backup_header().start() as usize + 16] ^= 0xFF;
        let handle = Recording {
            bytes: image,
            reads: std::cell::RefCell::new(Vec::new()),
        };
        assert!(matches!(read_gpt(&handle, 512), Ok(GptRead::Damaged(_))));
        assert!(matches!(
            observed_view(&handle, Some(512)),
            Ok(TableView::Damaged { .. })
        ));
    }

    #[test]
    fn an_unsigned_disk_is_still_absent_after_checking_the_backup() {
        let handle = Recording {
            bytes: vec![0u8; 1 << 20],
            reads: std::cell::RefCell::new(Vec::new()),
        };
        assert!(matches!(read_gpt(&handle, 512), Ok(GptRead::Absent)));
        assert!(matches!(
            observed_view(&handle, Some(512)),
            Ok(TableView::None)
        ));
    }

    #[test]
    fn ambiguous_mbr_candidates_are_refused_unless_the_sector_is_explicit() {
        let handle = mbr_image_sector(&[(0x83, 34, 100)], 2048, 4096);
        let geometry = GeometryContext::resolve_override(&handle, None).expect("镜像几何可解析");
        let error = observe(&handle, &geometry).expect_err("4K MBR 在候选下不唯一必须拒绝");
        let ObserveError::AmbiguousSector { candidates } = error else {
            panic!("应报告候选扇区歧义：{error:?}");
        };
        assert!(candidates.contains(&512), "{candidates:?}");
        assert!(candidates.contains(&4096), "{candidates:?}");

        let geometry =
            GeometryContext::resolve_override(&handle, Some(4096)).expect("显式几何可解析");
        let observed = observe(&handle, &geometry).expect("显式扇区应唯一确定 MBR");
        assert_eq!(
            observed.geometry.source(),
            super::super::SectorSource::ExplicitRequest
        );
        let TableView::Mbr(view) = observed.view else {
            panic!("应得到 MBR 视图");
        };
        assert_eq!(view.sector_size, 4096);
        assert_eq!(view.partitions[0].first_lba, 34);
        assert_eq!(view.partitions[0].base_bytes, 34 * 4096);
    }

    #[test]
    fn explicit_sector_resolves_a_512_mbr_that_would_otherwise_be_ambiguous() {
        let handle = mbr_image(&[(0x83, 2048, 1024)], 8192);
        let geometry = GeometryContext::resolve_override(&handle, None).expect("镜像几何可解析");
        assert!(matches!(
            observe(&handle, &geometry),
            Err(ObserveError::AmbiguousSector { .. })
        ));
        let geometry =
            GeometryContext::resolve_override(&handle, Some(512)).expect("显式几何可解析");
        let observed = observe(&handle, &geometry).expect("显式 512 应读出 MBR");
        let TableView::Mbr(view) = observed.view else {
            panic!("应得到 MBR 视图");
        };
        assert_eq!(view.sector_size, 512);
        assert_eq!(view.partitions[0].base_bytes, 2048 * 512);
    }

    #[test]
    fn empty_mbr_keeps_the_image_default_sector_without_claiming_a_unique_probe() {
        let handle = mbr_image(&[], 8192);
        let geometry = GeometryContext::resolve_override(&handle, None).expect("镜像几何可解析");
        let observed = observe(&handle, &geometry).expect("空 MBR 没有分区几何冲突");
        assert_eq!(observed.geometry.sector_size(), 512);
        assert_eq!(
            observed.geometry.source(),
            super::super::SectorSource::ImageDefault
        );
        let TableView::Mbr(view) = observed.view else {
            panic!("应得到空 MBR 视图");
        };
        assert!(view.partitions.is_empty());
    }
    #[test]
    fn damaged_mbr_candidates_do_not_share_a_geometry_signature_with_clean_ones() {
        let clean = MbrView {
            sector_size: 512,
            partitions: Vec::new(),
            damage: None,
            stamp_regions: Vec::new(),
        };
        let damaged = MbrView {
            sector_size: 4096,
            partitions: Vec::new(),
            damage: Some("MBR entry claims a range outside the container".to_owned()),
            stamp_regions: Vec::new(),
        };
        let views = [(512u64, clean), (4096, damaged)];
        let refs: Vec<&(u64, MbrView)> = views.iter().collect();
        assert_eq!(
            distinct_mbr_geometries(&refs).len(),
            2,
            "损伤结论不同的 MBR 候选必须被视为不同几何而不是同一空表"
        );
    }
}
