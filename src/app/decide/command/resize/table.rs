//! `resize` 的表几何判定：把请求换算成终点，并生成写表步骤。
//!
//! 纯文件系统判定在 [`super::filesystem`]，在线 PV/LV 在 [`super::pv`]，
//! 搬迁几何在 [`super::relocation`]。

use super::{admission, beyond_table, finish, refuse, refuse_selector, table_admission, unusable};

use diskedit_core::fs::{ContentKind, MoveRepair, Support, Verb, catalog};
use diskedit_core::table::create::Segment;
use diskedit_core::table::edit::{self, GptTable};

use crate::app::observe::resize::ResizeSnapshot;
use crate::app::observe::table::TableView;
use crate::app::observe::{
    Command, MinimumSizeError, PartitionSelector, Probe, Request, ResizeRequest, SizeSpec,
    TableFacts, TableFormat,
};

use super::super::super::plan::step::{Step, StepKind, TableSegment, sectors_floor, span_bytes};
use super::super::super::report_value::ResizePreview;
use super::super::super::{Decision, MIB, Refusal};

use super::filesystem::{FsGeometry, filesystem_step, online};
use super::pv::{pv_chain_step, pv_online};
use super::relocation::{Relocation, plan_relocations, relocation_grow_ceiling};

pub fn decide(snapshot: &ResizeSnapshot, request: &Request) -> Decision {
    let Command::Resize(resize) = request.command() else {
        return refuse("resize reached with a different command");
    };
    if resize.fs_only {
        return refuse("resize --fs-only reached the partition-geometry path");
    }
    // 表损伤与写阻断必须先于在线/PV 分支判定：块设备的内核全集补采不会把
    // MBR damage 自动变成 Unknown，不能让在线路径绕过普通 admission 的表闸。
    if let Some(refusal) = table_admission(snapshot) {
        return Decision::Refuse(refusal);
    }
    if matches!(snapshot.view, TableView::None) {
        if let Some(refusal) = admission(snapshot) {
            return Decision::Refuse(refusal);
        }
        return superfloppy(snapshot, resize);
    }
    if let Some(refusal) = online_precondition(snapshot) {
        return Decision::Refuse(refusal);
    }
    if let Some(decision) = pv_online(snapshot, resize) {
        return decision;
    }
    if snapshot.online.is_some() {
        return online(snapshot, resize);
    }
    if let Some(refusal) = admission(snapshot) {
        return Decision::Refuse(refusal);
    }
    let Some(partition) = &snapshot.selected else {
        return Decision::Refuse(match snapshot.selector {
            Some(PartitionSelector::Number(number)) => Refusal::PartitionMissing { number },
            Some(PartitionSelector::Last) => refuse_selector(),
            None => Refusal::TableMissing,
        });
    };
    let pv = partition.content == ContentKind::Lvm2Pv;
    if (resize.grow_lv || resize.lv.is_some()) && !pv {
        return Decision::Refuse(Refusal::TableEdit {
            why: format!(
                "--grow-lv/--lv needs an LVM2 PV — partition #{0} holds {1}",
                partition.number,
                partition.content.as_str()
            ),
        });
    }
    if pv && resize.no_fs {
        return Decision::Refuse(Refusal::TableEdit {
            why: "--no-fs cannot resize an LVM2 PV — the PV has to be resized together with the \
                  partition; omit --no-fs"
                .to_owned(),
        });
    }
    let Some(fingerprint) = snapshot.target.identity else {
        return Decision::Refuse(Refusal::IdentityUnprovable {
            why: "the target gives no comparable identity".to_owned(),
        });
    };
    let identity = match super::super::super::write_identity(fingerprint) {
        Ok(identity) => identity,
        Err(refusal) => return Decision::Refuse(refusal),
    };
    let sector = snapshot.target.sector_size();
    if sector == 0 {
        return Decision::Refuse(Refusal::GeometryUnknown {
            why: "the logical sector size is unknown".to_owned(),
        });
    }

    let (table, protective_mbr) = match editable(snapshot) {
        Ok(editable) => editable,
        Err(refusal) => return Decision::Refuse(refusal),
    };

    // MBR 主表没有可搬移的数据通道：`--allow-move` 与 `--chunk` 在 MBR 上无从执行，
    // 拒绝（退出码 3），而不是静默忽略后按普通扩缩继续。
    if matches!(table, Resizable::Mbr { .. }) {
        if resize.allow_move {
            return Decision::Refuse(Refusal::TableEdit {
                why: "--allow-move is not supported for MBR resize — MBR cannot relocate \
                      blocking partitions"
                    .to_owned(),
            });
        }
        if resize.chunk.is_some() {
            return Decision::Refuse(Refusal::TableEdit {
                why: "--chunk has no effect for MBR resize — MBR cannot relocate blocking \
                      partitions"
                    .to_owned(),
            });
        }
    }

    let number = partition.number;
    let start = partition.first_lba;
    let old_end = partition.last_lba;
    let current = partition.bytes;
    let chunk = resize.chunk.unwrap_or_else(|| {
        snapshot
            .prior
            .resume_chunk(super::super::super::DEFAULT_CHUNK)
    });
    let last_usable = match table.last_usable() {
        Ok(last_usable) => last_usable,
        Err(refusal) => return Decision::Refuse(refusal),
    };
    let free = free_right(&table.used_ranges(), old_end, last_usable);

    // `--allow-move` 只在 GPT 上成立（MBR 已在上面拒绝）：让 `grow` 能吃掉右侧被
    // 邻接分区占住的空间，并把这些分区整体右移。
    let relocatable = matches!(table, Resizable::Gpt(_)) && resize.allow_move;
    // `grow --allow-move` 的天花板：右侧分区整体右移后仍要落在 last usable 之内，
    // 因此可扩的量 = 右侧空隙 + 盘尾余量。
    let grow_ceiling = if relocatable && resize.size.as_ref() == Some(&SizeSpec::Grow) {
        match relocation_grow_ceiling(&table.used_ranges(), old_end, last_usable) {
            Some(ceiling) => Some(ceiling),
            None => {
                return Decision::Refuse(Refusal::TableEdit {
                    why: "the relocation ceiling overflows the LBA range".to_owned(),
                });
            }
        }
    } else {
        None
    };
    let bound_end =
        match super::bound_resize_target(snapshot, resize, number, start, old_end, current, sector)
        {
            Ok(bound) => bound,
            Err(refusal) => return Decision::Refuse(refusal),
        };
    let new_end = match bound_end {
        Some(end) => end,
        None => match resolve_end(
            resize,
            EndContext {
                start,
                old_end,
                current,
                free,
                sector,
                last_usable,
                grow_ceiling,
            },
        ) {
            Ok(end) => end,
            Err(refusal) => return Decision::Refuse(refusal),
        },
    };
    if new_end < start {
        return Decision::Refuse(Refusal::TableEdit {
            why: "the requested resize lands before the partition start — refusing a zero-length \
                  or reversed partition"
                .to_owned(),
        });
    }
    // 表终点已经达到时，不能先落入 `Unchanged`：表后可能还差 FS/PV。
    // 是否进入剩余阶段由 `enter_content_resume` 判定；无记录的裸 `grow` 除外，
    // 它在终点未扩大时仍按无空间可扩拒绝。
    if let Some(refusal) = super::resume::filesystem_exceeds_current(snapshot, current) {
        return Decision::Refuse(refusal);
    }
    let zero_increment = explicit_zero_increment(resize, current);
    if new_end == old_end
        && !zero_increment
        && super::resume::enter_content_resume(snapshot, resize, free == 0)
    {
        let geometry = FsGeometry {
            number,
            start_lba: start,
            old_bytes: current,
            new_bytes: current,
            sector,
        };
        return super::resume::grow_remaining(snapshot, resize, identity, geometry, "");
    }
    let grow = new_end > old_end;
    let shrink = new_end < old_end;
    if shrink {
        if resize.allow_move {
            return Decision::Refuse(Refusal::TableEdit {
                why: "--allow-move cannot be honoured when shrinking: shrinking moves no blocking \
                      partition"
                    .to_owned(),
            });
        }
        if resize.chunk.is_some() {
            return Decision::Refuse(Refusal::TableEdit {
                why: "--chunk has no effect when shrinking: no partition data is relocated"
                    .to_owned(),
            });
        }
        if resize.lv.is_some() {
            return Decision::Refuse(Refusal::TableEdit {
                why: "--lv/--grow-lv cannot be honoured when shrinking a PV".to_owned(),
            });
        }
    }
    // 裸 `grow` 无空间且没有 pending/可判定的剩余内容：保持原有两种拒绝。
    // 显式 SIZE/--end 等于现状才是空操作。
    if resize.size.as_ref() == Some(&SizeSpec::Grow) && !grow && !shrink {
        let why = if old_end >= last_usable {
            format!("partition already ends at last_usable_lba {last_usable} — nothing to grow")
        } else {
            "right side is occupied — pass --allow-move to relocate the blocking partitions \
             (plan will be printed; --yes confirms)"
                .to_owned()
        };
        return Decision::Refuse(Refusal::TableEdit { why });
    }

    // 右侧被挡时的搬移计划：把 `old_end` 之后的分区整体右移，腾出的空间恰好够
    // 目标终点。没有 `--allow-move` 时拒绝。
    let mut moves: Vec<Relocation> = Vec::new();
    if grow && new_end - old_end > free {
        if !resize.allow_move {
            return Decision::Refuse(Refusal::TableEdit {
                why: "the right side is occupied by another partition — move it first, then rerun"
                    .to_owned(),
            });
        }
        let Resizable::Gpt(gpt) = &table else {
            return Decision::Refuse(Refusal::TableEdit {
                why: "--allow-move is not supported for MBR resize — MBR cannot relocate \
                      blocking partitions"
                    .to_owned(),
            });
        };
        let delta = (new_end - old_end) - free;
        match plan_relocations(gpt, old_end, delta, last_usable) {
            // 每条搬移记录只携带一个数据源与进度游标；多个被挡分区不能塞进一次
            // 执行，交给用户逐次处理。
            Ok(planned) if planned.len() > 1 => {
                return Decision::Refuse(Refusal::TableEdit {
                    why: "the space after the partition is blocked by more than one partition; \
                          move the blocking partitions one at a time with `diskedit move`, \
                          then rerun resize"
                        .to_owned(),
                });
            }
            Ok(planned) => moves = planned,
            Err(refusal) => return Decision::Refuse(refusal),
        }
        // 被搬分区的内容类型取自本次观察：档案登记了平移修复项的族必须跟着新起点走。
        for relocation in &mut moves {
            relocation.ntfs_hidden =
                snapshot
                    .view
                    .find(relocation.number)
                    .is_some_and(|partition| {
                        matches!(
                            catalog::profile(partition.content).move_repair,
                            MoveRepair::NtfsHiddenSectors
                        )
                    });
        }
    } else if resize.allow_move && grow {
        // 右侧本来就空：`--allow-move` 没有可搬的对象，拒绝而不是静默忽略。
        return Decision::Refuse(Refusal::TableEdit {
            why: "no partition to relocate (right side is free — no --allow-move needed)"
                .to_owned(),
        });
    } else if resize.chunk.is_some() && grow && moves.is_empty() {
        return Decision::Refuse(Refusal::TableEdit {
            why: "--chunk has no effect for this resize: no partition is relocated".to_owned(),
        });
    }

    let Some(new_bytes) = span_bytes(start, new_end, sector) else {
        return Decision::Refuse(Refusal::TableEdit {
            why: "the new partition size overflows a 64-bit byte count".to_owned(),
        });
    };
    let geometry = FsGeometry {
        number,
        start_lba: start,
        old_bytes: current,
        new_bytes,
        sector,
    };
    // btrfs 的收缩由执行器临时挂载完成，判定层接受未挂载目标；执行器在挂载前
    // 核对多设备成员占用，把"成员不能单独缩"按不支持拒绝。档案标注需要下限探针
    // 的族（ext、ntfs、btrfs）在离线采集阶段取到最小尺寸：目标小于最小值即拒绝，
    // 探针本身失败按"最小值未知"拒绝，两者都发生在任何写盘之前。layout、dry-run
    // 与 MBR 路径共用同一判据。
    let floor_probed = catalog::profile(partition.content).shrink_floor.is_probed();
    // 在线形态不做下限判断：收缩下限由 `btrfs filesystem resize` 在执行期判。
    if shrink && !resize.no_fs && floor_probed && snapshot.online.is_none() {
        match &snapshot.min_bytes {
            Some(Ok(minimum)) if geometry.new_bytes < *minimum => {
                return Decision::Refuse(Refusal::BelowMinimumSize {
                    number,
                    minimum: *minimum,
                    requested: geometry.new_bytes,
                });
            }
            Some(Ok(_)) => {}
            // 缺工具与基线同义，按 ToolMissing（不支持）拒绝；探针失败按下限未知。
            Some(Err(MinimumSizeError::ToolMissing(program))) => {
                return Decision::Refuse(Refusal::ToolMissing { program: *program });
            }
            Some(Err(MinimumSizeError::Probe(why))) => {
                return Decision::Refuse(Refusal::MinimumSizeUnknown {
                    number,
                    why: why.clone(),
                });
            }
            // 标了"必须探"却没有探到：判据不依赖上游记得填。
            None => {
                return Decision::Refuse(Refusal::MinimumSizeUnknown {
                    number,
                    why: "the shrink floor was not probed for this offline target".to_owned(),
                });
            }
        }
    }
    let lvm_step = if pv {
        match pv_chain_step(snapshot, resize, grow, shrink, &geometry) {
            Ok(step) => step,
            Err(refusal) => return Decision::Refuse(refusal),
        }
    } else {
        None
    };
    let filesystem_step = if pv {
        None
    } else {
        match filesystem_step(
            partition.content,
            resize.no_fs,
            grow,
            shrink,
            &geometry,
            &snapshot.tools,
            None,
        ) {
            Ok(step) => step,
            Err(refusal) => return Decision::Refuse(refusal),
        }
    };

    if !grow && !shrink {
        if let Some(decision) = super::existing_record_blocks_noop(snapshot) {
            return decision;
        }
        if let Some(refusal) = unconsumed_flags(resize) {
            return Decision::Refuse(refusal);
        }
        if zero_increment {
            return Decision::Unchanged {
                note: format!(
                    "partition #{number} already ends at LBA {old_end} and the requested size \
                     changes it by zero bytes — nothing to resize"
                ),
            };
        }
        return Decision::Unchanged {
            note: format!("partition #{number} already ends at LBA {old_end} — nothing to resize"),
        };
    }
    let mut segments = match table.resized(number, start, new_end, &moves) {
        Ok(segments) => segments,
        Err(why) => return Decision::Refuse(Refusal::TableDamaged { why }),
    };
    super::super::repair::append_protective(&mut segments, protective_mbr);
    let table_step = table_step(table.format(), sector, segments, snapshot.stamp);

    let mut steps = Vec::new();
    if shrink {
        // 收缩：先缩 PV/文件系统，再写表。
        if let Some(step) = &lvm_step {
            steps.push(step.clone());
        }
        if let Some(step) = &filesystem_step {
            steps.push(step.clone());
        }
        steps.push(table_step);
    } else {
        // 扩容：先把挡路分区搬到新位置，再写表，最后扩 PV/文件系统。
        for relocation in &moves {
            match relocation.step(sector, chunk) {
                Ok(step) => steps.push(step),
                Err(refusal) => return Decision::Refuse(refusal),
            }
        }
        steps.push(table_step);
        if let Some(step) = &filesystem_step {
            steps.push(step.clone());
        }
        if let Some(step) = &lvm_step {
            steps.push(step.clone());
        }
    }
    let plan = match super::write_plan(snapshot, steps, identity) {
        Ok(plan) => plan,
        Err(refusal) => return Decision::Refuse(refusal),
    };
    let plan = match super::attach_resize_binding(
        plan,
        resize,
        super::ResizeBindingGeometry {
            partition: number,
            sector,
            start_lba: start,
            old_end_lba: old_end,
            old_bytes: current,
            target_end_lba: new_end,
            target_bytes: new_bytes,
        },
    ) {
        Ok(plan) => plan,
        Err(refusal) => return Decision::Refuse(refusal),
    };
    let preview = ResizePreview {
        partition: number,
        start_lba: start,
        old_end_lba: old_end,
        new_end_lba: new_end,
        sector_size: sector,
        filesystem: filesystem_step
            .as_ref()
            .map(|_| partition.content)
            .or_else(|| lvm_step.as_ref().map(|_| partition.content)),
        grow,
    };
    let relocated = if moves.is_empty() {
        String::new()
    } else {
        format!(", relocated {} blocking partition(s)", moves.len())
    };
    finish(
        snapshot,
        resize,
        plan,
        preview,
        format!(
            "resized partition #{number} to LBA {start}..{new_end}{relocated} (verify with: diskedit layout {})",
            snapshot.target.display
        ),
    )
}

