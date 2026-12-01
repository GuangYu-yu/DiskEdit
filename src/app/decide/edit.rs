//! `add` / `delete` / `set` 的判定：把请求落成一份整表写入计划。
//!
//! 三条命令共用同一条路径：先确认目标空闲且表可编辑，再在纯核里算出新表字节，
//! 最后把"写哪几段、写前摘要是什么"交给执行层。判定层不碰句柄，也不决定写。
//!
//! `set label` 与 `set uuid` 改的是分区内部的内容属性，判定层只做能力与参数校验，
//! 落成一条内容属性步骤交给文件系统执行路径；任何越界或形态不符都在写盘之前拒绝。

use diskedit_core::fs::{
    ContentKind, FsKind, LabelReadback, Support, catalog, label_problem, uuid_support,
};
use diskedit_core::table::Guid;
use diskedit_core::table::create::Segment;
use diskedit_core::table::edit::{
    self, BASIC_DATA_TYPE_GUID, EditError, GptFlag, GptTable, LINUX_FS_TYPE_GUID, LINUX_MBR_TYPE,
    MbrFlag,
};
use diskedit_core::table::gpt::entries::PartitionEntry;

use crate::app::observe::edit::{EditSnapshot, TableFacts};
use crate::app::observe::table::TableView;
use crate::app::observe::{
    Alignment, Command, ContentProperty, PartitionSelector, Request, SetKey, SetRequest, StartSpec,
    TableFormat, TypeSelector,
};

use super::plan::PartitionGeometry;
use super::report::{AddPreview, Report};
use super::step::{
    Displacement, PropertyValue, Step, StepKind, TableSegment, lba_bytes, sectors_ceil,
    sectors_floor, span_bytes, span_sectors,
};
use super::{
    DEFAULT_CHUNK, Decision, MIB, OccupancyScope, OccupancySnapshot, PartitionUsage, Plan, Refusal,
    repair,
};

/// 判定 `move`：保持长度，把分区内容与条目平移到新起点。
pub fn move_partition(snapshot: &EditSnapshot, request: &Request) -> Decision {
    let Command::Move(moved) = request.command() else {
        return refuse_edit("move reached with a different command");
    };
    if let Some(refusal) = precheck(snapshot, "move") {
        return Decision::Refuse(refusal);
    }
    let Some(fingerprint) = snapshot.target.identity else {
        return Decision::Refuse(Refusal::IdentityUnprovable {
            why: "the target gives no comparable identity".to_owned(),
        });
    };
    let identity = match super::write_identity(fingerprint) {
        Ok(identity) => identity,
        Err(refusal) => return Decision::Refuse(refusal),
    };
    let Some(TableFacts::Gpt {
        header,
        entries,
        sector_size,
        total_bytes,
        state,
        pmbr,
        lba0,
    }) = &snapshot.facts
    else {
        return Decision::Refuse(Refusal::GptRequired {
            what: "`move` needs a GPT partition table".to_owned(),
        });
    };
    let mut table = GptTable {
        header: header.clone(),
        entries: entries.clone(),
        sector_size: *sector_size,
        total_bytes: *total_bytes,
    };
    let repaired = match repair::adopt(&mut table, *state, *pmbr, lba0) {
        Ok(repaired) => repaired,
        Err(refusal) => return Decision::Refuse(refusal),
    };
    let Some(number) = resolve_gpt(&table, moved.partition) else {
        return refuse_edit("there is no partition to point `:last` at");
    };
    let index = match table.live_index(number) {
        Ok(index) => index,
        Err(error) => return refuse_edit(&error.to_string()),
    };
    let entry = table.entries[index];
    let old_start = entry.starting_lba;
    let len = match span_sectors(old_start, entry.ending_lba) {
        Some(len) => len,
        None => return refuse_edit("the partition's LBA range is inverted"),
    };
    let new_start = match start_lba(&table, moved.start, moved.align, old_start, Some(len)) {
        Ok(start) => start,
        Err(refusal) => return Decision::Refuse(refusal),
    };
    if new_start == old_start {
        return Decision::Unchanged {
            note: format!(
                "partition #{number} already starts at LBA {new_start} — nothing to move"
            ),
        };
    }
    let Some(new_end) = new_start.checked_add(len - 1) else {
        return refuse_edit("the move target overflows the LBA range");
    };
    if let Err(refusal) = place_range(&table, index, new_start, new_end, true) {
        return Decision::Refuse(refusal);
    }
    let Some(displacement) = Displacement::between(old_start, new_start) else {
        return refuse_edit("the move displacement exceeds the addressable range");
    };
    let chunk = moved.chunk.unwrap_or(DEFAULT_CHUNK);
    let mut updated = table.entries.clone();
    updated[index].starting_lba = new_start;
    updated[index].ending_lba = new_end;
    let mut segments = match table.segments(&updated) {
        Ok(segments) => segments,
        Err(error) => {
            return Decision::Refuse(Refusal::TableDamaged {
                why: error.to_string(),
            });
        }
    };
    repair::append_protective(&mut segments, repaired.protective_mbr);
    // 平移后 NTFS 的 HiddenSectors 必须跟着改；内容类型取自本次观察，读不出
    // 内容（未识别）时不改，保持与原分区一致的保守行为。
    let ntfs = snapshot
        .view
        .find(number)
        .is_some_and(|partition| partition.content == ContentKind::Filesystem(FsKind::Ntfs));
    let data_region = match region_of(new_start, new_end, *sector_size) {
        Ok(range) => range,
        Err(refusal) => return Decision::Refuse(refusal),
    };
    let data = Step::new(
        StepKind::MovePartition {
            partition: number,
            source_lba: old_start,
            offset_sectors: displacement.sectors(),
            chunk,
            ntfs_hidden: ntfs,
        },
        vec![data_region],
    );
    let table_step = table_step(TableFormat::Gpt, *sector_size, segments, snapshot.stamp);
    let plan = Plan::write(vec![data, table_step], identity).map(|plan| {
        plan.with_geometry(vec![PartitionGeometry {
            number,
            start_lba: old_start,
            sectors: len,
        }])
    });
    finish(
        snapshot,
        plan,
        format!(
            "moved partition #{number} to LBA {new_start} (verify with: diskedit layout {})",
            snapshot.target.display
        ),
    )
}

