//! 表编辑命令的现场：原始表字节、写前摘要、占用与记录。
//!
//! `add` / `delete` / `set` 的判定需要"当前表长什么样"，而表视图只留了渲染用的
//! 投影。这里把可编辑的原始表与渲染视图一起采齐：判定层据此算出新字节，执行层
//! 只消费由此生成的写段。

use diskedit_core::fs::{Program, label_programs, uuid_programs};
use diskedit_core::policy::gpt::GptReadiness;
use diskedit_core::region::Region;
use diskedit_core::table::create::MBR_SECTOR_BYTES;
use diskedit_core::table::gpt::entries::PartitionEntry;
use diskedit_core::table::gpt::header::GptHeader;

use crate::platform::{
    MountControl, Occupancy, OccupancyProbe, RecordStore, TargetHandle, TargetIo, ToolRunner,
};

use super::new::{PriorState, prior_state, read_region, stamp_of};
use super::records::RecordState;
use super::snapshot::{
    CaptureError, PartitionUsageFacts, Probe, TargetFacts, capture_affected_partition, open_target,
    opened_partition_node, partition_facts_for_view, record_state,
};
use super::table::{self, GptObserved, TableView};
use super::{Command, Request, SetKey, SetRequest};

/// 可编辑的表事实。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TableFacts {
    Gpt {
        header: GptHeader,
        entries: Vec<PartitionEntry>,
        sector_size: u64,
        total_bytes: u64,
        /// 由同一 `GptCopy` 与 `PmbrPlan` 一次性派生的表写就绪结论；位置/PMBR 维护与
        /// 表写拒绝只消费它，不重算问题集合或保护 MBR 字节。
        readiness: GptReadiness,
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
    /// 写前表区摘要（含采样区间）：无未结表原像时等于当前 `stamp`；有 pending 表
    /// 原像时按记录原像还原摘要窗口后计算。
    pub pre_write_stamp: diskedit_core::table::stamp::TableSnapshot,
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
    let table::ObservedTable {
        view,
        geometry,
        gpt,
        ..
    } = table::observe(handle.as_ref(), &target.geometry)?;
    let target = TargetFacts { geometry, ..target };
    let record = record_state(platform, &target)?;
    let occupancy = platform.occupancy(&target.path)?;
    let is_partition_node = opened_partition_node(&target)?;
    let sector_size = target.sector_size();
    let (stamp, facts) =
        table_facts_and_stamp(handle.as_ref(), target.bytes, sector_size, &view, gpt)?;
    let prior = prior_state(&record);
    let pre_write_stamp = super::new::pre_write_table_snapshot(
        handle.as_ref(),
        super::new::stamp_regions(target.bytes, sector_size, &view)?,
        stamp,
        &prior,
        record.bytes.as_deref(),
    )?;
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
        pre_write_stamp,
        is_partition_node,
        partition_usage,
        table_partitions,
        tools,
    })
}

