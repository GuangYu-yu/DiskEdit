//! 表编辑命令的现场：原始表字节、写前摘要、占用与记录。
//!
//! `add` / `delete` / `set` 的判定需要"当前表长什么样"，而表视图只留了渲染用的
//! 投影。这里把可编辑的原始表与渲染视图一起采齐：判定层据此算出新字节，执行层
//! 只消费由此生成的写段。

use diskedit_core::fs::{Program, label_programs, uuid_programs};
use diskedit_core::region::Region;
use diskedit_core::table::PRIMARY_HEADER_LBA;
use diskedit_core::table::create::{MBR_SECTOR_BYTES, PmbrSize, pmbr_size_state};
use diskedit_core::table::gpt::entries::PartitionEntry;
use diskedit_core::table::gpt::header::GptHeader;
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
use super::{Command, Request, SetKey, SetRequest};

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
    let observed = table::observe(handle.as_ref(), &target.geometry)?;
    let target = TargetFacts {
        geometry: observed.geometry,
        ..target
    };
    let view = observed.view;
    let record = record_state(platform, &target)?;
    let occupancy = platform.occupancy(&target.path)?;
    let is_partition_node = opened_partition_node(&target)?;
    let sector_size = target.sector_size();
    let stamp = stamp_of(handle.as_ref(), target.bytes, sector_size, &view)?;
    let facts = match &view {
        TableView::Gpt(_) => Some(capture_gpt_view(
            handle.as_ref(),
            target.bytes,
            sector_size,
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
        target,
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
    let partition = view.resolve_selector(selector)?;
    capture_affected_partition(platform, target, partition.number, partition.base_bytes)
}

/// `set` 的内容属性所需程序；表属性、缺失分区或不支持的内容都没有程序。
fn set_tools<P: ToolRunner + ?Sized>(
    view: &TableView,
    set: &SetRequest,
    platform: &P,
) -> Vec<(Program, bool)> {
    let Some(partition) = view.resolve_selector(set.partition) else {
        return Vec::new();
    };
    let programs = match set.key {
        SetKey::Label => label_programs(partition.content),
        SetKey::Uuid => uuid_programs(partition.content, set.random || set.value == "random"),
        SetKey::Name | SetKey::Flag | SetKey::Type => return Vec::new(),
    };
    programs
        .into_iter()
        .map(|program| (program, platform.tool_available(program)))
        .collect()
}

pub(super) fn capture_gpt_view(
    handle: &dyn TargetHandle,
    total_bytes: u64,
    sector_size: u64,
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
    // 每份条目数组都按它自己的头字段定位与定长，并使用与只读观察相同的读取
    // 判据：头本身不可解析或数组几何不可信时交出空数组，由分类判为这一份
    // 损坏并尝试另一份副本，而不是单独中止整表采集。
    let read_array = |header: &GptHeader| {
        table::read_declared_array(handle, Some(header), sector_size).map_err(|error| {
            CaptureError::Unreadable {
                why: error.to_string(),
            }
        })
    };
    let primary_array = match &primary_shape {
        Some(header) => read_array(header)?,
        None => Vec::new(),
    };
    let backup_array = match &backup_shape {
        Some(header) => read_array(header)?,
        None => Vec::new(),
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
    use crate::app::observe::{PartitionSelector, TargetSpec};
    use crate::platform::TargetIo;
    use crate::platform::testing::{FakePlatform, SECTOR};
    use diskedit_core::fs::{Program, ProgramKind};
    use diskedit_core::table::Guid;
    use diskedit_core::table::create::gpt_content;
    use diskedit_core::table::edit::{GptTable, new_entry};
    use diskedit_core::table::gpt::entries::PartitionEntry;
    use diskedit_core::table::gpt::parse::HeaderIssue;
    use diskedit_core::table::mbr::primary::MBR_ENTRY_BASE;

    fn gpt_image(total_bytes: u64, entries: &[(u64, u64)], magic: &[(u64, &[u8])]) -> Vec<u8> {
        let sector = SECTOR as u64;
        let content = gpt_content(total_bytes, sector, Guid([9; 16])).expect("GPT 内容可生成");
        let mut bytes = vec![0u8; total_bytes as usize];
        for segment in &content.segments {
            let start = usize::try_from(segment.region.start()).expect("起点可表示");
            let end = usize::try_from(segment.region.end()).expect("终点可表示");
            bytes[start..end].copy_from_slice(&segment.bytes);
        }
        let header =
            GptHeader::parse(&bytes[sector as usize..(sector as usize) * 2]).expect("主头可解析");
        let mut all = vec![PartitionEntry::EMPTY; header.number_of_partition_entries as usize];
        for (index, &(start, end)) in entries.iter().enumerate() {
            all[index] = new_entry(
                start,
                end,
                Guid([0x83; 16]),
                Guid([index as u8 + 1; 16]),
                "",
            );
        }
        let table = GptTable {
            header,
            entries: all.clone(),
            sector_size: sector,
            total_bytes,
        };
        for segment in table.segments(&all).expect("GPT 表段可生成") {
            let start = usize::try_from(segment.region.start()).expect("起点可表示");
            let end = usize::try_from(segment.region.end()).expect("终点可表示");
            bytes[start..end].copy_from_slice(&segment.bytes);
        }
        for &(offset, magic) in magic {
            let start = offset as usize;
            bytes[start..start + magic.len()].copy_from_slice(magic);
        }
        bytes
    }

    fn repair_header_crc(bytes: &mut [u8], at: usize) {
        let size = u32::from_le_bytes(bytes[at + 12..at + 16].try_into().expect("头长度")) as usize;
        bytes[at + 16..at + 20].fill(0);
        let crc = diskedit_core::table::crc32(&bytes[at..at + size]);
        bytes[at + 16..at + 20].copy_from_slice(&crc.to_le_bytes());
    }

    fn label_last_request() -> Request {
        Request::new(
            TargetSpec::new("memory", Some(PartitionSelector::Last)),
            Command::Set(SetRequest {
                partition: PartitionSelector::Last,
                key: SetKey::Label,
                value: "label".to_owned(),
                state: String::new(),
                random: false,
                type_guid: None,
            }),
        )
        .with_sector_size(Some(SECTOR as u64))
        .with_confirmation(true)
    }

    fn assert_last_label_selects_partition_one(bytes: Vec<u8>, offset: u64) {
        let platform =
            FakePlatform::with_target(bytes.clone()).with_content_occupancy(Occupancy::Idle);
        let request = label_last_request();
        let snapshot = capture_edit(&platform, &request).expect("现场应可采集");
        let usage = snapshot.partition_usage.as_ref().expect("应有分区使用事实");
        assert_eq!(usage.number(), 1, "占用事实必须取自末端最靠后的分区 1");
        let PartitionUsageFacts::ImageContent { offset: actual, .. } = usage else {
            panic!("镜像分区应得到内容占用事实：{usage:?}");
        };
        assert_eq!(*actual, offset);
        assert_eq!(
            snapshot.tools,
            vec![(Program::from_kind(ProgramKind::Tune2fs), true)],
            "内容属性程序必须按同一个分区的内容选择"
        );
        let decision = crate::app::decide::command::edit::set(&snapshot, &request);
        let crate::app::decide::Decision::Execute { plan, .. } = decision else {
            panic!("空闲目标上的 set label :last 应生成计划：{decision:?}");
        };
        assert!(
            matches!(
                &plan.steps()[0].kind,
                crate::app::decide::StepKind::SetProperty { partition: 1, .. }
            ),
            "写入号也必须与占用/程序选中的是同一个分区：{:?}",
            plan.steps()
        );

        let occupied = FakePlatform::with_target(bytes).with_content_occupancy(Occupancy::Used {
            evidence: "mounted from a loop device".to_owned(),
        });
        let snapshot = capture_edit(&occupied, &request).expect("占用现场应可采集");
        assert_eq!(
            snapshot
                .partition_usage
                .as_ref()
                .map(PartitionUsageFacts::number),
            Some(1)
        );
        let decision = crate::app::decide::command::edit::set(&snapshot, &request);
        assert!(
            matches!(
                decision,
                crate::app::decide::Decision::Refuse(crate::app::decide::Refusal::Occupied { .. })
            ),
            ":last 选中的分区被占用时必须拒绝：{decision:?}"
        );
    }

    #[test]
    fn last_selector_is_consistent_on_a_gpt_whose_entry_order_differs_from_extent_order() {
        let total = 16 << 20;
        let first = (12288u64, 20479u64);
        let second = (4096u64, 6143u64);
        let mut ext = [0u8; 64];
        ext[0..4].copy_from_slice(&16u32.to_le_bytes());
        ext[4..8].copy_from_slice(&256u32.to_le_bytes());
        ext[24..28].copy_from_slice(&0u32.to_le_bytes());
        ext[32..36].copy_from_slice(&8192u32.to_le_bytes());
        ext[40..44].copy_from_slice(&16u32.to_le_bytes());
        ext[56..58].copy_from_slice(&0xEF53u16.to_le_bytes());
        let bytes = gpt_image(
            total,
            &[first, second],
            &[(first.0 * 512 + 1024, ext.as_slice())],
        );
        assert_last_label_selects_partition_one(bytes, first.0 * 512);
    }

    fn mbr_with_logical_partition() -> Vec<u8> {
        let total_lba = 8192usize;
        let mut bytes = vec![0u8; total_lba * SECTOR];
        let put = |bytes: &mut [u8], offset: usize, kind: u8, start: u32, sectors: u32| {
            bytes[offset + 4] = kind;
            bytes[offset + 8..offset + 12].copy_from_slice(&start.to_le_bytes());
            bytes[offset + 12..offset + 16].copy_from_slice(&sectors.to_le_bytes());
        };
        put(&mut bytes, MBR_ENTRY_BASE, 0x83, 2048, 1024);
        put(&mut bytes, MBR_ENTRY_BASE + 16, 0x05, 4096, 2048);
        let ebr = 4096 * SECTOR;
        put(&mut bytes, ebr + MBR_ENTRY_BASE + 16, 0x83, 1, 512);
        bytes[510..512].copy_from_slice(&[0x55, 0xAA]);
        bytes[ebr + 510..ebr + 512].copy_from_slice(&[0x55, 0xAA]);
        let primary = 2048 * SECTOR;
        let sb = primary + 1024;
        bytes[sb..sb + 4].copy_from_slice(&16u32.to_le_bytes());
        bytes[sb + 4..sb + 8].copy_from_slice(&256u32.to_le_bytes());
        bytes[sb + 24..sb + 28].copy_from_slice(&0u32.to_le_bytes());
        bytes[sb + 32..sb + 36].copy_from_slice(&8192u32.to_le_bytes());
        bytes[sb + 40..sb + 44].copy_from_slice(&16u32.to_le_bytes());
        bytes[sb + 56..sb + 58].copy_from_slice(&0xEF53u16.to_le_bytes());
        bytes
    }

    #[test]
    fn last_selector_on_an_mbr_with_logical_partitions_stays_on_the_primary_table() {
        let bytes = mbr_with_logical_partition();
        assert_last_label_selects_partition_one(bytes, 2048 * (SECTOR as u64));
    }

    fn gpt_with_broken_primary_array_location() -> Vec<u8> {
        let total = 4 << 20;
        let mut bytes = gpt_image(total, &[(2048, 4095)], &[]);
        let primary = SECTOR;
        bytes[primary + 72..primary + 80].copy_from_slice(&(u64::MAX - 1).to_le_bytes());
        repair_header_crc(&mut bytes, primary);
        bytes
    }

    #[test]
    fn capture_matches_observation_when_the_primary_array_location_overflows() {
        let total = 4 << 20;
        let bytes = gpt_with_broken_primary_array_location();
        let platform = FakePlatform::with_target(bytes);
        let handle = platform
            .open_target_read_only(std::path::Path::new("memory"))
            .expect("内存目标可打开");
        let geometry = crate::app::observe::GeometryContext::resolve_override(
            handle.as_ref(),
            Some(SECTOR as u64),
        )
        .expect("测试几何应可解析");
        let view = table::observe(handle.as_ref(), &geometry)
            .expect("观察应回退到备份 GPT")
            .view;
        let TableView::Gpt(view) = view else {
            panic!("观察结果应为 GPT 视图：{view:?}");
        };
        assert!(
            view.issues.contains(&HeaderIssue::PrimaryUnreadable),
            "{:?}",
            view.issues
        );
        assert_eq!(view.partitions.len(), 1);
        let facts = capture_gpt_view(handle.as_ref(), total, SECTOR as u64)
            .expect("主头数组位置溢出不应让采集失败：应与观察一致回退备份");
        let TableFacts::Gpt { entries, state, .. } = facts else {
            panic!("应得到 GPT 事实");
        };
        assert!(matches!(
            state,
            GptState::NeedsRepair {
                cause: HeaderIssue::PrimaryUnreadable
            }
        ));
        let live: Vec<_> = entries
            .iter()
            .filter(|entry| !entry.partition_type_guid.is_zero())
            .collect();
        assert_eq!(live.len(), view.partitions.len());
        assert_eq!(live[0].starting_lba, view.partitions[0].first_lba);
        assert_eq!(live[0].ending_lba, view.partitions[0].last_lba);
    }

    #[test]
    fn capture_edit_collects_backup_facts_when_the_primary_array_location_overflows() {
        let bytes = gpt_with_broken_primary_array_location();
        let platform = FakePlatform::with_target(bytes).with_content_occupancy(Occupancy::Idle);
        let request = Request::new(
            TargetSpec::new("memory", Some(PartitionSelector::Number(1))),
            Command::Delete {
                partition: PartitionSelector::Number(1),
            },
        )
        .with_sector_size(Some(SECTOR as u64))
        .with_confirmation(true);
        let snapshot = capture_edit(&platform, &request).expect("编辑采集应由备份副本成功");
        let Some(TableFacts::Gpt { entries, .. }) = snapshot.facts else {
            panic!("应得到 GPT 编辑事实");
        };
        let live = entries
            .iter()
            .filter(|entry| !entry.partition_type_guid.is_zero())
            .count();
        assert_eq!(live, 1);
        let TableView::Gpt(view) = &snapshot.view else {
            panic!("视图应为 GPT");
        };
        assert_eq!(live, view.partitions.len());
    }

    #[test]
    fn capture_still_refuses_two_unusable_gpt_copies() {
        let total = 4 << 20;
        let mut bytes = gpt_with_broken_primary_array_location();
        let backup_header = (total as usize) - SECTOR;
        bytes[backup_header + 16] ^= 0xFF;
        let platform = FakePlatform::with_target(bytes);
        let handle = platform
            .open_target_read_only(std::path::Path::new("memory"))
            .expect("内存目标可打开");
        let geometry = crate::app::observe::GeometryContext::resolve_override(
            handle.as_ref(),
            Some(SECTOR as u64),
        )
        .expect("测试几何应可解析");
        assert!(
            matches!(
                table::observe(handle.as_ref(), &geometry).map(|observed| observed.view),
                Ok(TableView::Damaged { .. })
            ),
            "双副本损坏必须仍观察为 Damaged"
        );
        assert!(
            capture_gpt_view(handle.as_ref(), total, SECTOR as u64).is_err(),
            "双副本损坏时采集必须拒绝"
        );
    }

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
        } = capture_gpt_view(handle.as_ref(), total, sector_size).expect("应读出 GPT")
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
        assert_eq!(snapshot.target.sector_size(), 4096);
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
