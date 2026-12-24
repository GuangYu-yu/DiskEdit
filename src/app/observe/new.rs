//! `new` 的写侧现场：表区字节、覆盖探测所需的比较区间、写前摘要与记录状态。
//!
//! 判定层需要"表区长什么样""哪些字节将被覆盖""盘上有没有未收尾的记录"。
//! 这些事实一次采齐，避免判定与执行之间再读同一批扇区。

use std::path::PathBuf;

use diskedit_core::fingerprint::Fingerprint;
use diskedit_core::record;
use diskedit_core::region::{Region, RegionSet};
use diskedit_core::table::Guid;
use diskedit_core::table::create;
use diskedit_core::table::stamp::{TableSnapshot, table_stamp};

use crate::platform::{
    MountControl, Occupancy, OccupancyProbe, RecordStore, TargetHandle, TargetIo, ToolRunner,
};

use super::records::RecordState;
use super::snapshot::{
    CaptureError, PartitionUsageFacts, Probe, TargetFacts, open_target, opened_partition_node,
    partition_facts_for_view, record_state,
};
use super::table::{self, TableView};
use super::{Command, Request, TableFormat};

/// 一段被采集的表区字节。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CapturedRegion {
    /// 冲突消息里对这段区间的称呼。
    pub label: &'static str,
    pub region: Region,
    pub bytes: Vec<u8>,
}

/// 盘上已有的记录。
#[derive(Clone, Debug)]
pub struct PriorRecord {
    /// 记录体绑定的目标身份；续跑准入必须与当前目标一致。
    pub target: Fingerprint,
    /// 记录绑定的摘要。
    pub plan_digest: [u8; 32],
    /// 最后一帧是否已终结。
    pub pending: bool,
    /// 最近一条阶段意图帧的完整字节（含阶段请求摘要附件）；非不可逆占位同样提供阶段绑定凭证。
    pub intent: Option<Vec<u8>>,
    /// 记录含有可回放的表区原像；表事务未结清时不能直接进入剩余内容阶段。
    pub table_preimage: bool,
    /// 首帧是否为建表意图；其他命令的表记录不能被 `new` 接管。
    pub create_intent: bool,
    /// 可续跑搬移意图中保存的块大小。
    pub relocation_chunk: Option<u64>,
}

impl PriorRecord {
    /// 记录中是否已有与 `intent` 完全匹配且带完成帧的不可逆意图。
    ///
    /// 不可逆帧配对与执行端 `RecordSession` 共用 core 同一份规则；记录未落盘、
    /// 不可解码或非 pending 时不证明完成。
    pub fn content_completed(&self, record_bytes: Option<&[u8]>, intent: &[u8]) -> bool {
        if !self.pending {
            return false;
        }
        let Some(bytes) = record_bytes else {
            return false;
        };
        let Ok(decoded) = record::decode(bytes) else {
            return false;
        };
        diskedit_core::record::pair_irreversible_intents(&decoded.frames).is_ok_and(|entries| {
            entries
                .iter()
                .any(|(entry, completed)| *completed && entry.as_slice() == intent)
        })
    }
}

/// 记录无法采用的原因；`foreign` 由 core 的 `record::has_foreign_magic` 判定：前缀不少于 4 字节且非 `DREC`。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PriorReadError {
    pub message: String,
    pub foreign: bool,
}

/// 记录的存在形态。
#[derive(Clone, Debug)]
pub enum PriorState {
    Absent,
    Present(PriorRecord),
    /// 记录文件存在但无法解码，附给用户的原因与格式分类。
    Unreadable {
        why: PriorReadError,
    },
}

impl PriorState {
    /// 续跑同一条搬移记录时要沿用的块大小。
    ///
    /// 搬移摘要包含块大小；重算计划时不继承上次的值，摘要就对不上，记录只能被
    /// 放弃。没有可续跑的搬移记录时用调用方给的默认值。
    pub fn resume_chunk(&self, default: u64) -> u64 {
        match self {
            Self::Present(record) if record.pending => record.relocation_chunk.unwrap_or(default),
            Self::Present(_) | Self::Absent | Self::Unreadable { .. } => default,
        }
    }
}

