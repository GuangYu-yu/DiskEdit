//! 在线 LVM2 PV/LV 的判定与工具前提。

use super::{finish, refuse, write_plan};

use diskedit_core::fs::{ContentKind, catalog};

use crate::app::decide::admission::usage::held_by_device_mapper;
use crate::app::observe::resize::ResizeSnapshot;
use crate::app::observe::{Probe, ResizeRequest, SizeSpec};

use super::super::super::plan::step::{LvGrowTarget, Step, StepKind, lba_bytes, span_bytes};
use super::super::super::report_value::ResizePreview;
use super::super::super::{Decision, PartitionUsageFacts, Refusal};

use super::filesystem::FsGeometry;
use super::table::{EndContext, editable, free_right, resolve_end, table_step};

pub(super) fn pv_chain_step(
    snapshot: &ResizeSnapshot,
    resize: &ResizeRequest,
    grow: bool,
    shrink: bool,
    geometry: &FsGeometry,
) -> Result<Option<Step>, Refusal> {
    pv_chain_step_with_old_bytes(snapshot, resize, grow, shrink, geometry, None)
}

/// `recorded_old_bytes` 只用于表已提交后的同阶段续跑：当前 `geometry.old_bytes`
/// 已是新表容量，而原 `LvmGrowChain.old_bytes` 是表前 PV/分区字节数。该值必须
/// 来自已核对的阶段附件，并参与请求摘要比较；其它调用传 `None` 保持现场值。
pub(super) fn pv_chain_step_with_old_bytes(
    snapshot: &ResizeSnapshot,
    resize: &ResizeRequest,
    grow: bool,
    shrink: bool,
    geometry: &FsGeometry,
    recorded_old_bytes: Option<u64>,
) -> Result<Option<Step>, Refusal> {
    if !grow && !shrink {
        return Ok(None);
    }
    require_lvm_tools(snapshot, resize.grow_lv)?;
    let Some(facts) = &snapshot.lvm else {
        return Err(Refusal::FactUnknown {
            what: "the LVM PV facts were not captured".to_owned(),
        });
    };
    let start_bytes =
        lba_bytes(geometry.start_lba, geometry.sector).ok_or_else(|| Refusal::TableEdit {
            why: "the partition start overflows the byte offset".to_owned(),
        })?;
    if shrink {
        if resize.grow_lv {
            return Err(Refusal::TableEdit {
                why: "--grow-lv cannot be combined with shrinking the PV".to_owned(),
            });
        }
        // 缩 PV 的前提是"已分配 extent 的末端已被证明"：见证只有读到末端
        // 才能构造，读取失败不折成"末端为零"。
        let allocated = proven::ExtentEnd::prove(facts)?;
        allocated.fits_within(geometry.new_bytes)?;
        let region = super::super::super::region_of_span(start_bytes, geometry.old_bytes)?;
        return Ok(Some(Step::new(
            StepKind::LvmPvShrink {
                partition: geometry.number,
                start_bytes,
                bytes: geometry.new_bytes,
            },
            vec![region],
        )));
    }
    let lv_target: Option<LvGrowTarget> = if resize.grow_lv {
        match &facts.selection {
            Some(Ok(selection)) => {
                // lvextend -r 的写后回读只能在尺寸探针存在且可用时成立；缺失或没有
                // 探针的族在表写之前拒绝，避免留下"表已扩、文件系统无法核对"的半成品。
                let readback =
                    catalog::profile(ContentKind::Filesystem(selection.content)).size_readback;
                let Some((program, _, _, _)) = readback.probe() else {
                    return Err(Refusal::ContentUnsupported {
                        what: format!("--grow-lv on {}", selection.path),
                        why: format!(
                            "{} filesystems expose no read-back size probe, so lvextend -r cannot be verified",
                            selection.content.as_str()
                        ),
                    });
                };
                if !snapshot
                    .tools
                    .iter()
                    .any(|(known, available)| *known == program && *available)
                {
                    return Err(Refusal::ToolMissing { program });
                }
                // LV 级增量在判定期算清：不足一个 extent、LV 尺寸为零或目标溢出都不能
                // 等到表写之后才发现，否则会留下"表已扩、LV 未扩"的半成品。
                if selection.size == 0 {
                    return Err(Refusal::TableEdit {
                        why: format!("LV {} reports 0 bytes — nothing to extend", selection.path),
                    });
                }
                let delta = geometry
                    .new_bytes
                    .checked_sub(geometry.old_bytes)
                    .ok_or_else(|| Refusal::TableEdit {
                        why: "the new size is smaller than the current size".to_owned(),
                    })?;
                let extents = delta.checked_div(selection.extent_bytes).ok_or_else(|| {
                    Refusal::TableEdit {
                        why: format!(
                            "LV {} reports a zero extent size; cannot convert growth into extents",
                            selection.path
                        ),
                    }
                })?;
                if extents == 0 {
                    return Err(Refusal::TableEdit {
                        why: format!(
                            "added {delta} bytes is less than one extent ({} bytes) — the LV cannot \
                             take any of the added space",
                            selection.extent_bytes
                        ),
                    });
                }
                let grown = extents.checked_mul(selection.extent_bytes).ok_or_else(|| {
                    Refusal::TableEdit {
                        why: "the requested LV growth overflows the address space".to_owned(),
                    }
                })?;
                // 目标 LV 尺寸在判定期唯一算出并写进步骤；执行层与重跑都消费它，
                // 不在动完 PV 之后从当前 LV 尺寸反推。
                let target =
                    selection
                        .size
                        .checked_add(grown)
                        .ok_or_else(|| Refusal::TableEdit {
                            why: "the LV target size overflows the address space".to_owned(),
                        })?;
                if target == 0 {
                    return Err(Refusal::TableEdit {
                        why: format!("LV {} target size must be positive", selection.path),
                    });
                }
                Some(LvGrowTarget {
                    path: selection.path.clone(),
                    target_bytes: target,
                })
            }
            Some(Err(error)) => return Err(lvm_refusal(error)),
            None => {
                return Err(Refusal::FactUnknown {
                    what: "the target LV was not selected before the plan".to_owned(),
                });
            }
        }
    } else {
        None
    };
    let region = super::super::super::region_of_span(start_bytes, geometry.new_bytes)?;
    let old_bytes = recorded_old_bytes.unwrap_or(geometry.old_bytes);
    Ok(Some(Step::new(
        StepKind::LvmGrowChain {
            partition: geometry.number,
            start_bytes,
            old_bytes,
            new_bytes: geometry.new_bytes,
            lv_target,
        },
        vec![region],
    )))
}

