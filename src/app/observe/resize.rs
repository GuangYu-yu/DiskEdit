//! `resize` 的现场：可编辑表事实、所选分区几何、占用、记录与所需外部程序的一次采集。
//!
//! 判定层需要"当前表长什么样""所选分区占哪几个 LBA""分区里是什么内容""哪些工具
//! 可用"，这些事实在锁前采一次；判定只消费这份快照，磁盘探测止于采集阶段。

use std::path::PathBuf;

use diskedit_core::fs::{
    ContentKind, MinSizeParse, ProbeTarget, Program, ShrinkFloor, SizeParse, Verb, catalog,
    filesystem_resize_programs, lvm_shrink_programs, online_filesystem_programs,
    swap_rebuild_programs,
};

use crate::app::lvm::{self, LvSelection, LvmError};
use crate::platform::{
    HostEnvironment, Launched, LoopBindOutcome, LoopBinding, MountControl, MountFacts, Occupancy,
    OccupancyProbe, PartitionMount, RecordStore, TargetIo, TargetKind, ToolRunner,
};

use super::content;
use super::edit::{self, TableFacts};
use super::new::{PriorState, prior_state};
use super::records::RecordState;
use super::snapshot::{
    CaptureError, PartitionUsageFacts, Probe, TargetFacts, capture_affected_partition,
    capture_partition_usage, open_target, opened_partition_node, partition_facts_for_view,
    record_state,
};
use super::table::{self, PartitionView, TableView};
use super::{CarrierStatus, Command, PartitionSelector, Request, ResizeRequest, SizeSpec};

/// `resize` 消费的现场。
#[derive(Clone, Debug)]
pub struct ResizeSnapshot {
    pub target: TargetFacts,
    pub occupancy: Occupancy,
    pub record: RecordState,
    pub prior: PriorState,
    pub view: TableView,
    /// 表不可编辑时为 `None`；此时 `view` 说明原因。
    pub facts: Option<TableFacts>,
    /// 无分区表（superfloppy）时整盘内容；有表时为 `None`。
    pub whole_content: Option<ContentKind>,
    pub stamp: [u8; 32],
    /// 写前表区摘要（含采样区间）：无未结表原像时等于当前 `stamp`；有 pending 表
    /// 原像时按记录原像还原摘要窗口后计算。
    pub pre_write_stamp: diskedit_core::table::stamp::TableSnapshot,
    pub is_partition_node: bool,
    pub selector: Option<PartitionSelector>,
    /// 选择器在表里的落点。
    pub selected: Option<PartitionView>,
    /// 所选内容在扩容与收缩两个方向上需要的程序及其可用性。
    pub tools: Vec<(Program, bool)>,
    /// 所选分区是 LVM2 PV 时的只读现场；其他内容或 `--no-fs` 时为 `None`。
    pub lvm: Option<LvmFacts>,
    /// 所选分区正在本命名空间里挂载时的在线现场；离线形态为 `None`。
    pub online: Option<OnlineFacts>,
    /// 内核当前看到的分区起点与字节长度；只在块设备上采集，读取失败显式保留。
    pub kernel_partition: Option<Result<Option<(u64, u64)>, String>>,
    /// 只读探得的当前内容尺寸；仅在“表几何已满足、判断剩余内容阶段”时采集。
    pub content_size: Option<Result<ContentSize, String>>,
    /// 所选分区的使用事实；`Device` 带挂载与活动 swap，`ImageContent` 只带内容占用。
    pub partition_usage: Option<PartitionUsageFacts>,
    /// 整表写前必须确认的完整分区集合；包含内核表外子分区。
    pub table_partitions: Probe<Vec<PartitionUsageFacts>>,
    /// 计划搬迁的右侧分区占用。
    pub relocation_usage: Vec<PartitionUsageFacts>,
    /// 收缩时的最小字节估算（ext 为最小块数 × 超级块块大小；ntfs 为 info 探针报的
    /// 可收缩字节数；btrfs 为超级块记录的本设备已分配字节数）。其余族、非收缩与
    /// `--no-fs`、在线形态为 `None`；需要下限却没取到时是 `Some(Err(..))`，由判定层
    /// 按"缺工具"或"探针失败"分别拒绝。
    pub min_bytes: Option<Result<u64, MinimumSizeError>>,
    /// 宿主 VM 载体的可用状态；在线扩容缺少本地工具时判定层据此决定是否交给载体。
    pub carrier: CarrierStatus,
}

/// 收缩下限读不到的原因：与判定层的拒绝一一对应。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MinimumSizeError {
    /// 所需外部程序不在 PATH 上；与基线的 `ToolMissing` 同义。
    ToolMissing(Program),
    /// 探针本身失败：命令退出非零、输出不可解析或超级块没有可用值。
    Probe(String),
}

/// 已挂载分区的在线几何调整现场。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OnlineFacts {
    /// 本命名空间里的挂载点；文件系统工具按它定位目标。
    pub mount_point: PathBuf,
    /// 分区设备节点；按节点寻址的文件系统工具用它。
    pub device: PathBuf,
    /// 分区所在的整盘；表写与内核视图调整都在它上面。
    pub disk: PathBuf,
    pub partition: u32,
}

/// LVM PV 链在判定前取到的只读事实。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LvmFacts {
    /// `--grow-lv` 时选定的目标 LV；未请求时为 `None`。
    pub selection: Option<Result<LvSelection, LvmError>>,
    /// 缩容方向必须让出的已分配末端字节数。
    pub allocated_end: Result<u64, LvmError>,
    /// PV 当前报表；表已达标后判断 PV 是否仍未吸收空间时使用。
    pub current: Option<Result<LvmCurrent, LvmError>>,
}

/// 判断 PV 是否已吸收新增空间所需的当前尺寸。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LvmCurrent {
    pub dev_size: u64,
    pub pv_size: u64,
    pub pv_pe_count: u64,
}