pub(super) enum Resizable {
    Gpt(GptTable),
    Mbr {
        lba0: Vec<u8>,
        total_lba: u64,
        /// 编辑前解析出的占用区间；解析失败在 `editable` 已按表损坏拒绝。
        used: Vec<(u64, u64)>,
    },
}

impl Resizable {
    pub(super) fn format(&self) -> TableFormat {
        match self {
            Self::Gpt(_) => TableFormat::Gpt,
            Self::Mbr { .. } => TableFormat::Mbr,
        }
    }

    /// 表的可用末端。
    ///
    /// GPT 侧取自 `GptArrayLayout`：可用区间同时受头声明与当前容器约束，这是
    /// 它唯一的推导处。在用记录末端越过它，说明表自身矛盾；按表损坏拒绝，
    /// 不把越界折成 0、也不当成空闲。MBR 的类型 0 残留不属于在用记录，不能
    /// 用其声明末端制造损伤；它的盘内部分只在 [`Self::used_ranges`] 的重叠
    /// 避让视图中保留。下游只拿到已核对的末端，复核集中在这里。
    pub(super) fn last_usable(&self) -> Result<u64, Refusal> {
        let (last, live) = match self {
            Self::Gpt(table) => {
                let last = table
                    .array_layout()
                    .map_err(|error| Refusal::TableDamaged {
                        why: error.to_string(),
                    })?
                    .last_usable_lba;
                (last, table.used_ranges())
            }
            Self::Mbr {
                lba0, total_lba, ..
            } => {
                let last = total_lba
                    .checked_sub(1)
                    .ok_or_else(|| Refusal::GeometryUnknown {
                        why: "the MBR total sector count is zero".to_owned(),
                    })?;
                let live = edit::mbr_live_ranges(lba0, *total_lba).map_err(|error| {
                    Refusal::TableDamaged {
                        why: error.to_string(),
                    }
                })?;
                (last, live)
            }
        };
        if let Some((_, end)) = live.into_iter().find(|&(_, end)| end > last) {
            return Err(Refusal::TableDamaged {
                why: format!(
                    "a blocking partition ends at LBA {end}, past the last usable LBA {last}"
                ),
            });
        }
        Ok(last)
    }