/// 已分配 extent 末端的见证只在 [`proven`] 里构造，判定层拿不到它的字段。
pub(super) mod proven {
    use super::{Refusal, lvm_refusal};
    use crate::app::observe::resize::LvmFacts;

    /// 已分配 extent 的末端已被证明。
    ///
    /// 字段对本模块外不可见：只有 [`Self::prove`] 能构造它，读取失败不折成零。
    pub(crate) struct ExtentEnd(pub(crate) u64);

    impl ExtentEnd {
        /// 从只读现场取末端；查询失败按环境或请求拒绝，缺失不当作零。
        pub(crate) fn prove(facts: &LvmFacts) -> Result<Self, Refusal> {
            match &facts.allocated_end {
                Ok(bytes) => Ok(Self(*bytes)),
                Err(error) => Err(lvm_refusal(error)),
            }
        }

        /// 末端必须落在缩后的长度之内，否则缩 PV 会切进已分配数据。
        pub(crate) fn fits_within(self, new_bytes: u64) -> Result<(), Refusal> {
            if self.0 > new_bytes {
                return Err(Refusal::TableEdit {
                    why: format!(
                        "the PV's allocated extents end at {} bytes, past the requested \
                         {new_bytes} bytes — shrink the LV/filesystem inside it first",
                        self.0
                    ),
                });
            }
            Ok(())
        }
    }
}

/// PV 链所需的外部程序必须在现场采集时都可用。
pub(super) fn require_lvm_tools(snapshot: &ResizeSnapshot, grow_lv: bool) -> Result<(), Refusal> {
    let image = !snapshot.target.kind.is_block_device();
    for program in catalog::lvm_observation_programs(grow_lv, image) {
        let program = *program;
        if !snapshot
            .tools
            .iter()
            .any(|(known, available)| *known == program && *available)
        {
            return Err(Refusal::ToolMissing { program });
        }
    }
    Ok(())
}

