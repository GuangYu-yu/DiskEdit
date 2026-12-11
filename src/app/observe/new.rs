//! `new` 的写侧现场：表区字节、覆盖探测所需的比较区间、写前摘要与记录状态。
//!
//! 判定层需要"表区长什么样""哪些字节将被覆盖""盘上有没有未收尾的记录"。
//! 这些事实一次采齐，避免判定与执行之间再读同一批扇区。

use std::path::PathBuf;

use diskedit_core::record;
use diskedit_core::region::Region;
use diskedit_core::table::Guid;
use diskedit_core::table::create;
use diskedit_core::table::stamp::{self, table_stamp};

use crate::platform::{
    MountControl, Occupancy, OccupancyProbe, RecordStore, TargetHandle, TargetIo, ToolRunner,
};

use super::records::RecordState;
use super::snapshot::{
    CaptureError, PartitionUsageFacts, TargetFacts, capture_affected_partition, open_target,
    record_state,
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
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PriorRecord {
    /// 记录绑定的摘要。
    pub plan_digest: [u8; 32],
    /// 最后一帧是否已终结。
    pub pending: bool,
    /// 首帧是否为建表意图；其他命令的表记录不能被 `new` 接管。
    pub create_intent: bool,
    /// 可续跑搬移意图中保存的块大小。
    pub relocation_chunk: Option<u64>,
}

/// 记录的存在形态。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PriorState {
    Absent,
    Present(PriorRecord),
    /// 记录文件存在但无法解码。
    Unreadable,
}

impl PriorState {
    /// 续跑同一条搬移记录时要沿用的块大小。
    ///
    /// 搬移摘要包含块大小；重算计划时不继承上次的值，摘要就对不上，记录只能被
    /// 放弃。没有可续跑的搬移记录时用调用方给的默认值。
    pub fn resume_chunk(&self, default: u64) -> u64 {
        match self {
            Self::Present(record) if record.pending => record.relocation_chunk.unwrap_or(default),
            Self::Present(_) | Self::Absent | Self::Unreadable => default,
        }
    }
}