/// 只读探针得到的内容当前尺寸。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ContentSize {
    /// 文件系统覆盖的字节数；按族允许一个分配单元内的取整差。
    Filesystem { bytes: u64, unit: u64 },
    /// PV 的 `pv_size` 与 extent 数；`dev_size` 用于识别内核/设备是否已扩大。
    Pv(LvmCurrent),
    /// swap 没有尺寸回读出口；不能据此宣称内容阶段已完成。
    Unverifiable,
}

impl ResizeSnapshot {
    /// 写前表摘要（含采样区间）；表写构造器据此构造写前闸期望摘要。
    pub fn pre_write_table_stamp(&self) -> diskedit_core::table::stamp::TableSnapshot {
        self.pre_write_stamp.clone()
    }
}

impl ResizeRequest {
    /// 未携带显式终点的裸 `grow`。
    ///
    /// 同时检查 `end` 与 `grow_to_end`：即使调用方绕过解析器构造出混合字段，
    /// 也不能把 `--grow-to-end` 误归为普通裸 `grow`。
    pub fn is_plain_grow(&self) -> bool {
        self.end.is_none() && !self.grow_to_end && self.size.as_ref() == Some(&SizeSpec::Grow)
    }
}

/// 采集一次 `resize` 现场。
pub fn capture_resize<
    P: TargetIo + RecordStore + OccupancyProbe + MountControl + ToolRunner + HostEnvironment + ?Sized,
