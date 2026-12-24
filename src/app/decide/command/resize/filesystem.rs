//! `resize --fs-only` 与挂载文件系统的判定：只读 FS 快照，不碰表几何。

use super::{finish, refuse};

use diskedit_core::fs::{ContentKind, Program, Support, Verb, catalog};

use crate::app::observe::resize::ResizeSnapshot;
use crate::app::observe::{Command, FilesystemSnapshot, Request, ResizeRequest, SizeSpec};

use super::super::super::plan::step::{Step, StepKind, lba_bytes, span_bytes};
use super::super::super::report_value::ResizePreview;
use super::super::super::{Decision, Refusal};

use super::table::{EndContext, editable, free_right, resolve_end, table_step};
use crate::app::decide::command::filesystem as command_fs;

pub(super) struct FsGeometry {
    pub(super) number: u32,
    pub(super) start_lba: u64,
    pub(super) old_bytes: u64,
    pub(super) new_bytes: u64,
    pub(super) sector: u64,
}

/// 目标分区是 LVM2 PV 时的链条步骤。
///
/// 扩容在表写之后让 PV 吸收新空间（必要时再扩 LV 与其文件系统）；缩容在表写之前
/// 把 PV 元数据缩到新长度，但只在已分配 extent 都落在新长度之内时才允许。
pub(super) fn filesystem_step(
    content: ContentKind,
    no_fs: bool,
    grow: bool,
    shrink: bool,
    geometry: &FsGeometry,
    tools: &[(Program, bool)],
    online_carrier: Option<&crate::app::observe::CarrierStatus>,
) -> Result<Option<Step>, Refusal> {
    if no_fs {
        if shrink {
            return Err(Refusal::TableEdit {
                why: "--no-fs cannot shrink: the filesystem has to be shrunk first, otherwise the \
                      new partition end would cut into filesystem metadata"
                    .to_owned(),
            });
        }
        return Ok(None);
    }
    if !grow && !shrink {
        return Ok(None);
    }
    // swap 没有原地 resize：新尺寸只有按盘上的新分区重建才生效；这里安排表提交后的
    // 换区重建。收缩没有对应能力，按目录里的不支持理由拒绝。
    if content == ContentKind::Swap {
        let verb = if shrink { Verb::Shrink } else { Verb::Grow };
        let profile = catalog::profile(content);
        match profile.support(verb) {
            Support::Tools(_) => {
                let kind = StepKind::RebuildSwap {
                    partition: geometry.number,
                    start_bytes: 0,
                    bytes: geometry.new_bytes,
                };
                for program in kind.required_programs() {
                    if !tools
                        .iter()
                        .any(|(known, available)| *known == program && *available)
                    {
                        return Err(Refusal::ToolMissing { program });
                    }
                }
            }
            Support::Unsupported(why) => {
                return Err(Refusal::ContentUnsupported {
                    what: format!("resize {}", content.as_str()),
                    why: why.to_owned(),
                });
            }
            Support::NotApplicable => {
                return Err(Refusal::ContentUnsupported {
                    what: format!("resize {}", content.as_str()),
                    why: "this content kind carries no filesystem to resize".to_owned(),
                });
            }
        }
        let base =
            lba_bytes(geometry.start_lba, geometry.sector).ok_or_else(|| Refusal::TableEdit {
                why: "the partition start overflows the byte offset".to_owned(),
            })?;
        let region =
            diskedit_core::region::Region::sized(base, geometry.new_bytes).map_err(|_| {
                Refusal::TableEdit {
                    why: "the swap region does not fit the target".to_owned(),
                }
            })?;
        return Ok(Some(Step::new(
            StepKind::RebuildSwap {
                partition: geometry.number,
                start_bytes: base,
                bytes: geometry.new_bytes,
            },
            vec![region],
        )));
    }
    let Some(filesystem) = content.filesystem() else {
        return match content {
            ContentKind::Unknown => Err(Refusal::FilesystemUnknown {
                number: geometry.number,
            }),
            ContentKind::Filesystem(_) => Ok(None),
            ContentKind::Swap
            | ContentKind::Lvm2Pv
            | ContentKind::Luks
            | ContentKind::BitLocker => Err(Refusal::NoFilesystem {
                number: geometry.number,
                what: content.as_str().to_owned(),
            }),
        };
    };
    let verb = if shrink { Verb::Shrink } else { Verb::Grow };
    let profile = catalog::profile(content);
    let kind = if shrink {
        StepKind::ShrinkFilesystem {
            partition: geometry.number,
            filesystem,
            bytes: geometry.new_bytes,
        }
    } else {
        StepKind::GrowFilesystem {
            partition: geometry.number,
            filesystem,
            bytes: geometry.new_bytes,
        }
    };
    match profile.support(verb) {
        Support::Tools(steps) => {
            for step in steps {
                step.validate_size_args(geometry.new_bytes)
                    .map_err(|error| Refusal::GeometryUnknown {
                        why: format!(
                            "the filesystem target size cannot be passed exactly: {error}"
                        ),
                    })?;
            }
            if let Some(carrier) = online_carrier {
                online_filesystem(content, geometry.number, tools, carrier)?;
            } else {
                for program in kind.required_programs() {
                    if !tools
                        .iter()
                        .any(|(known, available)| *known == program && *available)
                    {
                        return Err(Refusal::ToolMissing { program });
                    }
                }
            }
        }
        Support::Unsupported(why) => {
            return Err(Refusal::ContentUnsupported {
                what: format!("resize {}", content.as_str()),
                why: why.to_owned(),
            });
        }
        Support::NotApplicable => {
            return Err(Refusal::ContentUnsupported {
                what: format!("resize {}", content.as_str()),
                why: "this content kind carries no filesystem to resize".to_owned(),
            });
        }
    }
    let bytes = geometry.new_bytes;
    // 扩容时设备要暴露新的（更大的）区间；收缩时仍暴露原区间，工具按显式尺寸收缩。
    let device_len = if shrink { geometry.old_bytes } else { bytes };
    let base =
        lba_bytes(geometry.start_lba, geometry.sector).ok_or_else(|| Refusal::TableEdit {
            why: "the partition start overflows the byte offset".to_owned(),
        })?;
    let region =
        diskedit_core::region::Region::sized(base, device_len).map_err(|_| Refusal::TableEdit {
            why: "the filesystem region does not fit the target".to_owned(),
        })?;
    Ok(Some(Step::new(kind, vec![region])))
}