/// `new` 消费的现场。
#[derive(Clone, Debug)]
pub struct NewSnapshot {
    pub target: TargetFacts,
    pub occupancy: Occupancy,
    pub partition_usage: Vec<PartitionUsageFacts>,
    pub record: RecordState,
    pub prior: PriorState,
    pub table: TableView,
    /// 目标本身是不是块设备上的分区节点。
    pub is_partition_node: bool,
    /// 覆盖探测与冲突判定共享的比较区间，按起点升序。
    pub captured: Vec<CapturedRegion>,
    /// 写前表区摘要；取样窗口见 [`stamp::stamp_regions`]，与执行层同源。
    pub stamp: [u8; 32],
    /// 未收尾建表记录里的写后表段；续跑必须沿用这些字节。
    pub resume_segments: Option<Vec<CapturedRegion>>,
    /// 当 `new` 的目标格式为 MBR 时，额外需要清掉的 GPT 签名绝对偏移。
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
    let sector_size = request.sector_size().unwrap_or(target.sector_size);
    let Command::New { table, .. } = request.command() else {
        return Err(CaptureError::Unreadable {
            why: "capture_new called for a different command".to_owned(),
        });
    };
    let format = *table;
    let table_view = table::observe(handle.as_ref(), request.sector_size(), handle.sector_size())
        .map_err(|error| CaptureError::Unreadable {
        why: error.to_string(),
    })?;
    let record = record_state(platform, &target)?;
    let occupancy = platform.occupancy(&target.path)?;
    let partition_usage = table_view
        .partitions()
        .iter()
        .filter_map(|partition| {
            capture_affected_partition(platform, &target, partition.number, partition.base_bytes)
        })
        .collect();
    let is_partition_node = platform.is_partition_node(&target.path);
    let (captured, signature_sites) = match format {
        TableFormat::Gpt => (
            capture_gpt(handle.as_ref(), target.bytes, sector_size)?,
            Vec::new(),
        ),
        TableFormat::Mbr => capture_mbr(handle.as_ref(), target.bytes, sector_size)?,
    };
    let stamp = stamp_of(handle.as_ref(), target.bytes, sector_size)?;
    // 同一条记录只解码一次：这一份结果同时用来判形态与取续跑段。
    let decoded = record
        .bytes
        .as_ref()
        .map(|bytes| record::decode_prefix(bytes));
    let prior = match &decoded {
        // 没有字节时不再解码，形态只按读取失败与缺失区分。
        None => prior_state(&record),
        Some(Ok(decoded)) => prior_from_decoded(decoded),
        Some(Err(_)) => PriorState::Unreadable,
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
    Ok(NewSnapshot {
        target: TargetFacts {
            sector_size,
            ..target
        },
        occupancy,
        partition_usage,
        record,
        prior,
        table: table_view,
        is_partition_node,
        captured,
        stamp,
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
) -> Result<Vec<CapturedRegion>, CaptureError> {
    let Ok(layout) = create::gpt_layout(total_bytes, sector_size) else {
        return Ok(Vec::new());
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
    Ok(captured)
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
        regions.push(("the GPT header bytes this msdos table clears", region));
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

pub(crate) fn stamp_of(
    handle: &dyn TargetHandle,
    total_bytes: u64,
    sector_size: u64,
) -> Result<[u8; 32], CaptureError> {
    if total_bytes == 0 || sector_size == 0 {
        return Ok(table_stamp(&[]));
    }
    let sectors = stamp::stamp_regions(total_bytes, sector_size)
        .into_iter()
        .map(|region| read_region(handle, region))
        .collect::<Result<Vec<_>, CaptureError>>()?;
    let parts: Vec<&[u8]> = sectors.iter().map(Vec::as_slice).collect();
    Ok(table_stamp(&parts))
}

pub(super) fn read_region(
    handle: &dyn TargetHandle,
    region: Region,
) -> Result<Vec<u8>, CaptureError> {
    let mut bytes = vec![0u8; region.len() as usize];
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

/// 记录形态的判定：残尾只对可续跑的搬移记录成立，其余记录的追加区无法认证，
/// 按不可读处理；否则按最后一帧是否终结与首帧意图归档。
fn prior_from_decoded(decoded: &record::DecodedPrefix) -> PriorState {
    if decoded.trailing > 0 && !record::tail_is_resumable(&decoded.frames) {
        return PriorState::Unreadable;
    }
    let pending = decoded
        .frames
        .last()
        .map(|frame| !frame.kind.is_terminal())
        .unwrap_or(true);
    PriorState::Present(PriorRecord {
        plan_digest: decoded.body.plan_digest,
        pending,
        create_intent: decoded.frames.first().is_some_and(|frame| {
            frame.kind == record::FrameKind::Intent
                && !frame.irreversible
                && frame.intent == record::CREATE_TABLE_INTENT
        }),
        relocation_chunk: record::resumable_relocation_chunk(&decoded.frames),
    })
}

pub(super) fn prior_state(record: &RecordState) -> PriorState {
    let Some(bytes) = record.bytes.as_ref() else {
        // 记录位置已知而读取失败时，不能当成"没有记录"：写路径会据此继续。
        return match (record.file.as_ref(), record.unavailable.as_ref()) {
            (Some(_), Some(_)) => PriorState::Unreadable,
            _ => PriorState::Absent,
        };
    };
    match record::decode_prefix(bytes) {
        Ok(decoded) => prior_from_decoded(&decoded),
        Err(_) => PriorState::Unreadable,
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
    fn a_record_that_cannot_be_read_is_not_reported_absent() {
        let state = record(None, Some("cannot read the record: permission denied"));
        assert_eq!(prior_state(&state), PriorState::Unreadable);
    }

    #[test]
    fn a_target_with_no_record_file_is_absent() {
        let state = record(None, None);
        assert_eq!(prior_state(&state), PriorState::Absent);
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

    /// 首帧意图加一帧未终结的进度帧，末尾再追加一个完整帧的前 N-1 字节。
    fn record_with_a_torn_tail(intent: Vec<u8>) -> Vec<u8> {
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
    fn a_torn_tail_on_a_resumable_relocation_record_is_present_and_resumable() {
        // 判定层与恢复层用同一条判据：可续跑搬移记录的残尾不算损坏，仍按存在且
        // 可续跑归档，块大小随判定结果交给调用方。
        let spec = record::RelocationSpec {
            resumable: true,
            source_lba: 2048,
            sectors: 4096,
            dest_lba: 8192,
            chunk: 64,
            sector_size: 512,
            disk_len: 1 << 20,
        };
        let bytes = record_with_a_torn_tail(spec.encode());
        let state = prior_state(&record(Some(bytes), None));
        let PriorState::Present(prior) = state else {
            panic!("可续跑搬移记录的残尾必须判为已存在，实际：{state:?}");
        };
        assert!(prior.pending, "最后一帧未终结，记录仍在进行中");
        assert!(
            prior.relocation_chunk.is_some(),
            "可续跑搬移记录的块大小必须从判定结果里带出"
        );
    }

    #[test]
    fn a_torn_tail_on_another_record_is_unreadable() {
        // 非搬移记录的追加区无法认证：残片可能掩盖已发生的写入，判定层按不可读处理，
        // 不按完整前缀续跑。
        let bytes = record_with_a_torn_tail(b"step".to_vec());
        assert_eq!(
            prior_state(&record(Some(bytes), None)),
            PriorState::Unreadable,
            "残尾在非搬移记录上不可认证，必须按不可读处理"
        );
    }
}