/// 判定 `copy`：把源分区内容与条目复制到新起点，源保持不变。
pub fn copy_partition(snapshot: &EditSnapshot, request: &Request) -> Decision {
    let Command::Copy(copied) = request.command() else {
        return refuse_edit("copy reached with a different command");
    };
    if let Some(refusal) = precheck(snapshot, "copy") {
        return Decision::Refuse(refusal);
    }
    let Some(fingerprint) = snapshot.target.identity else {
        return Decision::Refuse(Refusal::IdentityUnprovable {
            why: "the target gives no comparable identity".to_owned(),
        });
    };
    let identity = match super::write_identity(fingerprint) {
        Ok(identity) => identity,
        Err(refusal) => return Decision::Refuse(refusal),
    };
    let Some(TableFacts::Gpt {
        header,
        entries,
        sector_size,
        total_bytes,
        state,
        pmbr,
        lba0,
    }) = &snapshot.facts
    else {
        return Decision::Refuse(Refusal::GptRequired {
            what: "`copy` needs a GPT partition table".to_owned(),
        });
    };
    let mut table = GptTable {
        header: header.clone(),
        entries: entries.clone(),
        sector_size: *sector_size,
        total_bytes: *total_bytes,
    };
    let repaired = match repair::adopt(&mut table, *state, *pmbr, lba0) {
        Ok(repaired) => repaired,
        Err(refusal) => return Decision::Refuse(refusal),
    };
    let Some(number) = resolve_gpt(&table, copied.partition) else {
        return refuse_edit("there is no partition to point `:last` at");
    };
    let index = match table.live_index(number) {
        Ok(index) => index,
        Err(error) => return refuse_edit(&error.to_string()),
    };
    if copied.start == StartSpec::Align {
        return Decision::Refuse(Refusal::TableEdit {
            why: "`copy --start align` has no existing start to align — give the destination LBA or `end`"
                .to_owned(),
        });
    }
    let entry = table.entries[index];
    let len = match span_sectors(entry.starting_lba, entry.ending_lba) {
        Some(len) => len,
        None => return refuse_edit("the partition's LBA range is inverted"),
    };
    let new_start = match start_lba(
        &table,
        copied.start,
        copied.align,
        entry.starting_lba,
        Some(len),
    ) {
        Ok(start) => start,
        Err(refusal) => return Decision::Refuse(refusal),
    };
    let Some(new_end) = new_start.checked_add(len - 1) else {
        return refuse_edit("the copy target overflows the LBA range");
    };
    // 副本占用新的条目槽位；目标区间与任何既有条目（含源）重叠都拒绝。
    if let Err(refusal) = place_range(&table, usize::MAX, new_start, new_end, false) {
        return Decision::Refuse(refusal);
    }
    let mut clone = entry;
    if let Some(name) = &copied.name {
        if let Err(refusal) = check_name(name) {
            return Decision::Refuse(refusal);
        }
        clone.name = diskedit_core::table::gpt::entries::PartitionName::from_str_lossy(name);
    }
    clone.starting_lba = new_start;
    clone.ending_lba = new_end;
    if !copied.keep_partuuid {
        clone.unique_partition_guid = derive_unique(fingerprint, new_start, new_end);
    }
    let slot = match table.add_slot(None, new_start, new_end) {
        Ok(slot) => slot,
        Err(error) => return refuse_edit(&error.to_string()),
    };
    let mut updated = table.entries.clone();
    updated[slot] = clone;
    let mut segments = match table.segments(&updated) {
        Ok(segments) => segments,
        Err(error) => {
            return Decision::Refuse(Refusal::TableDamaged {
                why: error.to_string(),
            });
        }
    };
    repair::append_protective(&mut segments, repaired.protective_mbr);
    let data_region = match region_of(new_start, new_end, *sector_size) {
        Ok(range) => range,
        Err(refusal) => return Decision::Refuse(refusal),
    };
    let data = Step::new(
        StepKind::CopyPartition {
            source: number,
            source_lba: entry.starting_lba,
            start_lba: new_start,
            sectors: len,
            chunk: copied.chunk.unwrap_or(DEFAULT_CHUNK),
        },
        vec![data_region],
    );
    let table_step = table_step(TableFormat::Gpt, *sector_size, segments, snapshot.stamp);
    let plan = Plan::write(vec![data, table_step], identity).map(|plan| {
        plan.with_geometry(vec![PartitionGeometry {
            number,
            start_lba: entry.starting_lba,
            sectors: len,
        }])
    });
    let number = u32::try_from(slot + 1).expect("条目下标可表示");
    finish_copy(
        snapshot,
        plan,
        format!(
            "copied to partition #{number} (verify with: diskedit layout {})",
            snapshot.target.display
        ),
    )
}

/// 起点选择：LBA 按 --align 上取整，`end` 贴末，`align` 取原起点之后的下一个 1 MiB 边界。
fn start_lba(
    table: &GptTable,
    start: StartSpec,
    align: Alignment,
    old_start: u64,
    length: Option<u64>,
) -> Result<u64, Refusal> {
    if align != Alignment::Default && matches!(start, StartSpec::End | StartSpec::Align) {
        return Err(Refusal::TableEdit {
            why: "`--align` applies only to an explicit --start LBA".to_owned(),
        });
    }
    let first = table.header.first_usable_lba;
    let last = usable_last(table)?;
    let aligned = |lba: u64| -> Result<u64, Refusal> {
        if align == Alignment::Mib {
            let unit = align_unit(table.sector_size)?;
            lba.div_ceil(unit)
                .checked_mul(unit)
                .ok_or_else(|| Refusal::TableEdit {
                    why: "the aligned start overflows the LBA range".to_owned(),
                })
        } else {
            Ok(lba)
        }
    };
    let new_start = match start {
        StartSpec::Lba(lba) => aligned(lba)?,
        StartSpec::End => {
            let len = length.ok_or_else(|| Refusal::TableEdit {
                why: "`--start end` needs a known length".to_owned(),
            })?;
            let span = len.checked_sub(1).ok_or_else(|| Refusal::TableEdit {
                why: "`--start end` needs a length above zero".to_owned(),
            })?;
            last.checked_sub(span).ok_or_else(|| Refusal::TableEdit {
                why: "the partition is longer than the usable range".to_owned(),
            })?
        }
        StartSpec::Align => {
            let unit = align_unit(table.sector_size)?;
            old_start
                .div_ceil(unit)
                .checked_mul(unit)
                .ok_or_else(|| Refusal::TableEdit {
                    why: "the aligned start overflows the LBA range".to_owned(),
                })?
        }
    };
    if new_start < first {
        return Err(Refusal::TableEdit {
            why: format!("the start LBA {new_start} is before the first usable LBA {first}"),
        });
    }
    Ok(new_start)
}