    pub(super) fn used_ranges(&self) -> Vec<(u64, u64)> {
        match self {
            Self::Gpt(table) => table.used_ranges(),
            Self::Mbr { used, .. } => used.clone(),
        }
    }

    /// 把指定分区的新终点落进表字节，返回写段；`moves` 里的分区同时改到新起点。
    pub(super) fn resized(
        &self,
        number: u32,
        start: u64,
        new_end: u64,
        moves: &[Relocation],
    ) -> Result<Vec<Segment>, String> {
        match self {
            Self::Gpt(table) => {
                let index = table
                    .live_index(number)
                    .map_err(|error| error.to_string())?;
                let mut entries = table.entries.clone();
                entries[index].ending_lba = new_end;
                for relocation in moves {
                    let new_end = relocation.new_end().ok_or_else(|| {
                        "the relocation target overflows the LBA range".to_owned()
                    })?;
                    entries[relocation.index].starting_lba = relocation.new_start;
                    entries[relocation.index].ending_lba = new_end;
                }
                table.segments(&entries).map_err(|error| error.to_string())
            }
            Self::Mbr {
                lba0, total_lba, ..
            } => {
                let bytes = edit::resize_mbr(lba0, number, start, new_end, *total_lba)
                    .map_err(|error| error.to_string())?;
                let region = super::super::super::region_of_span(0, bytes.len() as u64)
                    .map_err(|error| error.describe())?;
                Ok(vec![Segment { region, bytes }])
            }
        }
    }
}

/// `resolve_end` 的输入：当前几何、右侧空隙与（`--allow-move` 时的）增长天花板。
pub(super) struct EndContext {
    pub(super) start: u64,
    pub(super) old_end: u64,
    pub(super) current: u64,
    pub(super) free: u64,
    pub(super) sector: u64,
    pub(super) last_usable: u64,
    pub(super) grow_ceiling: Option<u64>,
}

/// 计算新终点：SIZE、`--end`、`--grow-to-end` 三种入口，逐项 checked。
pub(super) fn resolve_end(resize: &ResizeRequest, context: EndContext) -> Result<u64, Refusal> {
    let EndContext {
        start,
        old_end,
        current,
        free,
        sector,
        last_usable,
        grow_ceiling,
    } = context;
    let end = if resize.grow_to_end {
        last_usable
    } else if let Some(end) = resize.end {
        end
    } else if let Some(size) = &resize.size {
        if *size == SizeSpec::Grow {
            match grow_ceiling {
                Some(ceiling) => ceiling,
                None => old_end
                    .checked_add(free)
                    .ok_or_else(|| beyond_table("the grow ceiling overflows the LBA range"))?,
            }
        } else {
            let bytes = resolve_bytes(*size, current)?;
            if bytes < sector {
                let direction = match bytes.cmp(&current) {
                    std::cmp::Ordering::Less => "shrink",
                    std::cmp::Ordering::Equal => "resize",
                    std::cmp::Ordering::Greater => "grow",
                };
                return Err(Refusal::TableEdit {
                    why: format!(
                        "the requested {direction} to {bytes} bytes rounds to zero sectors (less \
                         than one {sector}-byte sector); refusing a zero-length partition"
                    ),
                });
            }
            let sectors = sectors_floor(bytes, sector)
                .ok_or_else(|| beyond_table("the sector size is zero"))?;
            start
                .checked_add(sectors)
                .and_then(|end| end.checked_sub(1))
                .ok_or_else(|| beyond_table(format!("size {bytes} overflows the LBA range")))?
        }
    } else {
        return Err(beyond_table(
            "`resize` needs a size, --end or --grow-to-end",
        ));
    };
    // 方向由用户在未对齐的终点上请求的方向决定；对齐只能在不改变方向的前提下
    // 调整终点。下取整可能把扩容拉回旧终点、把收缩推到旧终点之外，若照对齐结果
    // 反推 grow/shrink，用户请求扩容会被静默执行成收缩。
    let requested_end = end;
    let requested = requested_end.cmp(&old_end);
    let end = align_down(end, resize.align, sector)?;
    if requested == std::cmp::Ordering::Greater && end <= old_end {
        if end < old_end {
            return Err(Refusal::TableEdit {
                why: format!(
                    "the requested grow to LBA {requested_end} cannot be aligned down without \
                     landing before the current end {old_end} (aligned end {end}) — refusing \
                     to shrink instead"
                ),
            });
        }
        return Err(Refusal::TableEdit {
            why: format!(
                "the requested grow to LBA {requested_end} aligns down to the current end \
                 {old_end} — the grow would not extend the partition; request a larger size \
                 or pass a smaller --align"
            ),
        });
    }
    if requested == std::cmp::Ordering::Less && end >= old_end {
        return Err(Refusal::TableEdit {
            why: format!(
                "the requested shrink below LBA {old_end} cannot be aligned down without \
                 landing at or after the current end {old_end} (aligned end {end}) — refusing to \
                 grow instead"
            ),
        });
    }
    if requested == std::cmp::Ordering::Equal && end != old_end {
        return Err(Refusal::TableEdit {
            why: format!(
                "the request lands on the current end {old_end}, but alignment moves it to \
                 {end}; refusing to change the partition size in either direction"
            ),
        });
    }
    if end > last_usable {
        return Err(Refusal::TableEdit {
            why: format!("the requested end {end} is past the last usable LBA {last_usable}"),
        });
    }
    if end < start {
        let direction = match requested {
            std::cmp::Ordering::Less => "shrink",
            std::cmp::Ordering::Greater => "grow",
            std::cmp::Ordering::Equal => "resize",
        };
        return Err(Refusal::TableEdit {
            why: format!(
                "the requested {direction} to LBA {end} lands before the partition start {start}; \
                 refusing a zero-length or reversed partition"
            ),
        });
    }
    Ok(end)
}

/// 显式 SIZE 请求是否换算为零增量（终值等于当前尺寸）；裸 `grow` 与绝对/终点等值
/// 请求不属于这一类，各有自己的内容完成或 no-op 契约。
fn explicit_zero_increment(resize: &ResizeRequest, current: u64) -> bool {
    if resize.end.is_some() || resize.grow_to_end {
        return false;
    }
    match resize.size {
        Some(SizeSpec::Delta { bytes: 0, .. }) => true,
        Some(SizeSpec::Percent { .. }) => {
            matches!(resolve_bytes(*resize.size.as_ref().expect("已检查 Some"), current), Ok(bytes) if bytes == current)
        }
        Some(SizeSpec::Grow)
        | Some(SizeSpec::Absolute(_))
        | Some(SizeSpec::Delta { .. })
        | None => false,
    }
}

/// 显式旗标在当前分支无从兑现时按拒绝处理，不能静默忽略。
pub(super) fn unconsumed_flags(resize: &ResizeRequest) -> Option<Refusal> {
    if resize.allow_move {
        return Some(Refusal::TableEdit {
            why: "--allow-move cannot be honoured for this resize: it would relocate no blocking \
                  partition"
                .to_owned(),
        });
    }
    if resize.chunk.is_some() {
        return Some(Refusal::TableEdit {
            why: "--chunk has no effect for this resize: it relocates no partition data".to_owned(),
        });
    }
    if resize.grow_lv || resize.lv.is_some() {
        return Some(Refusal::TableEdit {
            why: "--grow-lv/--lv cannot be honoured for this resize: no partition growth is \
                  available to extend the LV"
                .to_owned(),
        });
    }
    None
}