/// `new` 消费的现场。
#[derive(Clone, Debug)]
pub struct NewSnapshot {
    pub target: TargetFacts,
    pub occupancy: Occupancy,
    pub partition_usage: Probe<Vec<PartitionUsageFacts>>,
    pub record: RecordState,
    pub prior: PriorState,
    pub table: TableView,
    /// 目标本身是不是块设备上的分区节点。
    pub is_partition_node: bool,
    /// 覆盖探测与冲突判定共享的比较区间，按起点升序。
    pub captured: Vec<CapturedRegion>,
    /// 当前表区摘要；区间由同一份表视图与本次采集区域在构造写上下文时取出。
    pub stamp: [u8; 32],
    /// 写前表区摘要（含采样区间）：无未结表原像时等于当前 `stamp`；有 pending 表
    /// 原像时按记录原像还原摘要窗口后计算，供表写计划写前闸复核。
    pub pre_write_stamp: TableSnapshot,
    /// 未收尾建表记录里的写后表段；续跑必须沿用这些字节。
    pub resume_segments: Option<Vec<CapturedRegion>>,
    /// 本次建表需要清掉的旧 GPT 头签名绝对偏移（按全部允许扇区布局枚举）。
    pub signature_sites: Vec<u64>,
    /// 新 GPT 的磁盘 GUID；由宿主随机源生成，判定层只使用。
    pub disk_guid: Guid,
}

/// 采集 `new` 的现场。
pub fn capture_new<
    P: TargetIo + RecordStore + OccupancyProbe + MountControl + ToolRunner + ?Sized,
>(
    platform: &P,
    request: &Request,
) -> Result<NewSnapshot, CaptureError> {
    let target = open_target(platform, request)?;
    let handle = platform.open_target_read_only(&target.path)?;
    let Command::New { table, .. } = request.command() else {
        return Err(CaptureError::Unreadable {
            why: "capture_new called for a different command".to_owned(),
        });
    };
    let format = *table;
    let observed = table::observe(handle.as_ref(), &target.geometry)?;
    let target = TargetFacts {
        geometry: observed.geometry,
        ..target
    };
    let sector_size = target.sector_size();
    let table_view = observed.view;
    let record = record_state(platform, &target)?;
    let occupancy = platform.occupancy(&target.path)?;
    let partition_usage = partition_facts_for_view(platform, &target, &table_view);
    let is_partition_node = opened_partition_node(&target)?;
    let (captured, signature_sites) = match format {
        TableFormat::Gpt => capture_gpt(handle.as_ref(), target.bytes, sector_size)?,
        TableFormat::Mbr => capture_mbr(handle.as_ref(), target.bytes, sector_size)?,
    };
    let stamp = new_stamp_of(
        handle.as_ref(),
        target.bytes,
        sector_size,
        &table_view,
        &captured,
    )?;
    // 同一条记录只解码一次：这一份结果同时用来判形态与取续跑段。
    let decoded = record.bytes.as_ref().map(|bytes| record::decode(bytes));
    let prior = match &decoded {
        // 没有字节时跳过解码，形态只按读取失败与缺失区分。
        None => prior_state(&record),
        Some(Ok(decoded)) => prior_from_decoded(decoded),
        Some(Err(error)) => unreadable(
            error.to_string(),
            record::has_foreign_magic(record.bytes.as_deref().unwrap_or_default()),
        ),
    };
    let resume_segments = match (&prior, decoded) {
        (PriorState::Present(prior), Some(Ok(decoded))) if prior.pending && prior.create_intent => {
            Some(decoded)
        }
        _ => None,
    }
    .map(|decoded| {
        decoded
            .frames
            .iter()
            .filter(|frame| frame.kind == record::FrameKind::Preimage)
            .flat_map(|frame| frame.regions.iter())
            .map(|region| {
                let start = region.offset;
                let len = region.len;
                let bytes = region.after.clone();
                if bytes.len() as u64 != len {
                    return Err(CaptureError::Unreadable {
                        why: "the pending create-table record has no complete postimage".to_owned(),
                    });
                }
                Ok(CapturedRegion {
                    label: "recorded table segment",
                    region: Region::sized(start, len).expect("recorded region was validated"),
                    bytes,
                })
            })
            .collect::<Result<Vec<_>, _>>()
    })
    .transpose()?;
    let resuming_create = resume_segments
        .as_ref()
        .is_some_and(|segments| !segments.is_empty());
    let disk_guid = if resuming_create {
        Guid::ZERO
    } else {
        random_guid(platform)?
    };
    let pre_write_stamp = pre_write_table_snapshot(
        handle.as_ref(),
        new_stamp_regions(target.bytes, sector_size, &table_view, &captured)?,
        stamp,
        &prior,
        record.bytes.as_deref(),
    )?;
    Ok(NewSnapshot {
        target,
        occupancy,
        partition_usage,
        record,
        prior,
        table: table_view,
        is_partition_node,
        captured,
        stamp,
        pre_write_stamp,
        resume_segments,
        signature_sites,
        disk_guid,
    })
}