/// LVM 查询失败 → 拒绝成因：请求不符归 3，环境失败归 4，缺工具归 6。
pub(super) fn lvm_refusal(error: &crate::app::lvm::LvmError) -> Refusal {
    use crate::app::lvm::LvmError;
    match error {
        LvmError::Refused(message) | LvmError::Inactive(message) => Refusal::TableEdit {
            why: format!("{message} — {}", error.hint()),
        },
        LvmError::Failed(message) => Refusal::LvmFailed {
            why: message.clone(),
        },
        LvmError::ToolMissing(message) => Refusal::PlatformCannotRunTools {
            why: message.clone(),
        },
    }
}

/// 文件系统步骤；`--no-fs` 或只改表时为 `None`。
/// 在线 PV 几何：块设备上的 LVM2 PV 分区被 device-mapper 持有（占用为 `Used`）但未挂载时，
/// 走在线路径——写表、按分区同步内核视图、再让 PV 吸收新空间。只扩不缩。
///
/// 返回 `None` 表示这不是在线 PV 现场，交回常规判定：未持有的 PV 走离线链，未判定的占用
/// 交给占用闸，别的主机形态维持既有拒绝。
pub(super) fn pv_online(snapshot: &ResizeSnapshot, resize: &ResizeRequest) -> Option<Decision> {
    let partition = snapshot.selected.as_ref()?;
    if partition.content != ContentKind::Lvm2Pv || snapshot.is_partition_node {
        return None;
    }
    // 只处理整盘块设备上的 PV；镜像与挂载形态各走自己的路径。
    if !snapshot.target.kind.is_block_device() || snapshot.online.is_some() {
        return None;
    }
    // 在线 PV 只存在于设备形态；镜像没有分区设备节点。
    let PartitionUsageFacts::Device {
        swap_active,
        occupancy,
        ..
    } = snapshot.partition_usage.as_ref()?
    else {
        return None;
    };
    // 活动 swap 不能走在线 PV；swap 未知同样不能证明可安全处理，交回占用闸拒绝。
    if matches!(swap_active, Probe::Known(true) | Probe::Unknown { .. }) {
        return None;
    }
    // 只有分区设备被明确的 DM-only holder 链持有才是在线；md、mount、swap、
    // 普通 Used 与空闲都走各自的离线/拒绝路径，读不出交给占用闸。
    if !matches!(occupancy, Probe::Known(occupied) if held_by_device_mapper(occupied)) {
        return None;
    }
    Some(pv_online_decide(snapshot, resize, partition))
}