/// SIZE 解析为目标字节数：`Absolute` 是绝对值，`Delta` 与 `Percent` 在当前尺寸上换算。
pub(super) fn resolve_bytes(size: SizeSpec, current: u64) -> Result<u64, Refusal> {
    match size {
        SizeSpec::Grow => Ok(current),
        SizeSpec::Absolute(bytes) => Ok(bytes),
        SizeSpec::Delta { grow, bytes } => {
            if grow {
                current
                    .checked_add(bytes)
                    .ok_or_else(|| beyond_table("SIZE overflows the partition size"))
            } else {
                current
                    .checked_sub(bytes)
                    .ok_or_else(|| beyond_table(format!("SIZE exceeds the current size {current}")))
            }
        }
        SizeSpec::Percent { grow, num, denom } => {
            let raw = (current as u128)
                .checked_mul(num as u128)
                .and_then(|value| value.checked_div(100u128 * denom as u128))
                .filter(|value| *value <= u64::MAX as u128)
                .ok_or_else(|| beyond_table("SIZE overflows the partition size"))?
                as u64;
            let delta = raw / MIB * MIB;
            if grow {
                current
                    .checked_add(delta)
                    .ok_or_else(|| beyond_table("SIZE overflows the partition size"))
            } else {
                current
                    .checked_sub(delta)
                    .ok_or_else(|| beyond_table(format!("SIZE exceeds the current size {current}")))
            }
        }
    }
}

/// 按 `--align` 下取整新终点；未给出对齐时原样返回。
///
/// 对齐单位以字节给出，必须正好是整数个扇区：不整倍的对齐会把"对齐到某边界"
/// 悄悄降成"对齐到更弱的边界"，按拒绝处理。
pub(super) fn align_down(end: u64, align: Option<u64>, sector: u64) -> Result<u64, Refusal> {
    let Some(bytes) = align.filter(|bytes| *bytes > 1) else {
        return Ok(end);
    };
    let unit =
        sectors_floor(bytes, sector).ok_or_else(|| beyond_table("the sector size is zero"))?;
    if unit == 0 || !bytes.is_multiple_of(sector) {
        return Err(beyond_table(format!(
            "the alignment unit {bytes} is not a whole number of {sector}-byte sectors"
        )));
    }
    Ok(end / unit * unit)
}

/// 选中分区右侧到 last usable 的空隙；右侧第一个占用分区的起点截断它。
pub(super) fn free_right(used: &[(u64, u64)], old_end: u64, last_usable: u64) -> u64 {
    if old_end >= last_usable {
        return 0;
    }
    let mut free = last_usable - old_end;
    for &(start, _end) in used {
        if start > old_end {
            free = free.min(start - old_end - 1);
        }
    }
    free
}

/// 生成写分区表的步骤；执行端凭 `stamp` 在首个写步骤前复核表未被改动。
pub(super) fn table_step(
    format: TableFormat,
    segment_size: u64,
    segments: Vec<Segment>,
    stamp: [u8; 32],
) -> Step {
    let regions = segments.iter().map(|segment| segment.region).collect();
    let segments: Vec<TableSegment> = segments
        .into_iter()
        .map(|segment| TableSegment {
            region: segment.region,
            bytes: segment.bytes,
        })
        .collect();
    Step::new(
        StepKind::WriteTable {
            format,
            intent: crate::app::decide::TableWriteIntent::Edit,
            segment_size,
            stamp,
            segments,
        },
        regions,
    )
}

/// 公共前置：分区节点、表形态、占用。
/// 无分区表（superfloppy）的 resize：文件系统占整盘，唯一有意义的动作是把它撑到
/// 容器末端；缩与"超过容器"都无分区边界可依，拒绝。
///
/// 分区节点、整盘占用与分区占用集已由共用的 [`table_admission`]/[`admission`] 判定。
pub(super) fn superfloppy(snapshot: &ResizeSnapshot, resize: &ResizeRequest) -> Decision {
    if let Some(selector) = resize.partition {
        let shown = match selector {
            PartitionSelector::Number(number) => number.to_string(),
            PartitionSelector::Last => "last".to_owned(),
        };
        return Decision::Refuse(Refusal::TableEdit {
            why: format!(
                "target has no partition table — drop :{shown} (the FS occupies the whole device)"
            ),
        });
    }
    if resize.grow_lv || resize.lv.is_some() {
        return Decision::Refuse(Refusal::TableEdit {
            why: "--grow-lv/--lv needs an LVM PV — a superfloppy has no partitions".to_owned(),
        });
    }
    if resize.no_fs {
        return Decision::Refuse(Refusal::TableEdit {
            why:
                "--no-fs leaves nothing to do on a superfloppy — there is no partition to change, \
                  the only action is the filesystem grow"
                    .to_owned(),
        });
    }
    if resize.allow_move {
        return Decision::Refuse(Refusal::TableEdit {
            why: "--allow-move has nothing to do on a superfloppy — there are no partitions to \
                  relocate"
                .to_owned(),
        });
    }
    if resize.chunk.is_some() {
        return Decision::Refuse(Refusal::TableEdit {
            why: "--chunk has no effect on a superfloppy — there is nothing to relocate".to_owned(),
        });
    }
    if resize.align.is_some() {
        return Decision::Refuse(Refusal::TableEdit {
            why: "--align has no partition boundary to align on a superfloppy — the filesystem \
                  occupies the whole device"
                .to_owned(),
        });
    }
    let Some(fingerprint) = snapshot.target.identity else {
        return Decision::Refuse(Refusal::IdentityUnprovable {
            why: "the target gives no comparable identity".to_owned(),
        });
    };
    let identity = match super::super::super::write_identity(fingerprint) {
        Ok(identity) => identity,
        Err(refusal) => return Decision::Refuse(refusal),
    };
    let current = snapshot.target.bytes;
    let Some(size) = &resize.size else {
        return Decision::Refuse(Refusal::TableEdit {
            why: "`resize` needs a size or `grow`".to_owned(),
        });
    };
    let requested = match resolve_bytes(*size, current) {
        Ok(bytes) => bytes,
        Err(refusal) => return Decision::Refuse(refusal),
    };
    if requested < current {
        return Decision::Refuse(Refusal::TableEdit {
            why: "superfloppy cannot shrink — the FS occupies the whole device, there is no \
                  partition boundary to shrink to"
                .to_owned(),
        });
    }
    if requested > current {
        return Decision::Refuse(Refusal::TableEdit {
            why: "target exceeds device/image size — extend the image or replace the disk first \
                  (this tool does not resize the container)"
                .to_owned(),
        });
    }
    let Some(content) = snapshot.whole_content else {
        return Decision::Refuse(Refusal::TableEdit {
            why: "the whole-device content could not be identified".to_owned(),
        });
    };
    let Some(filesystem) = content.filesystem() else {
        return match content {
            ContentKind::Filesystem(_) => Decision::Refuse(Refusal::TableEdit {
                why: "this filesystem carries no grow step".to_owned(),
            }),
            ContentKind::Unknown
            | ContentKind::Swap
            | ContentKind::Lvm2Pv
            | ContentKind::Luks
            | ContentKind::BitLocker => Decision::Refuse(Refusal::NoFilesystem {
                number: 0,
                what: content.as_str().to_owned(),
            }),
        };
    };
    let profile = catalog::profile(content);
    match profile.support(Verb::Grow) {
        Support::Tools(_) => {
            let kind = StepKind::GrowFilesystem {
                partition: 0,
                filesystem,
                bytes: current,
            };
            for program in kind.required_programs() {
                if !snapshot
                    .tools
                    .iter()
                    .any(|(known, available)| *known == program && *available)
                {
                    return Decision::Refuse(Refusal::ToolMissing { program });
                }
            }
        }
        Support::Unsupported(why) => {
            return Decision::Refuse(Refusal::ContentUnsupported {
                what: format!("resize {}", content.as_str()),
                why: why.to_owned(),
            });
        }
        Support::NotApplicable => {
            return Decision::Refuse(Refusal::ContentUnsupported {
                what: format!("resize {}", content.as_str()),
                why: "this content kind carries no filesystem to resize".to_owned(),
            });
        }
    }
    let Ok(region) = diskedit_core::region::Region::sized(0, current) else {
        return Decision::Refuse(Refusal::TableEdit {
            why: "the device region is not addressable".to_owned(),
        });
    };
    let step = Step::new(
        StepKind::GrowFilesystem {
            partition: 0,
            filesystem,
            bytes: current,
        },
        vec![region],
    );
    let plan = match super::write_plan(snapshot, vec![step], identity) {
        Ok(plan) => plan,
        Err(refusal) => return Decision::Refuse(refusal),
    };
    let sector = snapshot.target.sector_size();
    let end_lba = current
        .checked_div(sector)
        .and_then(|sectors| sectors.checked_sub(1))
        .unwrap_or(0);
    let preview = ResizePreview {
        partition: 0,
        start_lba: 0,
        old_end_lba: end_lba,
        new_end_lba: end_lba,
        sector_size: sector,
        filesystem: Some(content),
        grow: true,
    };
    finish(
        snapshot,
        resize,
        plan,
        preview,
        format!(
            "superfloppy: {} grown to full device ({current} bytes) — verify with: diskedit layout {}",
            content.as_str(),
            snapshot.target.display
        ),
    )
}

