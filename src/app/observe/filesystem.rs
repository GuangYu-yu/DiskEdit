//! 文件系统命令的现场：目标、表视图、记录、占用与所选分区的事实。
//!
//! 外部程序能否运行是宿主事实，与分区内容一起一次采齐；判定层据此给出
//! `ToolMissing`，而不是等执行时才发现。这里不决定任何做法，只如实记录。

use diskedit_core::fs::{ContentKind, MOUNT_STEP, MountNeed, Program, UMOUNT_STEP, Verb, catalog};

use crate::platform::{
    MountControl, MountFacts, Occupancy, OccupancyProbe, RecordStore, TargetIo, TargetKind,
    ToolRunner,
};

use super::new::{PriorState, prior_state, stamp_of};
use super::records::RecordState;
use super::snapshot::{
    CaptureError, PartitionUsageFacts, TargetFacts, capture_affected_partition, open_path,
    open_target, opened_partition_node, record_state,
};
use super::table::{self, PartitionView, TableView};
use super::{Command, PartitionSelector, Request};

/// 所选分区在目标上的事实。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PartitionFacts {
    pub number: u32,
    pub base_bytes: u64,
    pub bytes: u64,
    pub content: ContentKind,
}

/// 文件系统命令消费的现场。
#[derive(Clone, Debug)]
pub struct FilesystemSnapshot {
    pub target: TargetFacts,
    pub view: TableView,
    pub record: RecordState,
    pub occupancy: Occupancy,
    pub prior: PriorState,
    pub is_partition_node: bool,
    /// 用户给出的分区选择器；整目标形态为 `None`。
    pub selector: Option<PartitionSelector>,
    /// 选择器在表里的落点；选择器为空或落点不存在时为 `None`。
    pub selected: Option<PartitionFacts>,
    /// 所选能力需要的程序及其可用性，按执行顺序。
    pub tools: Vec<(Program, bool)>,
    /// 设备形态下所选分区的使用事实；镜像与在线挂载形态不适用时为 `None`。
    pub partition_usage: Option<PartitionUsageFacts>,
    /// 挂载点形态的挂载事实；分区形态为 `None`。
    pub mount: Option<MountFacts>,
    /// 计划期整张分区表的摘要；执行端在首个写步骤前按表视图区间重算并比对。
    pub stamp: [u8; 32],
}