/// 校验目标区间在可用范围内，且不与应避开的既有条目相交。
///
/// `skip` 是要避开的条目下标（搬移自身可与之相交）；`usize::MAX` 表示不跳过任何条目。
fn place_range(
    table: &GptTable,
    skip: usize,
    start: u64,
    end: u64,
    allow_self: bool,
) -> Result<(), Refusal> {
    let first = table.header.first_usable_lba;
    let last = usable_last(table)?;
    if start > end || start < first || end > last {
        return Err(Refusal::TableEdit {
            why: format!("the target range {start}..{end} is outside the usable {first}..{last}"),
        });
    }
    for (index, entry) in table.entries.iter().enumerate() {
        if entry.partition_type_guid.is_zero() {
            continue;
        }
        if allow_self && index == skip {
            continue;
        }
        if !(end < entry.starting_lba || start > entry.ending_lba) {
            return Err(Refusal::PartitionOverlap {
                number: u32::try_from(index + 1).unwrap_or(u32::MAX),
            });
        }
    }
    Ok(())
}

/// 落位可用的末端：表头声明的末端与容器容量取更小者。
///
/// 表头可以把可用区写得比磁盘还大（损坏或来自更大的盘）；新增落位必须同时受
/// 容器容量约束，超容量的位置在这里被拒绝，而不是只比表头字段。
fn placement_last(header_last: u64, total_bytes: u64, sector_size: u64) -> Result<u64, Refusal> {
    let sectors =
        sectors_floor(total_bytes, sector_size).ok_or_else(|| Refusal::GeometryUnknown {
            why: "the logical sector size is zero".to_owned(),
        })?;
    let capacity_last = sectors
        .checked_sub(1)
        .ok_or_else(|| Refusal::GeometryUnknown {
            why: "the target is smaller than one sector".to_owned(),
        })?;
    Ok(header_last.min(capacity_last))
}

/// 一张 GPT 的可落位末端。
fn usable_last(table: &GptTable) -> Result<u64, Refusal> {
    placement_last(
        table.header.last_usable_lba,
        table.total_bytes,
        table.sector_size,
    )
}

/// 1 MiB 对齐单位换算成扇区；不整倍即拒绝，不把单位悄悄降级。
fn align_unit(sector_size: u64) -> Result<u64, Refusal> {
    let unit = sectors_floor(MIB, sector_size).ok_or_else(|| Refusal::GeometryUnknown {
        why: "the logical sector size is zero".to_owned(),
    })?;
    if unit == 0 || !MIB.is_multiple_of(sector_size) {
        return Err(Refusal::TableEdit {
            why: format!("1 MiB is not a whole number of {sector_size}-byte sectors"),
        });
    }
    Ok(unit)
}

/// 一段 LBA 区间的字节区间；换算溢出即拒绝。
fn region_of(
    start_lba: u64,
    end_lba: u64,
    sector_size: u64,
) -> Result<diskedit_core::region::Region, Refusal> {
    let start = lba_bytes(start_lba, sector_size)
        .ok_or_else(|| geometry_refusal("the range start overflows the byte offset"))?;
    let len = span_bytes(start_lba, end_lba, sector_size)
        .ok_or_else(|| geometry_refusal("the range length overflows the byte offset"))?;
    super::region_of_span(start, len)
}

fn geometry_refusal(why: &str) -> Refusal {
    Refusal::GeometryUnknown {
        why: why.to_owned(),
    }
}

/// 组装数据步之后的整表写入步。
fn table_step(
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
            segment_size,
            stamp,
            segments,
        },
        regions,
    )
}

/// `copy` 不接受续跑：目标上已有未收尾记录一律拒绝。
fn finish_copy(snapshot: &EditSnapshot, plan: Result<Plan, Refusal>, note: String) -> Decision {
    let plan = match plan {
        Ok(plan) => plan
            .with_occupancy(occupancy_snapshot(snapshot))
            .with_stamp(snapshot.stamp),
        Err(refusal) => return Decision::Refuse(refusal),
    };
    let path = record_path(snapshot);
    match &snapshot.prior {
        crate::app::observe::PriorState::Absent => {}
        crate::app::observe::PriorState::Unreadable => {
            return Decision::Refuse(Refusal::RecordUnreadable { path });
        }
        crate::app::observe::PriorState::Present(_) => {
            return Decision::Refuse(Refusal::RecordConflict { path });
        }
    }
    Decision::Execute { plan, note }
}

