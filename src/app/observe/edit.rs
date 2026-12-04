//! 表编辑命令的现场：原始表字节、写前摘要、占用与记录。
//!
//! `add` / `delete` / `set` 的判定需要"当前表长什么样"，而表视图只留了渲染用的
//! 投影。这里把可编辑的原始表与渲染视图一起采齐：判定层据此算出新字节，执行层
//! 只消费由此生成的写段。

use diskedit_core::fs::{Program, label_program, uuid_program};
use diskedit_core::region::Region;
use diskedit_core::table::create::{MBR_SECTOR_BYTES, PmbrSize, pmbr_size_state};
use diskedit_core::table::gpt::entries::PartitionEntry;
use diskedit_core::table::gpt::header::GptHeader;
use diskedit_core::table::gpt::parse::entry_array_span;
use diskedit_core::table::gpt::parse::{self, GptEvidence, GptState};
use diskedit_core::table::{PRIMARY_ARRAY_LBA, PRIMARY_HEADER_LBA};

use crate::platform::{
    MountControl, Occupancy, OccupancyProbe, RecordStore, TargetHandle, TargetIo, ToolRunner,
};

use super::new::{PriorState, prior_state, read_region, stamp_of};
use super::records::RecordState;
use super::snapshot::{
    CaptureError, PartitionUsageFacts, TargetFacts, capture_affected_partition, open_target,
    record_state,
};
use super::table::{self, TableView};
use super::{Command, PartitionSelector, Request, SetKey, SetRequest};

/// 可编辑的表事实。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TableFacts {
    Gpt {
        header: GptHeader,
        entries: Vec<PartitionEntry>,
        sector_size: u64,
        total_bytes: u64,
        /// 解析出的副本状态；非 `Valid` 时写路径先在同一个表写里修复它。
        state: GptState,
        /// 保护 MBR 的 SizeInLBA 结论。
        pmbr: PmbrSize,
        /// LBA0 的整扇区原字节，供保护 MBR 重写时保留前 446 字节。
        lba0: Vec<u8>,
    },
    Mbr {
        /// LBA0 的整段字节（至少 512 字节）。
        lba0: Vec<u8>,
        /// 容器的 LBA 数；MBR 的区间上界。
        total_lba: u64,
    },
}

/// `add` / `delete` / `set` 消费的现场。
#[derive(Clone, Debug)]
pub struct EditSnapshot {
    pub target: TargetFacts,
    pub occupancy: Occupancy,
    pub record: RecordState,
    pub prior: PriorState,
    pub view: TableView,
    /// 表不可编辑时为 `None`；此时 `view` 说明原因。
    pub facts: Option<TableFacts>,
    pub stamp: [u8; 32],
    pub is_partition_node: bool,
    /// 受影响分区的使用事实（`move`/`copy` 的源、`delete`/`set` 的目标）；不涉及
    /// 某个分区时为 `None`。设备形态下逐项采集，`Unknown` 由判定层拒绝。
    pub partition_usage: Option<PartitionUsageFacts>,
    /// `set label` / `set uuid` 需要的程序及其可用性；其余命令为空。
    pub tools: Vec<(Program, bool)>,
}

/// 采集一次编辑现场。
pub fn capture_edit<
    P: TargetIo + RecordStore + OccupancyProbe + MountControl + ToolRunner + ?Sized,