/// 把快照里的表事实变成可编辑的表；GPT 先按 readiness 落位置/保护 MBR 维护或拒绝损坏/分歧表。
pub(super) fn editable(snapshot: &ResizeSnapshot) -> Result<(Resizable, Option<Vec<u8>>), Refusal> {
    let Some(facts) = &snapshot.facts else {
        return Err(unusable(snapshot));
    };
    match facts {
        TableFacts::Gpt {
            header,
            entries,
            sector_size,
            total_bytes,
            readiness,
        } => {
            let mut gpt = GptTable {
                header: header.clone(),
                entries: entries.clone(),
                sector_size: *sector_size,
                total_bytes: *total_bytes,
            };
            let repaired = super::super::repair::adopt(&mut gpt, readiness)?;
            Ok((Resizable::Gpt(gpt), repaired.protective_mbr))
        }
        TableFacts::Mbr { lba0, total_lba } => Ok((mbr_resizable(lba0, *total_lba)?, None)),
    }
}

/// MBR 的可编辑形态：占用区间在这里解析一次，解析失败是表不可用，不是"没有占用"。
pub(super) fn mbr_resizable(lba0: &[u8], total_lba: u64) -> Result<Resizable, Refusal> {
    let used = edit::mbr_used_ranges(lba0, total_lba).map_err(|error| Refusal::TableDamaged {
        why: error.to_string(),
    })?;
    Ok(Resizable::Mbr {
        lba0: lba0.to_vec(),
        total_lba,
        used,
    })
}

/// 在线路径之前的使用事实：别的命名空间里的挂载、活动 swap 都不能在本次处理。
pub(super) fn online_precondition(snapshot: &ResizeSnapshot) -> Option<Refusal> {
    let selected = snapshot.selected.as_ref();
    let usage = snapshot.partition_usage.as_ref();
    if let Some(partition) = selected {
        let in_use = usage.and_then(|usage| usage.mount()).is_some_and(|mount| {
            matches!(
                mount,
                Probe::Known(
                    crate::platform::PartitionMount::Here { .. }
                        | crate::platform::PartitionMount::Elsewhere { .. }
                        | crate::platform::PartitionMount::Ambiguous
                )
            )
        });
        let mount_unknown = usage
            .and_then(|usage| usage.mount())
            .is_some_and(|mount| matches!(mount, Probe::Unknown { .. }));
        if partition.content == ContentKind::Lvm2Pv
            && (snapshot.online.is_some() || in_use || mount_unknown)
        {
            return Some(Refusal::TableEdit {
                why: "an LVM2 PV cannot be resized while its partition may be held by active \
                      volumes — the online PV geometry path is not available in this build; \
                      deactivate the volume group and use the offline PV path (or --grow-lv on an \
                      unmounted PV)"
                    .to_owned(),
            });
        }
    }
    // 下面两条成因的文案写明被占用的分区号；选中分区读不到时不在这里判断，
    // 交给调用方按既有的"分区缺失/无表"拒绝路径。
    let number = selected.map(|partition| partition.number)?;
    if let Some(block) = crate::app::decide::admission::usage::admit_whole_occupancy(
        "writing this target",
        &snapshot.occupancy,
    ) {
        return Some(block.into_refusal());
    }
    // 选中号没有绕过路径：其余分区先按普通占用规则逐项过；选中分区自身随后用
    // 在线专项判据核挂载（只允许本命名空间）、swap 与设备占用（只允许明确空闲或
    // 仅挂载占用的 Mounted，任何 holder/多设备成员/未知都拒绝）。
    if let Err(block) = crate::app::decide::admission::usage::admit_table_partition_usage_set(
        &snapshot.table_partitions,
        Some(number),
    ) {
        return Some(block.into_refusal());
    }
    match usage {
        Some(usage) => {
            // 在线路径允许本命名空间里的挂载点（它就是用户给出的目标）；其他挂载形态、
            // swap 与未知都拒绝。
            if let Some(mount) = usage.mount()
                && let Some(block) =
                    crate::app::decide::admission::usage::admit_partition_mount(number, mount, true)
            {
                return Some(block.into_refusal());
            }
            if let Some(swap_active) = usage.swap_active()
                && let Some(block) =
                    crate::app::decide::admission::usage::admit_partition_swap(number, swap_active)
            {
                return Some(block.into_refusal());
            }
            let dm_compatible =
                selected.is_some_and(|partition| partition.content == ContentKind::Lvm2Pv);
            if let Some(occupancy) = usage.occupancy()
                && let Some(block) =
                    crate::app::decide::admission::usage::admit_online_partition_occupancy(
                        number,
                        occupancy,
                        dm_compatible,
                    )
            {
                return Some(block.into_refusal());
            }
        }
        // 镜像形态没有分区设备；设备形态必须带上分区级事实，缺了就是未知。
        None if snapshot.target.kind.is_block_device() => {
            return Some(Refusal::FactUnknown {
                what: format!("partition #{number} usage was not captured"),
            });
        }
        None => {}
    }
    None
}

#[cfg(test)]
mod tests {
    use crate::app::decide::MIB;
    use crate::app::decide::Refusal;
    use diskedit_core::table::edit::{self, GptTable};
    use diskedit_core::table::{GptHeader, Guid};

    use super::*;

    #[test]
    fn an_mbr_table_too_short_for_entries_is_not_an_empty_table() {
        // 短于一个扇区的 MBR 解析不出任何分区记录：占用区间是"不知道"，不是
        // "没有占用"。按空集继续会让扩容把已有分区当成空白区域。
        assert!(
            matches!(
                mbr_resizable(&[0u8; 64], 1024),
                Err(Refusal::TableDamaged { .. })
            ),
            "解析不出分区记录的 MBR 必须拒绝，不能按无占用继续"
        );
    }

