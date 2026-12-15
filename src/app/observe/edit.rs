//! 表编辑命令的现场：原始表字节、写前摘要、占用与记录。
//!
//! `add` / `delete` / `set` 的判定需要"当前表长什么样"，而表视图只留了渲染用的
//! 投影。这里把可编辑的原始表与渲染视图一起采齐：判定层据此算出新字节，执行层
//! 只消费由此生成的写段。

use diskedit_core::fs::{Program, label_program, uuid_program};
use diskedit_core::region::Region;
use diskedit_core::table::PRIMARY_HEADER_LBA;
use diskedit_core::table::create::{MBR_SECTOR_BYTES, PmbrSize, pmbr_size_state};
use diskedit_core::table::gpt::entries::PartitionEntry;
use diskedit_core::table::gpt::header::GptHeader;
use diskedit_core::table::gpt::parse::entry_array_span;
use diskedit_core::table::gpt::parse::{self, GptEvidence, GptState};

use crate::platform::{
    MountControl, Occupancy, OccupancyProbe, RecordStore, TargetHandle, TargetIo, ToolRunner,
};

use super::new::{PriorState, prior_state, read_region, stamp_of};
use super::records::RecordState;
use super::snapshot::{
    CaptureError, PartitionUsageFacts, Probe, TargetFacts, capture_affected_partition, open_target,
    opened_partition_node, partition_facts_for_view, record_state,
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
    /// 命令直接指向的分区使用事实；不涉及单个分区时为 `None`。
    pub partition_usage: Option<PartitionUsageFacts>,
    /// 表写会覆盖的完整分区集合；块设备含内核表外子分区，镜像在表可能漏项时 Unknown。
    /// 只有 `Known` 且逐项准入通过后才能构造执行期重探列表。
    pub table_partitions: Probe<Vec<PartitionUsageFacts>>,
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
    let is_partition_node = opened_partition_node(&target)?;
    let sector_size = view.sector_size().unwrap_or(target.sector_size);
    let stamp = stamp_of(handle.as_ref(), target.bytes, sector_size, &view)?;
    let facts = match &view {
        TableView::Gpt(_) => Some(capture_gpt_view(
            handle.as_ref(),
            target.bytes,
            sector_size,
            Some(&view),
        )?),
        TableView::Mbr(_) => Some(capture_mbr(handle.as_ref(), target.bytes, sector_size)?),
        TableView::Damaged { .. } | TableView::None => None,
    };
    let prior = prior_state(&record);
    let partition_usage = affected_partition_usage(platform, &target, &view, request);
    let table_partitions = partition_facts_for_view(platform, &target, &view);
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
        table_partitions,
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

pub(super) fn capture_gpt_view(
    handle: &dyn TargetHandle,
    total_bytes: u64,
    sector_size: u64,
    view: Option<&TableView>,
) -> Result<TableFacts, CaptureError> {
    if sector_size == 0 {
        return Err(CaptureError::Unreadable {
            why: "the target reports no logical sector size".to_owned(),
        });
    }
    let last_lba = total_bytes / sector_size;
    if last_lba < 2 {
        return Err(CaptureError::Unreadable {
            why: "the target is too small for a GPT".to_owned(),
        });
    }
    let last_lba = last_lba - 1;
    let primary_header = read_region(handle, sector(PRIMARY_HEADER_LBA, sector_size))?;
    let backup_header = read_region(handle, sector(last_lba, sector_size))?;
    let (primary_shape, backup_shape) = match (
        GptHeader::parse(&primary_header),
        GptHeader::parse(&backup_header),
    ) {
        (Err(error), Err(_)) => {
            return Err(CaptureError::Unreadable {
                why: format!("GPT header: {error}"),
            });
        }
        (primary, backup) => (primary.ok(), backup.ok()),
    };
    // 每份条目数组都按它自己的头字段定位与定长；头不可解析时那份数组不参与判定。
    let observed_arrays = match view {
        Some(TableView::Gpt(view)) => Some(view.entry_arrays),
        _ => None,
    };
    let primary_array = match (&primary_shape, observed_arrays.and_then(|arrays| arrays[0])) {
        (Some(header), Some(region)) if entry_array_region(header, sector_size) == Some(region) => {
            read_region(handle, region)?
        }
        (Some(header), _) => read_entry_array(handle, header, sector_size)?,
        (None, _) => Vec::new(),
    };
    let backup_array = match (&backup_shape, observed_arrays.and_then(|arrays| arrays[1])) {
        (Some(header), Some(region)) if entry_array_region(header, sector_size) == Some(region) => {
            read_region(handle, region)?
        }
        (Some(header), _) => read_entry_array(handle, header, sector_size)?,
        (None, _) => Vec::new(),
    };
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

fn entry_array_region(header: &GptHeader, sector_size: u64) -> Option<Region> {
    let span = entry_array_span(
        header.number_of_partition_entries,
        header.size_of_partition_entry,
        sector_size,
    )
    .ok()?;
    let bytes = span.checked_mul(sector_size)?;
    let start = header.partition_entry_lba.checked_mul(sector_size)?;
    Region::sized(start, bytes).ok()
}

/// 按头字段读取一份条目数组：位置与长度都取自该副本自己的头。
///
/// 头给出的区间越出介质时不在这里报错，而是交出空数组让分类判为这一份损坏——
/// 另一份副本仍可能可用，不能因为一份头不可信就放弃整张表。
fn read_entry_array(
    handle: &dyn TargetHandle,
    header: &GptHeader,
    sector_size: u64,
) -> Result<Vec<u8>, CaptureError> {
    let span = entry_array_span(
        header.number_of_partition_entries,
        header.size_of_partition_entry,
        sector_size,
    )
    .map_err(|error| CaptureError::Unreadable {
        why: format!("GPT entry array: {error}"),
    })?;
    let bytes = span
        .checked_mul(sector_size)
        .ok_or_else(|| CaptureError::Unreadable {
            why: "GPT entry array size overflows".to_owned(),
        })?;
    let start = header
        .partition_entry_lba
        .checked_mul(sector_size)
        .ok_or_else(|| CaptureError::Unreadable {
            why: "GPT entry array offset overflows".to_owned(),
        })?;
    let Some(end) = start.checked_add(bytes) else {
        return Ok(Vec::new());
    };
    if end > handle.len() {
        return Ok(Vec::new());
    }
    read_region(
        handle,
        Region::sized(start, bytes).map_err(|_| CaptureError::Unreadable {
            why: "GPT entry array does not fit the target address space".to_owned(),
        })?,
    )
}

pub(super) fn capture_mbr(
    handle: &dyn TargetHandle,
    total_bytes: u64,
    sector_size: u64,
) -> Result<TableFacts, CaptureError> {
    if sector_size == 0 {
        return Err(CaptureError::Unreadable {
            why: "the target reports no logical sector size".to_owned(),
        });
    }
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::observe::TargetSpec;
    use crate::platform::TargetIo;
    use crate::platform::testing::{FakePlatform, SECTOR};
    use diskedit_core::table::Guid;
    use diskedit_core::table::create::gpt_content;
    use diskedit_core::table::mbr::primary::MBR_ENTRY_BASE;

    /// 现场采集的数组位置来自头字段：有效的规范 GPT 能被完整读出。
    #[test]
    fn capture_reads_both_arrays_through_the_header_positions() {
        let total = 1 << 20;
        let sector_size = SECTOR as u64;
        let content = gpt_content(total, sector_size, Guid([9; 16])).expect("GPT 内容可生成");
        let mut bytes = vec![0u8; total as usize];
        for segment in &content.segments {
            let start = usize::try_from(segment.region.start()).expect("起点可表示");
            let end = usize::try_from(segment.region.end()).expect("终点可表示");
            bytes[start..end].copy_from_slice(&segment.bytes);
        }
        let platform = FakePlatform::with_target(bytes);
        let handle = platform
            .open_target_read_only(std::path::Path::new("memory"))
            .expect("内存目标可打开");
        let TableFacts::Gpt {
            header, entries, ..
        } = capture_gpt_view(handle.as_ref(), total, sector_size, None).expect("应读出 GPT")
        else {
            panic!("应得到 GPT 事实");
        };
        assert_eq!(
            header.partition_entry_lba,
            diskedit_core::table::PRIMARY_ARRAY_LBA
        );
        assert_eq!(entries.len(), header.number_of_partition_entries as usize);
    }

    #[test]
    fn capture_mbr_keeps_the_user_selected_4k_sector_size() {
        let sector_size = 4096;
        let total_lba = 2048;
        let mut bytes = vec![0u8; total_lba * sector_size];
        let offset = MBR_ENTRY_BASE;
        bytes[offset + 4] = 0x83;
        bytes[offset + 8..offset + 12].copy_from_slice(&34u32.to_le_bytes());
        bytes[offset + 12..offset + 16].copy_from_slice(&100u32.to_le_bytes());
        bytes[510] = 0x55;
        bytes[511] = 0xAA;
        let mut platform = FakePlatform::with_target(bytes);
        platform.content_occupancy = std::sync::Mutex::new(Some(Occupancy::Idle));
        let request = Request::new(
            TargetSpec::new("memory", None),
            Command::Add(crate::app::observe::AddRequest {
                size: 100 * sector_size as u64,
                start: None,
                align: crate::app::observe::Alignment::None,
                part_number: None,
                name: None,
                type_guid: None,
                dry_run: true,
            }),
        )
        .with_sector_size(Some(sector_size as u64));
        let snapshot = capture_edit(&platform, &request).expect("MBR 现场应可采集");
        assert_eq!(snapshot.target.sector_size, 4096);
        let Some(TableFacts::Mbr { total_lba, lba0 }) = snapshot.facts else {
            panic!("应得到 MBR 事实");
        };
        assert_eq!(total_lba, 2048);
        assert_eq!(lba0.len(), 4096);
        let TableView::Mbr(view) = &snapshot.view else {
            panic!("应得到 MBR 视图");
        };
        assert_eq!(view.sector_size, 4096);
        assert_eq!(view.partitions[0].base_bytes, 34 * 4096);
        assert_eq!(view.partitions[0].bytes, 100 * 4096);
    }
}