>(
    platform: &P,
    request: &Request,
) -> Result<EditSnapshot, CaptureError> {
    if !matches!(
        request.command(),
        Command::Add(_)
            | Command::Delete { .. }
            | Command::Set(_)
            | Command::Move(_)
            | Command::Copy(_)
    ) {
        return Err(CaptureError::Unreadable {
            why: "capture_edit called for a different command".to_owned(),
        });
    }
    let target = open_target(platform, request)?;
    let handle = platform.open_target_read_only(&target.path)?;
    let view = table::observe(handle.as_ref(), request.sector_size(), handle.sector_size())
        .map_err(|error| CaptureError::Unreadable {
            why: error.to_string(),
        })?;
    let record = record_state(platform, &target)?;
    let occupancy = platform.occupancy(&target.path)?;
    let is_partition_node = platform.is_partition_node(&target.path);
    let sector_size = match &view {
        TableView::Gpt(view) => view.sector_size,
        TableView::Mbr(view) => view.sector_size,
        TableView::Damaged { sector_size, .. } => *sector_size,
        TableView::None => target.sector_size,
    };
    let stamp = stamp_of(handle.as_ref(), target.bytes, sector_size)?;
    let facts = match &view {
        TableView::Gpt(_) => Some(capture_gpt(handle.as_ref(), target.bytes, sector_size)?),
        TableView::Mbr(_) => Some(capture_mbr(handle.as_ref(), target.bytes, sector_size)?),
        TableView::Damaged { .. } | TableView::None => None,
    };
    let prior = prior_state(&record);
    let partition_usage = affected_partition_usage(platform, &target, &view, request);
    let tools = match request.command() {
        Command::Set(set) => set_tools(&view, set, platform),
        Command::Layout { .. }
        | Command::RecordsList { .. }
        | Command::RecordsVerify { .. }
        | Command::RecordsShow
        | Command::Resize(_)
        | Command::Move(_)
        | Command::Copy(_)
        | Command::Delete { .. }
        | Command::Check { .. }
        | Command::Mkfs { .. }
        | Command::Undo
        | Command::Replay
        | Command::Release { .. }
        | Command::New { .. }
        | Command::Add(_) => Vec::new(),
    };
    Ok(EditSnapshot {
        target: TargetFacts {
            sector_size,
            ..target
        },
        occupancy,
        record,
        prior,
        view,
        facts,
        stamp,
        is_partition_node,
        partition_usage,
        tools,
    })
}

/// 采集受影响分区的使用事实：`move`/`copy`/`delete`/`set` 指向的那个分区。
///
/// 设备分区按节点逐项采集挂载、swap 与 holders；镜像分区按文件偏移读内容。
/// `Other` 形态或分区在视图里不存在时没有可采集的对象，返回 `None`。
fn affected_partition_usage<P: MountControl + OccupancyProbe + ?Sized>(
    platform: &P,
    target: &TargetFacts,
    view: &TableView,
    request: &Request,
) -> Option<PartitionUsageFacts> {
    let selector = match request.command() {
        Command::Move(moved) => moved.partition,
        Command::Copy(copied) => copied.partition,
        Command::Delete { partition } => *partition,
        Command::Set(set) => set.partition,
        Command::Add(_)
        | Command::Layout { .. }
        | Command::RecordsList { .. }
        | Command::RecordsVerify { .. }
        | Command::RecordsShow
        | Command::Resize(_)
        | Command::Check { .. }
        | Command::Mkfs { .. }
        | Command::Undo
        | Command::Replay
        | Command::Release { .. }
        | Command::New { .. } => return None,
    };
    let partition = match selector {
        PartitionSelector::Number(number) => view.find(number),
        PartitionSelector::Last => view.last(),
    }?;
    capture_affected_partition(platform, target, partition.number, partition.base_bytes)
}

/// `set` 的内容属性所需程序；表属性、缺失分区或不支持的内容都没有程序。
fn set_tools<P: ToolRunner + ?Sized>(
    view: &TableView,
    set: &SetRequest,
    platform: &P,
) -> Vec<(Program, bool)> {
    let partition = match set.partition {
        PartitionSelector::Number(number) => view.find(number),
        PartitionSelector::Last => view.last(),
    };
    let Some(partition) = partition else {
        return Vec::new();
    };
    let program = match set.key {
        SetKey::Label => label_program(partition.content),
        SetKey::Uuid => uuid_program(partition.content, set.random || set.value == "random"),
        SetKey::Name | SetKey::Flag | SetKey::Type => None,
    };
    program.map_or_else(Vec::new, |program| {
        vec![(program, platform.tool_available(program))]
    })
}