    #[test]
    fn mbr_resize_uses_4k_total_lba_and_plan_sector_size() {
        let sector_size = 4096u64;
        let total_lba = 2048u64;
        let mut lba0 = vec![0u8; 512];
        lba0[446 + 4] = 0x83;
        lba0[446 + 8..446 + 12].copy_from_slice(&34u32.to_le_bytes());
        lba0[446 + 12..446 + 16].copy_from_slice(&100u32.to_le_bytes());
        lba0[510] = 0x55;
        lba0[511] = 0xAA;
        let partition = crate::app::observe::table::PartitionView {
            number: 1,
            first_lba: 34,
            last_lba: 133,
            type_text: "0x83".to_owned(),
            name: String::new(),
            base_bytes: 34 * sector_size,
            bytes: 100 * sector_size,
            content: ContentKind::Unknown,
        };
        let view = TableView::Mbr(crate::app::observe::table::MbrView {
            sector_size,
            partitions: vec![partition.clone()],
            damage: None,
            stamp_regions: Vec::new(),
        });
        let snapshot = crate::app::observe::ResizeSnapshot {
            target: crate::app::observe::TargetFacts {
                display: "disk.img".to_owned(),
                path: std::path::PathBuf::from("disk.img"),
                bytes: total_lba * sector_size,
                kind: crate::platform::TargetKind::File,
                geometry: crate::app::observe::GeometryContext::fixed(
                    sector_size,
                    crate::app::observe::SectorSource::TableProbed,
                )
                .expect("测试扇区应合法"),
                identity: Some(diskedit_core::fingerprint::Fingerprint::strong([7; 32])),
                is_partition_node: Some(false),
            },
            occupancy: crate::platform::Occupancy::Idle,
            record: crate::app::observe::records::RecordState {
                directory: None,
                directory_exists: false,
                file: None,
                bytes: None,
                unavailable: None,
            },
            prior: crate::app::observe::PriorState::Absent,
            view,
            facts: Some(TableFacts::Mbr {
                lba0: lba0.clone(),
                total_lba,
            }),
            whole_content: None,
            stamp: [0; 32],
            pre_write_stamp: diskedit_core::table::TableSnapshot::from_digest([0; 32], Vec::new()),
            is_partition_node: false,
            selector: Some(PartitionSelector::Number(1)),
            selected: Some(partition),
            tools: Vec::new(),
            lvm: None,
            online: None,
            kernel_partition: None,
            content_size: None,
            partition_usage: None,
            table_partitions: crate::app::observe::Probe::Known(Vec::new()),
            relocation_usage: Vec::new(),
            min_bytes: None,
            carrier: crate::app::observe::CarrierStatus::Absent,
        };
        let request = Request::new(
            crate::app::observe::TargetSpec::new("disk.img", Some(PartitionSelector::Number(1))),
            Command::Resize(ResizeRequest {
                partition: Some(PartitionSelector::Number(1)),
                size: None,
                end: None,
                grow_to_end: true,
                align: None,
                allow_move: false,
                chunk: None,
                grow_lv: false,
                lv: None,
                no_fs: true,
                fs_only: false,
                dry_run: false,
            }),
        );
        let decision = decide(&snapshot, &request);
        let crate::app::decide::Decision::Execute { plan, .. } = decision else {
            panic!("4K resize 应生成写计划：{decision:?}");
        };
        let table_steps: Vec<_> = plan
            .steps()
            .iter()
            .filter_map(|step| match &step.kind {
                crate::app::decide::StepKind::WriteTable {
                    segment_size,
                    segments,
                    ..
                } => Some((segment_size, segments)),
                crate::app::decide::StepKind::Inspect
                | crate::app::decide::StepKind::Check { .. }
                | crate::app::decide::StepKind::ListRecords
                | crate::app::decide::StepKind::VerifyRecord { .. }
                | crate::app::decide::StepKind::ScanRecords
                | crate::app::decide::StepKind::SetProperty { .. }
                | crate::app::decide::StepKind::MakeFilesystem { .. }
                | crate::app::decide::StepKind::GrowFilesystem { .. }
                | crate::app::decide::StepKind::ShrinkFilesystem { .. }
                | crate::app::decide::StepKind::RebuildSwap { .. }
                | crate::app::decide::StepKind::GrowFilesystemOnline { .. }
                | crate::app::decide::StepKind::ShrinkFilesystemOnline { .. }
                | crate::app::decide::StepKind::LvmPvShrink { .. }
                | crate::app::decide::StepKind::LvmGrowChain { .. }
                | crate::app::decide::StepKind::CopyPartition { .. }
                | crate::app::decide::StepKind::MovePartition { .. }
                | crate::app::decide::StepKind::RefreshKernelView { .. }
                | crate::app::decide::StepKind::RecoverRecords { .. } => None,
            })
            .collect();
        assert_eq!(table_steps.len(), 1);
        let (plan_sector, segments) = table_steps[0];
        assert_eq!(plan_sector, &4096);
        let record = &segments[0].bytes[446 + 8..446 + 16];
        assert_eq!(&record[..4], &34u32.to_le_bytes());
        assert_eq!(&record[4..], &(total_lba as u32 - 34).to_le_bytes());
    }

    #[test]
    fn mbr_live_range_past_last_usable_is_table_damaged() {
        // 在用记录声明到 LBA4096，越过 3001 扇区容器：按表损坏严格拒绝。
        let mut lba0 = vec![0u8; 512];
        lba0[510] = 0x55;
        lba0[511] = 0xAA;
        lba0[446 + 4] = 0x83;
        lba0[446 + 8..446 + 12].copy_from_slice(&2048u32.to_le_bytes());
        lba0[446 + 12..446 + 16].copy_from_slice(&2049u32.to_le_bytes());
        let table = Resizable::Mbr {
            lba0,
            total_lba: 3001,
            used: Vec::new(),
        };
        assert!(matches!(
            table.last_usable(),
            Err(Refusal::TableDamaged { .. })
        ));
    }

    #[test]
    fn mbr_last_usable_ignores_crossing_empty_residue_but_free_space_does_not() {
        let mut lba0 = vec![0u8; 512];
        lba0[510] = 0x55;
        lba0[511] = 0xAA;
        lba0[446 + 4] = 0x83;
        lba0[446 + 8..446 + 12].copy_from_slice(&990u32.to_le_bytes());
        lba0[446 + 12..446 + 16].copy_from_slice(&5u32.to_le_bytes());
        lba0[462 + 8..462 + 12].copy_from_slice(&1000u32.to_le_bytes());
        lba0[462 + 12..462 + 16].copy_from_slice(&100u32.to_le_bytes());

        let table = mbr_resizable(&lba0, 1024).expect("越界空槽不应损伤 MBR");
        assert_eq!(table.used_ranges(), vec![(990, 994), (1000, 1023)]);
        assert_eq!(table.last_usable().expect("末端不看空槽声明"), 1023);
        assert_eq!(free_right(&table.used_ranges(), 994, 1023), 5);
    }

    #[test]
    fn mbr_resizable_rejects_a_crossing_residue_overlapping_the_live_entry() {
        let mut lba0 = vec![0u8; 512];
        lba0[510] = 0x55;
        lba0[511] = 0xAA;
        lba0[446 + 4] = 0x83;
        lba0[446 + 8..446 + 12].copy_from_slice(&990u32.to_le_bytes());
        lba0[446 + 12..446 + 16].copy_from_slice(&5u32.to_le_bytes());
        lba0[462 + 8..462 + 12].copy_from_slice(&992u32.to_le_bytes());
        lba0[462 + 12..462 + 16].copy_from_slice(&100u32.to_le_bytes());

        assert!(matches!(
            mbr_resizable(&lba0, 1024),
            Err(Refusal::TableDamaged { why })
                if why.contains("two MBR entry ranges overlap")
        ));
    }

    #[test]
    fn mbr_resizable_ignores_completely_out_of_container_empty_residue_for_last_usable() {
        let mut lba0 = vec![0u8; 512];
        lba0[510] = 0x55;
        lba0[511] = 0xAA;
        // 槽 1：正常在用分区；槽 2：类型 0，但声明 LBA 5000..5099，越过 3001 的容器。
        lba0[446 + 4] = 0x83;
        lba0[446 + 8..446 + 12].copy_from_slice(&100u32.to_le_bytes());
        lba0[446 + 12..446 + 16].copy_from_slice(&20u32.to_le_bytes());
        lba0[462 + 8..462 + 12].copy_from_slice(&5000u32.to_le_bytes());
        lba0[462 + 12..462 + 16].copy_from_slice(&100u32.to_le_bytes());

        let table = mbr_resizable(&lba0, 3001).expect("越界空槽不应损伤 MBR");
        assert_eq!(table.used_ranges(), vec![(100, 119)]);
        assert_eq!(
            table.last_usable().expect("last usable 不应被残留压低"),
            3000
        );
    }

    #[test]
    fn gpt_entry_past_last_usable_is_table_damaged() {
        let mut type_bytes = [0u8; 16];
        type_bytes[0] = 0x0c;
        let entry = edit::new_entry(2048, 4096, Guid(type_bytes), Guid::ZERO, "");
        let table = Resizable::Gpt(GptTable {
            header: GptHeader {
                revision: 0x0001_0000,
                primary_lba: 1,
                backup_lba: 3000,
                first_usable_lba: 34,
                last_usable_lba: 3000,
                disk_guid: Guid::ZERO,
                partition_entry_lba: 2,
                number_of_partition_entries: 128,
                size_of_partition_entry: 128,
                header_size: 92,
                entry_array_crc32: 0,
            },
            entries: vec![entry],
            sector_size: 512,
            total_bytes: 3001 * 512,
        });
        assert!(matches!(
            table.last_usable(),
            Err(Refusal::TableDamaged { .. })
        ));
    }

    #[test]
    fn free_right_gap_covers_adjacent_boundary_empty_table_and_reversed_end() {
        // 右侧分区起点紧接选中末端：空隙为 0。
        assert_eq!(free_right(&[(1025u64, 2048u64)], 1024, 5000), 0);
        // 选中末端不早于 last usable：右侧没有可表达的空隙，返回 0。
        assert_eq!(free_right(&[], 5000, 3000), 0);
        // 右侧无占用：空隙即 last usable 与选中末端之差。
        assert_eq!(free_right(&[], 1024, 5000), 3976);
    }

    #[test]
    fn an_alignment_unit_that_is_not_a_whole_sector_is_refused() {
        assert!(align_down(1000, Some(MIB), 512).is_ok());
        assert!(
            align_down(1000, Some(1000), 512).is_err(),
            "不整倍的对齐单位不能悄悄降级"
        );
        assert!(align_down(1000, Some(MIB), 0).is_err(), "零扇区必须拒绝");
    }

    fn resize_request(size: Option<SizeSpec>) -> ResizeRequest {
        ResizeRequest {
            partition: Some(PartitionSelector::Number(1)),
            size,
            end: None,
            grow_to_end: false,
            align: Some(2 * MIB),
            allow_move: false,
            chunk: None,
            grow_lv: false,
            lv: None,
            no_fs: true,
            fs_only: false,
            dry_run: false,
        }
    }