/// RFC 4122 版本 4 的 GUID；熵只从平台端口取。
fn random_guid<P: ToolRunner + ?Sized>(platform: &P) -> Result<Guid, CaptureError> {
    let mut bytes = platform
        .entropy(16)
        .map_err(|error| CaptureError::Unreadable {
            why: error.to_string(),
        })?;
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    Ok(Guid(bytes.try_into().expect("熵长度为 16")))
}

fn capture_gpt(
    handle: &dyn TargetHandle,
    total_bytes: u64,
    sector_size: u64,
) -> Result<(Vec<CapturedRegion>, Vec<u64>), CaptureError> {
    let Ok(layout) = create::gpt_layout(total_bytes, sector_size) else {
        return Ok((Vec::new(), Vec::new()));
    };
    let labels = [
        "protective MBR",
        "primary GPT header",
        "primary entry array",
        "backup entry array",
        "backup GPT header",
    ];
    let mut captured = Vec::new();
    for (label, region) in labels.into_iter().zip(layout.regions()) {
        let bytes = read_region(handle, region)?;
        captured.push(CapturedRegion {
            label,
            region,
            bytes,
        });
    }
    let mut sites = Vec::new();
    for offset in create::signature_sites(total_bytes, sector_size) {
        if layout
            .regions()
            .iter()
            .any(|region| region.contains_offset(offset))
        {
            continue;
        }
        sites.push(offset);
        let len = 8u64.min(total_bytes.saturating_sub(offset));
        if len == 0 {
            continue;
        }
        let region = Region::sized(offset, len).expect("旧 GPT 签名站点区间自洽");
        let bytes = read_region(handle, region)?;
        captured.push(CapturedRegion {
            label: "candidate GPT signature site",
            region,
            bytes,
        });
    }
    Ok((captured, sites))
}

fn capture_mbr(
    handle: &dyn TargetHandle,
    total_bytes: u64,
    sector_size: u64,
) -> Result<(Vec<CapturedRegion>, Vec<u64>), CaptureError> {
    if total_bytes / sector_size < 3 {
        return Ok((Vec::new(), Vec::new()));
    }
    let last_lba = total_bytes / sector_size - 1;
    let mut regions = Vec::new();
    for (label, lba) in [
        ("the MBR sector", 0u64),
        ("the GPT header sector this msdos table zeros", 1),
        ("the last sector this msdos table zeros", last_lba),
    ] {
        let start = lba.saturating_mul(sector_size);
        let len = sector_size.min(total_bytes.saturating_sub(start));
        let region = Region::sized(start, len).expect("区间自洽");
        regions.push((label, region));
    }
    let mut sites = Vec::new();
    for offset in create::signature_sites(total_bytes, sector_size) {
        let covered = regions
            .iter()
            .any(|(_, region)| region.contains_offset(offset));
        if covered {
            continue;
        }
        sites.push(offset);
        let len = 8u64.min(total_bytes.saturating_sub(offset));
        let region = Region::sized(offset, len).expect("区间自洽");
        regions.push(("candidate GPT signature site", region));
    }
    regions.sort_by_key(|(_, region)| region.start());
    let captured = regions
        .into_iter()
        .map(|(label, region)| {
            let bytes = read_region(handle, region)?;
            Ok(CapturedRegion {
                label,
                region,
                bytes,
            })
        })
        .collect::<Result<Vec<_>, CaptureError>>()?;
    Ok((captured, sites))
}