pub(super) fn capture_gpt(
    handle: &dyn TargetHandle,
    total_bytes: u64,
    sector_size: u64,
) -> Result<TableFacts, CaptureError> {
    let last_lba = total_bytes / sector_size;
    if last_lba < 2 {
        return Err(CaptureError::Unreadable {
            why: "the target is too small for a GPT".to_owned(),
        });
    }
    let last_lba = last_lba - 1;
    let primary_header = read_region(handle, sector(PRIMARY_HEADER_LBA, sector_size))?;
    let backup_header = read_region(handle, sector(last_lba, sector_size))?;
    let shape = GptHeader::parse(&primary_header)
        .or_else(|_| GptHeader::parse(&backup_header))
        .map_err(|error| CaptureError::Unreadable {
            why: format!("GPT header: {error}"),
        })?;
    let span = entry_array_span(
        shape.number_of_partition_entries,
        shape.size_of_partition_entry,
        sector_size,
    )
    .map_err(|error| CaptureError::Unreadable {
        why: format!("GPT entry array: {error}"),
    })?;
    let array_bytes = span
        .checked_mul(sector_size)
        .ok_or_else(|| CaptureError::Unreadable {
            why: "GPT entry array size overflows".to_owned(),
        })?;
    let primary_array = read_region(
        handle,
        Region::sized(PRIMARY_ARRAY_LBA * sector_size, array_bytes).expect("区间自洽"),
    )?;
    let backup_array_lba = last_lba
        .checked_sub(span)
        .ok_or_else(|| CaptureError::Unreadable {
            why: "no room for the backup GPT entry array".to_owned(),
        })?;
    let backup_array = read_region(
        handle,
        Region::sized(backup_array_lba * sector_size, array_bytes).expect("区间自洽"),
    )?;
    let lba0 = read_region(
        handle,
        Region::sized(0, sector_size.max(MBR_SECTOR_BYTES as u64)).map_err(|_| {
            CaptureError::Unreadable {
                why: "the protective MBR sector does not fit the target".to_owned(),
            }
        })?,
    )?;
    match parse::classify(
        &primary_header,
        &primary_array,
        &backup_header,
        &backup_array,
        last_lba,
        sector_size,
    ) {
        GptEvidence::Usable(copy) => Ok(TableFacts::Gpt {
            header: copy.header,
            entries: copy.entries,
            sector_size,
            total_bytes,
            state: copy.state,
            pmbr: pmbr_size_state(&lba0, total_bytes, sector_size),
            lba0,
        }),
        GptEvidence::Damaged(error) => Err(CaptureError::Unreadable {
            why: format!("GPT: {error}"),
        }),
        GptEvidence::Absent => Err(CaptureError::Unreadable {
            why: "the GPT disappeared while it was being read".to_owned(),
        }),
    }
}

pub(super) fn capture_mbr(
    handle: &dyn TargetHandle,
    total_bytes: u64,
    sector_size: u64,
) -> Result<TableFacts, CaptureError> {
    let len = sector_size.max(MBR_SECTOR_BYTES as u64);
    let bytes = read_region(
        handle,
        Region::sized(0, len).map_err(|_| CaptureError::Unreadable {
            why: "the MBR sector does not fit the target".to_owned(),
        })?,
    )?;
    if !total_bytes.is_multiple_of(sector_size) {
        return Err(CaptureError::Unreadable {
            why: "the target length is not a whole number of sectors".to_owned(),
        });
    }
    Ok(TableFacts::Mbr {
        lba0: bytes,
        total_lba: total_bytes / sector_size,
    })
}

fn sector(lba: u64, sector_size: u64) -> Region {
    Region::sized(lba * sector_size, sector_size).expect("扇区区间自洽")
}