    fn superfloppy_snapshot() -> crate::app::observe::ResizeSnapshot {
        let bytes = 2048 * 512;
        let program = |kind| (diskedit_core::fs::Program::from_kind(kind), true);
        crate::app::observe::ResizeSnapshot {
            target: crate::app::observe::TargetFacts {
                display: "disk.img".to_owned(),
                path: std::path::PathBuf::from("disk.img"),
                bytes,
                kind: crate::platform::TargetKind::File,
                geometry: crate::app::observe::GeometryContext::fixed(
                    512,
                    crate::app::observe::SectorSource::ImageDefault,
                )
                .expect("测试扇区应合法"),
                identity: Some(diskedit_core::fingerprint::Fingerprint::strong([7; 32])),
                is_partition_node: Some(false),
            },
            occupancy: crate::platform::Occupancy::Idle,
            record: crate::app::observe::records::RecordState {
                directory: None,
                directory_exists: false,
                file: None,
                bytes: None,
                unavailable: None,
            },
            prior: crate::app::observe::PriorState::Absent,
            view: TableView::None,
            facts: None,
            whole_content: Some(ContentKind::Filesystem(diskedit_core::fs::FsKind::Ext)),
            stamp: [0; 32],
            pre_write_stamp: diskedit_core::table::TableSnapshot::from_digest([0; 32], Vec::new()),
            is_partition_node: false,
            selector: None,
            selected: None,
            tools: vec![
                program(diskedit_core::fs::ProgramKind::E2fsck),
                program(diskedit_core::fs::ProgramKind::Resize2fs),
                program(diskedit_core::fs::ProgramKind::Dumpe2fs),
            ],
            lvm: None,
            online: None,
            kernel_partition: None,
            content_size: None,
            partition_usage: None,
            table_partitions: crate::app::observe::Probe::Known(Vec::new()),
            relocation_usage: Vec::new(),
            min_bytes: None,
            carrier: crate::app::observe::CarrierStatus::Absent,
        }
    }

    fn superfloppy_request(dry_run: bool) -> Request {
        Request::new(
            crate::app::observe::TargetSpec::new("disk.img", None),
            Command::Resize(ResizeRequest {
                partition: None,
                size: Some(SizeSpec::Grow),
                end: None,
                grow_to_end: false,
                align: None,
                allow_move: false,
                chunk: None,
                grow_lv: false,
                lv: None,
                no_fs: false,
                fs_only: false,
                dry_run,
            }),
        )
        .with_confirmation(true)
    }

    #[test]
    fn superfloppy_dry_run_only_previews_and_never_plans_execution() {
        let snapshot = superfloppy_snapshot();
        let decision = decide(&snapshot, &superfloppy_request(true));
        let Decision::Report {
            report: crate::app::decide::Report::Resize(preview),
            ..
        } = decision
        else {
            panic!("superfloppy --dry-run 必须只返回预览：{decision:?}");
        };
        assert_eq!(preview.partition, 0);
        assert_eq!(preview.start_lba, 0);
        assert_eq!(preview.sector_size, 512);
        assert_eq!(
            preview.filesystem,
            Some(ContentKind::Filesystem(diskedit_core::fs::FsKind::Ext))
        );
        assert!(preview.grow);

        let decision = decide(&snapshot, &superfloppy_request(false));
        assert!(
            matches!(decision, Decision::Execute { .. }),
            "非 dry-run 的 superfloppy 仍应生成执行计划：{decision:?}"
        );
    }

    #[test]
    fn superfloppy_refuses_explicit_alignment_instead_of_ignoring_it() {
        let snapshot = superfloppy_snapshot();
        let mut resize = ResizeRequest {
            partition: None,
            size: Some(SizeSpec::Grow),
            end: None,
            grow_to_end: false,
            align: Some(1 << 20),
            allow_move: false,
            chunk: None,
            grow_lv: false,
            lv: None,
            no_fs: false,
            fs_only: false,
            dry_run: false,
        };
        let request = Request::new(
            crate::app::observe::TargetSpec::new("disk.img", None),
            Command::Resize(resize.clone()),
        )
        .with_confirmation(true);
        let decision = decide(&snapshot, &request);
        let Decision::Refuse(Refusal::TableEdit { why }) = decision else {
            panic!("superfloppy 的显式 --align 必须拒绝而不是静默忽略：{decision:?}");
        };
        assert!(why.contains("--align"), "{why}");
        resize.align = None;
        let accepted = decide(
            &snapshot,
            &Request::new(
                crate::app::observe::TargetSpec::new("disk.img", None),
                Command::Resize(resize),
            )
            .with_confirmation(true),
        );
        assert!(
            matches!(accepted, Decision::Execute { .. }),
            "未给 --align 的 superfloppy grow 仍应生成计划：{accepted:?}"
        );
    }

    #[test]
    fn superfloppy_keeps_the_shared_target_admission() {
        let request = superfloppy_request(false);

        let mut snapshot = superfloppy_snapshot();
        snapshot.is_partition_node = true;
        assert!(
            matches!(
                decide(&snapshot, &request),
                Decision::Refuse(Refusal::PartitionNodeTarget { .. })
            ),
            "无表的分区节点仍必须按分区节点拒绝"
        );

        let mut snapshot = superfloppy_snapshot();
        snapshot.occupancy = crate::platform::Occupancy::Used {
            evidence: "backing loop is mounted".to_owned(),
        };
        assert!(
            matches!(
                decide(&snapshot, &request),
                Decision::Refuse(Refusal::Occupied { .. })
            ),
            "整盘占用被占用时 superfloppy 必须拒绝"
        );

        let mut snapshot = superfloppy_snapshot();
        snapshot.partition_usage = Some(crate::app::observe::PartitionUsageFacts::Device {
            number: 1,
            mount: crate::app::observe::Probe::Known(crate::platform::PartitionMount::NotMounted),
            swap_active: crate::app::observe::Probe::Known(false),
            occupancy: crate::app::observe::Probe::Known(crate::platform::Occupancy::Used {
                evidence: "partition device is held".to_owned(),
            }),
        });
        assert!(
            matches!(
                decide(&snapshot, &request),
                Decision::Refuse(Refusal::Occupied { .. })
            ),
            "受影响分区被占用时 superfloppy 必须拒绝"
        );

        let mut snapshot = superfloppy_snapshot();
        snapshot.table_partitions = crate::app::observe::Probe::Known(vec![
            crate::app::observe::PartitionUsageFacts::Device {
                number: 1,
                mount: crate::app::observe::Probe::Known(
                    crate::platform::PartitionMount::NotMounted,
                ),
                swap_active: crate::app::observe::Probe::Known(false),
                occupancy: crate::app::observe::Probe::Known(crate::platform::Occupancy::Used {
                    evidence: "stale kernel partition is in use".to_owned(),
                }),
            },
        ]);
        assert!(
            matches!(
                decide(&snapshot, &request),
                Decision::Refuse(Refusal::Occupied { .. })
            ),
            "表外残留/内核分区的占用集必须进入 superfloppy 准入"
        );

        let snapshot = superfloppy_snapshot();
        assert!(
            matches!(decide(&snapshot, &request), Decision::Execute { .. }),
            "空闲的无表整盘仍应放行"
        );
    }

    fn context() -> EndContext {
        EndContext {
            start: 2048,
            old_end: 5000,
            current: (5000 - 2048 + 1) * 512,
            free: 0,
            sector: 512,
            last_usable: 10_000,
            grow_ceiling: None,
        }
    }

    #[test]
    fn a_grow_aligned_back_onto_the_old_end_is_refused_instead_of_shrinking() {
        // 请求只增一个扇区（5000 -> 5001），但 2 MiB 对齐把它下取整到 4096，
        // 落在旧终点之前。方向必须按未对齐的请求判定，不能静默改判成收缩。
        let request = resize_request(Some(SizeSpec::Delta {
            grow: true,
            bytes: 512,
        }));
        let refusal = resolve_end(&request, context()).expect_err("扩容被对齐成收缩必须拒绝");
        let Refusal::TableEdit { why } = refusal else {
            panic!("应作为表编辑拒绝");
        };
        assert!(why.contains("refusing to shrink"), "{why}");
        assert!(why.contains("5001"), "文案应给出用户请求的终点：{why}");
    }

    #[test]
    fn a_grow_aligned_onto_the_old_end_is_refused_as_a_no_op_not_a_shrink() {
        // 请求只增一个扇区（4096 -> 4097），2 MiB 对齐把它拉回旧终点本身：终点没有
        // 前移，谈不上收缩。文案要按事实说"没有扩大"并给出路，不能谎称要收缩。
        let mut context = context();
        context.old_end = 4096;
        context.current = (4096 - 2048 + 1) * 512;
        let request = resize_request(Some(SizeSpec::Delta {
            grow: true,
            bytes: 512,
        }));
        let refusal = resolve_end(&request, context).expect_err("对齐拉回旧终点的扩容必须拒绝");
        let Refusal::TableEdit { why } = refusal else {
            panic!("应作为表编辑拒绝");
        };
        assert!(why.contains("would not extend"), "{why}");
        assert!(!why.contains("refusing to shrink"), "{why}");
        assert!(why.contains("4097"), "文案应给出用户请求的终点：{why}");
    }