/// 新 GPT 分区的唯一 GUID 由目标身份与区间稳定派生。
fn derive_unique(identity: diskedit_core::fingerprint::Fingerprint, start: u64, end: u64) -> Guid {
    let mut bytes = [0u8; 16];
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    for byte in identity
        .bytes()
        .iter()
        .copied()
        .chain(start.to_le_bytes())
        .chain(end.to_le_bytes())
    {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    for (index, chunk) in bytes.chunks_mut(8).enumerate() {
        let seed = hash.wrapping_add((index as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15));
        chunk.copy_from_slice(&seed.to_le_bytes());
    }
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    Guid(bytes)
}

/// 判定 `add`。
pub fn add(snapshot: &EditSnapshot, request: &Request) -> Decision {
    let Command::Add(add) = request.command() else {
        return refuse_edit("add reached with a different command");
    };
    if let Some(refusal) = precheck(snapshot, "add") {
        return Decision::Refuse(refusal);
    }
    let Some(identity) = snapshot.target.identity else {
        return Decision::Refuse(Refusal::IdentityUnprovable {
            why: "the target gives no comparable identity".to_owned(),
        });
    };
    if add.size == 0 {
        return Decision::Refuse(Refusal::ArgumentOutOfRange {
            what: "`add` needs a SIZE above zero".to_owned(),
        });
    }
    let Some(facts) = &snapshot.facts else {
        return Decision::Refuse(unusable(&snapshot.view));
    };
    match facts {
        TableFacts::Gpt {
            header,
            entries,
            sector_size,
            total_bytes,
            state,
            pmbr,
            lba0,
        } => {
            let sectors = match sectors_ceil(add.size, *sector_size) {
                Some(sectors) => sectors,
                None => {
                    return Decision::Refuse(geometry_refusal(
                        "the logical sector size is zero, so the size cannot be placed",
                    ));
                }
            };
            if sectors == 0 {
                return Decision::Refuse(Refusal::ArgumentOutOfRange {
                    what: "the requested size rounds down to zero sectors".to_owned(),
                });
            }
            let mut table = GptTable {
                header: header.clone(),
                entries: entries.clone(),
                sector_size: *sector_size,
                total_bytes: *total_bytes,
            };
            let repaired = match repair::adopt(&mut table, *state, *pmbr, lba0) {
                Ok(repaired) => repaired,
                Err(refusal) => return Decision::Refuse(refusal),
            };
            // 落位同时受表头可用末端与容器容量约束：超容量的位置拒绝。
            let last = match usable_last(&table) {
                Ok(last) => last,
                Err(refusal) => return Decision::Refuse(refusal),
            };
            let placed = match place(
                &table.used_ranges(),
                table.header.first_usable_lba,
                last,
                add.align,
                *sector_size,
                sectors,
                add.start,
            ) {
                Ok(range) => range,
                Err(error) => return refuse_edit(&error.to_string()),
            };
            let type_guid = match add.type_guid {
                None => LINUX_FS_TYPE_GUID,
                Some(TypeSelector::Guid(guid)) => guid,
                Some(TypeSelector::Mbr(_)) => {
                    return refuse_edit(
                        "`--type-guid 0xNN` is an MBR type byte — a GPT entry takes a GUID",
                    );
                }
            };
            if type_guid.is_zero() {
                return refuse_edit(&EditError::ZeroTypeGuid.to_string());
            }
            let name = add.name.as_deref().unwrap_or("");
            if let Err(refusal) = check_name(name) {
                return Decision::Refuse(refusal);
            }
            let index = match table.add_slot(add.part_number, placed.0, placed.1) {
                Ok(index) => index,
                Err(error) => return refuse_edit(&error.to_string()),
            };
            let mut entries = table.entries.clone();
            entries[index] = edit::new_entry(
                placed.0,
                placed.1,
                type_guid,
                derive_unique(identity, placed.0, placed.1),
                name,
            );
            let mut segments = match table.segments(&entries) {
                Ok(segments) => segments,
                Err(error) => {
                    return Decision::Refuse(Refusal::TableDamaged {
                        why: error.to_string(),
                    });
                }
            };
            repair::append_protective(&mut segments, repaired.protective_mbr);
            let number = u32::try_from(index + 1).expect("条目下标可表示");
            conclude_add(
                snapshot,
                add.dry_run,
                table_plan(
                    TableFormat::Gpt,
                    *sector_size,
                    segments,
                    snapshot.stamp,
                    identity,
                ),
                AddPreview {
                    partition: number,
                    start_lba: placed.0,
                    end_lba: placed.1,
                    sector_size: *sector_size,
                },
                format!(
                    "added partition #{number} (verify with: diskedit layout {})",
                    snapshot.target.display
                ),
            )
        }
        TableFacts::Mbr { lba0, total_lba } => {
            if add.name.is_some() {
                return Decision::Refuse(Refusal::GptRequired {
                    what: "`--name` sets a GPT partition name — MBR entries have none; drop --name"
                        .to_owned(),
                });
            }
            let os_type = match add.type_guid {
                None => LINUX_MBR_TYPE,
                Some(TypeSelector::Mbr(byte)) => byte,
                Some(TypeSelector::Guid(_)) => {
                    return refuse_edit(
                        "`--type-guid` with a GUID is a GPT type — an MBR entry takes a type byte like 0x83",
                    );
                }
            };
            let sectors = match sectors_ceil(add.size, snapshot.target.sector_size) {
                Some(sectors) => sectors,
                None => {
                    return Decision::Refuse(geometry_refusal(
                        "the logical sector size is zero, so the size cannot be placed",
                    ));
                }
            };
            if sectors == 0 {
                return Decision::Refuse(Refusal::ArgumentOutOfRange {
                    what: "the requested size rounds down to zero sectors".to_owned(),
                });
            }
            let used = match edit::mbr_used_ranges(lba0, *total_lba) {
                Ok(used) => used,
                Err(error) => return refuse_edit(&error.to_string()),
            };
            let last = match total_lba.checked_sub(1) {
                Some(last) => last,
                None => {
                    return Decision::Refuse(geometry_refusal(
                        "the target has no sector to place a partition in",
                    ));
                }
            };
            let placed = match place(
                &used,
                1,
                last,
                add.align,
                snapshot.target.sector_size,
                sectors,
                add.start,
            ) {
                Ok(range) => range,
                Err(error) => return refuse_edit(&error.to_string()),
            };
            let (bytes, number) = match edit::add_mbr(
                lba0,
                add.part_number,
                placed.0,
                placed.1,
                os_type,
                *total_lba,
            ) {
                Ok(result) => result,
                Err(error) => return refuse_edit(&error.to_string()),
            };
            let sector_size = bytes.len() as u64;
            let table_region = match super::region_of_span(0, sector_size) {
                Ok(region) => region,
                Err(refusal) => return Decision::Refuse(refusal),
            };
            let segments = vec![Segment {
                region: table_region,
                bytes,
            }];
            conclude_add(
                snapshot,
                add.dry_run,
                table_plan(
                    TableFormat::Mbr,
                    sector_size,
                    segments,
                    snapshot.stamp,
                    identity,
                ),
                AddPreview {
                    partition: number,
                    start_lba: placed.0,
                    end_lba: placed.1,
                    sector_size,
                },
                format!(
                    "added partition #{number} (verify with: diskedit layout {})",
                    snapshot.target.display
                ),
            )
        }
    }
}

/// 判定 `delete`。
pub fn delete(snapshot: &EditSnapshot, request: &Request) -> Decision {
    let Command::Delete { partition } = request.command() else {
        return refuse_edit("delete reached with a different command");
    };
    if let Some(refusal) = precheck(snapshot, "delete") {
        return Decision::Refuse(refusal);
    }
    let Some(identity) = snapshot.target.identity else {
        return Decision::Refuse(Refusal::IdentityUnprovable {
            why: "the target gives no comparable identity".to_owned(),
        });
    };
    let Some(facts) = &snapshot.facts else {
        return Decision::Refuse(unusable(&snapshot.view));
    };
    match facts {
        TableFacts::Gpt {
            header,
            entries,
            sector_size,
            total_bytes,
            state,
            pmbr,
            lba0,
        } => {
            let mut table = GptTable {
                header: header.clone(),
                entries: entries.clone(),
                sector_size: *sector_size,
                total_bytes: *total_bytes,
            };
            let repaired = match repair::adopt(&mut table, *state, *pmbr, lba0) {
                Ok(repaired) => repaired,
                Err(refusal) => return Decision::Refuse(refusal),
            };
            let Some(number) = resolve_gpt(&table, *partition) else {
                return refuse_edit("there is no partition to point `:last` at");
            };
            let index = match table.live_index(number) {
                Ok(index) => index,
                Err(error) => return refuse_edit(&error.to_string()),
            };
            let mut entries = table.entries.clone();
            entries[index] = PartitionEntry::EMPTY;
            let mut segments = match table.segments(&entries) {
                Ok(segments) => segments,
                Err(error) => {
                    return Decision::Refuse(Refusal::TableDamaged {
                        why: error.to_string(),
                    });
                }
            };
            repair::append_protective(&mut segments, repaired.protective_mbr);
            finish(
                snapshot,
                table_plan(
                    TableFormat::Gpt,
                    *sector_size,
                    segments,
                    snapshot.stamp,
                    identity,
                ),
                format!(
                    "deleted partition #{number} (verify with: diskedit layout {})",
                    snapshot.target.display
                ),
            )
        }
        TableFacts::Mbr { lba0, .. } => {
            let Some(number) = resolve_mbr(lba0, *partition) else {
                return refuse_edit("there is no partition to point `:last` at");
            };
            let bytes = match edit::delete_mbr(lba0, number) {
                Ok(bytes) => bytes,
                Err(error) => return refuse_edit(&error.to_string()),
            };
            let sector_size = lba0.len() as u64;
            let table_region = match super::region_of_span(0, sector_size) {
                Ok(region) => region,
                Err(refusal) => return Decision::Refuse(refusal),
            };
            let segments = vec![Segment {
                region: table_region,
                bytes,
            }];
            finish(
                snapshot,
                table_plan(
                    TableFormat::Mbr,
                    sector_size,
                    segments,
                    snapshot.stamp,
                    identity,
                ),
                format!(
                    "deleted partition #{number} (verify with: diskedit layout {})",
                    snapshot.target.display
                ),
            )
        }
    }
}

/// 判定 `set`。
pub fn set(snapshot: &EditSnapshot, request: &Request) -> Decision {
    let Command::Set(set) = request.command() else {
        return refuse_edit("set reached with a different command");
    };
    if set.random && set.key != SetKey::Uuid {
        return Decision::Refuse(Refusal::ArgumentOutOfRange {
            what: "`--random` only applies to `set uuid`".to_owned(),
        });
    }
    if set.key != SetKey::Flag && !set.state.is_empty() {
        return refuse_edit(&format!(
            "`set {}` takes no state argument — only `set flag` does",
            set.key.as_str()
        ));
    }
    match set.key {
        SetKey::Label if set.value.is_empty() => {
            return refuse_edit("`set label` needs a value");
        }
        SetKey::Uuid if set.value.is_empty() && !set.random => {
            return refuse_edit("`set uuid` needs a value or --random");
        }
        SetKey::Name | SetKey::Label | SetKey::Uuid | SetKey::Flag | SetKey::Type => {}
    }
    if let Some(refusal) = precheck(snapshot, "set") {
        return Decision::Refuse(refusal);
    }
    let Some(identity) = snapshot.target.identity else {
        return Decision::Refuse(Refusal::IdentityUnprovable {
            why: "the target gives no comparable identity".to_owned(),
        });
    };
    let Some(facts) = &snapshot.facts else {
        return Decision::Refuse(unusable(&snapshot.view));
    };
    match facts {
        TableFacts::Gpt {
            header,
            entries,
            sector_size,
            total_bytes,
            state,
            pmbr,
            lba0,
        } => {
            let mut table = GptTable {
                header: header.clone(),
                entries: entries.clone(),
                sector_size: *sector_size,
                total_bytes: *total_bytes,
            };
            let repaired = match repair::adopt(&mut table, *state, *pmbr, lba0) {
                Ok(repaired) => repaired,
                Err(refusal) => return Decision::Refuse(refusal),
            };
            set_gpt(snapshot, set, identity, table, repaired.protective_mbr)
        }
        TableFacts::Mbr { lba0, .. } => set_mbr(snapshot, set, identity, lba0),
    }
}

fn set_gpt(
    snapshot: &EditSnapshot,
    set: &SetRequest,
    identity: diskedit_core::fingerprint::Fingerprint,
    table: GptTable,
    protective_mbr: Option<Vec<u8>>,
) -> Decision {
    let Some(number) = resolve_gpt(&table, set.partition) else {
        return refuse_edit("there is no partition to point `:last` at");
    };
    let index = match table.live_index(number) {
        Ok(index) => index,
        Err(error) => return refuse_edit(&error.to_string()),
    };
    let mut entries = table.entries.clone();
    let note = match set.key {
        SetKey::Name => {
            if set.value.is_empty() {
                return refuse_edit("`set name` needs a name");
            }
            if let Err(refusal) = check_name(&set.value) {
                return Decision::Refuse(refusal);
            }
            entries[index].name =
                diskedit_core::table::gpt::entries::PartitionName::from_str_lossy(&set.value);
            format!("renamed partition #{number} to {:?}", set.value)
        }
        SetKey::Type => {
            if set.value.is_empty() {
                return refuse_edit("`set type` needs a type GUID");
            }
            let Some(guid) = Guid::parse(&set.value) else {
                return refuse_edit(&format!(
                    "`{}` is not a GUID — expected 8-4-4-4-12 hexadecimal",
                    set.value
                ));
            };
            if guid.is_zero() {
                return refuse_edit(&EditError::ZeroTypeGuid.to_string());
            }
            entries[index].partition_type_guid = guid;
            format!(
                "type set on partition #{number} (verify with: diskedit layout {})",
                snapshot.target.display
            )
        }
        SetKey::Flag => {
            let (Some(flag), Some(on)) = (GptFlag::parse(&set.value), parse_state(&set.state))
            else {
                return refuse_edit(&format!(
                    "`set flag` takes one of {} and `on|off`",
                    GptFlag::NAMES
                ));
            };
            let fallback = match snapshot.view.find(number) {
                Some(partition) if matches!(partition.content.as_str(), "vfat" | "ntfs") => {
                    Some(BASIC_DATA_TYPE_GUID)
                }
                _ => Some(LINUX_FS_TYPE_GUID),
            };
            if let Err(error) = edit::apply_gpt_flag(&mut entries[index], flag, on, fallback) {
                return refuse_edit(&error.to_string());
            }
            format!("flag {}={} on partition #{number}", set.value, set.state)
        }
        SetKey::Label | SetKey::Uuid => return content_property(snapshot, number, set),
    };
    let mut segments = match table.segments(&entries) {
        Ok(segments) => segments,
        Err(error) => {
            return Decision::Refuse(Refusal::TableDamaged {
                why: error.to_string(),
            });
        }
    };
    repair::append_protective(&mut segments, protective_mbr);
    finish(
        snapshot,
        table_plan(
            TableFormat::Gpt,
            table.sector_size,
            segments,
            snapshot.stamp,
            identity,
        ),
        note,
    )
}

fn set_mbr(
    snapshot: &EditSnapshot,
    set: &SetRequest,
    identity: diskedit_core::fingerprint::Fingerprint,
    lba0: &[u8],
) -> Decision {
    let Some(number) = resolve_mbr_number(lba0, set.partition) else {
        return refuse_edit("there is no partition to point `:last` at");
    };
    if set.key == SetKey::Name {
        return Decision::Refuse(Refusal::GptRequired {
            what: "`set name` sets a GPT partition name — MBR entries have none".to_owned(),
        });
    }
    if matches!(set.key, SetKey::Label | SetKey::Uuid) {
        return content_property(snapshot, number, set);
    }
    let note;
    let bytes = match set.key {
        SetKey::Type => {
            if set.value.is_empty() {
                return refuse_edit("`set type` needs a type byte like 0x83");
            }
            let Some(byte) = parse_mbr_type(&set.value) else {
                return refuse_edit(&format!(
                    "`{}` is not an MBR type byte — expected 0xNN",
                    set.value
                ));
            };
            match edit::set_mbr_type(lba0, number, byte) {
                Ok(bytes) => {
                    note = format!(
                        "type set on partition #{number} (verify with: diskedit layout {})",
                        snapshot.target.display
                    );
                    bytes
                }
                Err(error) => return refuse_edit(&error.to_string()),
            }
        }
        SetKey::Flag => {
            let Some(flag) = MbrFlag::parse(&set.value) else {
                return refuse_edit(&format!(
                    "on an MBR table `set flag` takes one of {}",
                    MbrFlag::NAMES
                ));
            };
            let Some(on) = parse_state(&set.state) else {
                return refuse_edit("`set flag` takes `on|off`");
            };
            let bytes = match flag {
                MbrFlag::Boot => match edit::set_mbr_boot(lba0, number, on) {
                    Ok(bytes) => bytes,
                    Err(error) => return refuse_edit(&error.to_string()),
                },
                MbrFlag::Hidden => match edit::set_mbr_hidden(lba0, number, on) {
                    Ok(Some(bytes)) => bytes,
                    Ok(None) => {
                        return Decision::Unchanged {
                            note: format!("flag hidden={} on partition #{number}", set.state),
                        };
                    }
                    Err(error) => return refuse_edit(&error.to_string()),
                },
            };
            note = format!("flag {}={} on partition #{number}", set.value, set.state);
            bytes
        }
        SetKey::Name | SetKey::Label | SetKey::Uuid => {
            unreachable!("上面的分派已经拦下这些属性")
        }
    };
    let sector_size = lba0.len() as u64;
    let table_region = match super::region_of_span(0, sector_size) {
        Ok(region) => region,
        Err(refusal) => return Decision::Refuse(refusal),
    };
    let segments = vec![Segment {
        region: table_region,
        bytes,
    }];
    finish(
        snapshot,
        table_plan(
            TableFormat::Mbr,
            lba0.len() as u64,
            segments,
            snapshot.stamp,
            identity,
        ),
        note,
    )
}

/// 自动/显式起点的统一入口。
fn place(
    used: &[(u64, u64)],
    first: u64,
    last: u64,
    alignment: Alignment,
    sector_size: u64,
    sectors: u64,
    start: Option<StartSpec>,
) -> Result<(u64, u64), EditError> {
    if sector_size == 0 {
        return Err(EditError::UnusableTable("the logical sector size is zero"));
    }
    match start {
        None => edit::first_fit(
            used,
            first,
            last,
            auto_unit(alignment, sector_size)?,
            sectors,
        ),
        Some(StartSpec::Lba(lba)) => edit::fixed_start(
            used,
            first,
            last,
            start_unit(alignment, sector_size)?,
            sectors,
            lba,
        ),
        Some(StartSpec::End) => Err(EditError::UnusableTable(
            "`--start end` is not valid for `add` — give an LBA or omit --start",
        )),
        Some(StartSpec::Align) => Err(EditError::UnusableTable(
            "`--start align` is not valid for `add` — use --align",
        )),
    }
}

/// 自动放置的对齐单位：未给出 `--align` 时按 1 MiB。
fn auto_unit(alignment: Alignment, sector_size: u64) -> Result<u64, EditError> {
    match alignment {
        Alignment::Default | Alignment::Mib => sectors_floor(MIB, sector_size)
            .ok_or(EditError::UnusableTable("the logical sector size is zero")),
        Alignment::None => Ok(1),
    }
}

/// 显式起点的对齐单位：未给出 `--align` 时按给定 LBA 原样落位。
fn start_unit(alignment: Alignment, sector_size: u64) -> Result<u64, EditError> {
    match alignment {
        Alignment::Default | Alignment::None => Ok(1),
        Alignment::Mib => sectors_floor(MIB, sector_size)
            .ok_or(EditError::UnusableTable("the logical sector size is zero")),
    }
}

fn resolve_gpt(table: &GptTable, selector: PartitionSelector) -> Option<u32> {
    match selector {
        PartitionSelector::Number(number) => Some(number),
        PartitionSelector::Last => table.last_live(),
    }
}

fn resolve_mbr(lba0: &[u8], selector: PartitionSelector) -> Option<u32> {
    resolve_mbr_number(lba0, selector)
}

fn resolve_mbr_number(lba0: &[u8], selector: PartitionSelector) -> Option<u32> {
    match selector {
        PartitionSelector::Number(number) => Some(number),
        PartitionSelector::Last => edit::mbr_last_live(lba0).ok().flatten(),
    }
}

fn check_name(name: &str) -> Result<(), Refusal> {
    let units = name.encode_utf16().count();
    if units > 36 {
        return Err(Refusal::TableEdit {
            why: format!(
                "a GPT partition name holds at most 36 UTF-16 units; `{name}` has {units}"
            ),
        });
    }
    Ok(())
}

fn parse_state(state: &str) -> Option<bool> {
    match state {
        "on" => Some(true),
        "off" => Some(false),
        _ => None,
    }
}

fn parse_mbr_type(value: &str) -> Option<u8> {
    let digits = value
        .strip_prefix("0x")
        .or_else(|| value.strip_prefix("0X"))
        .unwrap_or(value);
    if digits.is_empty() || !digits.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    u8::from_str_radix(digits, 16).ok()
}

/// `set label` / `set uuid`：校验内容能力与参数，落成一条内容属性步骤。
///
/// 判定顺序：先按内容类型判能力（uuid 的不支持一律是"拒绝"，label 的不支持是
/// "不支持该内容"），LVM2 PV 单独按拒绝处理，然后确认工具可用，最后才判参数容量
/// （卷标字段、UUID 形状）。两条命令的退出码由这一顺序决定。
fn content_property(snapshot: &EditSnapshot, number: u32, set: &SetRequest) -> Decision {
    let Some(partition) = snapshot.view.find(number) else {
        return Decision::Refuse(Refusal::FilesystemUnknown { number });
    };
    let content = partition.content;
    let (property, value) = match set.key {
        SetKey::Label => (
            ContentProperty::Label,
            PropertyValue::Text(set.value.clone()),
        ),
        SetKey::Uuid => {
            if set.random || set.value == "random" {
                (ContentProperty::Uuid, PropertyValue::Generate)
            } else {
                (
                    ContentProperty::Uuid,
                    PropertyValue::Text(set.value.clone()),
                )
            }
        }
        SetKey::Name | SetKey::Flag | SetKey::Type => {
            return refuse_edit("`set label`/`set uuid` reached with a table property");
        }
    };

    match property {
        ContentProperty::Label => {
            if content == diskedit_core::fs::ContentKind::Lvm2Pv {
                return Decision::Refuse(Refusal::PropertyRefused {
                    why: format!(
                        "set label on partition #{number} — target is an LVM2 PV, not a \
                         filesystem; PV metadata is changed with pvchange(8)"
                    ),
                });
            }
            match catalog::profile(content).attrs {
                Support::Tools(_) => {}
                Support::Unsupported(why) => {
                    return Decision::Refuse(Refusal::ContentUnsupported {
                        what: "set label".to_owned(),
                        why: why.to_owned(),
                    });
                }
                Support::NotApplicable => {
                    return Decision::Refuse(Refusal::ContentUnsupported {
                        what: "set label".to_owned(),
                        why: "this content has no label field".to_owned(),
                    });
                }
            }
            if let Err(why) = label_readback_gate(content) {
                return Decision::Refuse(why);
            }
        }
        ContentProperty::Uuid => {
            let support = uuid_support(content);
            let explicit = matches!(value, PropertyValue::Text(_));
            if let Some(why) = support.reason() {
                return Decision::Refuse(Refusal::PropertyRefused {
                    why: format!("cannot set uuid on {}: {why}", content.as_str()),
                });
            }
            if explicit && !support.accepts_explicit() {
                return Decision::Refuse(Refusal::PropertyRefused {
                    why: format!(
                        "{} exposes a settable serial, not a volume UUID — it cannot take a \
                         chosen value; use --random to generate a new one (a serial is not the \
                         Windows volume UUID)",
                        content.as_str()
                    ),
                });
            }
            if !explicit && !support.accepts_generated() {
                return Decision::Refuse(Refusal::PropertyRefused {
                    why: format!(
                        "{} has no generate form — pass an explicit UUID value",
                        content.as_str()
                    ),
                });
            }
        }
    }

    // 顺序：能力与工具存在性先判，参数容量（卷标字段、UUID 形状）后判。
    if let Some((program, false)) = snapshot.tools.first() {
        return Decision::Refuse(Refusal::ToolMissing { program: *program });
    }

    match property {
        ContentProperty::Label => {
            if let Some(why) = label_problem(content, &set.value) {
                return Decision::Refuse(Refusal::PropertyRefused { why });
            }
        }
        ContentProperty::Uuid => {
            if let PropertyValue::Text(uuid) = &value
                && !is_uuid(uuid)
            {
                return Decision::Refuse(Refusal::ArgumentOutOfRange {
                    what: format!("`set uuid` value {uuid:?} is not a UUID"),
                });
            }
        }
    }

    let region = match super::region_of_span(partition.base_bytes, partition.bytes) {
        Ok(region) => region,
        Err(refusal) => return Decision::Refuse(refusal),
    };
    let step = Step::new(
        StepKind::SetProperty {
            partition: number,
            property,
            value,
            content,
        },
        vec![region],
    );
    let fingerprint = snapshot.target.identity.expect("身份在 set 入口已核对");
    let identity = match super::write_identity(fingerprint) {
        Ok(identity) => identity,
        Err(refusal) => return Decision::Refuse(refusal),
    };
    finish(
        snapshot,
        Plan::write(vec![step], identity),
        format!(
            "set {} on partition #{number} ({})",
            set.key.as_str(),
            content.as_str()
        ),
    )
}

/// 公共前置：分区节点、表形态、占用。
fn precheck(snapshot: &EditSnapshot, command: &str) -> Option<Refusal> {
    if snapshot.is_partition_node {
        return Some(Refusal::PartitionNodeTarget {
            command: command.to_owned(),
            target: snapshot.target.display.clone(),
        });
    }
    match &snapshot.view {
        TableView::None => return Some(Refusal::TableMissing),
        TableView::Damaged { why, .. } => {
            return Some(Refusal::TableDamaged { why: why.clone() });
        }
        TableView::Gpt(_) | TableView::Mbr(_) => {}
    }
    super::admit_usage(&snapshot.occupancy, snapshot.partition_usage.as_ref())
}

fn unusable(view: &TableView) -> Refusal {
    match view {
        TableView::None => Refusal::TableMissing,
        TableView::Damaged { why, .. } => Refusal::TableDamaged { why: why.clone() },
        TableView::Gpt(_) | TableView::Mbr(_) => Refusal::TableEdit {
            why: "the table bytes could not be read back for editing".to_owned(),
        },
    }
}

/// 卷标写入必须能在写后回读核对；档案里没有回读出口的内容在动目标字节之前拒绝。
///
/// 判定只读档案列，不碰平台与句柄，可独立测；回读程序、旗标与解析策略全部来自
/// [`diskedit_core::fs::catalog`]，本层不按族名判断能力。
fn label_readback_gate(content: ContentKind) -> Result<(), Refusal> {
    match catalog::profile(content).label_readback {
        LabelReadback::Verified { .. } => Ok(()),
        LabelReadback::Unverified(why) => Err(Refusal::ContentUnsupported {
            what: "set label".to_owned(),
            why: why.to_owned(),
        }),
    }
}

/// 值是否为 UUID 文本：36 字符的连字符分组形式，或 32 字符的裸十六进制。
///
/// 两种写法都表示同一个 GUID：连字符只影响文本分组，因此这里都接受，不把裸形式
/// 判成"不是 UUID"。
fn is_uuid(value: &str) -> bool {
    let bytes = value.as_bytes();
    let hyphened = bytes.len() == 36
        && bytes.iter().enumerate().all(|(index, byte)| {
            if matches!(index, 8 | 13 | 18 | 23) {
                *byte == b'-'
            } else {
                byte.is_ascii_hexdigit()
            }
        });
    let bare = bytes.len() == 32 && bytes.iter().all(u8::is_ascii_hexdigit);
    hyphened || bare
}

fn refuse_edit(why: &str) -> Decision {
    Decision::Refuse(Refusal::TableEdit {
        why: why.to_owned(),
    })
}

/// `add` 的收尾：`--dry-run` 只给落位预览（同一条判定链，只换输出通道），
/// 否则按执行计划收尾。
fn conclude_add(
    snapshot: &EditSnapshot,
    dry_run: bool,
    plan: Result<Plan, Refusal>,
    preview: AddPreview,
    note: String,
) -> Decision {
    if dry_run {
        if let Err(refusal) = plan {
            return Decision::Refuse(refusal);
        }
        return super::report::decision(
            Report::Add(preview),
            vec![Step::new(StepKind::Inspect, Vec::new())],
        );
    }
    finish(snapshot, plan, note)
}

/// 组装执行计划，并处理未收尾记录的同计划续跑/异计划冲突。
fn finish(snapshot: &EditSnapshot, plan: Result<Plan, Refusal>, note: String) -> Decision {
    let plan = match plan {
        Ok(plan) => plan
            .with_occupancy(occupancy_snapshot(snapshot))
            .with_stamp(snapshot.stamp),
        Err(refusal) => return Decision::Refuse(refusal),
    };
    let path = record_path(snapshot);
    match &snapshot.prior {
        crate::app::observe::PriorState::Absent => {}
        crate::app::observe::PriorState::Unreadable => {
            return Decision::Refuse(Refusal::RecordUnreadable { path });
        }
        crate::app::observe::PriorState::Present(prior) if prior.pending => {
            if prior.plan_digest != plan.digest() {
                return Decision::Refuse(Refusal::RecordConflict { path });
            }
        }
        crate::app::observe::PriorState::Present(_) => {}
    }
    Decision::Execute { plan, note }
}

fn record_path(snapshot: &EditSnapshot) -> String {
    snapshot
        .record
        .file
        .as_ref()
        .map(|path| path.display().to_string())
        .unwrap_or_else(|| "(record path unresolved)".to_owned())
}

/// 本次观察得到的占用现场；设备形态下带上受影响分区的挂载、swap 与占用。
fn occupancy_snapshot(snapshot: &EditSnapshot) -> OccupancySnapshot {
    let partition = snapshot
        .partition_usage
        .as_ref()
        .map(|usage| PartitionUsage {
            number: usage.number,
            mount: usage.mount.clone(),
            swap_active: usage.swap_active.clone(),
            occupancy: usage.occupancy.clone(),
        });
    OccupancySnapshot {
        scope: OccupancyScope::Target,
        occupancy: snapshot.occupancy.clone(),
        partition,
    }
}

fn table_plan(
    format: TableFormat,
    segment_size: u64,
    segments: Vec<Segment>,
    stamp: [u8; 32],
    identity: diskedit_core::fingerprint::Fingerprint,
) -> Result<Plan, Refusal> {
    let regions = segments.iter().map(|segment| segment.region).collect();
    let segments: Vec<TableSegment> = segments
        .into_iter()
        .map(|segment| TableSegment {
            region: segment.region,
            bytes: segment.bytes,
        })
        .collect();
    let step = Step::new(
        StepKind::WriteTable {
            format,
            segment_size,
            stamp,
            segments,
        },
        regions,
    );
    Plan::write(vec![step], super::write_identity(identity)?)
}

#[cfg(test)]
mod tests {
    use super::is_uuid;
    use super::label_readback_gate;
    use super::{Alignment, Refusal, StartSpec, place, placement_last, sectors_ceil, span_sectors};

    #[test]
    fn label_write_families_publish_a_verified_readback() {
        use diskedit_core::fs::{ContentKind, FsKind};
        let verified = [
            ContentKind::Filesystem(FsKind::Ext),
            ContentKind::Filesystem(FsKind::Xfs),
            ContentKind::Filesystem(FsKind::Btrfs),
            ContentKind::Filesystem(FsKind::Ntfs),
            ContentKind::Filesystem(FsKind::Vfat),
            ContentKind::Filesystem(FsKind::Exfat),
            ContentKind::Swap,
        ];
        for kind in verified {
            assert!(label_readback_gate(kind).is_ok(), "{kind:?}");
        }
        for kind in [
            ContentKind::Filesystem(FsKind::F2fs),
            ContentKind::Lvm2Pv,
            ContentKind::Luks,
            ContentKind::BitLocker,
            ContentKind::Unknown,
        ] {
            assert!(
                matches!(
                    label_readback_gate(kind),
                    Err(Refusal::ContentUnsupported { .. })
                ),
                "{kind:?}"
            );
        }
    }

    #[test]
    fn uuid_text_accepts_both_canonical_forms() {
        assert!(is_uuid("4d4f4e4b-0000-4000-8000-000000000000"));
        assert!(is_uuid("4D4F4E4B-0000-4000-8000-000000000000"));
        assert!(is_uuid("4d4f4e4b000040008000000000000000"));
        assert!(!is_uuid("4d4f4e4b-0000-4000-8000-00000000000"));
        assert!(!is_uuid("4d4f4e4b00004000800000000000000"));
        assert!(!is_uuid("not-a-uuid"));
    }

    #[test]
    fn a_placement_is_capped_by_the_target_capacity() {
        // 表头声称可用到 LBA 1000，但盘只有 100 个扇区：末端收缩到 99。
        let capacity = placement_last(1000, 100 * 512, 512).expect("容量可算");
        assert_eq!(capacity, 99);
        // 表头比容量小：仍以表头为准。
        assert_eq!(placement_last(50, 100 * 512, 512).expect("容量可算"), 50);
        // 零扇区与不足一个扇区的容量都拒绝。
        assert!(matches!(
            placement_last(10, 100 * 512, 0),
            Err(Refusal::GeometryUnknown { .. })
        ));
        assert!(matches!(
            placement_last(10, 100, 512),
            Err(Refusal::GeometryUnknown { .. })
        ));
        // 超过容量的显式落位必须被拒绝（不是只比表头字段）。
        assert!(
            place(
                &[],
                34,
                capacity,
                Alignment::None,
                512,
                10,
                Some(StartSpec::Lba(95))
            )
            .is_err()
        );
        assert!(
            place(
                &[],
                34,
                capacity,
                Alignment::None,
                512,
                10,
                Some(StartSpec::Lba(80))
            )
            .is_ok()
        );
    }

    #[test]
    fn non_multiple_sizes_round_up_to_whole_sectors() {
        assert_eq!(sectors_ceil(1000, 512), Some(2));
        assert_eq!(sectors_ceil(1024, 512), Some(2));
        assert_eq!(sectors_ceil(1, 512), Some(1));
        assert_eq!(sectors_ceil(10, 0), None);
        assert_eq!(span_sectors(10, 9), None);
    }
}