>(
    platform: &P,
    request: &Request,
) -> Result<ResizeSnapshot, CaptureError> {
    let Command::Resize(resize) = request.command() else {
        return Err(CaptureError::Unreadable {
            why: "capture_resize called for a different command".to_owned(),
        });
    };
    if let Some(path) = request.target()
        && platform.is_directory(path)
    {
        return capture_mounted(platform, request, path);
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
        edit::table_facts_and_stamp(handle.as_ref(), target.bytes, sector_size, &view, gpt)?;
    let whole_content = match &view {
        TableView::None => Some(crate::platform::probe::identify(
            handle.as_ref(),
            0,
            target.bytes,
        )?),
        TableView::Gpt(_) | TableView::Mbr(_) | TableView::Damaged { .. } => None,
    };
    let prior = prior_state(&record);
    let selector = resize.partition;
    let selected = selector
        .and_then(|selector| view.resolve_selector(selector))
        .cloned();
    let is_pv = selected
        .as_ref()
        .is_some_and(|partition| partition.content == ContentKind::Lvm2Pv);
    // PV 镜像的 loop 被 dm 栈持有时仍可收尾；其余形态按整目标占用判定。
    let occupancy = if is_pv && !target.kind.is_block_device() {
        platform.occupancy_for_lvm(&target.path)?
    } else {
        occupancy
    };
    // 设备形态：所选分区的挂载、swap 与 holders 都要在锁前如实采集。任何一项读不到
    // 都是 `Unknown`，不折叠成"未挂载/空闲"；整盘占用看不到分区级的 dm 持有者，所以
    // 只要分区被选中就探测，与"内容是否识别为 PV"无关。镜像形态没有
    // 设备节点，按分区起点读内容，才能看见多设备成员。
    let partition_usage = selected.as_ref().and_then(|partition| {
        capture_affected_partition(platform, &target, partition.number, partition.base_bytes)
    });
    let table_partitions = partition_facts_for_view(platform, &target, &view);
    let relocation_usage = match (&selected, resize.allow_move) {
        (Some(selected), true) => view
            .partitions()
            .iter()
            .filter(|partition| partition.first_lba > selected.last_lba)
            .filter_map(|partition| {
                capture_affected_partition(
                    platform,
                    &target,
                    partition.number,
                    partition.base_bytes,
                )
            })
            .collect(),
        _ => Vec::new(),
    };
    let online = match (&partition_usage, &selected) {
        (Some(usage), Some(partition)) if !is_pv => match usage.mount() {
            Some(Probe::Known(PartitionMount::Here { mount_point })) => {
                let device = platform.partition_device(&target.path, partition.number)?;
                Some(OnlineFacts {
                    mount_point: mount_point.clone(),
                    device,
                    disk: target.path.clone(),
                    partition: partition.number,
                })
            }
            // 未挂载、挂载在别处、读不出，或镜像分区没有挂载事实：按离线路径走。
            Some(
                Probe::Known(PartitionMount::NotMounted)
                | Probe::Known(PartitionMount::Elsewhere { .. })
                | Probe::Known(PartitionMount::Ambiguous)
                | Probe::Unknown { .. },
            )
            | None => None,
        },
        _ => None,
    };
    let mut programs = match (&selected, whole_content) {
        (Some(partition), _) => programs_for(partition.content),
        (None, Some(content)) => programs_for(content),
        (None, None) => Vec::new(),
    };
    if is_pv && !resize.no_fs && online.is_none() {
        for program in
            catalog::lvm_observation_programs(resize.grow_lv, target.kind == TargetKind::File)
        {
            let program = *program;
            if !programs.contains(&program) {
                programs.push(program);
            }
        }
    }
    let mut tools: Vec<(Program, bool)> = programs
        .into_iter()
        .map(|program| (program, platform.tool_available(program)))
        .collect();
    let lvm = match (&selected, resize.no_fs) {
        (Some(partition), false) if is_pv && online.is_none() => Some(capture_lvm(
            platform,
            &target,
            partition,
            resize.grow_lv,
            resize.lv.as_deref(),
            &tools,
        )?),
        _ => None,
    };
    // 选中 LV 的写后尺寸探针按现场识别出的文件系统族登记，只补实际需要的那一个。
    if let Some(LvmFacts {
        selection: Some(Ok(selection)),
        ..
    }) = &lvm
    {
        let readback = catalog::profile(ContentKind::Filesystem(selection.content)).size_readback;
        if let Some((program, _, _, _)) = readback.probe()
            && !tools.iter().any(|(known, _)| *known == program)
        {
            tools.push((program, platform.tool_available(program)));
        }
    }
    let kernel_partition = match (&selected, target.kind, &online) {
        (Some(partition), TargetKind::BlockDevice, _) | (Some(partition), _, Some(_)) => Some(
            platform
                .kernel_partition(&target.path, partition.number)
                .map_err(|error| error.to_string()),
        ),
        _ => None,
    };
    let content_size = if resize.fs_only {
        None
    } else if let Some(partition) = &selected {
        let requested_end = requested_end_for_probe(resize, partition, target.sector_size());
        content_probe_needed(
            requested_end,
            resize,
            partition,
            ContentProbeTable {
                view: &view,
                target_bytes: target.bytes,
                sector_size,
            },
            &prior,
            kernel_partition.as_ref(),
        )
        .then(|| {
            capture_content_size(
                platform,
                &target,
                partition,
                &tools,
                lvm.as_ref(),
                online.as_ref(),
            )
        })
    } else {
        None
    };
    let min_bytes = offline_min_bytes(
        platform,
        &target,
        selected.as_ref(),
        resize,
        online.as_ref(),
        &tools,
    );
    let carrier = super::capture_carrier(platform);
    let pre_write_stamp = super::new::pre_write_table_snapshot(
        handle.as_ref(),
        super::new::stamp_regions(target.bytes, sector_size, &view)?,
        stamp,
        &prior,
        record.bytes.as_deref(),
    )?;
    Ok(ResizeSnapshot {
        target,
        occupancy,
        record,
        prior,
        view,
        facts,
        whole_content,
        stamp,
        pre_write_stamp,
        is_partition_node,
        selector,
        selected,
        tools,
        lvm,
        online,
        kernel_partition,
        content_size,
        partition_usage,
        table_partitions,
        relocation_usage,
        min_bytes,
        carrier,
    })
}

/// 挂载点形态：先反查挂载事实，再以所在整盘为现场；判定层按在线几何调整处理。
fn capture_mounted<
    P: TargetIo + RecordStore + OccupancyProbe + MountControl + ToolRunner + HostEnvironment + ?Sized,
>(
    platform: &P,
    request: &Request,
    path: &std::path::Path,
) -> Result<ResizeSnapshot, CaptureError> {
    let facts = platform.mount_facts(path)?;
    let mounted = match &facts {
        MountFacts::Mounted(mounted) => mounted,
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
    let disk = mounted.disk().to_path_buf();
    let device = mounted.device().to_path_buf();
    let number = mounted.partition();
    let target = super::filesystem::open_disk(platform, &disk, request)?;
    let handle = platform.open_target_read_only(&target.path)?;
    if handle.kind() == TargetKind::BlockDevice {
        platform
            .verify_online_mount_device(mounted, handle.block_device_number())
            .map_err(|error| CaptureError::Unreadable {
                why: error.to_string(),
            })?;
    }
    let table::ObservedTable {
        view,
        geometry,
        gpt,
        ..
    } = table::observe(handle.as_ref(), &target.geometry)?;
    let target = TargetFacts { geometry, ..target };
    let record = record_state(platform, &target)?;
    let prior = prior_state(&record);
    let sector_size = target.sector_size();
    let (stamp, table_facts) =
        edit::table_facts_and_stamp(handle.as_ref(), target.bytes, sector_size, &view, gpt)?;
    let selector = PartitionSelector::Number(number);
    let selected = view.find(number).cloned();
    let tools: Vec<(Program, bool)> = selected
        .as_ref()
        .map_or_else(Vec::new, |partition| programs_for(partition.content))
        .into_iter()
        .map(|program| (program, platform.tool_available(program)))
        .collect();
    // 在线形态：目标就是用户已挂载的挂载点，占用闸改由在线前置处理；这里仍如实
    // 探测整盘占用与分区级使用，读不到就是 `Unknown`，空闲只由明确的探测结果给出。
    let occupancy = platform.occupancy(&target.path)?;
    let partition_usage = Some(capture_partition_usage(platform, &target.path, number));
    let table_partitions = partition_facts_for_view(platform, &target, &view);
    let online = match partition_usage.as_ref().and_then(|usage| usage.mount()) {
        Some(Probe::Known(PartitionMount::Here { mount_point })) => Some(OnlineFacts {
            mount_point: mount_point.clone(),
            device,
            disk,
            partition: number,
        }),
        // 未挂载、挂载在别处或读不出：没有在线事实，按离线路径走。
        Some(
            Probe::Known(PartitionMount::NotMounted)
            | Probe::Known(PartitionMount::Elsewhere { .. })
            | Probe::Known(PartitionMount::Ambiguous)
            | Probe::Unknown { .. },
        )
        | None => None,
    };
    let kernel_partition = selected.as_ref().map(|partition| {
        platform
            .kernel_partition(&target.path, partition.number)
            .map_err(|error| error.to_string())
    });
    let Command::Resize(resize) = request.command() else {
        return Err(CaptureError::Unreadable {
            why: "capture_mounted reached for a different command".to_owned(),
        });
    };
    let content_size = match (&selected, online.as_ref()) {
        (Some(partition), Some(online))
            if content_probe_needed(
                requested_end_for_probe(resize, partition, target.sector_size()),
                resize,
                partition,
                ContentProbeTable {
                    view: &view,
                    target_bytes: target.bytes,
                    sector_size,
                },
                &prior,
                kernel_partition.as_ref(),
            ) =>
        {
            Some(capture_content_size(
                platform,
                &target,
                partition,
                &tools,
                None,
                Some(online),
            ))
        }
        _ => None,
    };
    let pre_write_stamp = super::new::pre_write_table_snapshot(
        handle.as_ref(),
        super::new::stamp_regions(target.bytes, sector_size, &view)?,
        stamp,
        &prior,
        record.bytes.as_deref(),
    )?;
    Ok(ResizeSnapshot {
        target,
        occupancy,
        record,
        prior,
        view,
        facts: table_facts,
        whole_content: None,
        stamp,
        pre_write_stamp,
        is_partition_node: false,
        selector: Some(selector),
        selected,
        tools,
        lvm: None,
        online,
        kernel_partition,
        content_size,
        partition_usage,
        table_partitions,
        relocation_usage: Vec::new(),
        min_bytes: None,
        carrier: super::capture_carrier(platform),
    })
}

/// 采集 PV 的只读现场；工具缺失时如实记录，不尝试调用。
fn capture_lvm<P: ToolRunner + TargetIo + MountControl + ?Sized>(
    platform: &P,
    target: &TargetFacts,
    partition: &PartitionView,
    grow_lv: bool,
    want_lv: Option<&str>,
    tools: &[(Program, bool)],
) -> Result<LvmFacts, CaptureError> {
    let available = |program: Program| tools.iter().any(|(known, ok)| *known == program && *ok);
    if let Some(program) =
        catalog::lvm_observation_programs(grow_lv, target.kind == TargetKind::File)
            .iter()
            .copied()
            .find(|program| !available(*program))
    {
        let error = LvmError::ToolMissing(format!(
            "LVM tooling missing: {} not found in PATH (install lvm2)",
            platform.tool_name(program)
        ));
        return Ok(LvmFacts {
            selection: grow_lv.then(|| Err(error.clone())),
            allocated_end: Err(error.clone()),
            current: Some(Err(error)),
        });
    }
    let start = partition.first_lba.saturating_mul(target.sector_size());
    let bytes = partition.bytes;
    let mut loop_binding = None;
    let device = match target.kind {
        TargetKind::BlockDevice => platform
            .partition_device(&target.path, partition.number)
            .map_err(|error| LvmError::Failed(error.to_string())),
        TargetKind::File => match platform.bind_loop(&target.path, start, bytes) {
            Launched::Unstarted(error) | Launched::Started(LoopBindOutcome::Failed(error)) => {
                Err(LvmError::Failed(error.to_string()))
            }
            Launched::Started(LoopBindOutcome::Bound(binding)) => {
                let path = binding.device().to_path_buf();
                loop_binding = Some(binding);
                Ok(path)
            }
            Launched::Started(LoopBindOutcome::Indeterminate(reason, detail)) => {
                let suffix = if detail.is_empty() {
                    String::new()
                } else {
                    format!(": {detail}")
                };
                return Err(CaptureError::Unreadable {
                    why: format!(
                        "the loop binding outcome for {} is unknown ({reason}); a loop mapping \
                         may remain attached — inspect and detach any leftover loop mapping \
                         before retrying{suffix}",
                        target.path.display()
                    ),
                });
            }
        },
        TargetKind::Other => Err(LvmError::Failed(
            "the target is neither an image nor a block device".to_owned(),
        )),
    };
    let lvm_failed_facts = |error: LvmError| LvmFacts {
        selection: grow_lv.then(|| Err(error.clone())),
        allocated_end: Err(error.clone()),
        current: Some(Err(error)),
    };
    let facts = match device.and_then(|path| {
        path.to_str().map(str::to_owned).ok_or_else(|| {
            LvmError::Failed("the partition device path is not valid UTF-8".to_owned())
        })
    }) {
        Ok(device) => {
            let report = lvm::pv_size_report(platform, &device);
            let allocated_end = match &report {
                Ok(report) => lvm::pv_allocated_end_from_report(platform, &device, report),
                Err(error) => Err(error.clone()),
            };
            let current = Some(report.map(|report| LvmCurrent {
                dev_size: report.dev_size,
                pv_size: report.pv_size,
                pv_pe_count: report.pv_pe_count,
            }));
            let selection = grow_lv.then(|| lvm::select_lv(platform, &device, want_lv));
            LvmFacts {
                selection,
                allocated_end,
                current,
            }
        }
        Err(error) => lvm_failed_facts(error),
    };
    // 只要建立了临时 loop，交回事实前必须显式解绑一次；解绑未证成功不返回干净事实。
    if let Some(binding) = loop_binding {
        release_probe_loop(platform, binding).map_err(|why| CaptureError::Unreadable { why })?;
    }
    Ok(facts)
}

/// 显式解绑只读探针的临时 loop；失败时返回带残留警告与人工分离指引的错误文本。
fn release_probe_loop<P: MountControl + ToolRunner + ?Sized>(
    platform: &P,
    binding: LoopBinding,
) -> Result<(), String> {
    let node = binding.device().to_path_buf();
    platform.release_loop(binding).map_err(|error| {
        let tool = platform.tool_name(diskedit_core::fs::LOSETUP_STEP.program);
        format!(
            "temporary loop detach for {} was not confirmed ({error}); a loop mapping may remain \
             attached and must be checked and detached manually with {tool} -d {} after verifying \
             ownership before relying on probe results or retrying",
            node.display(),
            node.display(),
        )
    })
}

/// 汇总探针结果与显式解绑结果：解绑未证成功时绝不返回干净的探针值。
fn finish_probe<T>(
    probe_result: Result<T, String>,
    released: Result<(), String>,
) -> Result<T, String> {
    match (probe_result, released) {
        (Ok(value), Ok(())) => Ok(value),
        (Err(probe), Ok(())) => Err(probe),
        (Ok(_), Err(release)) => Err(release),
        (Err(probe), Err(release)) => Err(format!("{release}; the probe had also failed: {probe}")),
    }
}

/// 收缩前的最小尺寸探针：只对"离线 + 未 `--no-fs` + 可收缩族 + 收缩请求"采集。
///
/// 其余情形返回 `None`；在线形态不在此处采（在线收缩只允许 btrfs）。需要下限却
/// 没取到时区分两种原因：程序缺失是 [`MinimumSizeError::ToolMissing`]，探针失败是
/// [`MinimumSizeError::Probe`]，两者都不折成"可收缩"。
fn offline_min_bytes<P: ToolRunner + MountControl + OccupancyProbe + ?Sized>(
    platform: &P,
    target: &TargetFacts,
    selected: Option<&PartitionView>,
    resize: &ResizeRequest,
    online: Option<&OnlineFacts>,
    tools: &[(Program, bool)],
) -> Option<Result<u64, MinimumSizeError>> {
    if resize.no_fs || online.is_some() {
        return None;
    }
    let partition = selected?;
    if !is_shrink_request(resize, partition) {
        return None;
    }
    let available = |program: Program| tools.iter().any(|(known, ok)| *known == program && *ok);
    let missing = |program: Program| Some(Err(MinimumSizeError::ToolMissing(program)));
    let probe = |result: Result<u64, String>| Some(result.map_err(MinimumSizeError::Probe));
    let ShrinkFloor::Probed { programs, parse } = catalog::profile(partition.content).shrink_floor
    else {
        return None;
    };
    for program in programs {
        if !available(*program) {
            return missing(*program);
        }
    }
    probe(match parse {
        MinSizeParse::ExtGeometry => probe_min_bytes(platform, target, partition, programs),
        MinSizeParse::NtfsInfo => probe_ntfs_min_bytes(platform, target, partition, programs),
        MinSizeParse::BtrfsSuperblock => probe_btrfs_min_bytes(platform, target, partition),
    })
}

/// 请求方向是否为收缩：显式 `--end` 小于当前末端，或尺寸规格指向更小。
fn is_shrink_request(resize: &ResizeRequest, partition: &PartitionView) -> bool {
    if let Some(end) = resize.end {
        return end < partition.last_lba;
    }
    match resize.size.as_ref() {
        Some(SizeSpec::Absolute(bytes)) => *bytes < partition.bytes,
        Some(SizeSpec::Delta { grow: false, .. }) | Some(SizeSpec::Percent { grow: false, .. }) => {
            true
        }
        _ => false,
    }
}

/// 探针用的分区设备节点。
///
/// 镜像要先绑定临时块设备视图；探针读完必须经 [`ProbeDevice::release`] 显式解绑后
/// 才采信探针结果。
struct ProbeDevice {
    path: String,
    binding: Option<LoopBinding>,
}

impl ProbeDevice {
    fn path(&self) -> &str {
        &self.path
    }

    fn release<P: MountControl + ToolRunner + ?Sized>(
        mut self,
        platform: &P,
    ) -> Result<(), String> {
        match self.binding.take() {
            Some(binding) => release_probe_loop(platform, binding),
            None => Ok(()),
        }
    }
}

/// 定位分区设备节点；镜像同时拿到保持到探针结束的临时绑定。
fn probe_device<P: MountControl + ToolRunner + ?Sized>(
    platform: &P,
    target: &TargetFacts,
    partition: &PartitionView,
) -> Result<ProbeDevice, String> {
    let start = partition.first_lba.saturating_mul(target.sector_size());
    let bytes = partition.bytes;
    let (path, binding) = match target.kind {
        TargetKind::BlockDevice => (
            platform
                .partition_device(&target.path, partition.number)
                .map_err(|error| error.to_string())?,
            None,
        ),
        TargetKind::File => {
            let binding = match platform.bind_loop(&target.path, start, bytes) {
                Launched::Unstarted(error) | Launched::Started(LoopBindOutcome::Failed(error)) => {
                    return Err(error.to_string());
                }
                Launched::Started(LoopBindOutcome::Bound(binding)) => binding,
                Launched::Started(LoopBindOutcome::Indeterminate(reason, detail)) => {
                    let suffix = if detail.is_empty() {
                        String::new()
                    } else {
                        format!(": {detail}")
                    };
                    return Err(format!(
                        "the loop binding outcome for {} is unknown ({reason}); a loop mapping \
                         may remain attached and must be checked and detached before retrying{suffix}",
                        target.path.display()
                    ));
                }
            };
            (binding.device().to_path_buf(), Some(binding))
        }
        TargetKind::Other => {
            return Err("the target is neither an image nor a block device".to_owned());
        }
    };
    let Some(path_text) = path.to_str() else {
        let failure = Err("the partition device path is not valid UTF-8".to_owned());
        let released = match binding {
            Some(binding) => release_probe_loop(platform, binding),
            None => Ok(()),
        };
        return finish_probe::<ProbeDevice>(failure, released);
    };
    let path = path_text.to_owned();
    Ok(ProbeDevice { path, binding })
}

/// ext 只读探针：最小块数 × 超级块块大小。
fn probe_min_bytes<P: ToolRunner + MountControl + ?Sized>(
    platform: &P,
    target: &TargetFacts,
    partition: &PartitionView,
    programs: &[Program],
) -> Result<u64, String> {
    let [resize, dumpe] = programs else {
        return Err("the ext minimum-size probe needs two programs".to_owned());
    };
    let device = probe_device(platform, target, partition)?;
    let probe_result: Result<u64, String> = (|| {
        let target_operand = diskedit_core::fs::path_operand(std::path::Path::new(device.path()))
            .map_err(|error| error.to_string())?;
        let run = match platform.run(
            *resize,
            &["-P".to_owned(), target_operand.clone()],
            crate::platform::TOOL_DEADLINE,
        ) {
            Launched::Started(run) => run,
            Launched::Unstarted(error) => return Err(error.to_string()),
        };
        if !run.succeeded() {
            return Err(format!(
                "the minimum-size probe (-P) {}: {}",
                run.outcome_text(),
                run.stderr.trim()
            ));
        }
        let blocks = leading_number(
            &format!("{}{}", run.stdout, run.stderr),
            "Estimated minimum size of the filesystem:",
        )
        .ok_or_else(|| {
            "the minimum-size probe (-P) did not report \"Estimated minimum size of the filesystem\""
                .to_owned()
        })?;
        if blocks == 0 {
            return Err("the minimum-size probe (-P) reported zero minimum blocks".to_owned());
        }
        let run = match platform.run(
            *dumpe,
            &["-h".to_owned(), target_operand],
            crate::platform::TOOL_DEADLINE,
        ) {
            Launched::Started(run) => run,
            Launched::Unstarted(error) => return Err(error.to_string()),
        };
        if !run.succeeded() {
            return Err(format!(
                "the superblock probe (-h) {}: {}",
                run.outcome_text(),
                run.stderr.trim()
            ));
        }
        let block_size = leading_number(&format!("{}{}", run.stdout, run.stderr), "Block size:")
            .ok_or_else(|| "the superblock probe (-h) did not report \"Block size\"".to_owned())?;
        if block_size == 0 {
            return Err("the superblock probe (-h) reported a zero block size".to_owned());
        }
        blocks.checked_mul(block_size).ok_or_else(|| {
            format!("minimum-size probe × block size overflows ({blocks} × {block_size})")
        })
    })();
    finish_probe(probe_result, device.release(platform))
}

/// ntfs 只读探针：info 输出里的 "You might resize at … bytes"。
///
/// 退出码非零、无退出状态或输出里取不到该数字都按探针失败处理，不折成"可收缩"。
fn probe_ntfs_min_bytes<P: ToolRunner + MountControl + ?Sized>(
    platform: &P,
    target: &TargetFacts,
    partition: &PartitionView,
    programs: &[Program],
) -> Result<u64, String> {
    let [tool] = programs else {
        return Err("the ntfs minimum-size probe needs one program".to_owned());
    };
    let device = probe_device(platform, target, partition)?;
    let probe_result: Result<u64, String> = (|| {
        let target_operand = diskedit_core::fs::path_operand(std::path::Path::new(device.path()))
            .map_err(|error| error.to_string())?;
        let run = match platform.run(
            *tool,
            &["--info".to_owned(), "--force".to_owned(), target_operand],
            crate::platform::TOOL_DEADLINE,
        ) {
            Launched::Started(run) => run,
            Launched::Unstarted(error) => return Err(error.to_string()),
        };
        if !run.succeeded() {
            return Err(format!(
                "the ntfs minimum-size probe (--info) {}: {}",
                run.outcome_text(),
                run.stderr.trim()
            ));
        }
        let bytes = leading_number(
            &format!("{}{}", run.stdout, run.stderr),
            "You might resize at",
        )
        .ok_or_else(|| {
            "the ntfs minimum-size probe (--info) did not report \"You might resize at\"".to_owned()
        })?;
        if bytes == 0 {
            return Err("the ntfs minimum-size probe (--info) reported zero bytes".to_owned());
        }
        Ok(bytes)
    })();
    finish_probe(probe_result, device.release(platform))
}

/// btrfs 只读探针：平台从超级块读出的本设备已分配字节数。
///
/// 超级块里没有可用尺寸、或是多设备成员时平台返回 `None`，这里按探针失败处理，
/// 不折成"可收缩"。
fn probe_btrfs_min_bytes<P: MountControl + OccupancyProbe + ToolRunner + ?Sized>(
    platform: &P,
    target: &TargetFacts,
    partition: &PartitionView,
) -> Result<u64, String> {
    let device = probe_device(platform, target, partition)?;
    let probe_result = match platform.minimum_content_bytes(std::path::Path::new(device.path())) {
        Ok(Some(0)) => Err(format!(
            "the btrfs superblock of {} reports zero allocated bytes, which cannot be a shrink floor",
            device.path()
        )),
        Ok(Some(bytes)) => Ok(bytes),
        Ok(None) => Err(format!(
            "the btrfs superblock of {} does not carry a usable minimum size",
            device.path()
        )),
        Err(error) => Err(error.to_string()),
    };
    finish_probe(probe_result, device.release(platform))
}

/// 取以 `prefix` 开头的行里紧随其后的十进制数。
fn leading_number(text: &str, prefix: &str) -> Option<u64> {
    text.lines().find_map(|line| {
        let rest = line.trim().strip_prefix(prefix)?;
        let digits: String = rest
            .trim()
            .chars()
            .take_while(|c| c.is_ascii_digit())
            .collect();
        if digits.is_empty() {
            None
        } else {
            digits.parse().ok()
        }
    })
}

struct ContentProbeTable<'a> {
    view: &'a TableView,
    target_bytes: u64,
    sector_size: u64,
}

/// 是否可能已经进入“表几何满足、剩余内容待完成”的现场。
///
/// 显式目标只在不短于当前末端时需要内容尺寸；普通仍有右侧空间的 grow 不增加
/// 探针。裸 grow/grow-to-end 的目标末端是动态的，因此用当前表右侧直接空间、
/// 已有记录或内核几何已变化作为补采信号；这些信号只决定是否只读探测，不授权
/// 写计划，最终方向、准入与摘要仍由判定层核对。
///
/// 无记录的纯 `SizeSpec::Grow` 在表终点不变时仍走原 TableEdit 拒绝，不需要为
/// 该路径补采内容尺寸；`grow_to_end` 与已有记录仍需探测表后剩余阶段。
fn content_probe_needed(
    requested_end: Option<u64>,
    resize: &ResizeRequest,
    partition: &PartitionView,
    table: ContentProbeTable<'_>,
    prior: &PriorState,
    kernel_partition: Option<&Result<Option<(u64, u64)>, String>>,
) -> bool {
    if requested_end.is_some_and(|end| end >= partition.last_lba) {
        return true;
    }
    if matches!(prior, PriorState::Absent) && resize.is_plain_grow() {
        return false;
    }
    let bare_grow = resize.size.as_ref() == Some(&SizeSpec::Grow) || resize.grow_to_end;
    if !bare_grow {
        return false;
    }
    let has_prior = !matches!(prior, PriorState::Absent);
    let ContentProbeTable {
        view,
        target_bytes,
        sector_size,
    } = table;
    let last_usable = match view {
        TableView::Gpt(gpt) => Some(gpt.last_usable_lba),
        // MBR 主分区可写到容器末端；扩展链的精确上界由判定层的可编辑表复核。
        TableView::Mbr(_) => target_bytes
            .checked_div(sector_size)
            .and_then(|sectors| sectors.checked_sub(1)),
        TableView::None | TableView::Damaged { .. } => None,
    };
    let no_direct_free = last_usable.is_some_and(|last| {
        if partition.last_lba >= last {
            return true;
        }
        view.partitions()
            .iter()
            .filter(|other| other.first_lba > partition.last_lba)
            .any(|other| other.first_lba <= partition.last_lba + 1)
    });
    let kernel_changed = kernel_partition.is_some_and(|observed| {
        matches!(observed, Ok(Some((start, len))) if *start == partition.base_bytes && *len != partition.bytes)
    });
    has_prior || no_direct_free || kernel_changed
}

fn requested_end_for_probe(
    resize: &ResizeRequest,
    partition: &PartitionView,
    sector: u64,
) -> Option<u64> {
    if resize.grow_to_end {
        return None;
    }
    if let Some(end) = resize.end {
        return Some(end);
    }
    let size = resize.size.as_ref()?;
    let bytes = match size {
        SizeSpec::Grow => return None,
        SizeSpec::Absolute(bytes) => *bytes,
        SizeSpec::Delta { grow, bytes } => {
            if *grow {
                partition.bytes.checked_add(*bytes)?
            } else {
                partition.bytes.checked_sub(*bytes)?
            }
        }
        SizeSpec::Percent { grow, num, denom } => {
            let raw = (partition.bytes as u128)
                .checked_mul(*num as u128)
                .and_then(|value| value.checked_div(100u128 * *denom as u128))?
                as u64;
            let delta =
                raw / diskedit_core::geometry::units::MIB * diskedit_core::geometry::units::MIB;
            if *grow {
                partition.bytes.checked_add(delta)?
            } else {
                partition.bytes.checked_sub(delta)?
            }
        }
    };
    // 末端 LBA 允许字节数落在扇区中间：向下取整得到最后一个完整扇区。
    let sector = diskedit_core::geometry::SectorSize::new(sector).ok()?;
    let sectors = diskedit_core::geometry::sectors_floor(bytes, sector);
    partition.first_lba.checked_add(sectors)?.checked_sub(1)
}

/// 采集剩余内容阶段所需的当前尺寸。设备定位或探针失败都保留为 `Err`。
fn capture_content_size<P: ToolRunner + TargetIo + MountControl + OccupancyProbe + ?Sized>(
    platform: &P,
    target: &TargetFacts,
    partition: &PartitionView,
    tools: &[(Program, bool)],
    lvm: Option<&LvmFacts>,
    online: Option<&OnlineFacts>,
) -> Result<ContentSize, String> {
    if partition.content == ContentKind::Lvm2Pv {
        let current = lvm
            .and_then(|facts| facts.current.as_ref())
            .ok_or_else(|| "the LVM PV facts were not captured".to_owned())?;
        return current
            .clone()
            .map(ContentSize::Pv)
            .map_err(|error| error.to_string());
    }
    let Some(filesystem) = partition.content.filesystem() else {
        return Ok(ContentSize::Unverifiable);
    };
    let profile = catalog::profile(partition.content);
    let Some((program, flags, parse, probe_target)) = profile.size_readback.probe() else {
        return Ok(ContentSize::Unverifiable);
    };
    if !tools
        .iter()
        .any(|(known, available)| *known == program && *available)
    {
        return Err(format!("{} is unavailable", platform.tool_name(program)));
    }
    let device = if probe_target == ProbeTarget::Device {
        Some(
            probe_device(platform, target, partition)
                .map_err(|why| format!("cannot locate partition #{}: {why}", partition.number))?,
        )
    } else {
        None
    };
    let probe_result: Result<ContentSize, String> = (|| {
        let probe_path = match probe_target {
            ProbeTarget::Device => diskedit_core::fs::path_operand(std::path::Path::new(
                device.as_ref().expect("设备探针已建立").path(),
            ))
            .map_err(|error| error.to_string())?,
            ProbeTarget::MountPoint => {
                let path = online
                    .map(|facts| facts.mount_point.as_path())
                    .ok_or_else(|| {
                        format!(
                            "the {} size probe for partition #{} requires its mount point",
                            filesystem.as_str(),
                            partition.number
                        )
                    })?;
                diskedit_core::fs::path_operand(path).map_err(|error| error.to_string())?
            }
        };
        let mut args = flags
            .iter()
            .map(|flag| (*flag).to_owned())
            .collect::<Vec<_>>();
        args.push(probe_path);
        let run = match platform.run(program, &args, crate::platform::TOOL_DEADLINE) {
            Launched::Started(run) => run,
            Launched::Unstarted(error) => return Err(error.to_string()),
        };
        if !run.succeeded() {
            return Err(format!(
                "{} {}: {}",
                platform.tool_name(program),
                run.outcome_text(),
                run.stderr.trim()
            ));
        }
        let (bytes, unit) = match parse {
            SizeParse::ExtGeometry | SizeParse::XfsDataGeometry => {
                let (blocks, unit) = if parse == SizeParse::ExtGeometry {
                    content::ext_geometry(&run.stdout)
                } else {
                    content::xfs_geometry(&run.stdout)
                }
                .ok_or_else(|| "the filesystem probe did not report its geometry".to_owned())?;
                if blocks == 0 || unit == 0 {
                    return Err(
                        "the filesystem probe reported a zero block count or block size; the value is untrusted"
                            .to_owned(),
                    );
                }
                (
                    blocks
                        .checked_mul(unit)
                        .ok_or_else(|| "the filesystem size overflows".to_owned())?,
                    unit,
                )
            }
            SizeParse::BtrfsSuperblock => {
                let bytes = content::leading_field(&run.stdout, "total_bytes")
                    .ok_or_else(|| "the btrfs probe did not report total_bytes".to_owned())?;
                let unit = content::leading_field(&run.stdout, "sectorsize")
                    .ok_or_else(|| "the btrfs probe did not report sectorsize".to_owned())?;
                if bytes == 0 || unit == 0 {
                    return Err(
                        "the btrfs probe reported a zero size or sectorsize; the value is untrusted"
                            .to_owned(),
                    );
                }
                (bytes, unit)
            }
            SizeParse::NtfsVolume => {
                let bytes = content::ntfs_current_size(&run.stdout).ok_or_else(|| {
                    "the NTFS probe did not report Current volume size".to_owned()
                })?;
                let unit = content::ntfs_cluster_size(&run.stdout)
                    .ok_or_else(|| "the NTFS probe did not report its cluster size".to_owned())?;
                if bytes == 0 || unit == 0 {
                    return Err(
                        "the NTFS probe reported a zero volume size or cluster size; the value is untrusted"
                            .to_owned(),
                    );
                }
                (bytes, unit)
            }
        };
        Ok(ContentSize::Filesystem { bytes, unit })
    })();
    let released = match device {
        Some(device) => device.release(platform),
        None => Ok(()),
    };
    finish_probe(probe_result, released)
}

fn programs_for(content: ContentKind) -> Vec<Program> {
    let mut programs: Vec<Program> = Vec::new();
    let mut add = |candidates: Vec<Program>| {
        for program in candidates {
            if !programs.contains(&program) {
                programs.push(program);
            }
        }
    };
    if let Some(filesystem) = content.filesystem() {
        add(filesystem_resize_programs(filesystem, Verb::Grow));
        add(filesystem_resize_programs(filesystem, Verb::Shrink));
        add(online_filesystem_programs(filesystem, false));
        add(online_filesystem_programs(filesystem, true));
    }
    match content {
        ContentKind::Swap => add(swap_rebuild_programs()),
        ContentKind::Lvm2Pv => add(lvm_shrink_programs()),
        ContentKind::Filesystem(_)
        | ContentKind::Luks
        | ContentKind::BitLocker
        | ContentKind::Unknown => {}
    }
    programs
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::Ordering;

    use super::*;
    use crate::app::observe::table::PartitionView;
    use crate::app::observe::{GeometryContext, SectorSource};
    use crate::platform::testing::FakePlatform;
    use crate::platform::{ToolOutcome, ToolRun};
    use diskedit_core::fingerprint::Fingerprint;
    use diskedit_core::fs::FsKind;

    fn ext_image_target() -> (TargetFacts, PartitionView) {
        let target = TargetFacts {
            display: "image".to_owned(),
            path: PathBuf::from("/images/content.img"),
            bytes: 64 * 1024 * 1024,
            kind: TargetKind::File,
            geometry: GeometryContext::fixed(512, SectorSource::ImageDefault)
                .expect("512 是合法扇区"),
            identity: Some(Fingerprint::strong([0x11; 32])),
            is_partition_node: Some(false),
        };
        let partition = PartitionView {
            number: 1,
            first_lba: 2048,
            last_lba: 4095,
            type_text: "ext".to_owned(),
            name: "data".to_owned(),
            base_bytes: 2048 * 512,
            bytes: 2048 * 512,
            content: ContentKind::Filesystem(FsKind::Ext),
        };
        (target, partition)
    }

    fn platform_with_ext_probe(release_fails: bool) -> FakePlatform {
        let platform = FakePlatform {
            fail_loop_release: release_fails,
            ..FakePlatform::default()
        };
        platform
            .loop_replies
            .lock()
            .unwrap()
            .push_back(Launched::Started(LoopBindOutcome::Bound(LoopBinding::new(
                PathBuf::from("/dev/loop-test"),
            ))));
        platform.replies.lock().unwrap().push_back(ToolRun {
            outcome: ToolOutcome::Succeeded,
            stdout: "Block count:               1024\nBlock size:               4096\n".to_owned(),
            stderr: String::new(),
        });
        platform
    }

    #[test]
    fn content_probe_releases_temporary_loop_once_before_returning_size() {
        let platform = platform_with_ext_probe(false);
        let (target, partition) = ext_image_target();
        let (program, ..) = catalog::profile(partition.content)
            .size_readback
            .probe()
            .expect("ext 有尺寸回读探针");
        let tools = vec![(program, true)];

        let size = capture_content_size(&platform, &target, &partition, &tools, None, None);

        assert_eq!(
            size,
            Ok(ContentSize::Filesystem {
                bytes: 1024 * 4096,
                unit: 4096,
            })
        );
        assert_eq!(platform.loop_release_calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn content_probe_refuses_size_when_temporary_loop_detach_is_unconfirmed() {
        let platform = platform_with_ext_probe(true);
        let (target, partition) = ext_image_target();
        let (program, ..) = catalog::profile(partition.content)
            .size_readback
            .probe()
            .expect("ext 有尺寸回读探针");
        let tools = vec![(program, true)];

        let size = capture_content_size(&platform, &target, &partition, &tools, None, None);

        let err = size.expect_err("解绑未证成功时不得返回干净的尺寸事实");
        assert!(err.contains("injected loop detach failure"), "{err}");
        assert_eq!(platform.loop_release_calls.load(Ordering::SeqCst), 1);
    }
}