/// 写前表摘要：pending 记录带可回滚表原像时，把记录原像字节叠回当前 `regions`
/// 字节后重算 `TableSnapshot`；无原像时直接以 `current_digest` 与 `regions` 构造，
/// 不向句柄发起额外读取。执行端写前闸对相同 `regions` 重读并叠同一组原像后比对。
pub fn pre_write_table_snapshot(
    handle: &dyn TargetHandle,
    regions: Vec<Region>,
    current_digest: [u8; 32],
    prior: &PriorState,
    record_bytes: Option<&[u8]>,
) -> Result<TableSnapshot, CaptureError> {
    let preimages: Vec<diskedit_core::record::Preimage> = match prior {
        PriorState::Present(record) if record.pending => record_bytes
            .and_then(|bytes| record::decode(bytes).ok())
            .map(|decoded| {
                decoded
                    .frames
                    .iter()
                    .filter(|frame| frame.is_restorable_preimage())
                    .flat_map(|frame| frame.regions.iter().cloned())
                    .collect()
            })
            .unwrap_or_default(),
        PriorState::Present(_) | PriorState::Absent | PriorState::Unreadable { .. } => Vec::new(),
    };
    if preimages.is_empty() {
        return Ok(TableSnapshot::from_digest(current_digest, regions));
    }
    let current = regions
        .iter()
        .copied()
        .map(|region| read_region(handle, region))
        .collect::<Result<Vec<_>, CaptureError>>()?;
    let restored =
        diskedit_core::table::stamp::reconstruct_stamp_parts(&regions, &current, &preimages);
    let parts: Vec<&[u8]> = restored.iter().map(Vec::as_slice).collect();
    Ok(TableSnapshot::from_parts(regions, &parts))
}

impl NewSnapshot {
    /// 写前表摘要（含采样区间）；表写构造器据此构造写前闸期望摘要。
    pub fn pre_write_table_stamp(&self) -> TableSnapshot {
        self.pre_write_stamp.clone()
    }
}

fn new_stamp_of(
    handle: &dyn TargetHandle,
    total_bytes: u64,
    sector_size: u64,
    view: &TableView,
    captured: &[CapturedRegion],
) -> Result<[u8; 32], CaptureError> {
    let regions = new_stamp_regions(total_bytes, sector_size, view, captured)?;
    let bytes = regions
        .iter()
        .copied()
        .map(|region| read_region(handle, region))
        .collect::<Result<Vec<_>, CaptureError>>()?;
    let parts: Vec<&[u8]> = bytes.iter().map(Vec::as_slice).collect();
    Ok(table_stamp(&parts))
}

/// 建表可能替换任何现有表副本；已识别的 EBR、默认 GPT 写段与本次全部 MBR
/// 采集/清除区域都必须覆盖。`captured` 与判定层实际生成的写段同源。
pub fn new_stamp_regions(
    total_bytes: u64,
    sector_size: u64,
    view: &TableView,
    captured: &[CapturedRegion],
) -> Result<Vec<Region>, CaptureError> {
    let mut regions = stamp_regions(total_bytes, sector_size, view)?;
    if view.stamp_regions().is_some() {
        regions.extend(default_creation_regions(total_bytes, sector_size)?);
    }
    regions.extend(captured.iter().map(|captured| captured.region));
    Ok(RegionSet::from_regions(regions).iter().collect())
}

pub(crate) fn stamp_of(
    handle: &dyn TargetHandle,
    total_bytes: u64,
    sector_size: u64,
    view: &TableView,
) -> Result<[u8; 32], CaptureError> {
    let snapshot = table_snapshot(handle, total_bytes, sector_size, view)?;
    Ok(snapshot.digest())
}

/// 读取视图确定的表区；没有完整表视图时覆盖新建 GPT/MBR 的固定写入位置。
pub fn table_snapshot(
    handle: &dyn TargetHandle,
    total_bytes: u64,
    sector_size: u64,
    view: &TableView,
) -> Result<TableSnapshot, CaptureError> {
    let regions = stamp_regions(total_bytes, sector_size, view)?;
    let bytes = regions
        .iter()
        .copied()
        .map(|region| read_region(handle, region))
        .collect::<Result<Vec<_>, CaptureError>>()?;
    let parts: Vec<&[u8]> = bytes.iter().map(Vec::as_slice).collect();
    Ok(TableSnapshot::from_parts(regions, &parts))
}