impl EditSnapshot {
    /// 写前表摘要（含采样区间）；表写构造器据此构造写前闸期望摘要。
    pub fn pre_write_table_stamp(&self) -> diskedit_core::table::stamp::TableSnapshot {
        self.pre_write_stamp.clone()
    }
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

/// 由单次表观察的产出组装编辑表事实与写前摘要：GPT 直接取 `table::observe` 单次
/// 读盘派生的 `GptObserved`（不重新读头/数组、不第二次 classify），MBR/无表沿用
/// 摘要区间读取。非 GPT 形态的 `stamp` 也在此一次性给出。
pub(super) fn table_facts_and_stamp(
    handle: &dyn TargetHandle,
    total_bytes: u64,
    sector_size: u64,
    view: &TableView,
    gpt: Option<GptObserved>,
) -> Result<([u8; 32], Option<TableFacts>), CaptureError> {
    match view {
        TableView::Gpt(_) => {
            let gpt = gpt.ok_or_else(|| CaptureError::Unreadable {
                why: "the GPT observation did not carry its single-read table facts".to_owned(),
            })?;
            Ok((
                gpt.stamp,
                Some(TableFacts::Gpt {
                    header: gpt.header,
                    entries: gpt.entries,
                    sector_size,
                    total_bytes,
                    readiness: gpt.readiness,
                }),
            ))
        }
        TableView::Mbr(_) => {
            let stamp = stamp_of(handle, total_bytes, sector_size, view)?;
            let facts = capture_mbr(handle, total_bytes, sector_size)?;
            Ok((stamp, Some(facts)))
        }
        TableView::None | TableView::Damaged { .. } => {
            let stamp = stamp_of(handle, total_bytes, sector_size, view)?;
            Ok((stamp, None))
        }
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
        let platform = FakePlatform::with_target(bytes.clone())
            .with_occupancy(Occupancy::Idle)
            .with_content_occupancy(Occupancy::Idle);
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

        let occupied = FakePlatform::with_target(bytes)
            .with_occupancy(Occupancy::Idle)
            .with_content_occupancy(Occupancy::Used {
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
        let observed = table::observe(handle.as_ref(), &geometry).expect("观察应回退到备份 GPT");
        let TableView::Gpt(view) = &observed.view else {
            panic!("观察结果应为 GPT 视图：{:?}", observed.view);
        };
        assert!(
            view.issues.contains(&HeaderIssue::PrimaryUnreadable),
            "{:?}",
            view.issues
        );
        assert_eq!(view.partitions.len(), 1);
        assert!(view.readiness.refusal_error().is_some());
        assert!(!view.readiness.is_clean());

        let TableFacts::Gpt {
            entries, readiness, ..
        } = table_facts_and_stamp(
            handle.as_ref(),
            total,
            SECTOR as u64,
            &observed.view,
            observed.gpt,
        )
        .expect("单次观察事实组装成功")
        .1
        .expect("GPT 视图必带表事实")
        else {
            panic!("应得到 GPT 事实");
        };
        assert_eq!(
            &readiness, &view.readiness,
            "facts 与 view 共用同一 readiness"
        );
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
        let platform = FakePlatform::with_target(bytes)
            .with_occupancy(Occupancy::Idle)
            .with_content_occupancy(Occupancy::Idle);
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
        let observed = table::observe(handle.as_ref(), &geometry).expect("双副本损坏观察不报错");
        assert!(
            matches!(observed.view, TableView::Damaged { .. }),
            "双副本损坏必须仍观察为 Damaged"
        );
        assert!(observed.gpt.is_none(), "双副本损坏时不产出可编辑 GPT 事实");
        let (stamp, facts) = table_facts_and_stamp(
            handle.as_ref(),
            total,
            SECTOR as u64,
            &observed.view,
            observed.gpt,
        )
        .expect("Damaged 视图只读摘要可采集");
        assert_eq!(
            stamp,
            stamp_of(handle.as_ref(), total, SECTOR as u64, &observed.view).expect("同摘要")
        );
        assert!(facts.is_none(), "Damaged 表不产出可编辑 facts");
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
        let observed = table::observe(
            handle.as_ref(),
            &crate::app::observe::GeometryContext::fixed(
                sector_size,
                crate::app::observe::SectorSource::ExplicitRequest,
            )
            .expect("几何合法"),
        )
        .expect("GPT 观察成功");
        let gpt = observed.gpt.expect("应带单次 GPT 事实");
        assert_eq!(
            gpt.header.partition_entry_lba,
            diskedit_core::table::PRIMARY_ARRAY_LBA
        );
        assert_eq!(
            gpt.entries.len(),
            gpt.header.number_of_partition_entries as usize
        );
    }

    /// 记录对元数据区间的每次 `read_at`，证明单次观察不重复读头或声明数组。
    struct MetadataCountingHandle {
        inner: Box<dyn TargetHandle>,
        spans: std::cell::RefCell<Vec<(u64, u64)>>,
    }

    impl crate::platform::TargetHandle for MetadataCountingHandle {
        fn path(&self) -> &std::path::Path {
            self.inner.path()
        }

        fn len(&self) -> u64 {
            self.inner.len()
        }

        fn kind(&self) -> crate::platform::TargetKind {
            self.inner.kind()
        }

        fn raw_fd(&self) -> Option<i32> {
            None
        }

        fn sector_size(&self) -> Option<u64> {
            self.inner.sector_size()
        }

        fn read_at(&self, offset: u64, buf: &mut [u8]) -> crate::platform::PlatformResult<usize> {
            self.spans
                .borrow_mut()
                .push((offset, offset.saturating_add(buf.len() as u64)));
            self.inner.read_at(offset, buf)
        }

        fn write_at(
            &mut self,
            _offset: u64,
            _buf: &[u8],
        ) -> crate::platform::PlatformResult<usize> {
            Err(crate::platform::PlatformError::not_supported("read-only"))
        }

        fn barrier(&mut self) -> crate::platform::PlatformResult<()> {
            Ok(())
        }

        fn refresh_partitions(&mut self) -> crate::platform::PlatformResult<()> {
            Ok(())
        }
    }

    fn overlap_bytes(spans: &[(u64, u64)], start: u64, end: u64) -> u64 {
        spans
            .iter()
            .filter_map(|&(a, b)| {
                let lo = a.max(start);
                let hi = b.min(end);
                if hi > lo { Some(hi - lo) } else { None }
            })
            .sum()
    }

    #[test]
    fn single_observation_reads_headers_and_arrays_once_and_matches_preflight_stamp() {
        let total = 4 << 20;
        let sector_size = SECTOR as u64;
        let bytes = gpt_image(total, &[(2048, 4095)], &[]);
        let raw = MetadataCountingHandle {
            inner: FakePlatform::with_target(bytes.clone())
                .open_target_read_only(std::path::Path::new("memory"))
                .expect("可打开"),
            spans: std::cell::RefCell::new(Vec::new()),
        };
        let geometry =
            crate::app::observe::GeometryContext::resolve_override(&raw, Some(sector_size))
                .expect("几何合法");
        let observed = table::observe(&raw, &geometry).expect("GPT 观察成功");
        assert!(matches!(observed.view, TableView::Gpt(_)));
        let observe_span_count = raw.spans.borrow().len();
        let (stamp, facts) = table_facts_and_stamp(
            &raw,
            total,
            sector_size,
            &observed.view,
            observed.gpt.clone(),
        )
        .expect("GPT facts 组装成功");
        assert!(facts.is_some());
        assert_eq!(stamp, observed.gpt.as_ref().expect("gpt facts").stamp);
        assert_eq!(
            raw.spans.borrow().len(),
            observe_span_count,
            "GPT table_facts_and_stamp 不得再向句柄发起任何读取"
        );
        let spans = raw.spans.borrow();
        assert_eq!(
            spans.len(),
            observe_span_count,
            "stamp_of 重读不应与单次观察读混算"
        );
        // 每个区间按“读取区间与目标区间的交叠字节数”累计不得超过区间长度；若是
        // 两次独立读取，交叠字节数会翻倍。
        assert_eq!(
            overlap_bytes(&spans, sector_size, 2 * sector_size),
            sector_size,
            "主头扇区必须只读一次：{spans:?}"
        );
        assert_eq!(
            overlap_bytes(&spans, 2 * sector_size, 34 * sector_size),
            32 * sector_size,
            "主数组声明区间不得重复读：{spans:?}"
        );
        drop(spans);
        assert_eq!(
            stamp,
            stamp_of(&raw, total, sector_size, &observed.view).expect("重读摘要"),
            "单次观察摘要必须与 preflight 同算法同区间重读一致"
        );

        // preflight 对 `stamp_regions` 重读后重算 `table_stamp`：只要摘要窗口内任意
        // 字节改变，哈希就必须改变（直接改内存切片验证摘要算法的字节敏感性，
        // 测试不调用原始句柄写接口）。
        let TableView::Gpt(gpt_view) = &observed.view else {
            panic!("预期 GPT 视图");
        };
        let mut altered_parts: Vec<Vec<u8>> = gpt_view
            .stamp_regions
            .iter()
            .map(|region| {
                let start = region.start() as usize;
                let end = region.end() as usize;
                bytes[start..end].to_vec()
            })
            .collect();
        altered_parts[0][100] ^= 0x40;
        let altered_refs: Vec<&[u8]> = altered_parts.iter().map(Vec::as_slice).collect();
        let altered_digest = diskedit_core::table::stamp::table_stamp(&altered_refs);
        assert_ne!(
            altered_digest, stamp,
            "stamp 窗口内任意字节改变时重算摘要必须与观察摘要不同"
        );
    }

    #[test]
    fn broken_pmbr_signature_or_chs_is_repaired_by_add_plan_not_skipped_as_clean() {
        let total = 4 << 20;
        let clean = gpt_image(total, &[(2048, 4095)], &[]);
        let pmbr = diskedit_core::table::create::protective_mbr_image(
            &vec![0u8; SECTOR],
            total / (SECTOR as u64),
        );
        let mut canonical = clean;
        canonical[..512].copy_from_slice(&pmbr);

        // 先验证完整合规 PMBR 不被误写：无问题表 add 新分区不应带 LBA0 修复段以外的差异。
        for mutate in [
            ("signature", 510usize, 0u8),
            ("start_chs", 447usize, 0xFFu8),
            ("end_chs", 451usize, 0x00u8),
        ] {
            let mut bytes = canonical.clone();
            bytes[mutate.1] = mutate.2;
            let platform = FakePlatform::with_target(bytes)
                .with_occupancy(Occupancy::Idle)
                .with_content_occupancy(Occupancy::Idle);
            let request = Request::new(
                TargetSpec::new("memory", None),
                Command::Add(crate::app::observe::AddRequest {
                    size: 512 * 512,
                    start: None,
                    align: crate::app::observe::Alignment::Default,
                    part_number: Some(2),
                    name: None,
                    type_guid: Some(crate::app::observe::TypeSelector::Guid(
                        Guid::parse("0FC63DAF-8483-4772-8E79-3D69D8477DE4").expect("type guid"),
                    )),
                    dry_run: false,
                }),
            )
            .with_sector_size(Some(SECTOR as u64))
            .with_confirmation(true);
            let snapshot = capture_edit(&platform, &request).expect("编辑现场可采集");
            let Some(TableFacts::Gpt { readiness, .. }) = &snapshot.facts else {
                panic!("应有 GPT 编辑事实");
            };
            assert!(
                !readiness.is_clean(),
                "{}: PMBR {} 破损不得判 Clean",
                mutate.0,
                mutate.0
            );
            let decision = crate::app::decide::command::edit::add(&snapshot, &request);
            let crate::app::decide::Decision::Execute { plan, .. } = decision else {
                panic!("{}: 应产出修复并入的执行计划：{decision:?}", mutate.0);
            };
            let lba0_segments: Vec<_> = plan
                .steps()
                .iter()
                .filter_map(|step| {
                    if let crate::app::decide::StepKind::WriteTable { segments, .. } = &step.kind {
                        Some(segments.as_slice())
                    } else {
                        None
                    }
                })
                .flatten()
                .filter(|segment| segment.region.start() == 0)
                .collect();
            assert_eq!(
                lba0_segments.len(),
                1,
                "{}: 应有且仅有一段 LBA0 修复段",
                mutate.0
            );
            let written = &lba0_segments[0].bytes;
            assert_eq!(&written[510..512], &[0x55, 0xAA]);
            assert_eq!(&written[447..450], &[0x00, 0x02, 0x00]);
            assert_eq!(&written[451..454], &[0xFF, 0xFF, 0xFF]);
        }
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
        let mut platform = FakePlatform::with_target(bytes).with_occupancy(Occupancy::Idle);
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