/// 在线 PV 几何的判定：只扩、只吃右侧连续空闲、必须能扩 PV。
pub(super) fn pv_online_decide(
    snapshot: &ResizeSnapshot,
    resize: &ResizeRequest,
    partition: &crate::app::observe::table::PartitionView,
) -> Decision {
    if let Some(refusal) = super::table_admission(snapshot) {
        return Decision::Refuse(refusal);
    }
    if resize.no_fs {
        return Decision::Refuse(Refusal::TableEdit {
            why: "--no-fs cannot resize an LVM2 PV — the PV has to be resized together with the \
                  partition; omit --no-fs"
                .to_owned(),
        });
    }
    if resize.allow_move {
        return Decision::Refuse(Refusal::TableEdit {
            why:
                "--allow-move is not available while the PV is held by active volumes — the online \
                  PV path cannot relocate blocking partitions"
                    .to_owned(),
        });
    }
    if resize.chunk.is_some() {
        return Decision::Refuse(Refusal::TableEdit {
            why:
                "--chunk has no effect while the PV is held by active volumes — the online PV path \
                  does not relocate data"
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
    let number = partition.number;
    let start = partition.first_lba;
    let old_end = partition.last_lba;
    let current = partition.bytes;
    let last_usable = match table.last_usable() {
        Ok(last_usable) => last_usable,
        Err(refusal) => return Decision::Refuse(refusal),
    };
    let free = free_right(&table.used_ranges(), old_end, last_usable);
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
                grow_ceiling: None,
            },
        ) {
            Ok(end) => end,
            Err(refusal) => return Decision::Refuse(refusal),
        },
    };
    if new_end < old_end {
        return Decision::Refuse(Refusal::TableEdit {
            why: "the online PV path can only grow the partition — shrinking a PV held by active \
                  volumes needs the LV/PV shrink chain; deactivate the volume group and use the \
                  offline path"
                .to_owned(),
        });
    }
    if let Some(refusal) = super::resume::filesystem_exceeds_current(snapshot, current) {
        return Decision::Refuse(refusal);
    }
    if new_end == old_end && super::resume::enter_content_resume(snapshot, resize, free == 0) {
        let geometry = FsGeometry {
            number,
            start_lba: start,
            old_bytes: current,
            new_bytes: current,
            sector,
        };
        return super::resume::grow_remaining(snapshot, resize, identity, geometry, "online PV: ");
    }
    if new_end == old_end {
        if resize.size.as_ref() == Some(&SizeSpec::Grow) {
            return Decision::Refuse(Refusal::TableEdit {
                why: "grow would not extend the PV partition — no usable free space to its right; \
                      the online PV path cannot relocate blocking partitions"
                    .to_owned(),
            });
        }
        if let Some(decision) = super::existing_record_blocks_noop(snapshot) {
            return decision;
        }
        return Decision::Unchanged {
            note: format!("partition #{number} is already {current} bytes — nothing to do"),
        };
    }
    if new_end - old_end > free {
        return Decision::Refuse(Refusal::TableEdit {
            why: "grow would not extend the PV partition — no usable free space to its right; the \
                  online PV path cannot relocate blocking partitions"
                .to_owned(),
        });
    }
    let bytes = match span_bytes(start, new_end, sector) {
        Some(bytes) => bytes,
        None => {
            return Decision::Refuse(Refusal::GeometryUnknown {
                why: "the grown partition length overflows the byte range".to_owned(),
            });
        }
    };
    let start_bytes = match lba_bytes(start, sector) {
        Some(bytes) => bytes,
        None => {
            return Decision::Refuse(Refusal::GeometryUnknown {
                why: "the partition start overflows the byte offset".to_owned(),
            });
        }
    };
    let geometry = FsGeometry {
        number,
        start_lba: start,
        old_bytes: current,
        new_bytes: bytes,
        sector,
    };
    let lvm_step = match pv_chain_step(snapshot, resize, true, false, &geometry) {
        Ok(Some(step)) => step,
        Ok(None) => return refuse("the online PV chain produced no step"),
        Err(refusal) => return Decision::Refuse(refusal),
    };
    let mut segments = match table.resized(number, start, new_end, &[]) {
        Ok(segments) => segments,
        Err(why) => return Decision::Refuse(Refusal::TableDamaged { why }),
    };
    super::super::repair::append_protective(&mut segments, protective_mbr);
    let table_step = table_step(table.format(), sector, segments, snapshot.stamp);
    let refresh = Step::new(
        StepKind::RefreshKernelView {
            disk: snapshot.target.path.clone(),
            partition: number,
            start_bytes,
            bytes,
        },
        Vec::new(),
    );
    // 扩容：先写表、再同步内核视图、最后让 PV 吸收新空间。
    let plan = match write_plan(
        snapshot,
        vec![table_step, refresh, lvm_step],
        identity,
        snapshot.stamp,
    ) {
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
            target_bytes: bytes,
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
        filesystem: Some(partition.content),
        grow: true,
    };
    finish(
        snapshot,
        resize,
        plan,
        preview,
        format!(
            "resized LVM2 PV partition #{number} online to LBA {start}..{new_end} (verify with: diskedit layout {})",
            snapshot.target.display
        ),
    )
}

#[cfg(test)]
mod tests {
    use super::proven::ExtentEnd;
    use crate::app::lvm::LvmError;
    use crate::app::observe::resize::LvmFacts;

    fn lvm_facts(allocated_end: Result<u64, LvmError>) -> LvmFacts {
        LvmFacts {
            selection: None,
            allocated_end,
            current: None,
        }
    }

    #[test]
    fn shrinking_a_pv_requires_a_proven_extent_end() {
        // 读不到已分配末端：没有见证可构造，缩 PV 的步骤也就造不出来。
        let unreadable = lvm_facts(Err(LvmError::Failed("pvs did not report".to_owned())));
        assert!(
            ExtentEnd::prove(&unreadable).is_err(),
            "没有末端证明时不得缩 PV"
        );
        // 读到了，但末端越过新长度：拒绝。
        let proven = ExtentEnd::prove(&lvm_facts(Ok(4096))).expect("有证明");
        assert!(proven.fits_within(2048).is_err(), "末端越过新长度必须拒绝");
        // 末端正好落在新长度内：允许。
        let proven = ExtentEnd::prove(&lvm_facts(Ok(4096))).expect("有证明");
        assert!(proven.fits_within(8192).is_ok());
    }
}