/// 计划构造与执行端共同使用的区间来源。
pub fn stamp_regions(
    total_bytes: u64,
    sector_size: u64,
    view: &TableView,
) -> Result<Vec<Region>, CaptureError> {
    if let Some(regions) = view.stamp_regions() {
        return Ok(regions.to_vec());
    }
    if total_bytes == 0 || sector_size == 0 {
        return Ok(Vec::new());
    }
    let mut regions = default_creation_regions(total_bytes, sector_size)?;
    if total_bytes >= 3 * sector_size {
        for lba in [0, 1, total_bytes / sector_size - 1] {
            let start = lba * sector_size;
            let len = sector_size.min(total_bytes - start);
            regions.push(Region::sized(start, len).expect("region is within the target"));
        }
    }
    for offset in create::signature_sites(total_bytes, sector_size) {
        let len = 8u64.min(total_bytes.saturating_sub(offset));
        regions.push(Region::sized(offset, len).expect("signature site is within the target"));
    }
    Ok(diskedit_core::region::RegionSet::from_regions(regions)
        .iter()
        .collect())
}

fn default_creation_regions(
    total_bytes: u64,
    sector_size: u64,
) -> Result<Vec<Region>, CaptureError> {
    if total_bytes == 0 || sector_size == 0 {
        return Ok(Vec::new());
    }
    match create::gpt_layout(total_bytes, sector_size) {
        Ok(layout) => Ok(layout.regions().to_vec()),
        Err(_) if total_bytes >= create::MBR_SECTOR_BYTES as u64 => Ok(vec![
            Region::sized(0, create::MBR_SECTOR_BYTES as u64).expect("MBR region is valid"),
        ]),
        Err(_) => Ok(Vec::new()),
    }
}

pub(super) fn read_region(
    handle: &dyn TargetHandle,
    region: Region,
) -> Result<Vec<u8>, CaptureError> {
    let len = usize::try_from(region.len()).map_err(|_| CaptureError::Unreadable {
        why: "region length does not fit this platform".to_owned(),
    })?;
    let mut bytes = vec![0u8; len];
    let mut filled = 0;
    while filled < bytes.len() {
        let at =
            region
                .start()
                .checked_add(filled as u64)
                .ok_or_else(|| CaptureError::Unreadable {
                    why: "read offset overflow".to_owned(),
                })?;
        let read =
            handle
                .read_at(at, &mut bytes[filled..])
                .map_err(|error| CaptureError::Unreadable {
                    why: error.to_string(),
                })?;
        if read == 0 {
            return Err(CaptureError::Unreadable {
                why: format!("reading {} bytes at {at} ended early", bytes.len()),
            });
        }
        filled += read;
    }
    Ok(bytes)
}

/// 记录形态的判定：只接受完整解码的当前格式记录，按最后一帧是否终结与首帧意图归档。
fn prior_from_decoded(decoded: &record::DecodedRecord) -> PriorState {
    let pending = decoded
        .frames
        .last()
        .map(|frame| !frame.kind.is_terminal())
        .unwrap_or(true);
    PriorState::Present(PriorRecord {
        target: decoded.body.target,
        plan_digest: decoded.body.plan_digest,
        pending,
        intent: decoded
            .frames
            .iter()
            .rev()
            .find(|frame| frame.kind == record::FrameKind::Intent)
            .map(|frame| frame.intent.clone()),
        table_preimage: decoded
            .frames
            .iter()
            .any(|frame| frame.kind == record::FrameKind::Preimage && !frame.regions.is_empty()),
        create_intent: decoded.frames.first().is_some_and(|frame| {
            frame.kind == record::FrameKind::Intent
                && !frame.irreversible
                && frame.intent == record::CREATE_TABLE_INTENT
        }),
        relocation_chunk: record::resumable_relocation_chunk(&decoded.frames),
    })
}