/// 采集文件系统命令的现场。
///
/// 目标是一个目录时先把它反查成挂载事实，再以所在整盘为现场：这样在线形态与
/// 离线形态消费同一份分区事实。
pub fn capture<P: TargetIo + RecordStore + OccupancyProbe + MountControl + ToolRunner + ?Sized>(
    platform: &P,
    request: &Request,
) -> Result<FilesystemSnapshot, CaptureError> {
    if let Some(path) = request.target()
        && platform.is_directory(path)
    {
        return capture_mounted(platform, request, path);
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
    let prior = prior_state(&record);
    let sector_size = handle.sector_size().unwrap_or(target.sector_size);
    let stamp = stamp_of(handle.as_ref(), handle.len(), sector_size, &view)?;
    let selector = selector_of(request.command());
    let selected = selector
        .and_then(|selector| resolve(&view, selector))
        .map(PartitionFacts::from);
    // 设备形态逐项采集分区使用；镜像按分区起点读内容。读不到就是 `Unknown`，
    // 判定层据此拒绝。
    let partition_usage = selected.as_ref().and_then(|partition| {
        capture_affected_partition(platform, &target, partition.number, partition.base_bytes)
    });
    let mut tools: Vec<(Program, bool)> = required_programs(request.command(), selected.as_ref())
        .into_iter()
        .map(|program| (program, platform.tool_available(program)))
        .collect();
    // 档案标注需要挂载完成 resize（扩或缩）的家族，还要证明挂载与卸载程序可用；
    // 哪些族需要挂载由档案的 mount 列给出，不在这里手写族清单。
    if matches!(request.command(), Command::Resize(resize) if resize.fs_only)
        && let Some(partition) = &selected
        && catalog::profile(partition.content).mount != MountNeed::Never
    {
        for program in [MOUNT_STEP.program, UMOUNT_STEP.program] {
            if !tools.iter().any(|(known, _)| *known == program) {
                tools.push((program, platform.tool_available(program)));
            }
        }
    }
    Ok(FilesystemSnapshot {
        target: TargetFacts {
            sector_size,
            ..target
        },
        view,
        record,
        occupancy,
        prior,
        is_partition_node,
        selector,
        selected,
        tools,
        partition_usage,
        mount: None,
        stamp,
    })
}

/// 挂载点形态：反查挂载事实，然后以所在整盘为现场。
///
/// 在线形态的目标本来就挂载着，占用闸不适用；这里只如实记录"它挂在哪里、是哪
/// 个分区的文件系统"。
fn capture_mounted<
    P: TargetIo + RecordStore + OccupancyProbe + MountControl + ToolRunner + ?Sized,
>(
    platform: &P,
    request: &Request,
    path: &std::path::Path,
) -> Result<FilesystemSnapshot, CaptureError> {
    let facts = platform.mount_facts(path)?;
    let (disk, number) = match &facts {
        MountFacts::Mounted {
            disk, partition, ..
        } => (disk.clone(), *partition),
        MountFacts::NotMounted => {
            return Err(CaptureError::Unreadable {
                why: format!("{} is not a mount point", path.display()),
            });
        }
        MountFacts::Ambiguous => {
            return Err(CaptureError::Unreadable {
                why: format!("{} has more than one mount record", path.display()),
            });
        }
        MountFacts::NotPartition { device } => {
            return Err(CaptureError::Unreadable {
                why: format!(
                    "{} is not a partition; use the :N form for a whole disk or volume",
                    device.display()
                ),
            });
        }
        MountFacts::Unmapped { why } => {
            return Err(CaptureError::Unreadable {
                why: format!("cannot map {} to a whole disk: {why}", path.display()),
            });
        }
    };
    let target = open_disk(platform, &disk, request)?;
    let handle = platform.open_target_read_only(&target.path)?;
    if handle.kind() == TargetKind::BlockDevice {
        platform
            .verify_online_mount_device(&facts, handle.block_device_number())
            .map_err(|error| CaptureError::Unreadable {
                why: error.to_string(),
            })?;
    }
    let view = table::observe(handle.as_ref(), request.sector_size(), handle.sector_size())
        .map_err(|error| CaptureError::Unreadable {
            why: error.to_string(),
        })?;
    let record = record_state(platform, &target)?;
    let prior = prior_state(&record);
    let selected = view.find(number).map(PartitionFacts::from);
    let sector_size = handle.sector_size().unwrap_or(target.sector_size);
    let stamp = stamp_of(handle.as_ref(), handle.len(), sector_size, &view)?;
    let tools = selected
        .as_ref()
        .map_or_else(Vec::new, |partition| {
            catalog::profile(partition.content).required_programs(Verb::Grow)
        })
        .into_iter()
        .map(|program| (program, platform.tool_available(program)))
        .collect();
    // 在线形态：目标就是用户已挂载的挂载点，占用闸由在线前置处理；仍如实探测整盘
    // 占用，读不到就是 `Unknown`，空闲只由明确的探测结果给出。
    let occupancy = platform.occupancy(&target.path)?;
    Ok(FilesystemSnapshot {
        target,
        view,
        record,
        occupancy,
        prior,
        is_partition_node: false,
        selector: None,
        selected,
        tools,
        partition_usage: None,
        mount: Some(facts),
        stamp,
    })
}

/// 以整盘为现场：与整目标形态同一套打开规则（身份探测失败不折成无身份、
/// 扇区尺寸不可知即拒绝、`--alias` 只用于自身证明不了身份的盘）。
pub(super) fn open_disk<P: TargetIo + ?Sized>(
    platform: &P,
    disk: &std::path::Path,
    request: &Request,
) -> Result<TargetFacts, CaptureError> {
    open_path(platform, disk, request.alias(), request.sector_size())
}

impl From<&PartitionView> for PartitionFacts {
    fn from(partition: &PartitionView) -> Self {
        Self {
            number: partition.number,
            base_bytes: partition.base_bytes,
            bytes: partition.bytes,
            content: partition.content,
        }
    }
}

fn resolve(view: &TableView, selector: PartitionSelector) -> Option<&PartitionView> {
    match selector {
        PartitionSelector::Number(number) => view.find(number),
        PartitionSelector::Last => view.last(),
    }
}

/// 命令携带的分区选择器；只有分区目标形态才有。
fn selector_of(command: &Command) -> Option<PartitionSelector> {
    match command {
        Command::Mkfs { partition, .. } => *partition,
        Command::Delete { partition } | Command::Check { partition, .. } => Some(*partition),
        Command::Resize(resize) => resize.partition,
        Command::Layout { .. }
        | Command::RecordsList { .. }
        | Command::RecordsVerify { .. }
        | Command::RecordsShow
        | Command::Move(_)
        | Command::Copy(_)
        | Command::Set(_)
        | Command::Undo
        | Command::Replay
        | Command::Release { .. }
        | Command::New { .. }
        | Command::Add(_) => None,
    }
}

/// 该命令所选能力需要的程序；能力不支持时为空。
fn required_programs(command: &Command, selected: Option<&PartitionFacts>) -> Vec<Program> {
    match command {
        Command::Mkfs { filesystem, .. } => {
            catalog::profile(filesystem.content()).required_programs(Verb::Mkfs)
        }
        Command::Resize(resize) if resize.fs_only => selected.map_or_else(Vec::new, |partition| {
            catalog::profile(partition.content).required_programs(Verb::Grow)
        }),
        Command::Layout { .. }
        | Command::RecordsList { .. }
        | Command::RecordsVerify { .. }
        | Command::RecordsShow
        | Command::Resize(_)
        | Command::Move(_)
        | Command::Copy(_)
        | Command::Delete { .. }
        | Command::Set(_)
        | Command::Check { .. }
        | Command::Undo
        | Command::Replay
        | Command::Release { .. }
        | Command::New { .. }
        | Command::Add(_) => Vec::new(),
    }
}