/// 已挂载分区的几何调整：只吃右侧连续空闲、必须带文件系统步；收缩只对档案
/// 提供在线收缩方式的族开放。
pub(super) fn online(snapshot: &ResizeSnapshot, resize: &ResizeRequest) -> Decision {
    if let Some(refusal) = super::table_admission(snapshot) {
        return Decision::Refuse(refusal);
    }
    let Some(online) = &snapshot.online else {
        return refuse("resize reached the online path without mount facts");
    };
    if resize.no_fs {
        return Decision::Refuse(Refusal::TableEdit {
            why:
                "--no-fs is not available online — the online path always includes the filesystem \
                  step; unmount the partition to skip it"
                    .to_owned(),
        });
    }
    if resize.allow_move {
        return Decision::Refuse(Refusal::TableEdit {
            why: "--allow-move is not available online — the online path cannot relocate blocking \
                  partitions"
                .to_owned(),
        });
    }
    if resize.chunk.is_some() {
        return Decision::Refuse(Refusal::TableEdit {
            why: "--chunk has no effect online — the online path does not relocate data".to_owned(),
        });
    }
    if resize.grow_lv || resize.lv.is_some() {
        return Decision::Refuse(Refusal::TableEdit {
            why: "--grow-lv/--lv is not available online — resizing a mounted PV needs the online \
                  PV geometry path, which this build does not provide"
                .to_owned(),
        });
    }
    let Some(partition) = &snapshot.selected else {
        return Decision::Refuse(Refusal::PartitionMissing {
            number: online.partition,
        });
    };
    if partition.number != online.partition {
        return Decision::Refuse(Refusal::FactUnknown {
            what: "the mounted partition does not match the selected partition".to_owned(),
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
        return super::resume::grow_remaining(snapshot, resize, identity, geometry, "online: ");
    }
    let shrink = new_end < old_end;
    if new_end == old_end {
        if resize.size.as_ref() == Some(&SizeSpec::Grow) {
            return Decision::Refuse(Refusal::TableEdit {
                why:
                    "grow would not extend the partition — no usable free space to its right; the \
                      online path cannot relocate blocking partitions (unmount to grow offline, or \
                      fill the filesystem with `resize <mountpoint> --fs-only`)"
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
    if !shrink && new_end - old_end > free {
        return Decision::Refuse(Refusal::TableEdit {
            why: "grow would not extend the partition — no usable free space to its right; the \
                  online path cannot relocate blocking partitions (unmount to grow offline, or \
                  fill the filesystem with `resize <mountpoint> --fs-only`)"
                .to_owned(),
        });
    }
    let filesystem = if shrink {
        // 在线收缩的族与程序由档案给出；档案没有在线收缩方式的内容仍拒绝。
        let Some(step) = catalog::online_shrink(partition.content) else {
            return Decision::Refuse(Refusal::OnlineShrink {
                why: format!(
                    "{} cannot shrink while mounted; unmount it and shrink through the offline \
                     path where supported",
                    partition.content.as_str()
                ),
            });
        };
        let Some(filesystem) = partition.content.filesystem() else {
            return Decision::Refuse(Refusal::NoFilesystem {
                number,
                what: partition.content.as_str().to_owned(),
            });
        };
        let program = step.program;
        if !snapshot
            .tools
            .iter()
            .any(|(known, ok)| *known == program && *ok)
        {
            return Decision::Refuse(Refusal::ToolMissing { program });
        }
        filesystem
    } else {
        match online_filesystem(
            partition.content,
            number,
            &snapshot.tools,
            &snapshot.carrier,
        ) {
            Ok(filesystem) => filesystem,
            Err(refusal) => return Decision::Refuse(refusal),
        }
    };
    let bytes = span_bytes(start, new_end, sector).ok_or_else(|| Refusal::GeometryUnknown {
        why: "the grown partition length overflows the byte range".to_owned(),
    });
    let bytes = match bytes {
        Ok(bytes) => bytes,
        Err(refusal) => return Decision::Refuse(refusal),
    };
    let size_step = if shrink {
        catalog::online_shrink(partition.content)
    } else {
        catalog::online_grow(partition.content).step()
    };
    if let Some(step) = size_step
        && let Err(error) = step.validate_size_args(bytes)
    {
        return Decision::Refuse(Refusal::GeometryUnknown {
            why: format!("the filesystem target size cannot be passed exactly: {error}"),
        });
    }
    let start_bytes = lba_bytes(start, sector).ok_or_else(|| Refusal::GeometryUnknown {
        why: "the partition start overflows the byte offset".to_owned(),
    });
    let start_bytes = match start_bytes {
        Ok(value) => value,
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
            disk: online.disk.clone(),
            partition: number,
            start_bytes,
            bytes,
        },
        Vec::new(),
    );
    // 收缩工具启动前内核仍是旧分区长度；只有 grow 的内容步骤排在 BLKPG 之后，
    // 其授权区间才使用新长度。
    let device_len = if shrink { current } else { bytes };
    let fs_region = match super::super::super::region_of_span(start_bytes, device_len) {
        Ok(region) => region,
        Err(refusal) => return Decision::Refuse(refusal),
    };
    let filesystem_step = if shrink {
        Step::new(
            StepKind::ShrinkFilesystemOnline {
                mount_point: online.mount_point.clone(),
                device: online.device.clone(),
                disk: online.disk.clone(),
                partition: number,
                filesystem,
                bytes,
            },
            vec![fs_region],
        )
    } else {
        Step::new(
            StepKind::GrowFilesystemOnline {
                mount_point: online.mount_point.clone(),
                device: online.device.clone(),
                disk: online.disk.clone(),
                partition: number,
                filesystem,
                bytes,
            },
            vec![fs_region],
        )
    };
    // 收缩必须先缩文件系统，再写表与内核视图；扩容次序相反。
    let steps = if shrink {
        vec![filesystem_step, table_step, refresh]
    } else {
        vec![table_step, refresh, filesystem_step]
    };
    let plan = match super::write_plan(snapshot, steps, identity, snapshot.stamp) {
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
        grow: !shrink,
    };
    finish(
        snapshot,
        resize,
        plan,
        preview,
        format!(
            "resized partition #{number} online to LBA {start}..{new_end} (verify with: diskedit layout {})",
            snapshot.target.display
        ),
    )
}

/// 在线扩容可用的文件系统族与工具；本地工具缺失时只有已校验的 VM 载体加宿主
/// 独立回读探针可以放行，否则如实拒绝。
pub(super) fn online_filesystem(
    content: ContentKind,
    number: u32,
    tools: &[(Program, bool)],
    carrier: &crate::app::observe::CarrierStatus,
) -> Result<diskedit_core::fs::FsKind, Refusal> {
    use diskedit_core::fs::OnlineGrow;
    let Some(filesystem) = content.filesystem() else {
        return Err(match content {
            ContentKind::Unknown => Refusal::FilesystemUnknown { number },
            ContentKind::Filesystem(_) => Refusal::ContentUnsupported {
                what: format!("resize {}", content.as_str()),
                why: "this filesystem carries no grow step".to_owned(),
            },
            ContentKind::Swap
            | ContentKind::Lvm2Pv
            | ContentKind::Luks
            | ContentKind::BitLocker => Refusal::NoFilesystem {
                number,
                what: content.as_str().to_owned(),
            },
        });
    };
    match catalog::online_grow(content) {
        OnlineGrow::Device(_) | OnlineGrow::MountPoint(_) => {
            if let Some(refusal) = super::super::super::plan::step::online_grow_host_refusal(
                filesystem, tools, carrier,
            ) {
                return Err(refusal);
            }
            Ok(filesystem)
        }
        OnlineGrow::Unsupported(why) => Err(Refusal::ContentUnsupported {
            what: format!("resize {} online", content.as_str()),
            why: why.to_owned(),
        }),
    }
}

pub fn decide_filesystem(snapshot: &FilesystemSnapshot, request: &Request) -> Decision {
    let Command::Resize(resize) = request.command() else {
        return refuse("resize --fs-only reached with a different command");
    };
    if resize.no_fs {
        return Decision::Refuse(Refusal::TableEdit {
            why: "--fs-only and --no-fs are mutually exclusive".to_owned(),
        });
    }
    if resize.dry_run {
        return Decision::Refuse(Refusal::TableEdit {
            why: "`resize --fs-only` does not accept --dry-run".to_owned(),
        });
    }
    if resize.partition.is_some() {
        fs_offline(snapshot)
    } else {
        filesystem_online(snapshot, resize.size.as_ref())
    }
}

/// 离线形态只扩容：文件系统末尾之前的分区空间此刻已经属于分区，工具把文件系统
/// 长满即可。
pub(super) fn fs_offline(snapshot: &FilesystemSnapshot) -> Decision {
    if let Some(refusal) = command_fs::admission(snapshot, "resize") {
        return Decision::Refuse(refusal);
    }
    let partition = match command_fs::selected(snapshot) {
        Ok(partition) => partition,
        Err(refusal) => return Decision::Refuse(refusal),
    };
    let fingerprint = match command_fs::identity(snapshot) {
        Ok(identity) => identity,
        Err(refusal) => return Decision::Refuse(refusal),
    };
    let identity = match super::super::super::write_identity(fingerprint) {
        Ok(identity) => identity,
        Err(refusal) => return Decision::Refuse(refusal),
    };
    let content = partition.content;
    match content {
        ContentKind::Unknown => {
            return Decision::Refuse(Refusal::FilesystemUnknown {
                number: partition.number,
            });
        }
        ContentKind::Swap => {
            return Decision::Refuse(Refusal::ContentUnsupported {
                what: "resize --fs-only swap".to_owned(),
                why: "a swap area has no in-place resize; rebuild it at the target size".to_owned(),
            });
        }
        ContentKind::Lvm2Pv => {
            return Decision::Refuse(Refusal::NoFilesystem {
                number: partition.number,
                what: "an LVM physical volume".to_owned(),
            });
        }
        ContentKind::Filesystem(_) => {}
        ContentKind::Luks | ContentKind::BitLocker => {
            return Decision::Refuse(Refusal::NoFilesystem {
                number: partition.number,
                what: content.as_str().to_owned(),
            });
        }
    }
    match catalog::profile(content).support(Verb::Grow) {
        Support::Tools(_) => {}
        Support::Unsupported(why) => {
            return Decision::Refuse(Refusal::ContentUnsupported {
                what: format!("resize --fs-only {}", content.as_str()),
                why: why.to_owned(),
            });
        }
        Support::NotApplicable => {
            return Decision::Refuse(Refusal::ContentUnsupported {
                what: format!("resize --fs-only {}", content.as_str()),
                why: "this content kind carries no filesystem to resize".to_owned(),
            });
        }
    }
    let Some(filesystem) = content.filesystem() else {
        return Decision::Refuse(Refusal::ContentUnsupported {
            what: format!("resize --fs-only {}", content.as_str()),
            why: "this content kind carries no filesystem to resize".to_owned(),
        });
    };
    if let Some((program, _)) = snapshot.tools.iter().find(|(_, available)| !available) {
        return Decision::Refuse(Refusal::ToolMissing { program: *program });
    }
    let region = match command_fs::region(partition) {
        Ok(region) => region,
        Err(refusal) => return Decision::Refuse(refusal),
    };
    let step = Step::new(
        StepKind::GrowFilesystem {
            partition: partition.number,
            filesystem,
            bytes: partition.bytes,
        },
        vec![region],
    );
    command_fs::finish(
        snapshot,
        command_fs::write_plan(snapshot, vec![step], identity, snapshot.stamp),
        format!(
            "resized the filesystem on partition #{} (verify with: diskedit layout {})",
            partition.number, snapshot.target.display
        ),
    )
}

/// 挂载点形态：在用户已有的挂载上把文件系统撑满所在分区。
///
/// 不写分区表、不卸载挂载。尺寸只允许省略或等于分区容量：大于容量要先改表，
/// 小于容量是收缩，两者都在任何写盘之前拒绝。
pub(super) fn filesystem_online(
    snapshot: &FilesystemSnapshot,
    requested: Option<&SizeSpec>,
) -> Decision {
    use crate::platform::MountFacts;

    let requested = match requested {
        None => None,
        Some(SizeSpec::Absolute(bytes)) => Some(*bytes),
        Some(_) => {
            return refuse("the mountpoint form takes an absolute BYTES value or none");
        }
    };
    let Some(MountFacts::Mounted(mounted)) = snapshot.mount.clone() else {
        return Decision::Refuse(Refusal::FactUnknown {
            what: "the mount point did not resolve to a mounted partition".to_owned(),
        });
    };
    let mount_point = mounted.mount_point().to_path_buf();
    let device = mounted.device().to_path_buf();
    let disk = mounted.disk().to_path_buf();
    let number = mounted.partition();
    let Some(selected) = snapshot
        .selected
        .as_ref()
        .filter(|facts| facts.number == number)
    else {
        return Decision::Refuse(Refusal::PartitionMissing { number });
    };
    if let Some(requested) = requested {
        if requested > selected.bytes {
            return Decision::Refuse(Refusal::CapacityInsufficient {
                needed: requested,
                available: selected.bytes,
            });
        }
        if requested < selected.bytes {
            return Decision::Refuse(Refusal::OnlineShrink {
                why: "this form grows the filesystem to fill its partition and never changes the \
                      partition table"
                    .to_owned(),
            });
        }
    }
    let content = selected.content;
    let filesystem = match online_filesystem(content, number, &snapshot.tools, &snapshot.carrier) {
        Ok(filesystem) => filesystem,
        Err(refusal) => return Decision::Refuse(refusal),
    };
    if let Some(step) = catalog::online_grow(content).step()
        && let Err(error) = step.validate_size_args(selected.bytes)
    {
        return Decision::Refuse(Refusal::GeometryUnknown {
            why: format!("the filesystem target size cannot be passed exactly: {error}"),
        });
    }
    let kind = StepKind::GrowFilesystemOnline {
        mount_point: mount_point.clone(),
        device: device.clone(),
        disk: disk.clone(),
        partition: number,
        filesystem,
        bytes: selected.bytes,
    };
    for program in super::super::super::plan::step::host_required_programs(
        &kind,
        &snapshot.tools,
        &snapshot.carrier,
    ) {
        if !snapshot
            .tools
            .iter()
            .any(|(known, available)| *known == program && *available)
        {
            return Decision::Refuse(Refusal::ToolMissing { program });
        }
    }
    let Ok(fingerprint) = command_fs::identity(snapshot) else {
        return Decision::Refuse(Refusal::IdentityUnprovable {
            why: "the target gives no comparable identity".to_owned(),
        });
    };
    let identity = match super::super::super::write_identity(fingerprint) {
        Ok(identity) => identity,
        Err(refusal) => return Decision::Refuse(refusal),
    };
    let region = match command_fs::region(selected) {
        Ok(region) => region,
        Err(refusal) => return Decision::Refuse(refusal),
    };
    let step = Step::new(kind, vec![region]);
    command_fs::finish(
        snapshot,
        command_fs::write_plan(snapshot, vec![step], identity, snapshot.stamp),
        format!("resized the filesystem on partition #{number} through its mounted volume"),
    )
}

#[cfg(test)]
mod tests {
    use diskedit_core::fs::ProgramKind;

    use super::*;
    use crate::app::observe::records::RecordState;
    use crate::app::observe::table::{MbrView, PartitionView, TableView};
    use crate::app::observe::{
        PartitionFacts, PartitionSelector, PriorState, TargetFacts, TargetSpec,
    };
    use crate::platform::{Occupancy, TargetKind};
    use diskedit_core::fingerprint::Fingerprint;
    use diskedit_core::fs::{ContentKind, FsKind};

    fn ext_grow_tools(resize_available: bool) -> Vec<(Program, bool)> {
        vec![
            (Program::from_kind(ProgramKind::E2fsck), true),
            (Program::from_kind(ProgramKind::Resize2fs), resize_available),
            (Program::from_kind(ProgramKind::Dumpe2fs), true),
        ]
    }

    fn snapshot(content: ContentKind, tools: Vec<(Program, bool)>) -> FilesystemSnapshot {
        let partition = PartitionFacts {
            number: 1,
            base_bytes: 2048 * 512,
            bytes: 4096,
            content,
        };
        let view = TableView::Mbr(MbrView {
            sector_size: 512,
            partitions: vec![PartitionView {
                number: 1,
                first_lba: 2048,
                last_lba: 2055,
                type_text: "83".to_owned(),
                name: String::new(),
                base_bytes: 2048 * 512,
                bytes: 4096,
                content,
            }],
            damage: None,
            stamp_regions: Vec::new(),
        });
        FilesystemSnapshot {
            target: TargetFacts {
                display: "disk.img".to_owned(),
                path: "disk.img".into(),
                bytes: 1 << 20,
                kind: TargetKind::File,
                geometry: crate::app::observe::GeometryContext::fixed(
                    512,
                    crate::app::observe::SectorSource::ImageDefault,
                )
                .expect("测试扇区应合法"),
                identity: Some(Fingerprint::strong([0x11; 32])),
                is_partition_node: Some(false),
            },
            view,
            record: RecordState {
                directory: None,
                directory_exists: false,
                file: None,
                bytes: None,
                unavailable: None,
            },
            occupancy: Occupancy::Idle,
            prior: PriorState::Absent,
            is_partition_node: false,
            selector: Some(PartitionSelector::Number(1)),
            selected: Some(partition),
            tools,
            partition_usage: None,
            mount: None,
            stamp: [0; 32],
            carrier: crate::app::observe::CarrierStatus::Absent,
        }
    }

    fn request(partition: Option<PartitionSelector>, no_fs: bool) -> Request {
        request_with_dry_run(partition, no_fs, false)
    }

    fn request_with_dry_run(
        partition: Option<PartitionSelector>,
        no_fs: bool,
        dry_run: bool,
    ) -> Request {
        Request::new(
            TargetSpec::new("disk.img", partition),
            Command::Resize(ResizeRequest {
                partition,
                size: None,
                end: None,
                grow_to_end: true,
                align: None,
                allow_move: false,
                chunk: None,
                grow_lv: false,
                lv: None,
                no_fs,
                fs_only: true,
                dry_run,
            }),
        )
    }

    #[test]
    fn fs_only_with_no_fs_is_refused_as_mutually_exclusive() {
        let snapshot = snapshot(ContentKind::Filesystem(FsKind::Ext), Vec::new());
        let decision = decide_filesystem(
            &snapshot,
            &request(Some(PartitionSelector::Number(1)), true),
        );
        let Decision::Refuse(Refusal::TableEdit { why }) = decision else {
            panic!("--fs-only 与 --no-fs 必须互斥");
        };
        assert!(why.contains("mutually exclusive"), "{why}");
    }

    #[test]
    fn an_unknown_content_is_refused_before_planning() {
        let snapshot = snapshot(ContentKind::Unknown, Vec::new());
        assert!(matches!(
            decide_filesystem(
                &snapshot,
                &request(Some(PartitionSelector::Number(1)), false)
            ),
            Decision::Refuse(Refusal::FilesystemUnknown { number: 1 })
        ));
    }

    #[test]
    fn a_swap_area_has_no_in_place_resize() {
        let snapshot = snapshot(ContentKind::Swap, Vec::new());
        assert!(matches!(
            decide_filesystem(
                &snapshot,
                &request(Some(PartitionSelector::Number(1)), false)
            ),
            Decision::Refuse(Refusal::ContentUnsupported { .. })
        ));
    }

    #[test]
    fn a_missing_grow_tool_is_refused_before_any_region_work() {
        let snapshot = snapshot(ContentKind::Filesystem(FsKind::Ext), ext_grow_tools(false));
        assert!(matches!(
            decide_filesystem(
                &snapshot,
                &request(Some(PartitionSelector::Number(1)), false)
            ),
            Decision::Refuse(Refusal::ToolMissing { program })
                if program == Program::from_kind(ProgramKind::Resize2fs)
        ));
    }

    #[test]
    fn a_supported_filesystem_with_its_tool_plans_a_grow() {
        let snapshot = snapshot(ContentKind::Filesystem(FsKind::Ext), ext_grow_tools(true));
        let Decision::Execute { plan, .. } = decide_filesystem(
            &snapshot,
            &request(Some(PartitionSelector::Number(1)), false),
        ) else {
            panic!("可增长的文件系统应给出执行计划");
        };
        assert!(matches!(
            plan.steps()[0].kind,
            StepKind::GrowFilesystem { partition: 1, .. }
        ));
    }

    #[test]
    fn mountpoint_form_obeys_the_online_grow_capability_table_at_plan_time() {
        use crate::app::observe::{Command, Request, TargetSpec};
        use crate::platform::{MountFacts, MountedFacts};

        let mut snapshot = snapshot(ContentKind::Filesystem(FsKind::F2fs), Vec::new());
        snapshot.mount = Some(MountFacts::Mounted(MountedFacts::new(
            std::path::PathBuf::from("/mnt"),
            std::path::PathBuf::from("/dev/sda1"),
            std::path::PathBuf::from("/dev/sda"),
            1,
        )));
        let request = Request::new(
            TargetSpec::new("/mnt", None),
            Command::Resize(ResizeRequest {
                partition: None,
                size: None,
                end: None,
                grow_to_end: false,
                align: None,
                allow_move: false,
                chunk: None,
                grow_lv: false,
                lv: None,
                no_fs: false,
                fs_only: false,
                dry_run: false,
            }),
        );
        let decision = decide_filesystem(&snapshot, &request);
        assert!(
            matches!(
                &decision,
                Decision::Refuse(Refusal::ContentUnsupported { why, .. })
                    if why.contains("online")
            ),
            "档案没有在线扩容方式的族必须在计划期拒绝：{decision:?}"
        );
    }

    #[test]
    fn mountpoint_online_grow_uses_the_carrier_only_with_host_readback() {
        use crate::app::observe::{CarrierStatus, Command, Request, TargetSpec};
        use crate::platform::{MountFacts, MountedFacts};

        let mounted = |snapshot: &mut FilesystemSnapshot, carrier, tools| {
            snapshot.target.bytes = 8 << 20;
            snapshot.tools = tools;
            snapshot.carrier = carrier;
            snapshot.mount = Some(MountFacts::Mounted(MountedFacts::new(
                std::path::PathBuf::from("/mnt"),
                std::path::PathBuf::from("/dev/sda1"),
                std::path::PathBuf::from("/dev/sda"),
                1,
            )));
        };
        let request = Request::new(
            TargetSpec::new("/mnt", None),
            Command::Resize(ResizeRequest {
                partition: None,
                size: None,
                end: None,
                grow_to_end: true,
                align: None,
                allow_move: false,
                chunk: None,
                grow_lv: false,
                lv: None,
                no_fs: false,
                fs_only: false,
                dry_run: false,
            }),
        );

        let mut state = snapshot(ContentKind::Filesystem(FsKind::Ext), Vec::new());
        mounted(&mut state, CarrierStatus::Available, ext_grow_tools(false));
        let Decision::Execute { plan, .. } = decide_filesystem(&state, &request) else {
            panic!("挂载点形态下载体已校验且宿主可回读时应允许在线扩容");
        };
        assert!(matches!(
            plan.steps()[0].kind,
            StepKind::GrowFilesystemOnline { .. }
        ));

        let mut missing_readback = ext_grow_tools(false);
        missing_readback
            .retain(|(program, _)| *program != Program::from_kind(ProgramKind::Dumpe2fs));
        let mut state = snapshot(ContentKind::Filesystem(FsKind::Ext), Vec::new());
        mounted(&mut state, CarrierStatus::Available, missing_readback);
        assert!(matches!(
            decide_filesystem(&state, &request),
            Decision::Refuse(Refusal::ToolMissing { program })
                if program == Program::from_kind(ProgramKind::Dumpe2fs)
        ));

        let mut state = snapshot(ContentKind::Filesystem(FsKind::Ext), Vec::new());
        mounted(&mut state, CarrierStatus::Absent, ext_grow_tools(false));
        assert!(matches!(
            decide_filesystem(&state, &request),
            Decision::Refuse(Refusal::ToolMissing { program })
                if program == Program::from_kind(ProgramKind::Resize2fs)
        ));
    }

    #[test]
    fn fs_only_rejects_dry_run_instead_of_planning_execution() {
        let snapshot = snapshot(ContentKind::Filesystem(FsKind::Ext), ext_grow_tools(true));
        let decision = decide_filesystem(
            &snapshot,
            &request_with_dry_run(Some(PartitionSelector::Number(1)), false, true),
        );
        let Decision::Refuse(Refusal::TableEdit { why }) = decision else {
            panic!("--fs-only --dry-run 必须拒绝而不是产出执行计划");
        };
        assert!(
            why.contains("`resize --fs-only` does not accept --dry-run"),
            "{why}"
        );

        let Decision::Execute { .. } = decide_filesystem(
            &snapshot,
            &request_with_dry_run(Some(PartitionSelector::Number(1)), false, false),
        ) else {
            panic!("非 dry-run 的 fs-only 计划应保持原有执行行为");
        };
    }

    fn prior_cursor_record(target: Fingerprint, disk_bytes: u64) -> (PriorState, Vec<u8>) {
        let spec = diskedit_core::record::RelocationSpec {
            resumable: true,
            source_lba: 2048,
            sectors: 1024,
            dest_lba: 8192,
            chunk: 64 * 512,
            sector_size: 512,
            disk_len: disk_bytes,
        };
        let frames = vec![
            diskedit_core::record::Frame {
                seq: 0,
                kind: diskedit_core::record::FrameKind::Intent,
                completed: false,
                irreversible: false,
                intent: spec.encode(),
                regions: Vec::new(),
            },
            diskedit_core::record::Frame {
                seq: 1,
                kind: diskedit_core::record::FrameKind::Progress,
                completed: true,
                irreversible: true,
                intent: diskedit_core::record::encode_relocation_cursor(16, [0xAB; 16]),
                regions: Vec::new(),
            },
        ];
        let bytes = diskedit_core::record::encode(
            &diskedit_core::record::RecordBody {
                target,
                length_generation: diskedit_core::record::length_generation(disk_bytes),
                plan_digest: [0x77; 32],
            },
            &frames,
        )
        .expect("cursor relocation record encodes");
        (
            PriorState::Present(crate::app::observe::PriorRecord {
                target,
                plan_digest: [0x77; 32],
                pending: true,
                intent: Some(spec.encode()),
                table_preimage: false,
                create_intent: false,
                relocation_chunk: Some(64 * 512),
            }),
            bytes,
        )
    }

    #[test]
    fn fs_only_unknown_content_keeps_cursor_relocation_record_resume_guidance() {
        let mut state = snapshot(ContentKind::Unknown, Vec::new());
        let (prior, bytes) = prior_cursor_record(
            state.target.identity.expect("target identity"),
            state.target.bytes,
        );
        state.prior = prior;
        state.record.bytes = Some(bytes);
        state.record.file = Some(std::path::PathBuf::from("/state/test-prior/record"));

        let decision = super::super::decide_filesystem(
            &state,
            &request(Some(PartitionSelector::Number(1)), false),
        );
        let Decision::Refuse(refusal) = decision else {
            panic!("unknown content must still refuse: {decision:?}");
        };
        let text = refusal.describe();
        let next = refusal.next_step();
        assert!(text.contains("not identified"), "{text}");
        assert!(
            text.contains("unfinished recovery record")
                && text.contains("/state/test-prior/record"),
            "early refusal must not hide the pending cursor record on disk: {text}"
        );
        assert!(
            next.contains("rerun the same command") || text.contains("rerun the same command"),
            "cursor-resumable record must guide rerunning the original command: {text} | {next}"
        );
        assert_eq!(
            crate::app::report::exit::exit_of_refusal(&refusal),
            crate::app::report::exit::REFUSED
        );
    }

    #[test]
    fn fs_only_unknown_content_keeps_non_cursor_pending_record_context() {
        let mut state = snapshot(ContentKind::Unknown, Vec::new());
        let identity = state.target.identity.expect("target identity");
        state.prior = PriorState::Present(crate::app::observe::PriorRecord {
            target: identity,
            plan_digest: [0x66; 32],
            pending: true,
            intent: Some(b"other-unfinished-work".to_vec()),
            table_preimage: false,
            create_intent: false,
            relocation_chunk: None,
        });
        state.record.bytes = None;
        state.record.file = Some(std::path::PathBuf::from("/state/other-prior/record"));

        let decision = super::super::decide_filesystem(
            &state,
            &request(Some(PartitionSelector::Number(1)), false),
        );
        let Decision::Refuse(refusal) = decision else {
            panic!("unknown content must still refuse: {decision:?}");
        };
        let text = refusal.describe();
        let next = refusal.next_step();
        assert!(text.contains("not identified"), "{text}");
        assert!(
            text.contains("unfinished recovery record")
                && text.contains("/state/other-prior/record"),
            "non-cursor pending record must not be hidden either: {text}"
        );
        assert!(
            next.contains("diskedit records show") || text.contains("diskedit records show"),
            "non-cursor record must point at records show: {text} | {next}"
        );
        assert_eq!(
            crate::app::report::exit::exit_of_refusal(&refusal),
            crate::app::report::exit::REFUSED
        );
    }

    #[test]
    fn mkfs_missing_tool_keeps_cursor_record_context_and_primary_exit_code() {
        let mut state = snapshot(ContentKind::Filesystem(FsKind::Ext), Vec::new());
        let (prior, bytes) = prior_cursor_record(
            state.target.identity.expect("target identity"),
            state.target.bytes,
        );
        state.prior = prior;
        state.record.bytes = Some(bytes);
        state.record.file = Some(std::path::PathBuf::from("/state/test-prior/record"));
        let mkfs_request = Request::new(
            TargetSpec::new("disk.img", Some(PartitionSelector::Number(1))),
            Command::Mkfs {
                partition: Some(PartitionSelector::Number(1)),
                filesystem: diskedit_core::fs::MkfsKind::Ext4,
                label: None,
            },
        );

        let decision = crate::app::decide::command::mkfs::decide(&state, &mkfs_request);
        let Decision::Refuse(refusal) = decision else {
            panic!("missing tool must still refuse: {decision:?}");
        };
        let text = refusal.describe();
        assert!(text.contains("not available"), "{text}");
        assert!(
            text.contains("unfinished recovery record")
                && text.contains("/state/test-prior/record"),
            "mkfs early refusal must also surface the pending record: {text}"
        );
        let primary_exit = crate::app::report::exit::exit_of_refusal(&Refusal::ToolMissing {
            program: Program::from_kind(ProgramKind::Mke2fs),
        });
        assert_eq!(
            crate::app::report::exit::exit_of_refusal(&refusal),
            primary_exit,
            "wrapper refusal must preserve the primary refusal exit code"
        );
    }
}