fn unreadable(message: String, foreign: bool) -> PriorState {
    PriorState::Unreadable {
        why: PriorReadError { message, foreign },
    }
}

pub(super) fn prior_state(record: &RecordState) -> PriorState {
    let Some(bytes) = record.bytes.as_ref() else {
        // 记录位置已知而读取失败时，不能当成"没有记录"：写路径会据此继续。
        return match (record.file.as_ref(), record.unavailable.as_ref()) {
            (Some(_), Some(why)) => unreadable(why.clone(), false),
            _ => PriorState::Absent,
        };
    };
    match record::decode(bytes) {
        Ok(decoded) => prior_from_decoded(&decoded),
        Err(error) => unreadable(error.to_string(), record::has_foreign_magic(bytes)),
    }
}

/// 记录文件的目录与路径；执行器写记录前使用。
pub fn record_paths(
    platform: &dyn RecordStore,
    identity: diskedit_core::fingerprint::Fingerprint,
) -> Option<(PathBuf, PathBuf)> {
    let root = platform.state_root()?;
    let directory = super::records::directory(&root, identity);
    let file = super::records::record_file(&directory);
    Some((directory, file))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::observe::TargetSpec;

    fn record(bytes: Option<Vec<u8>>, unavailable: Option<&str>) -> RecordState {
        RecordState {
            directory: Some(PathBuf::from("/state/images/key")),
            directory_exists: true,
            file: Some(PathBuf::from("/state/images/key/record")),
            bytes,
            unavailable: unavailable.map(str::to_owned),
        }
    }

    #[test]
    fn tiny_mbr_stamp_regions_cover_all_captured_write_sectors() {
        let sector_size = 512;
        let total_bytes = 3 * sector_size;
        let mut image = vec![0u8; total_bytes as usize];
        image[510] = 0x55;
        image[511] = 0xAA;
        let platform = crate::platform::testing::FakePlatform::with_target(image.clone());
        let handle = platform
            .open_target_read_only(std::path::Path::new("memory"))
            .expect("内存镜像应可打开");
        let (captured, _) = capture_mbr(handle.as_ref(), total_bytes, sector_size)
            .expect("小 MBR 目标的三个扇区都应可采集");
        assert_eq!(captured.len(), 3);
        let geometry = crate::app::observe::GeometryContext::resolve_override(
            handle.as_ref(),
            Some(sector_size),
        )
        .expect("测试几何应可解析");
        let view = table::observe(handle.as_ref(), &geometry)
            .expect("带签名的小 MBR 应可观察")
            .view;
        let TableView::Mbr(mbr_view) = &view else {
            panic!("应得到已识别 MBR 视图");
        };
        assert_eq!(mbr_view.stamp_regions.len(), 1, "旧视图只覆盖 LBA0");
        let regions =
            new_stamp_regions(total_bytes, sector_size, &view, &captured).expect("区间应可合并");
        let covered = RegionSet::from_regions(regions.clone());
        for captured in &captured {
            assert!(
                covered.covers(captured.region),
                "写段 {:?} 未被摘要区间完整覆盖：{regions:?}",
                captured.region
            );
        }
        let digest = new_stamp_of(handle.as_ref(), total_bytes, sector_size, &view, &captured)
            .expect("摘要应可计算");
        let expected_parts: Vec<&[u8]> = regions
            .iter()
            .map(|region| {
                let start = region.start() as usize;
                let end = region.end() as usize;
                &image[start..end]
            })
            .collect();
        assert_eq!(digest, table_stamp(&expected_parts));
    }

    #[test]
    fn missing_primary_signature_keeps_backup_partitions_in_new_admission() {
        let total = 16 << 20;
        let content = diskedit_core::table::create::gpt_content(total, 512, Guid([9; 16]))
            .expect("测试 GPT 应可生成");
        let layout = content.layout;
        let mut image = vec![0u8; total as usize];
        for segment in content.segments {
            let start = segment.region.start() as usize;
            let end = segment.region.end() as usize;
            image[start..end].copy_from_slice(&segment.bytes);
        }

        let array = layout.backup_array();
        let array_start = array.start() as usize;
        image[array_start..array_start + 16].fill(0x11);
        image[array_start + 16..array_start + 32].fill(0x22);
        image[array_start + 32..array_start + 40].copy_from_slice(&2048u64.to_le_bytes());
        image[array_start + 40..array_start + 48].copy_from_slice(&4095u64.to_le_bytes());
        let logical = 128 * 128;
        let array_crc = diskedit_core::table::crc32(&image[array_start..array_start + logical]);
        let backup_header = layout.backup_header().start() as usize;
        image[backup_header + 88..backup_header + 92].copy_from_slice(&array_crc.to_le_bytes());
        image[backup_header + 16..backup_header + 20].fill(0);
        let header_size = 92usize;
        let header_crc =
            diskedit_core::table::crc32(&image[backup_header..backup_header + header_size]);
        image[backup_header + 16..backup_header + 20].copy_from_slice(&header_crc.to_le_bytes());
        image[layout.primary_header().start() as usize
            ..layout.primary_header().start() as usize + 8]
            .fill(0);

        let platform = crate::platform::testing::FakePlatform::with_target(image)
            .with_occupancy(Occupancy::Idle);
        let request = Request::new(
            TargetSpec::new("memory", None),
            Command::New {
                table: TableFormat::Gpt,
                overwrite: true,
            },
        )
        .with_sector_size(Some(512));
        let snapshot = capture_new(&platform, &request).expect("备份可用时应完成采集");
        let TableView::Gpt(view) = &snapshot.table else {
            panic!("应观察到备份 GPT：{:?}", snapshot.table);
        };
        assert_eq!(view.partitions.len(), 1);
        assert!(
            view.issues
                .contains(&diskedit_core::table::gpt::HeaderIssue::PrimaryUnreadable)
        );
        let Probe::Known(partitions) = &snapshot.partition_usage else {
            panic!(
                "备份自洽时应得到已知分区全集：{:?}",
                snapshot.partition_usage
            );
        };
        assert_eq!(partitions.len(), 1);
        assert_eq!(partitions[0].number(), 1);

        let decision = crate::app::decide::command::new::decide(&snapshot, &request);
        assert!(
            matches!(
                decision,
                crate::app::decide::Decision::Refuse(
                    crate::app::decide::Refusal::OccupancyUnknown { .. }
                )
            ),
            "未配置内容占用结论时，备份分区不能被当成空闲：{decision:?}"
        );
    }

    #[test]
    fn a_record_that_cannot_be_read_is_not_reported_absent() {
        let state = record(None, Some("cannot read the record: permission denied"));
        assert!(matches!(prior_state(&state), PriorState::Unreadable { .. }));
    }

    #[test]
    fn write_admission_uses_one_foreign_magic_boundary() {
        let foreign = prior_state(&record(Some(b"ZZZZ-payload".to_vec()), None));
        assert!(matches!(
            &foreign,
            PriorState::Unreadable { why } if why.foreign
        ));
        assert!(matches!(
            crate::app::decide::prior_admission(&foreign, || "record".to_owned()),
            crate::app::decide::PriorAdmission::Refused(
                crate::app::decide::Refusal::RecordForeign { .. }
            )
        ));

        let mut damaged_current = record::MAGIC.to_vec();
        damaged_current.extend_from_slice(b" damaged payload");
        for bytes in [Vec::new(), b"Z".to_vec(), damaged_current] {
            let prior = prior_state(&record(Some(bytes), None));
            assert!(matches!(
                &prior,
                PriorState::Unreadable { why } if !why.foreign
            ));
            assert!(matches!(
                crate::app::decide::prior_admission(&prior, || "record".to_owned()),
                crate::app::decide::PriorAdmission::Refused(
                    crate::app::decide::Refusal::RecordUnreadable { .. }
                )
            ));
        }
    }

    #[test]
    fn a_target_with_no_record_file_is_absent() {
        let state = record(None, None);
        assert!(matches!(prior_state(&state), PriorState::Absent));
    }

    /// 一份记录的前缀字节：固定载荷前缀加给定帧序列。
    ///
    /// `prior_state` 只解码，不核对目标与长度代次，这里的取值只需自洽。
    fn bytes_of(frames: &[record::Frame]) -> Vec<u8> {
        let body = record::RecordBody {
            target: diskedit_core::fingerprint::Fingerprint::strong([0x42; 32]),
            length_generation: record::length_generation(1 << 20),
            plan_digest: [0x11; 32],
        };
        record::encode(&body, frames).expect("编码应成立")
    }

    /// 完整编码的记录之后再附加一个完整帧的前 N-1 字节。
    fn record_with_undeclared_partial_frame(intent: Vec<u8>) -> Vec<u8> {
        let mut bytes = bytes_of(&[
            record::Frame {
                seq: 0,
                kind: record::FrameKind::Intent,
                completed: false,
                irreversible: false,
                intent,
                regions: Vec::new(),
            },
            record::Frame {
                seq: 1,
                kind: record::FrameKind::Progress,
                completed: true,
                irreversible: true,
                intent: vec![0xAB; 24],
                regions: Vec::new(),
            },
        ]);
        let mut tail = record::encode_frame(&record::Frame {
            seq: 2,
            kind: record::FrameKind::Progress,
            completed: true,
            irreversible: true,
            intent: vec![0xAB; 24],
            regions: Vec::new(),
        })
        .expect("编码应成立");
        tail.truncate(tail.len() - 1);
        bytes.extend_from_slice(&tail);
        bytes
    }

    #[test]
    fn prior_record_keeps_the_latest_irreversible_intent_when_it_is_last() {
        let frame = |seq: u32, irreversible: bool, intent: &[u8]| record::Frame {
            seq,
            kind: record::FrameKind::Intent,
            completed: false,
            irreversible,
            intent: intent.to_vec(),
            regions: Vec::new(),
        };
        let bytes = bytes_of(&[
            frame(0, false, record::WRITE_TABLE_INTENT),
            frame(1, true, b"filesystem"),
            frame(2, true, b"lvm-pv"),
        ]);
        let state = prior_state(&record(Some(bytes), None));
        let PriorState::Present(prior) = state else {
            panic!("完整意图帧应解码为存在的记录：{state:?}");
        };
        assert_eq!(prior.intent.as_deref(), Some(b"lvm-pv".as_slice()));
        assert!(prior.pending);
    }

    #[test]
    fn an_undeclared_partial_frame_on_a_create_table_record_is_unreadable() {
        let bytes = record_with_undeclared_partial_frame(record::CREATE_TABLE_INTENT.to_vec());
        let state = prior_state(&record(Some(bytes), None));
        let PriorState::Unreadable { why } = state else {
            panic!("未声明尾随字节必须按不可读处理，实际：{state:?}");
        };
        assert!(!why.foreign);
        assert!(why.message.contains("declared"), "{why:?}");
    }

    #[test]
    fn a_relocation_tail_beyond_the_declared_payload_is_unreadable() {
        let spec = record::RelocationSpec {
            resumable: true,
            source_lba: 2048,
            sectors: 1024,
            dest_lba: 8192,
            chunk: 64 * 512,
            sector_size: 512,
            disk_len: 1 << 20,
        };
        let bytes = record_with_undeclared_partial_frame(spec.encode());
        let state = prior_state(&record(Some(bytes), None));
        assert!(
            matches!(&state, PriorState::Unreadable { why } if !why.foreign),
            "声明长度外残片必须按不可读处理：{state:?}"
        );
    }

    #[test]
    fn prior_record_intent_is_the_latest_stage_intent_even_when_non_irreversible() {
        let frame = |seq: u32, irreversible: bool, intent: &[u8]| record::Frame {
            seq,
            kind: record::FrameKind::Intent,
            completed: false,
            irreversible,
            intent: intent.to_vec(),
            regions: Vec::new(),
        };
        let bytes = bytes_of(&[
            frame(0, false, record::WRITE_TABLE_INTENT),
            frame(1, true, b"irreversible-step"),
            frame(2, false, b"placeholder-step"),
        ]);
        let state = prior_state(&record(Some(bytes), None));
        let PriorState::Present(prior) = state else {
            panic!("完整意图帧应解码为存在的记录：{state:?}");
        };
        assert_eq!(
            prior.intent.as_deref(),
            Some(b"placeholder-step".as_slice())
        );
    }
}