    #[test]
    fn a_grow_that_stays_above_the_old_end_after_alignment_is_accepted() {
        let mut request = resize_request(None);
        request.end = Some(8193);
        assert_eq!(
            resolve_end(&request, context()).expect("对齐后仍大于旧终点应成立"),
            8192
        );
    }

    #[test]
    fn an_unchanged_end_moved_by_alignment_is_refused() {
        // 请求落在旧终点上，对齐却把它挪到别处：既不是扩容也不是收缩，不能静默
        // 变成一次改尺寸。
        let mut request = resize_request(None);
        request.end = Some(5000);
        let refusal = resolve_end(&request, context()).expect_err("无改动的终点被对齐挪走必须拒绝");
        let Refusal::TableEdit { why } = refusal else {
            panic!("应作为表编辑拒绝");
        };
        assert!(why.contains("either direction"), "{why}");
    }
    #[test]
    fn an_online_resize_after_table_commit_refuses_stale_kernel_and_resumes_when_current() {
        use crate::app::observe::table::{MbrView, PartitionView};
        use crate::app::observe::{ContentSize, OnlineFacts, PriorRecord, TargetFacts};
        use crate::platform::Occupancy;
        use diskedit_core::fingerprint::Fingerprint;
        use diskedit_core::fs::{FsKind, Program, ProgramKind};
        use diskedit_core::record::{Frame, FrameKind, RecordBody, encode, length_generation};
        use diskedit_core::region::Region;

        let fp = Fingerprint::strong([0x21; 32]);
        let disk_bytes = 4096 * 512u64;
        let start_lba = 2048u64;
        let old_end_lba = 3071u64;
        let target_end_lba = 4095u64;
        let old_bytes = (old_end_lba - start_lba + 1) * 512;
        let target_bytes = (target_end_lba - start_lba + 1) * 512;
        let partition = PartitionView {
            number: 1,
            first_lba: start_lba,
            last_lba: target_end_lba,
            type_text: "Linux".to_owned(),
            name: String::new(),
            base_bytes: start_lba * 512,
            bytes: target_bytes,
            content: ContentKind::Filesystem(FsKind::Ext),
        };
        let mut resize = ResizeRequest {
            partition: Some(PartitionSelector::Number(1)),
            size: None,
            end: Some(target_end_lba),
            grow_to_end: false,
            align: None,
            allow_move: false,
            chunk: None,
            grow_lv: false,
            lv: None,
            no_fs: false,
            fs_only: false,
            dry_run: false,
        };
        let operation = [0xAB; 32];
        let request_digest = super::super::request_digest(&resize, 1, 512);
        let step = Step::new(
            StepKind::GrowFilesystemOnline {
                mount_point: std::path::PathBuf::from("/mnt"),
                device: std::path::PathBuf::from("/dev/sda1"),
                disk: std::path::PathBuf::from("/dev/sda"),
                partition: 1,
                filesystem: FsKind::Ext,
                bytes: target_bytes,
            },
            vec![Region::sized(start_lba * 512, target_bytes).expect("在线区间")],
        );
        let stage = crate::app::decide::plan::digest::stage_request_digest(fp, &[step]);
        let intent = crate::app::recovery::bind_stage_intent_parts(
            b"online-filesystem-resize\ndirection=grow\n",
            stage,
            operation,
            0,
        );
        let binding = crate::app::recovery::encode_resize_stage_binding(
            &crate::app::recovery::ResizeStageBinding {
                request: request_digest,
                operation,
                partition: 1,
                sector_size: 512,
                start_lba,
                old_end_lba,
                old_bytes,
                target_end_lba,
                target_bytes,
                grow: true,
            },
        )
        .expect("阶段绑定自洽");
        let record = encode(
            &RecordBody {
                target: fp,
                length_generation: length_generation(disk_bytes),
                plan_digest: operation,
            },
            &[
                Frame {
                    seq: 0,
                    kind: FrameKind::Intent,
                    completed: false,
                    irreversible: false,
                    intent: binding,
                    regions: Vec::new(),
                },
                Frame {
                    seq: 1,
                    kind: FrameKind::Intent,
                    completed: false,
                    irreversible: true,
                    intent: intent.clone(),
                    regions: Vec::new(),
                },
            ],
        )
        .expect("记录可编码");
        let mut lba0 = vec![0u8; 512];
        lba0[446 + 4] = 0x83;
        lba0[446 + 8..446 + 12].copy_from_slice(&(2048u32).to_le_bytes());
        lba0[446 + 12..446 + 16].copy_from_slice(&(2048u32).to_le_bytes());
        lba0[510] = 0x55;
        lba0[511] = 0xAA;
        let mut snapshot = crate::app::observe::ResizeSnapshot {
            target: TargetFacts {
                display: "/dev/sda".to_owned(),
                path: std::path::PathBuf::from("/dev/sda"),
                bytes: disk_bytes,
                kind: crate::platform::TargetKind::File,
                geometry: crate::app::observe::GeometryContext::fixed(
                    512,
                    crate::app::observe::SectorSource::ImageDefault,
                )
                .expect("测试扇区应合法"),
                identity: Some(fp),
                is_partition_node: Some(false),
            },
            occupancy: Occupancy::Idle,
            record: crate::app::observe::records::RecordState {
                directory: None,
                directory_exists: true,
                file: Some("/state/images/pending/record".into()),
                bytes: Some(record),
                unavailable: None,
            },
            prior: crate::app::observe::PriorState::Present(PriorRecord {
                target: fp,
                plan_digest: operation,
                pending: true,
                intent: Some(intent),
                table_preimage: false,
                create_intent: false,
                relocation_chunk: None,
            }),
            view: TableView::Mbr(MbrView {
                sector_size: 512,
                partitions: vec![partition.clone()],
                damage: None,
                stamp_regions: vec![Region::sized(0, 512).expect("主引导扇区")],
            }),
            facts: Some(TableFacts::Mbr {
                lba0,
                total_lba: disk_bytes / 512,
            }),
            whole_content: None,
            stamp: [0u8; 32],
            pre_write_stamp: diskedit_core::table::TableSnapshot::from_digest([0; 32], Vec::new()),
            is_partition_node: false,
            selector: Some(PartitionSelector::Number(1)),
            selected: Some(partition),
            tools: vec![
                (Program::from_kind(ProgramKind::E2fsck), true),
                (Program::from_kind(ProgramKind::Resize2fs), true),
                (Program::from_kind(ProgramKind::Dumpe2fs), true),
            ],
            lvm: None,
            online: Some(OnlineFacts {
                mount_point: std::path::PathBuf::from("/mnt"),
                device: std::path::PathBuf::from("/dev/sda1"),
                disk: std::path::PathBuf::from("/dev/sda"),
                partition: 1,
            }),
            kernel_partition: Some(Ok(Some((start_lba * 512, old_bytes)))),
            content_size: Some(Ok(ContentSize::Filesystem {
                bytes: old_bytes,
                unit: 4096,
            })),
            partition_usage: None,
            table_partitions: crate::app::observe::Probe::Known(Vec::new()),
            relocation_usage: Vec::new(),
            min_bytes: None,
            carrier: crate::app::observe::CarrierStatus::Absent,
        };
        let request = Request::new(
            crate::app::observe::TargetSpec::new("/dev/sda", Some(PartitionSelector::Number(1))),
            Command::Resize(resize.clone()),
        );

        let stale = decide(&snapshot, &request);
        let crate::app::decide::Decision::Refuse(Refusal::RecoveryRefused { why }) = stale else {
            panic!("表已提交但内核仍是旧长度时必须拒绝：{stale:?}");
        };
        assert!(
            why.contains("kernel still exposes the old partition length"),
            "{why}"
        );
        assert!(why.contains("no filesystem/PV write was planned"), "{why}");

        snapshot.kernel_partition = Some(Ok(Some((start_lba * 512, target_bytes))));
        let resumed = decide(&snapshot, &request);
        let crate::app::decide::Decision::Execute { plan, note } = resumed else {
            panic!("内核已刷新时必须能续完在线内容阶段：{resumed:?}");
        };
        assert_eq!(plan.steps().len(), 1, "{:?}", plan.steps());
        assert!(
            matches!(plan.steps()[0].kind, StepKind::GrowFilesystemOnline { .. }),
            "{:?}",
            plan.steps()
        );
        assert!(note.contains("kernel partition view verified"), "{note}");
        resize.dry_run = true;
        let preview_request = Request::new(
            crate::app::observe::TargetSpec::new("/dev/sda", Some(PartitionSelector::Number(1))),
            Command::Resize(resize),
        );
        assert!(matches!(
            decide(&snapshot, &preview_request),
            crate::app::decide::Decision::Report { .. }
        ));
    }
}
