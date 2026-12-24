//! `add` / `delete` / `set` 的判定：把请求落成一份整表写入计划。
//!
//! 三条命令共用同一条路径：先确认目标空闲且表可编辑，再在纯核里算出新表字节，
//! 最后把"写哪几段、写前摘要是什么"交给执行层。判定层不碰句柄，也不决定写。
//!
//! `set label` 与 `set uuid` 改的是分区内部的内容属性，判定层只做能力与参数校验，
//! 落成一条内容属性步骤交给文件系统执行路径；任何越界或形态不符都在写盘之前拒绝。

use diskedit_core::fs::{
    ContentKind, LabelReadback, MoveRepair, Support, catalog, label_problem, uuid_support,
};
use diskedit_core::table::Guid;
use diskedit_core::table::create::Segment;
use diskedit_core::table::edit::{self, EditError, GptFlag, GptTable, MbrFlag};
use diskedit_core::table::gpt::entries::PartitionEntry;
use sha2::{Digest, Sha256};

use crate::app::observe::edit::{EditSnapshot, TableFacts};
use crate::app::observe::table::TableView;
use crate::app::observe::{
    Alignment, Command, ContentProperty, PartitionSelector, Request, SetKey, SetRequest, StartSpec,
    TableFormat, TypeSelector,
};

use super::super::plan::model::PartitionGeometry;
use super::super::plan::step::{
    Displacement, PropertyValue, Step, StepKind, TableSegment, lba_bytes, sectors_ceil,
    sectors_floor, span_bytes, span_sectors,
};
use super::super::report_value::{AddPreview, Report};
use super::super::{
    DEFAULT_CHUNK, Decision, GeometryExpectation, MIB, OccupancyScope, OccupancySnapshot, Plan,
    Refusal, WriteContext,
};
use super::repair;

/// 判定 `move`：保持长度，把分区内容与条目平移到新起点。
pub fn move_partition(snapshot: &EditSnapshot, request: &Request) -> Decision {
    let Command::Move(moved) = request.command() else {
        return refuse_edit("move reached with a different command");
    };
    if let Some(refusal) = precheck(snapshot, "move", true) {
        return Decision::Refuse(refusal);
    }
    let Some(fingerprint) = snapshot.target.identity else {
        return Decision::Refuse(Refusal::IdentityUnprovable {
            why: "the target gives no comparable identity".to_owned(),
        });
    };
    let identity = match super::super::write_identity(fingerprint) {
        Ok(identity) => identity,
        Err(refusal) => return Decision::Refuse(refusal),
    };
    let Some(TableFacts::Gpt {
        header,
        entries,
        sector_size,
        total_bytes,
        readiness,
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
    let repaired = match repair::adopt(&mut table, readiness) {
        Ok(repaired) => repaired,
        Err(refusal) => return Decision::Refuse(refusal),
    };
    let Some(number) = resolve_number(snapshot, moved.partition) else {
        return refuse_edit("there is no partition to point `:last` at");
    };
    let index = match table.live_index(number) {
        Ok(index) => index,
        Err(error) => return refuse_edit(&error.to_string()),
    };
    let entry = &table.entries[index];
    let old_start = entry.starting_lba;
    let old_end = entry.ending_lba;
    let len = match span_sectors(old_start, old_end) {
        Some(len) => len,
        None => return refuse_edit("the partition's LBA range is inverted"),
    };
    let new_start = match start_lba(&table, moved.start, moved.align, old_start, Some(len)) {
        Ok(start) => start,
        Err(refusal) => return Decision::Refuse(refusal),
    };
    let maintenance_needed = !readiness.is_clean();
    if new_start == old_start && !maintenance_needed {
        if let Some(decision) = noop_blocked_by_record(snapshot) {
            return decision;
        }
        return Decision::Unchanged {
            note: format!(
                "partition #{number} already starts at LBA {new_start} — nothing to move"
            ),
        };
    }
    let new_end = if new_start == old_start {
        old_end
    } else {
        let Some(end) = new_start.checked_add(len - 1) else {
            return refuse_edit("the move target overflows the LBA range");
        };
        if let Err(refusal) = place_range(&table, index, new_start, end, true) {
            return Decision::Refuse(refusal);
        }
        end
    };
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
    let table_step = table_step(TableFormat::Gpt, *sector_size, segments, snapshot.stamp);
    let mut steps = Vec::new();
    if new_start != old_start {
        let Some(displacement) = Displacement::between(old_start, new_start) else {
            return refuse_edit("the move displacement exceeds the addressable range");
        };
        let chunk = moved
            .chunk
            .unwrap_or_else(|| snapshot.prior.resume_chunk(DEFAULT_CHUNK));
        // 平移后 NTFS 的 HiddenSectors 必须跟着改；内容类型取自本次观察，读不出
        // 内容（未识别）时不改，保持与原分区一致的保守行为。
        let ntfs = needs_ntfs_hidden_repair(snapshot, number);
        let data_region = match region_of(new_start, new_end, *sector_size) {
            Ok(range) => range,
            Err(refusal) => return Decision::Refuse(refusal),
        };
        steps.push(Step::new(
            StepKind::MovePartition {
                partition: number,
                source_lba: old_start,
                offset_sectors: displacement.sectors(),
                chunk,
                ntfs_hidden: ntfs,
            },
            vec![data_region],
        ));
    }
    steps.push(table_step);
    let stamp = match write_snapshot(snapshot, snapshot.stamp) {
        Ok(stamp) => stamp,
        Err(refusal) => return Decision::Refuse(refusal),
    };
    let occupancy = match occupancy_snapshot(snapshot, true) {
        Ok(occupancy) => occupancy,
        Err(refusal) => return Decision::Refuse(refusal),
    };
    let context = WriteContext::new(
        stamp,
        occupancy,
        GeometryExpectation::Compare(
            snapshot.target.sector_size(),
            vec![PartitionGeometry {
                number,
                start_lba: old_start,
                sectors: len,
            }],
        ),
    );
    let plan = Plan::write(steps, identity, context);
    let note = if new_start == old_start {
        format!(
            "maintained the GPT backup position or protective MBR while partition #{number} already starts at LBA {new_start} (verify with: diskedit layout {})",
            snapshot.target.display
        )
    } else {
        format!(
            "moved partition #{number} to LBA {new_start} (verify with: diskedit layout {})",
            snapshot.target.display
        )
    };
    finish(snapshot, plan, note)
}

/// 判定 `copy`：把源分区内容与条目复制到新起点，源保持不变。
pub fn copy_partition(snapshot: &EditSnapshot, request: &Request) -> Decision {
    let Command::Copy(copied) = request.command() else {
        return refuse_edit("copy reached with a different command");
    };
    if let Some(refusal) = precheck(snapshot, "copy", true) {
        return Decision::Refuse(refusal);
    }
    let Some(fingerprint) = snapshot.target.identity else {
        return Decision::Refuse(Refusal::IdentityUnprovable {
            why: "the target gives no comparable identity".to_owned(),
        });
    };
    let identity = match super::super::write_identity(fingerprint) {
        Ok(identity) => identity,
        Err(refusal) => return Decision::Refuse(refusal),
    };
    let Some(TableFacts::Gpt {
        header,
        entries,
        sector_size,
        total_bytes,
        readiness,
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
    let repaired = match repair::adopt(&mut table, readiness) {
        Ok(repaired) => repaired,
        Err(refusal) => return Decision::Refuse(refusal),
    };
    let Some(number) = resolve_number(snapshot, copied.partition) else {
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
    let entry = table.entries[index].clone();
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
    let mut clone = entry.clone();
    if let Some(name) = &copied.name {
        if let Err(refusal) = check_name(name) {
            return Decision::Refuse(refusal);
        }
        clone.name = diskedit_core::table::gpt::entries::PartitionName::from_str_lossy(name);
    }
    clone.starting_lba = new_start;
    clone.ending_lba = new_end;
    if !copied.keep_partuuid {
        clone.unique_partition_guid =
            unique_partition_guid(fingerprint, new_start, new_end, &table.entries);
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
            ntfs_hidden: needs_ntfs_hidden_repair(snapshot, number),
        },
        vec![data_region],
    );
    let table_step = table_step(TableFormat::Gpt, *sector_size, segments, snapshot.stamp);
    let stamp = match write_snapshot(snapshot, snapshot.stamp) {
        Ok(stamp) => stamp,
        Err(refusal) => return Decision::Refuse(refusal),
    };
    let occupancy = match occupancy_snapshot(snapshot, true) {
        Ok(occupancy) => occupancy,
        Err(refusal) => return Decision::Refuse(refusal),
    };
    let context = WriteContext::new(
        stamp,
        occupancy,
        GeometryExpectation::Compare(
            snapshot.target.sector_size(),
            vec![PartitionGeometry {
                number,
                start_lba: entry.starting_lba,
                sectors: len,
            }],
        ),
    );
    let plan = Plan::write(vec![data, table_step], identity, context);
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
        if allow_self && index == skip {
            continue;
        }
        let Some((used_start, used_end)) =
            diskedit_core::table::gpt::entries::occupies_range(entry)
        else {
            continue;
        };
        if !(end < used_start || start > used_end) {
            return Err(Refusal::PartitionOverlap {
                number: u32::try_from(index + 1)
                    .expect("observed GPT entry count is bounded by MAX_ENTRIES"),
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
    super::super::region_of_span(start, len)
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
            intent: crate::app::decide::TableWriteIntent::Edit,
            segment_size,
            stamp,
            segments,
        },
        regions,
    )
}

/// 搬移或复制的内容元数据是否需要按档案的 `move_repair` 修复 NTFS HiddenSectors。
///
/// 搬移与复制共用同一份内容分类：只看本次观察到的源内容，不各自另写族名判断。
fn needs_ntfs_hidden_repair(snapshot: &EditSnapshot, number: u32) -> bool {
    snapshot.view.find(number).is_some_and(|partition| {
        matches!(
            catalog::profile(partition.content).move_repair,
            MoveRepair::NtfsHiddenSectors
        )
    })
}

/// `copy` 不接受续跑：目标上已有未收尾记录一律拒绝。
fn finish_copy(snapshot: &EditSnapshot, plan: Result<Plan, Refusal>, note: String) -> Decision {
    let plan = match plan {
        Ok(plan) => plan,
        Err(refusal) => return Decision::Refuse(refusal),
    };
    if let Some(program) =
        super::super::plan::step::missing_step_program(plan.steps(), &snapshot.tools)
    {
        return Decision::Refuse(Refusal::ToolMissing { program });
    }
    match super::super::prior_admission(&snapshot.prior, || record_path(snapshot)) {
        super::super::PriorAdmission::Fresh => {}
        // `copy` 不接受续跑：即便是摘要相同的未收尾记录也拒绝。
        super::super::PriorAdmission::Resume(_) => {
            return Decision::Refuse(Refusal::RecordConflict {
                path: record_path(snapshot),
            });
        }
        super::super::PriorAdmission::Refused(refusal) => return Decision::Refuse(refusal),
    }
    Decision::Execute { plan, note }
}

/// 新 GPT 分区的 PARTUUID：由目标身份、区间与顺延序号确定性派生的 UUIDv8。
///
/// 同一目标身份与区间总派生出同一值；与表内已有条目的 GUID 冲突时序号顺延，
/// 保证新条目不与当前表内其它条目重号。派生值带 RFC 9562 的 v8 版本位与
/// RFC 变体位，不是随机 UUID。
fn derive_unique(
    identity: diskedit_core::fingerprint::Fingerprint,
    start: u64,
    end: u64,
    ordinal: u64,
) -> Guid {
    let mut hasher = Sha256::new();
    hasher.update(b"diskedit.partuuid.v1\0");
    hasher.update(identity.bytes());
    hasher.update(start.to_le_bytes());
    hasher.update(end.to_le_bytes());
    hasher.update(ordinal.to_le_bytes());
    let digest = hasher.finalize();
    let mut bytes = [0u8; 16];
    bytes.copy_from_slice(&digest[..16]);
    bytes[6] = (bytes[6] & 0x0f) | 0x80;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    Guid(bytes)
}

/// 为新区间挑选一个不与 `entries` 中已定义条目重号的派生 GUID。
fn unique_partition_guid(
    identity: diskedit_core::fingerprint::Fingerprint,
    start: u64,
    end: u64,
    entries: &[PartitionEntry],
) -> Guid {
    let mut ordinal = 0u64;
    loop {
        let candidate = derive_unique(identity, start, end, ordinal);
        let taken = entries.iter().any(|entry| {
            !entry.partition_type_guid.is_zero() && entry.unique_partition_guid == candidate
        });
        if !taken {
            return candidate;
        }
        ordinal = ordinal.wrapping_add(1);
    }
}

/// 判定 `add`。
pub fn add(snapshot: &EditSnapshot, request: &Request) -> Decision {
    let Command::Add(add) = request.command() else {
        return refuse_edit("add reached with a different command");
    };
    if let Some(refusal) = precheck(snapshot, "add", true) {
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
            readiness,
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
            let repaired = match repair::adopt(&mut table, readiness) {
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
                None => {
                    return Decision::Refuse(Refusal::PartitionTypeRequired { command: "add" });
                }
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
            let index = match table.add_slot(add.part_number, placed.start(), placed.end()) {
                Ok(index) => index,
                Err(error) => return refuse_edit(&error.to_string()),
            };
            let mut entries = table.entries.clone();
            entries[index] = edit::new_entry(
                placed.start(),
                placed.end(),
                type_guid,
                unique_partition_guid(identity, placed.start(), placed.end(), &entries),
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
                    snapshot,
                    TableFormat::Gpt,
                    *sector_size,
                    segments,
                    snapshot.stamp,
                    identity,
                ),
                AddPreview::new(number, placed, *sector_size),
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
                None => {
                    return Decision::Refuse(Refusal::PartitionTypeRequired { command: "add" });
                }
                Some(TypeSelector::Mbr(byte)) => byte,
                Some(TypeSelector::Guid(_)) => {
                    return refuse_edit(
                        "`--type-guid` with a GUID is a GPT type — an MBR entry takes a type byte like 0x83",
                    );
                }
            };
            let sectors = match sectors_ceil(add.size, snapshot.target.sector_size()) {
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
                snapshot.target.sector_size(),
                sectors,
                add.start,
            ) {
                Ok(range) => range,
                Err(error) => return refuse_edit(&error.to_string()),
            };
            let (bytes, number) = match edit::add_mbr(
                lba0,
                add.part_number,
                placed.start(),
                placed.end(),
                os_type,
                *total_lba,
            ) {
                Ok(result) => result,
                Err(error) => return refuse_edit(&error.to_string()),
            };
            let sector_size = bytes.len() as u64;
            let table_region = match super::super::region_of_span(0, sector_size) {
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
                    snapshot,
                    TableFormat::Mbr,
                    sector_size,
                    segments,
                    snapshot.stamp,
                    identity,
                ),
                AddPreview::new(number, placed, sector_size),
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
    if let Some(refusal) = precheck(snapshot, "delete", true) {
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
            readiness,
        } => {
            let mut table = GptTable {
                header: header.clone(),
                entries: entries.clone(),
                sector_size: *sector_size,
                total_bytes: *total_bytes,
            };
            let repaired = match repair::adopt(&mut table, readiness) {
                Ok(repaired) => repaired,
                Err(refusal) => return Decision::Refuse(refusal),
            };
            let Some(number) = resolve_number(snapshot, *partition) else {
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
                    snapshot,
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
            let Some(number) = resolve_number(snapshot, *partition) else {
                return refuse_edit("there is no partition to point `:last` at");
            };
            let bytes = match edit::delete_mbr(lba0, number) {
                Ok(bytes) => bytes,
                Err(error) => return refuse_edit(&error.to_string()),
            };
            let sector_size = lba0.len() as u64;
            let table_region = match super::super::region_of_span(0, sector_size) {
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
                    snapshot,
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
    if set.key != SetKey::Flag && set.type_guid.is_some() {
        return refuse_edit(&format!(
            "`--type-guid` only applies to `set flag`, not `set {}`",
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
    let table_property = !matches!(set.key, SetKey::Label | SetKey::Uuid);
    if let Some(refusal) = precheck(snapshot, "set", table_property) {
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
            readiness,
        } => {
            if matches!(set.key, SetKey::Label | SetKey::Uuid) {
                // 内容属性只写分区内容，不写 LBA0 或 GPT 元数据：不调用会产出表维护段的
                // adopt；表结构/分歧/隐藏条目与占用阻断已由 precheck 统一判定，PmbrPlan
                // 修复拒绝只约束写表路径，不约束内容属性写。
                let Some(number) = resolve_number(snapshot, set.partition) else {
                    return refuse_edit("there is no partition to point `:last` at");
                };
                return content_property(snapshot, number, set);
            }
            let original = GptTable {
                header: header.clone(),
                entries: entries.clone(),
                sector_size: *sector_size,
                total_bytes: *total_bytes,
            };
            let mut table = original.clone();
            let repaired = match repair::adopt(&mut table, readiness) {
                Ok(repaired) => repaired,
                Err(refusal) => return Decision::Refuse(refusal),
            };
            set_gpt(
                snapshot,
                set,
                identity,
                original,
                table,
                repaired.protective_mbr,
            )
        }
        TableFacts::Mbr { lba0, .. } => set_mbr(snapshot, set, identity, lba0),
    }
}

fn set_gpt(
    snapshot: &EditSnapshot,
    set: &SetRequest,
    identity: diskedit_core::fingerprint::Fingerprint,
    original: GptTable,
    table: GptTable,
    protective_mbr: Option<Vec<u8>>,
) -> Decision {
    if let Some(refusal) = table_admission(snapshot) {
        return Decision::Refuse(refusal);
    }
    let Some(number) = resolve_number(snapshot, set.partition) else {
        return refuse_edit("there is no partition to point `:last` at");
    };
    let index = match table.live_index(number) {
        Ok(index) => index,
        Err(error) => return refuse_edit(&error.to_string()),
    };
    let mut entries = table.entries.clone();
    let mut esp_without_type = false;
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
                "type set on partition #{number} to {} (verify with: diskedit layout {})",
                guid.to_text(),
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
            let type_guid = match set.type_guid {
                None => None,
                Some(TypeSelector::Guid(guid)) => Some(guid),
                Some(TypeSelector::Mbr(_)) => {
                    return refuse_edit(
                        "`--type-guid 0xNN` is an MBR type byte — a GPT entry takes a GUID",
                    );
                }
            };
            esp_without_type = flag == GptFlag::Esp && type_guid.is_none();
            if let Err(error) = edit::apply_gpt_flag(&mut entries[index], flag, on, type_guid) {
                return refuse_edit(&error.to_string());
            }
            if esp_without_type {
                format!(
                    "GPT esp/boot selects the ESP type and has no separate attribute bit; \
                     partition #{number} type was left unchanged ({})",
                    entries[index].partition_type_guid.to_text()
                )
            } else if type_guid.is_some() {
                format!(
                    "flag {}={} on partition #{number}; type set to {}",
                    set.value,
                    set.state,
                    entries[index].partition_type_guid.to_text()
                )
            } else {
                format!("flag {}={} on partition #{number}", set.value, set.state)
            }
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
    let arrays_are_canonical = match &snapshot.view {
        TableView::Gpt(view) => {
            let backup = segments.first().map(|segment| segment.region);
            let primary = segments.get(2).map(|segment| segment.region);
            view.entry_arrays == [primary, backup]
        }
        TableView::Mbr(_) | TableView::None | TableView::Damaged { .. } => false,
    };
    if esp_without_type
        && protective_mbr.is_none()
        && original.header == table.header
        && original.entries == entries
        && arrays_are_canonical
        && matches!(&snapshot.view, TableView::Gpt(view) if view.readiness.is_clean() && !view.reserved_damaged)
    {
        if let Some(decision) = noop_blocked_by_record(snapshot) {
            return decision;
        }
        return Decision::Unchanged {
            note: format!("{note} — nothing to write"),
        };
    }
    repair::append_protective(&mut segments, protective_mbr);
    finish(
        snapshot,
        table_plan(
            snapshot,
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
    if let Some(refusal) = table_admission(snapshot) {
        return Decision::Refuse(refusal);
    }
    let Some(number) = resolve_number(snapshot, set.partition) else {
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
                        "type set on partition #{number} to 0x{byte:02X} (verify with: diskedit layout {})",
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
            if flag == MbrFlag::Hidden && set.type_guid.is_some() {
                return Decision::Refuse(Refusal::ArgumentOutOfRange {
                    what:
                        "`set flag hidden` changes the MBR type byte and cannot be combined with \
                           `--type-guid`; choose one type write"
                            .to_owned(),
                });
            }
            let bytes = match flag {
                MbrFlag::Boot => match edit::set_mbr_boot(lba0, number, on) {
                    Ok(bytes) => bytes,
                    Err(error) => return refuse_edit(&error.to_string()),
                },
                MbrFlag::Hidden => match edit::set_mbr_hidden(lba0, number, on) {
                    Ok(Some(bytes)) => bytes,
                    Ok(None) => {
                        if let Some(decision) = noop_blocked_by_record(snapshot) {
                            return decision;
                        }
                        let current = match edit::mbr_partition_type(lba0, number) {
                            Ok(kind) => kind,
                            Err(error) => return refuse_edit(&error.to_string()),
                        };
                        return Decision::Unchanged {
                            note: format!(
                                "flag hidden={} on partition #{number}; type is 0x{current:02X}",
                                set.state
                            ),
                        };
                    }
                    Err(error) => return refuse_edit(&error.to_string()),
                },
            };
            let bytes = if let Some(selector) = set.type_guid {
                let TypeSelector::Mbr(os_type) = selector else {
                    return refuse_edit(
                        "`--type-guid` with a GUID is a GPT type — an MBR entry takes a type byte like 0x83",
                    );
                };
                match edit::set_mbr_type(&bytes, number, os_type) {
                    Ok(updated) => updated,
                    Err(error) => return refuse_edit(&error.to_string()),
                }
            } else {
                bytes
            };
            let final_type = match edit::mbr_partition_type(&bytes, number) {
                Ok(kind) => kind,
                Err(error) => return refuse_edit(&error.to_string()),
            };
            note = format!(
                "flag {}={} on partition #{number}; type is 0x{final_type:02X}",
                set.value, set.state
            );
            bytes
        }
        SetKey::Name | SetKey::Label | SetKey::Uuid => {
            unreachable!("上面的分派已经拦下这些属性")
        }
    };
    let sector_size = lba0.len() as u64;
    let table_region = match super::super::region_of_span(0, sector_size) {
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
            snapshot,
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
) -> Result<edit::LbaExtent, EditError> {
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

fn resolve_number(snapshot: &EditSnapshot, selector: PartitionSelector) -> Option<u32> {
    snapshot
        .view
        .resolve_selector(selector)
        .map(|partition| partition.number)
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

    let kind = StepKind::SetProperty {
        partition: number,
        property,
        value: value.clone(),
        content,
    };
    // 顺序：能力与工具存在性先判，参数容量（卷标字段、UUID 形状）后判。
    // 工具集合覆盖写程序与写后回读程序；观察结果缺失某项也按不可用处理。
    if let Some(program) = super::super::plan::step::missing_step_program(
        &[Step::new(kind.clone(), Vec::new())],
        &snapshot.tools,
    ) {
        return Decision::Refuse(Refusal::ToolMissing { program });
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

    if partition.number != 0 && partition.base_bytes == 0 {
        return Decision::Refuse(Refusal::GeometryUnknown {
            why: format!(
                "partition #{} content range starts at byte 0, which is the table area",
                partition.number
            ),
        });
    }
    let region = match super::super::region_of_span(partition.base_bytes, partition.bytes) {
        Ok(region) => region,
        Err(refusal) => return Decision::Refuse(refusal),
    };
    let step = Step::new(kind, vec![region]);
    let fingerprint = snapshot.target.identity.expect("身份在 set 入口已核对");
    let identity = match super::super::write_identity(fingerprint) {
        Ok(identity) => identity,
        Err(refusal) => return Decision::Refuse(refusal),
    };
    let geometry = match snapshot.view.find(number) {
        Some(partition) => {
            let sector = snapshot.target.sector_size();
            let Some(start_lba) = partition.base_bytes.checked_div(sector) else {
                return Decision::Refuse(geometry_refusal("the sector size is zero"));
            };
            let Some(sectors) = partition.bytes.checked_div(sector) else {
                return Decision::Refuse(geometry_refusal("the sector size is zero"));
            };
            if sectors == 0 {
                return Decision::Refuse(geometry_refusal(
                    "the selected partition is shorter than one sector",
                ));
            }
            GeometryExpectation::Compare(
                snapshot.target.sector_size(),
                vec![PartitionGeometry {
                    number,
                    start_lba,
                    sectors,
                }],
            )
        }
        None => {
            return Decision::Refuse(Refusal::PartitionMissing { number });
        }
    };
    let stamp = match write_snapshot(snapshot, snapshot.stamp) {
        Ok(stamp) => stamp,
        Err(refusal) => return Decision::Refuse(refusal),
    };
    // 内容属性步骤不重写分区表：只复核选中分区，不要求完整表外集合 Known。
    let occupancy = match occupancy_snapshot(snapshot, false) {
        Ok(occupancy) => occupancy,
        Err(refusal) => return Decision::Refuse(refusal),
    };
    let context = WriteContext::new(stamp, occupancy, geometry);
    finish(
        snapshot,
        Plan::write(vec![step], identity, context),
        format!(
            "set {} on partition #{number} ({})",
            set.key.as_str(),
            content.as_str()
        ),
    )
}

/// 表写准入：任一现存分区被占用、表不可编辑或表形态未知时拒绝。
fn table_admission(snapshot: &EditSnapshot) -> Option<Refusal> {
    crate::app::decide::admission::table::admit_table_write(
        &snapshot.view,
        &snapshot.table_partitions,
    )
}

/// 公共前置：分区节点、表形态、占用；表写还需任一现存分区都未被占用。
fn precheck(snapshot: &EditSnapshot, command: &str, table_write: bool) -> Option<Refusal> {
    if snapshot.is_partition_node {
        return Some(Refusal::PartitionNodeTarget {
            command: command.to_owned(),
            target: snapshot.target.display.clone(),
        });
    }
    if matches!(snapshot.view, TableView::None) {
        return Some(Refusal::TableMissing);
    }
    if let Some(refusal) = table_admission(snapshot) {
        return Some(refusal);
    }
    if let Some(refusal) = crate::app::decide::admission::usage::admit_usage(
        &snapshot.occupancy,
        snapshot.partition_usage.as_ref(),
    )
    .map(crate::app::decide::admission::usage::UsageBlock::into_refusal)
    {
        return Some(refusal);
    }
    if table_write
        && let Err(block) = crate::app::decide::admission::usage::admit_partition_usage_set(
            &snapshot.table_partitions,
        )
    {
        return Some(block.into_refusal());
    }
    None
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
        return super::super::report_value::decision(
            Report::Add(preview),
            vec![Step::new(StepKind::Inspect, Vec::new())],
        );
    }
    finish(snapshot, plan, note)
}

/// 组装执行计划，并处理未收尾记录的同计划续跑/异计划冲突。
fn finish(snapshot: &EditSnapshot, plan: Result<Plan, Refusal>, note: String) -> Decision {
    let mut plan = match plan {
        Ok(plan) => plan,
        Err(refusal) => return Decision::Refuse(refusal),
    };
    if let Some(program) =
        super::super::plan::step::missing_step_program(plan.steps(), &snapshot.tools)
    {
        return Decision::Refuse(Refusal::ToolMissing { program });
    }
    let resumed = match super::super::admit_prior_plan(
        &snapshot.prior,
        plan.request_digest(),
        snapshot.target.identity,
        || record_path(snapshot),
    ) {
        Ok(resumed) => resumed,
        Err(refusal) => return Decision::Refuse(refusal),
    };
    if resumed {
        let Some(bytes) = snapshot.record.bytes.as_deref() else {
            return Decision::Refuse(Refusal::RecordConflict {
                path: record_path(snapshot),
            });
        };
        plan.mark_resumed_scene(bytes);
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

fn noop_blocked_by_record(snapshot: &EditSnapshot) -> Option<Decision> {
    super::super::existing_record_blocks_noop(&snapshot.prior, snapshot.target.identity, || {
        record_path(snapshot)
    })
}

/// 本次观察得到的占用现场；受影响分区的使用事实按 `Device`/`ImageContent` 原样带上。
fn occupancy_snapshot(
    snapshot: &EditSnapshot,
    table_write: bool,
) -> Result<OccupancySnapshot, Refusal> {
    let extra_partitions = if table_write {
        match &snapshot.table_partitions {
            crate::app::observe::Probe::Known(partitions) => partitions.clone(),
            crate::app::observe::Probe::Unknown { why } => {
                return Err(Refusal::OccupancyUnknown {
                    why: format!("the target's partition usage is incomplete: {why}"),
                });
            }
        }
    } else {
        Vec::new()
    };
    let partition = snapshot.partition_usage.as_ref().cloned();
    Ok(OccupancySnapshot {
        scope: OccupancyScope::Target,
        occupancy: snapshot.occupancy.clone(),
        partition,
        // 表写可能覆盖每个现存表项；执行端按编号逐项重探，镜像项按当前偏移定位。
        extra_partitions,
    })
}

fn write_snapshot(
    snapshot: &EditSnapshot,
    digest: [u8; 32],
) -> Result<diskedit_core::table::TableSnapshot, Refusal> {
    let regions = crate::app::observe::new::stamp_regions(
        snapshot.target.bytes,
        snapshot.target.sector_size(),
        &snapshot.view,
    )
    .map_err(|error| Refusal::GeometryUnknown {
        why: error.to_string(),
    })?;
    Ok(diskedit_core::table::TableSnapshot::from_digest(
        digest, regions,
    ))
}

fn table_plan(
    snapshot: &EditSnapshot,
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
            intent: crate::app::decide::TableWriteIntent::Edit,
            segment_size,
            stamp,
            segments,
        },
        regions,
    );
    // 表编辑不移动既有分区：逐号核对所有仍在使用的旧表项，防止覆盖外部几何改动。
    let mut geometry = Vec::new();
    for partition in snapshot.view.partitions() {
        let sectors = span_sectors(partition.first_lba, partition.last_lba).ok_or_else(|| {
            Refusal::GeometryUnknown {
                why: format!("partition {} has an inverted LBA span", partition.number),
            }
        })?;
        geometry.push(PartitionGeometry {
            number: partition.number,
            start_lba: partition.first_lba,
            sectors,
        });
    }
    let sector_size = snapshot.target.sector_size();
    let expectation = if geometry.is_empty() {
        // 空表新增首个分区没有旧项几何可比；整表摘要仍覆盖外部表改动。
        GeometryExpectation::NewTable(sector_size)
    } else {
        GeometryExpectation::Compare(sector_size, geometry)
    };
    let context = WriteContext::new(
        write_snapshot(snapshot, snapshot.stamp)?,
        occupancy_snapshot(snapshot, true)?,
        expectation,
    );
    Plan::write(vec![step], super::super::write_identity(identity)?, context)
}

#[cfg(test)]
mod tests {
    use diskedit_core::region::Region;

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

    use std::path::PathBuf;

    use diskedit_core::fingerprint::Fingerprint;
    use diskedit_core::fs::ContentKind;
    use diskedit_core::policy::gpt::GptReadiness;
    use diskedit_core::table::Guid;
    use diskedit_core::table::gpt::entries::{PartitionEntry, PartitionName};
    use diskedit_core::table::gpt::header::GptHeader;
    use diskedit_core::table::gpt::parse::GptEvidence;
    use diskedit_core::table::mbr::primary::{MBR_ENTRY_BASE, MBR_SIGNATURE_OFFSET};

    use crate::app::decide::{Decision, StepKind};
    use crate::app::observe::edit::TableFacts;
    use crate::app::observe::records::RecordState;
    use crate::app::observe::table::{GptView, MbrView, PartitionView, TableView};
    use crate::app::observe::{
        Command, EditSnapshot, PartitionSelector, PriorRecord, PriorState, Request, SetKey,
        SetRequest, TargetFacts, TargetSpec, TypeSelector,
    };
    use crate::platform::{Occupancy, TargetKind};

    const NOOP_IDENTITY: Fingerprint = Fingerprint::strong([0x42; 32]);

    fn noop_partition(number: u32, first_lba: u64, last_lba: u64) -> PartitionView {
        PartitionView {
            number,
            first_lba,
            last_lba,
            type_text: "0x0C".to_owned(),
            name: String::new(),
            base_bytes: first_lba * 512,
            bytes: (last_lba - first_lba + 1) * 512,
            content: ContentKind::Unknown,
        }
    }

    fn noop_snapshot(view: TableView, facts: TableFacts) -> EditSnapshot {
        EditSnapshot {
            target: TargetFacts {
                display: "disk.img".to_owned(),
                path: PathBuf::from("disk.img"),
                bytes: 4096 * 512,
                kind: TargetKind::File,
                geometry: crate::app::observe::GeometryContext::fixed(
                    512,
                    crate::app::observe::SectorSource::ImageDefault,
                )
                .expect("测试扇区应合法"),
                identity: Some(NOOP_IDENTITY),
                is_partition_node: Some(false),
            },
            occupancy: Occupancy::Idle,
            record: RecordState {
                directory: Some(PathBuf::from("state/images/test")),
                directory_exists: true,
                file: Some(PathBuf::from("state/images/test/record")),
                bytes: None,
                unavailable: None,
            },
            prior: PriorState::Absent,
            view,
            facts: Some(facts),
            stamp: [0; 32],
            is_partition_node: false,
            partition_usage: None,
            table_partitions: crate::app::observe::Probe::Known(Vec::new()),
            tools: Vec::new(),
        }
    }

    fn set_pending_record(snapshot: &mut EditSnapshot) {
        snapshot.prior = PriorState::Present(PriorRecord {
            target: NOOP_IDENTITY,
            plan_digest: [0xD; 32],
            pending: true,
            intent: None,
            table_preimage: false,
            create_intent: false,
            relocation_chunk: None,
        });
    }

    fn assert_pending_blocks_noop(snapshot: &mut EditSnapshot, decision: Decision) {
        assert!(
            matches!(decision, Decision::Unchanged { .. }),
            "无记录时该请求应是 no-op：{decision:?}"
        );
        set_pending_record(snapshot);
    }

    fn gpt_flag_request() -> Request {
        Request::new(
            TargetSpec::new("disk.img", None),
            Command::Set(SetRequest {
                partition: PartitionSelector::Number(1),
                key: SetKey::Flag,
                value: "boot".to_owned(),
                state: "on".to_owned(),
                random: false,
                type_guid: None,
            }),
        )
    }

    fn gpt_esp_snapshot_from_real_bytes(
        last_usable_lba: u64,
        backup_lba: u64,
        pmbr_stale: bool,
    ) -> EditSnapshot {
        gpt_snapshot_with_pmbr_size(last_usable_lba, backup_lba, pmbr_stale, None)
    }

    fn gpt_snapshot_with_pmbr_size(
        last_usable_lba: u64,
        backup_lba: u64,
        pmbr_stale: bool,
        pmbr_size: Option<u32>,
    ) -> EditSnapshot {
        let total_bytes: u64 = 4096 * 512;
        let sector_size: u64 = 512;
        let content =
            diskedit_core::table::create::gpt_content(total_bytes, sector_size, Guid([0x55; 16]))
                .expect("GPT content");
        let layout = content.layout;
        let mut bytes = vec![0u8; total_bytes as usize];
        for segment in &content.segments {
            let start = segment.region.start() as usize;
            let end = segment.region.end() as usize;
            bytes[start..end].copy_from_slice(&segment.bytes);
        }
        let base_header = GptHeader::parse(&bytes[512..1024]).expect("primary header");
        let entry = PartitionEntry {
            partition_type_guid: Guid([0x0C; 16]),
            unique_partition_guid: Guid([0x01; 16]),
            starting_lba: 2048,
            ending_lba: 3071,
            attributes: 0,
            name: PartitionName::EMPTY,
            tail: Vec::new(),
        };
        let mut entries = vec![PartitionEntry::EMPTY; 128];
        entries[0] = entry;
        let table = diskedit_core::table::edit::GptTable {
            header: base_header,
            entries: entries.clone(),
            sector_size,
            total_bytes,
        };
        let segments = table.segments(&entries).expect("table segments");
        for segment in &segments {
            let start = segment.region.start() as usize;
            let end = segment.region.end() as usize;
            bytes[start..end].copy_from_slice(&segment.bytes);
        }
        if backup_lba != 4095 {
            bytes[512 + 32..512 + 40].copy_from_slice(&backup_lba.to_le_bytes());
        }
        if last_usable_lba != 4062 {
            bytes[512 + 48..512 + 56].copy_from_slice(&last_usable_lba.to_le_bytes());
        }
        if backup_lba != 4095 || last_usable_lba != 4062 {
            bytes[512 + 16..512 + 20].fill(0);
            let crc = diskedit_core::table::crc32(&bytes[512..512 + 92]);
            bytes[512 + 16..512 + 20].copy_from_slice(&crc.to_le_bytes());
        }
        let mut lba0 = diskedit_core::table::create::protective_mbr_image(&[0u8; 512], 4096);
        if let Some(size) = pmbr_size {
            lba0[MBR_ENTRY_BASE + 12..MBR_ENTRY_BASE + 16].copy_from_slice(&size.to_le_bytes());
        } else if pmbr_stale {
            lba0[MBR_ENTRY_BASE + 12..MBR_ENTRY_BASE + 16].copy_from_slice(&32u32.to_le_bytes());
        }
        bytes[..512].copy_from_slice(&lba0);

        let primary_array_start = layout.primary_array().start() as usize;
        let backup_array_start = layout.backup_array().start() as usize;
        let primary_array = &bytes[primary_array_start..primary_array_start + 128 * 128];
        let backup_array = &bytes[backup_array_start..backup_array_start + 128 * 128];
        let primary_header_bytes = &bytes[512..1024];
        let backup_header_bytes = &bytes[4095 * 512..4096 * 512];
        let GptEvidence::Usable(copy) = diskedit_core::table::gpt::parse::classify(
            primary_header_bytes,
            primary_array,
            backup_header_bytes,
            backup_array,
            4095,
            sector_size,
        ) else {
            panic!("fixture GPT must classify usable");
        };
        let pmbr_plan =
            diskedit_core::policy::gpt::PmbrPlan::derive(&lba0, total_bytes, sector_size);
        let readiness = GptReadiness::derive(&copy, &pmbr_plan, 4095, sector_size);
        let primary_region = segments.get(2).map(|segment| segment.region);
        let backup_region = segments.first().map(|segment| segment.region);
        let view_partitions = copy
            .entries
            .iter()
            .enumerate()
            .filter(|(_, entry)| !entry.partition_type_guid.is_zero())
            .map(|(index, entry)| {
                let mut part = noop_partition(
                    u32::try_from(index + 1).expect("entry index fits u32"),
                    entry.starting_lba,
                    entry.ending_lba,
                );
                part.type_text = entry.partition_type_guid.to_text();
                part
            })
            .collect();
        noop_snapshot(
            TableView::Gpt(GptView {
                sector_size,
                disk_guid: copy.header.disk_guid.to_text(),
                last_usable_lba: copy.header.last_usable_lba,
                partitions: view_partitions,
                reserved_damaged: false,
                issues: copy.issues.clone(),
                readiness: readiness.clone(),
                stamp_regions: Vec::new(),
                entry_arrays: [primary_region, backup_region],
                unadopted_entries: false,
            }),
            TableFacts::Gpt {
                header: copy.header,
                entries: copy.entries,
                sector_size,
                total_bytes,
                readiness,
            },
        )
    }

    fn gpt_esp_snapshot_clean() -> EditSnapshot {
        gpt_esp_snapshot_from_real_bytes(4062, 4095, false)
    }

    #[test]
    fn pmbr_inconsistent_blocks_table_writes_but_allows_content_only_commands() {
        use crate::app::observe::filesystem::FilesystemSnapshot;
        use crate::app::observe::{AddRequest, Alignment, ResizeRequest, SizeSpec, TargetSpec};
        use diskedit_core::fs::{ContentKind, FsKind, MkfsKind};

        let edit_snap = gpt_snapshot_with_pmbr_size(4062, 4095, false, Some(5000));
        assert!(
            matches!(
                edit_snap.facts,
                Some(TableFacts::Gpt { ref readiness, .. })
                    if readiness.refusal_error().is_some()
            ),
            "夹具的 PmbrPlan 必须是 Refuse"
        );
        assert_eq!(
            edit_snap.view.write_blocker(),
            None,
            "PMBR 修复拒绝不是内容写命令的几何阻断：{:?}",
            edit_snap.view.write_blocker()
        );

        let selected_view = edit_snap.view.partitions()[0].clone();
        let selected = crate::app::observe::filesystem::PartitionFacts {
            number: selected_view.number,
            base_bytes: selected_view.base_bytes,
            bytes: selected_view.bytes,
            content: ContentKind::Filesystem(FsKind::Ext),
        };
        let mkfs_kind = StepKind::MakeFilesystem {
            partition: 1,
            filesystem: MkfsKind::Ext4,
            label: None,
        };
        let grow_kind = StepKind::GrowFilesystem {
            partition: 1,
            filesystem: FsKind::Ext,
            bytes: selected.bytes,
        };
        let mut tools = Vec::new();
        for program in mkfs_kind
            .required_programs()
            .into_iter()
            .chain(grow_kind.required_programs())
        {
            if !tools.iter().any(|(known, _)| *known == program) {
                tools.push((program, true));
            }
        }
        let fs_snapshot = FilesystemSnapshot {
            target: edit_snap.target.clone(),
            view: edit_snap.view.clone(),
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
            selected: Some(selected),
            tools,
            partition_usage: None,
            mount: None,
            stamp: [0; 32],
            carrier: crate::app::observe::CarrierStatus::Absent,
        };
        let mkfs_request = Request::new(
            TargetSpec::new("disk.img", Some(PartitionSelector::Number(1))),
            Command::Mkfs {
                partition: Some(PartitionSelector::Number(1)),
                filesystem: MkfsKind::Ext4,
                label: None,
            },
        );
        let mkfs_decision = crate::app::decide::command::mkfs::decide(&fs_snapshot, &mkfs_request);
        assert!(
            matches!(mkfs_decision, Decision::Execute { .. }),
            "PMBR Refuse 不得阻断不写表的 mkfs：{mkfs_decision:?}"
        );

        let fs_only_request = Request::new(
            TargetSpec::new("disk.img", Some(PartitionSelector::Number(1))),
            Command::Resize(ResizeRequest {
                partition: Some(PartitionSelector::Number(1)),
                size: Some(SizeSpec::Grow),
                end: None,
                grow_to_end: false,
                align: None,
                allow_move: false,
                chunk: None,
                grow_lv: false,
                lv: None,
                no_fs: false,
                fs_only: true,
                dry_run: false,
            }),
        );
        let fs_only_decision =
            crate::app::decide::command::resize::decide_filesystem(&fs_snapshot, &fs_only_request);
        assert!(
            matches!(fs_only_decision, Decision::Execute { .. }),
            "PMBR Refuse 不得阻断不写表的 resize --fs-only：{fs_only_decision:?}"
        );

        let add_request = Request::new(
            TargetSpec::new("disk.img", None),
            Command::Add(AddRequest {
                size: 32 * 512,
                start: None,
                align: Alignment::None,
                part_number: None,
                name: None,
                type_guid: Some(TypeSelector::Mbr(0x83)),
                dry_run: false,
            }),
        );
        let delete_request = Request::new(
            TargetSpec::new("disk.img", Some(PartitionSelector::Number(1))),
            Command::Delete {
                partition: PartitionSelector::Number(1),
            },
        );
        let move_request = Request::new(
            TargetSpec::new("disk.img", Some(PartitionSelector::Number(1))),
            Command::Move(crate::app::observe::MoveRequest {
                partition: PartitionSelector::Number(1),
                start: StartSpec::Lba(1024),
                align: Alignment::None,
                chunk: None,
            }),
        );
        for decision in [
            super::add(&edit_snap, &add_request),
            super::set(&edit_snap, &gpt_flag_request()),
            super::delete(&edit_snap, &delete_request),
            super::move_partition(&edit_snap, &move_request),
        ] {
            let Decision::Refuse(refusal @ Refusal::TableDamaged { .. }) = decision else {
                panic!("写表 add/set 必须因 PmbrPlan::Refuse 拒绝：{decision:?}");
            };
            assert_eq!(
                crate::app::report::exit::exit_of_refusal(&refusal),
                crate::app::report::exit::REFUSED,
                "{refusal:?}"
            );
            let Refusal::TableDamaged { why } = &refusal else {
                unreachable!("already matched Refusal::TableDamaged above");
            };
            assert!(
                why.to_ascii_lowercase().contains("protective mbr"),
                "拒绝理由必须说明保护 MBR 原因：{why}"
            );
        }
    }

    fn execute_table_segments(
        decision: Decision,
    ) -> Vec<super::super::super::plan::step::TableSegment> {
        let Decision::Execute { plan, .. } = decision else {
            panic!("修复请求必须继续生成执行计划：{decision:?}");
        };
        let mut segments = Vec::new();
        for step in plan.steps() {
            if let StepKind::WriteTable {
                segments: written, ..
            } = &step.kind
            {
                segments.extend(written.iter().cloned());
            }
        }
        segments
    }

    #[test]
    fn a_property_write_without_the_write_or_readback_program_is_refused() {
        let mut snapshot = gpt_esp_snapshot_clean();
        if let TableView::Gpt(view) = &mut snapshot.view {
            view.partitions[0].content = ContentKind::Filesystem(diskedit_core::fs::FsKind::Ext);
        }
        snapshot.tools = Vec::new();
        let request = Request::new(
            TargetSpec::new("disk.img", None),
            Command::Set(SetRequest {
                partition: PartitionSelector::Number(1),
                key: SetKey::Label,
                value: "DATA".to_owned(),
                state: String::new(),
                random: false,
                type_guid: None,
            }),
        );
        let decision = super::set(&snapshot, &request);
        let Decision::Refuse(Refusal::ToolMissing { program }) = decision else {
            panic!("missing label program must refuse before planning: {decision:?}");
        };
        assert_eq!(
            program,
            diskedit_core::fs::Program::from_kind(diskedit_core::fs::ProgramKind::Tune2fs)
        );
    }

    #[test]
    fn gpt_esp_without_type_is_noop_but_a_pending_record_still_blocks_it() {
        let mut snapshot = gpt_esp_snapshot_clean();
        let request = gpt_flag_request();
        let decision = super::set(&snapshot, &request);
        let Decision::Unchanged { note } = &decision else {
            panic!("无需修复时应为 unchanged：{decision:?}");
        };
        assert!(note.contains("type was left unchanged"), "{note}");
        assert_pending_blocks_noop(&mut snapshot, decision);

        let decision = super::set(&snapshot, &request);
        assert!(
            matches!(decision, Decision::Refuse(Refusal::RecordConflict { .. })),
            "pending 记录存在时 ESP no-op 必须走既有守卫：{decision:?}"
        );
    }

    #[test]
    fn gpt_esp_noop_does_not_swallow_protective_mbr_repair() {
        let snapshot = gpt_esp_snapshot_from_real_bytes(4062, 4095, true);
        let Some(TableFacts::Gpt { readiness, .. }) = &snapshot.facts else {
            unreachable!();
        };
        assert!(readiness.refusal_error().is_none());
        assert!(
            !readiness.is_clean(),
            "PMBR SizeInLBA 陈旧必须使 readiness 非 Clean"
        );

        let segments = execute_table_segments(super::set(&snapshot, &gpt_flag_request()));
        assert!(
            segments.iter().any(|segment| segment.region.start() == 0),
            "PMBR 修复段不得被 ESP no-op 吞掉：{segments:?}"
        );
    }

    #[test]
    fn gpt_esp_noop_does_not_swallow_backup_position_maintenance() {
        let snapshot = gpt_esp_snapshot_from_real_bytes(4062, 2047, false);
        let segments = execute_table_segments(super::set(&snapshot, &gpt_flag_request()));
        assert_eq!(segments.len(), 4, "主备头与主备数组都应写入：{segments:?}");
        let primary_header = segments
            .iter()
            .find(|segment| segment.region.start() == 512)
            .expect("主头段");
        let written_last_usable = u64::from_le_bytes(
            primary_header.bytes[48..56]
                .try_into()
                .expect("LastUsableLBA 字段在界内"),
        );
        assert_eq!(
            written_last_usable, 4062,
            "备份指针陈旧维护必须把可用区上界重算为容器末端减跨度减一"
        );

        // 主头 LastUsable 与备份不一致时同时出现 BackupLbaStale 与 CopiesDiverge：分歧优先拒绝。
        let diverging = gpt_esp_snapshot_from_real_bytes(4000, 2047, false);
        assert!(
            matches!(
                super::set(&diverging, &gpt_flag_request()),
                Decision::Refuse(Refusal::TableDamaged { .. })
            ),
            "BackupLbaStale 不得掩盖伴随的 CopiesDiverge"
        );
    }

    #[test]
    fn move_to_the_current_start_with_a_pending_record_is_a_conflict() {
        let mut snapshot = gpt_esp_snapshot_clean();
        let request = Request::new(
            TargetSpec::new("disk.img", None),
            Command::Move(crate::app::observe::MoveRequest {
                partition: PartitionSelector::Number(1),
                start: StartSpec::Lba(2048),
                align: Alignment::None,
                chunk: None,
            }),
        );
        let decision = super::move_partition(&snapshot, &request);
        assert_pending_blocks_noop(&mut snapshot, decision);
        let decision = super::move_partition(&snapshot, &request);
        assert!(
            matches!(decision, Decision::Refuse(Refusal::RecordConflict { .. })),
            "pending 记录存在时 move no-op 不得成功：{decision:?}"
        );
    }

    #[test]
    fn mbr_add_uses_4k_total_lba_and_plan_sector_size() {
        let sector_size = 4096u64;
        let total_lba = 2048u64;
        let mut lba0 = vec![0u8; sector_size as usize];
        lba0[510] = 0x55;
        lba0[511] = 0xAA;
        let view = TableView::Mbr(MbrView {
            sector_size,
            partitions: Vec::new(),
            damage: None,
            stamp_regions: Vec::new(),
        });
        let mut snapshot = noop_snapshot(
            view,
            TableFacts::Mbr {
                lba0: lba0.clone(),
                total_lba,
            },
        );
        snapshot.target.geometry = crate::app::observe::GeometryContext::fixed(
            sector_size,
            crate::app::observe::SectorSource::TableProbed,
        )
        .expect("4K 扇区应合法");
        snapshot.target.bytes = total_lba * sector_size;
        let request = Request::new(
            TargetSpec::new("disk.img", None),
            Command::Add(crate::app::observe::AddRequest {
                size: 100 * sector_size,
                start: Some(crate::app::observe::StartSpec::Lba(2047)),
                align: crate::app::observe::Alignment::None,
                part_number: None,
                name: None,
                type_guid: Some(crate::app::observe::TypeSelector::Mbr(0x83)),
                dry_run: true,
            }),
        );
        let decision = super::add(&snapshot, &request);
        let Decision::Refuse(Refusal::TableEdit { why }) = decision else {
            panic!("LBA 2047..2146 应越过 2048 个 4K 扇区：{decision:?}");
        };
        assert!(why.contains("outside the usable range 1..2047"), "{why}");

        let request = Request::new(
            TargetSpec::new("disk.img", None),
            Command::Add(crate::app::observe::AddRequest {
                size: 100 * sector_size,
                start: Some(crate::app::observe::StartSpec::Lba(100)),
                align: crate::app::observe::Alignment::None,
                part_number: None,
                name: None,
                type_guid: Some(crate::app::observe::TypeSelector::Mbr(0x83)),
                dry_run: false,
            }),
        );
        let decision = super::add(&snapshot, &request);
        let Decision::Execute { plan, .. } = decision else {
            panic!("4K 范围内的新增应生成计划：{decision:?}");
        };
        let table_steps: Vec<_> = plan
            .steps()
            .iter()
            .filter_map(|step| match &step.kind {
                StepKind::WriteTable {
                    segment_size,
                    segments,
                    ..
                } => Some((segment_size, segments)),
                StepKind::Inspect
                | StepKind::Check { .. }
                | StepKind::ListRecords
                | StepKind::VerifyRecord { .. }
                | StepKind::ScanRecords
                | StepKind::SetProperty { .. }
                | StepKind::MakeFilesystem { .. }
                | StepKind::GrowFilesystem { .. }
                | StepKind::ShrinkFilesystem { .. }
                | StepKind::RebuildSwap { .. }
                | StepKind::GrowFilesystemOnline { .. }
                | StepKind::ShrinkFilesystemOnline { .. }
                | StepKind::LvmPvShrink { .. }
                | StepKind::LvmGrowChain { .. }
                | StepKind::CopyPartition { .. }
                | StepKind::MovePartition { .. }
                | StepKind::RefreshKernelView { .. }
                | StepKind::RecoverRecords { .. } => None,
            })
            .collect();
        assert_eq!(table_steps.len(), 1);
        let (segment_size, segments) = table_steps[0];
        assert_eq!(segment_size, &4096);
        assert_eq!(segments[0].region.start(), 0);
        assert_eq!(segments[0].region.len(), 4096);
        let record = &segments[0].bytes[MBR_ENTRY_BASE + 8..MBR_ENTRY_BASE + 16];
        assert_eq!(&record[..4], &100u32.to_le_bytes());
        assert_eq!(&record[4..], &100u32.to_le_bytes());
    }

    #[test]
    fn damaged_extended_chain_blocks_add_before_any_table_step() {
        let lba0 = mbr_test_sector();
        let view = TableView::Mbr(MbrView {
            sector_size: 512,
            partitions: Vec::new(),
            damage: Some("MBR extended chain: logical partition 5 overlaps the EBR".to_owned()),
            stamp_regions: vec![Region::sized(0, 512).expect("主引导扇区")],
        });
        let snapshot = noop_snapshot(
            view,
            TableFacts::Mbr {
                lba0,
                total_lba: 4096,
            },
        );
        let request = Request::new(
            TargetSpec::new("disk.img", None),
            Command::Add(crate::app::observe::AddRequest {
                size: 100 * 512,
                start: Some(StartSpec::Lba(100)),
                align: Alignment::None,
                part_number: None,
                name: None,
                type_guid: Some(TypeSelector::Mbr(0x83)),
                dry_run: false,
            }),
        );
        let decision = super::add(&snapshot, &request);
        let Decision::Refuse(Refusal::TableDamaged { why }) = decision else {
            panic!("扩展链损坏必须由公共写闸拒绝：{decision:?}");
        };
        assert!(why.contains("overlaps the EBR"), "{why}");
    }

    #[test]
    fn unknown_complete_partition_set_refuses_even_when_the_view_is_empty() {
        let lba0 = mbr_test_sector();
        let mut snapshot = noop_snapshot(
            TableView::Mbr(MbrView {
                sector_size: 512,
                partitions: Vec::new(),
                damage: None,
                stamp_regions: vec![Region::sized(0, 512).expect("主引导扇区")],
            }),
            TableFacts::Mbr {
                lba0,
                total_lba: 4096,
            },
        );
        snapshot.table_partitions = crate::app::observe::Probe::Unknown {
            why: "kernel #7 disappeared before geometry read".to_owned(),
        };
        let request = Request::new(
            TargetSpec::new("disk.img", None),
            Command::Add(crate::app::observe::AddRequest {
                size: 1024 * 512,
                start: None,
                align: Alignment::Mib,
                part_number: None,
                type_guid: Some(TypeSelector::Mbr(0x83)),
                name: None,
                dry_run: false,
            }),
        );
        let decision = super::add(&snapshot, &request);
        assert!(
            matches!(decision, Decision::Refuse(Refusal::OccupancyUnknown { .. })),
            "Unknown 全集不得在 add 中变成空列表：{decision:?}"
        );
    }

    fn mbr_test_sector() -> Vec<u8> {
        let mut lba0 = vec![0u8; 512];
        lba0[510] = 0x55;
        lba0[511] = 0xAA;
        lba0
    }

    fn real_ext_gpt_bytes() -> Vec<u8> {
        let total_bytes: u64 = 16 << 20;
        let sector_size: u64 = 512;
        let content =
            diskedit_core::table::create::gpt_content(total_bytes, sector_size, Guid([0x77; 16]))
                .expect("GPT content");
        let last_lba = content.layout.last_lba;
        let mut bytes = vec![0u8; total_bytes as usize];
        for segment in content.segments {
            let start = segment.region.start() as usize;
            let end = segment.region.end() as usize;
            bytes[start..end].copy_from_slice(&segment.bytes);
        }
        let header = GptHeader::parse(&bytes[512..1024]).expect("header");
        let mut entries = vec![PartitionEntry::EMPTY; 128];
        entries[0] = PartitionEntry {
            partition_type_guid: Guid::parse("0FC63DAF-8483-4772-8E79-3D69D8477DE4").unwrap(),
            unique_partition_guid: Guid([0x42; 16]),
            starting_lba: 2048,
            ending_lba: 4095,
            attributes: 0,
            name: PartitionName::from_str_lossy("root"),
            tail: Vec::new(),
        };
        let table = diskedit_core::table::edit::GptTable {
            header,
            entries: entries.clone(),
            sector_size,
            total_bytes,
        };
        for segment in table.segments(&entries).expect("segments") {
            let start = segment.region.start() as usize;
            let end = segment.region.end() as usize;
            bytes[start..end].copy_from_slice(&segment.bytes);
        }
        let pmbr = diskedit_core::table::create::protective_mbr_image(&[0u8; 512], last_lba + 1);
        bytes[..512].copy_from_slice(&pmbr);

        let mut ext = [0u8; 64];
        ext[0..4].copy_from_slice(&16u32.to_le_bytes());
        ext[4..8].copy_from_slice(&256u32.to_le_bytes());
        ext[32..36].copy_from_slice(&8192u32.to_le_bytes());
        ext[40..44].copy_from_slice(&16u32.to_le_bytes());
        ext[56..58].copy_from_slice(&0xEF53u16.to_le_bytes());
        let sb = 2048 * 512 + 1024;
        bytes[sb..sb + ext.len()].copy_from_slice(&ext);
        bytes
    }

    fn repair_fixture_header_crc(bytes: &mut [u8], at: usize) {
        let size = u32::from_le_bytes(bytes[at + 12..at + 16].try_into().unwrap()) as usize;
        bytes[at + 16..at + 20].fill(0);
        let crc = diskedit_core::table::crc32(&bytes[at..at + size]);
        bytes[at + 16..at + 20].copy_from_slice(&crc.to_le_bytes());
    }

    fn edit_request(path: &str, selector: PartitionSelector, command: Command) -> Request {
        Request::new(TargetSpec::new(path, Some(selector)), command)
            .with_sector_size(Some(512))
            .with_confirmation(true)
    }

    fn assert_refused_table_damaged(decision: Decision, label: &str) {
        let Decision::Refuse(refusal @ Refusal::TableDamaged { .. }) = decision else {
            panic!("{label}: expected TableDamaged refusal, got {decision:?}");
        };
        assert_eq!(
            crate::app::report::exit::exit_of_refusal(&refusal),
            crate::app::report::exit::REFUSED,
            "{label}: {refusal:?}"
        );
        let Refusal::TableDamaged { why } = &refusal else {
            unreachable!()
        };
        assert!(
            why.contains("does not automatically repair or adopt"),
            "{label}: unexpected reason: {why}"
        );
        assert!(
            !why.contains("PrimaryUnreadable")
                && !why.contains("BackupUnreadable")
                && !why.contains("CopiesDiverge"),
            "{label}: user-visible reason leaks internal identifiers: {why}"
        );
    }

    #[test]
    fn damaged_copies_and_divergence_refuse_table_writes_with_exit_3_and_unchanged_bytes() {
        use crate::platform::testing::FakePlatform;

        let base = real_ext_gpt_bytes();
        let last_lba = base.len() / 512 - 1;
        let backup_header = last_lba * 512;
        let backup_array = backup_header - 32 * 512;

        let mut primary_crc = base.clone();
        primary_crc[512 + 16] ^= 0xFF;

        let mut backup_crc = base.clone();
        backup_crc[backup_header + 16] ^= 0xFF;

        let mut metadata_diverge = base.clone();
        metadata_diverge[1024 + 56] = b'Z';
        let crc = diskedit_core::table::crc32(&metadata_diverge[1024..1024 + 16_384]);
        metadata_diverge[512 + 88..512 + 92].copy_from_slice(&crc.to_le_bytes());
        repair_fixture_header_crc(&mut metadata_diverge, 512);

        let mut covered_lba_diverge = base.clone();
        covered_lba_diverge[backup_array + 40..backup_array + 48]
            .copy_from_slice(&4094u64.to_le_bytes());
        let crc =
            diskedit_core::table::crc32(&covered_lba_diverge[backup_array..backup_array + 16_384]);
        covered_lba_diverge[backup_header + 88..backup_header + 92]
            .copy_from_slice(&crc.to_le_bytes());
        repair_fixture_header_crc(&mut covered_lba_diverge, backup_header);

        let sel1 = PartitionSelector::Number(1);
        for (name, bytes) in [
            ("primary CRC", primary_crc),
            ("backup CRC", backup_crc),
            ("metadata divergence", metadata_diverge),
            ("covered LBA divergence", covered_lba_diverge),
        ] {
            let platform = FakePlatform::with_target(bytes.clone())
                .with_occupancy(crate::platform::Occupancy::Idle)
                .with_content_occupancy(crate::platform::Occupancy::Idle);

            let add_for = |dry_run: bool| {
                Request::new(
                    TargetSpec::new("memory", None),
                    Command::Add(crate::app::observe::AddRequest {
                        size: 32 * 512,
                        start: Some(StartSpec::Lba(8192)),
                        align: Alignment::None,
                        part_number: None,
                        name: None,
                        type_guid: Some(TypeSelector::Guid(
                            Guid::parse("0FC63DAF-8483-4772-8E79-3D69D8477DE4").unwrap(),
                        )),
                        dry_run,
                    }),
                )
                .with_sector_size(Some(512))
                .with_confirmation(true)
            };
            let add_req = add_for(false);
            let snap = crate::app::observe::capture_edit(&platform, &add_req).expect("capture add");
            assert_refused_table_damaged(super::add(&snap, &add_req), &format!("{name} add"));

            let add_req = add_for(true);
            let snap = crate::app::observe::capture_edit(&platform, &add_req).expect("capture dry");
            assert_refused_table_damaged(
                super::add(&snap, &add_req),
                &format!("{name} add --dry-run"),
            );

            let delete_req = edit_request("memory", sel1, Command::Delete { partition: sel1 });
            let snap =
                crate::app::observe::capture_edit(&platform, &delete_req).expect("capture del");
            assert_refused_table_damaged(
                super::delete(&snap, &delete_req),
                &format!("{name} delete"),
            );

            let move_req = edit_request(
                "memory",
                sel1,
                Command::Move(crate::app::observe::MoveRequest {
                    partition: sel1,
                    start: StartSpec::Lba(8192),
                    align: Alignment::None,
                    chunk: None,
                }),
            );
            let snap = crate::app::observe::capture_edit(&platform, &move_req).expect("capture mv");
            assert_refused_table_damaged(
                super::move_partition(&snap, &move_req),
                &format!("{name} move"),
            );

            for (key, value, state) in [
                (SetKey::Name, "renamed".to_owned(), String::new()),
                (SetKey::Flag, "boot".to_owned(), "on".to_owned()),
                (SetKey::Label, "NEWLABEL".to_owned(), String::new()),
                (
                    SetKey::Uuid,
                    "4d4f4e4b-0000-4000-8000-000000000000".to_owned(),
                    String::new(),
                ),
            ] {
                let set_req = edit_request(
                    "memory",
                    sel1,
                    Command::Set(SetRequest {
                        partition: sel1,
                        key,
                        value,
                        state,
                        random: false,
                        type_guid: None,
                    }),
                );
                let snap =
                    crate::app::observe::capture_edit(&platform, &set_req).expect("capture set");
                assert_refused_table_damaged(
                    super::set(&snap, &set_req),
                    &format!("{name} set {key:?}"),
                );
            }

            assert_eq!(
                platform.target_bytes(),
                bytes,
                "{name}: all refusals must leave target bytes byte-for-byte unchanged"
            );
        }
    }

    #[test]
    fn nonzero_header_extension_blocks_table_writes_and_reports_layout_damaged() {
        use crate::app::decide::command::layout;
        use crate::app::decide::report_value::Report;
        use crate::app::observe::{AddRequest, Alignment, capture};
        use crate::platform::testing::FakePlatform;

        let base = real_ext_gpt_bytes();
        let last_lba = base.len() / 512 - 1;
        let backup_header = last_lba * 512;

        let with_extension = |primary_fill: u8, backup_fill: u8| {
            let mut bytes = base.clone();
            for (at, fill) in [(512usize, primary_fill), (backup_header, backup_fill)] {
                bytes[at + 12..at + 16].copy_from_slice(&128u32.to_le_bytes());
                bytes[at + 92..at + 128].fill(fill);
                repair_fixture_header_crc(&mut bytes, at);
            }
            bytes
        };

        // 正例：扩展全零时 128 字节头可正常规划表写，layout 不报 damaged。
        let clean_ext = with_extension(0x00, 0x00);
        let clean_platform = FakePlatform::with_target(clean_ext.clone())
            .with_occupancy(crate::platform::Occupancy::Idle)
            .with_content_occupancy(crate::platform::Occupancy::Idle);
        let sel1 = PartitionSelector::Number(1);
        let clean_add = Request::new(
            TargetSpec::new("memory", None),
            Command::Add(AddRequest {
                size: 32 * 512,
                start: Some(StartSpec::Lba(8192)),
                align: Alignment::None,
                part_number: None,
                name: None,
                type_guid: Some(TypeSelector::Guid(
                    Guid::parse("0FC63DAF-8483-4772-8E79-3D69D8477DE4").unwrap(),
                )),
                dry_run: true,
            }),
        )
        .with_sector_size(Some(512))
        .with_confirmation(true);
        let clean_snap = crate::app::observe::capture_edit(&clean_platform, &clean_add)
            .expect("capture clean extended header");
        assert!(
            !matches!(super::add(&clean_snap, &clean_add), Decision::Refuse(_)),
            "全零扩展的 128 字节头不应被拒绝"
        );
        let layout_req = Request::new(
            TargetSpec::new("memory", None),
            Command::Layout { json: true },
        )
        .with_sector_size(Some(512));
        let clean_layout_snap =
            capture(&clean_platform, &layout_req).expect("capture clean layout");
        let Decision::Report {
            report: Report::Layout(report),
            ..
        } = layout::decide(&clean_layout_snap, &layout_req)
        else {
            panic!("全零扩展 layout 应产出 Layout 报告");
        };
        assert!(!report.damaged, "全零扩展 layout damaged 应为 false");
        assert_eq!(report.partitions.len(), 1);

        for (name, bytes) in [
            ("primary 0xAA / backup 0xBB", with_extension(0xAA, 0xBB)),
            ("primary 0xAA / backup zero", with_extension(0xAA, 0x00)),
            ("primary zero / backup 0xBB", with_extension(0x00, 0xBB)),
        ] {
            let platform = FakePlatform::with_target(bytes.clone())
                .with_occupancy(crate::platform::Occupancy::Idle)
                .with_content_occupancy(crate::platform::Occupancy::Idle);

            let layout_req = Request::new(
                TargetSpec::new("memory", None),
                Command::Layout { json: true },
            )
            .with_sector_size(Some(512));
            let layout_snap = capture(&platform, &layout_req).expect("capture layout");
            let Decision::Report {
                report: Report::Layout(report),
                ..
            } = layout::decide(&layout_snap, &layout_req)
            else {
                panic!("{name}: layout 应报告可读副本而不是 Refuse");
            };
            assert!(report.damaged, "{name}: layout damaged 必须为 true");
            assert_eq!(
                report.partitions.len(),
                1,
                "{name}: layout 仍列出可读副本的分区"
            );

            for dry_run in [false, true] {
                let add_req = Request::new(
                    TargetSpec::new("memory", None),
                    Command::Add(AddRequest {
                        size: 32 * 512,
                        start: Some(StartSpec::Lba(8192)),
                        align: Alignment::None,
                        part_number: None,
                        name: None,
                        type_guid: Some(TypeSelector::Guid(
                            Guid::parse("0FC63DAF-8483-4772-8E79-3D69D8477DE4").unwrap(),
                        )),
                        dry_run,
                    }),
                )
                .with_sector_size(Some(512))
                .with_confirmation(true);
                let snap =
                    crate::app::observe::capture_edit(&platform, &add_req).expect("capture add");
                assert_refused_table_damaged(
                    super::add(&snap, &add_req),
                    &format!("{name} add {dry_run}"),
                );
            }

            let delete_req = edit_request("memory", sel1, Command::Delete { partition: sel1 });
            let snap =
                crate::app::observe::capture_edit(&platform, &delete_req).expect("capture delete");
            assert_refused_table_damaged(
                super::delete(&snap, &delete_req),
                &format!("{name} delete"),
            );

            for (key, value, state) in [
                (SetKey::Name, "renamed".to_owned(), String::new()),
                (SetKey::Flag, "boot".to_owned(), "on".to_owned()),
                (SetKey::Label, "NEWLABEL".to_owned(), String::new()),
                (
                    SetKey::Uuid,
                    "4d4f4e4b-0000-4000-8000-000000000000".to_owned(),
                    String::new(),
                ),
            ] {
                let set_req = edit_request(
                    "memory",
                    sel1,
                    Command::Set(SetRequest {
                        partition: sel1,
                        key,
                        value,
                        state,
                        random: false,
                        type_guid: None,
                    }),
                );
                let snap =
                    crate::app::observe::capture_edit(&platform, &set_req).expect("capture set");
                assert_refused_table_damaged(
                    super::set(&snap, &set_req),
                    &format!("{name} set {key:?}"),
                );
            }

            assert_eq!(
                platform.target_bytes(),
                bytes,
                "{name}: 所有拒绝都必须保持目标字节逐字不变"
            );
        }
    }

    fn repair_regression_gpt_bytes() -> Vec<u8> {
        use diskedit_core::table::Guid;
        use diskedit_core::table::create::{gpt_content, protective_mbr_image};
        use diskedit_core::table::edit::{GptTable, new_entry};

        let total_bytes: u64 = 16 << 20;
        let sector: u64 = 512;
        let content = gpt_content(total_bytes, sector, Guid([0x31; 16])).expect("GPT content");
        let layout = content.layout;
        let mut bytes = vec![0u8; total_bytes as usize];
        for segment in content.segments {
            let start = segment.region.start() as usize;
            let end = segment.region.end() as usize;
            bytes[start..end].copy_from_slice(&segment.bytes);
        }
        let header = diskedit_core::table::GptHeader::parse(&bytes[512..1024]).expect("header");
        let mut entries = vec![PartitionEntry::EMPTY; 128];
        entries[0] = new_entry(2048, 4095, Guid([0x83; 16]), Guid([0x11; 16]), "one");
        let table = GptTable {
            header,
            entries: entries.clone(),
            sector_size: sector,
            total_bytes,
        };
        for segment in table.segments(&entries).expect("segments") {
            let start = segment.region.start() as usize;
            let end = segment.region.end() as usize;
            bytes[start..end].copy_from_slice(&segment.bytes);
        }
        let pmbr = protective_mbr_image(&[0u8; 512], layout.last_lba + 1);
        bytes[..512].copy_from_slice(&pmbr);
        bytes
    }

    fn fix_regression_header_crc(bytes: &mut [u8], header_at: usize) {
        let size =
            u32::from_le_bytes(bytes[header_at + 12..header_at + 16].try_into().unwrap()) as usize;
        bytes[header_at + 16..header_at + 20].fill(0);
        let crc = diskedit_core::table::crc32(&bytes[header_at..header_at + size]);
        bytes[header_at + 16..header_at + 20].copy_from_slice(&crc.to_le_bytes());
    }

    #[test]
    fn damaged_copies_are_refused_for_edits_but_authenticated_undo_replay_still_work() {
        use crate::app::decide::admission::{replay, undo};
        use crate::app::decide::command::{edit, layout};
        use crate::app::decide::{Decision, Refusal};
        use crate::app::observe::records::RecordState;
        use crate::app::observe::{
            AddRequest, Alignment, Command, PartitionSelector, Probe, RecoverSnapshot, Request,
            SetKey, SetRequest, TargetSpec, TypeSelector, capture, capture_edit,
        };
        use crate::platform::Occupancy;
        use crate::platform::testing::FakePlatform;
        use diskedit_core::fingerprint::Fingerprint;
        use diskedit_core::record::{
            Frame, FrameKind, Preimage, RecordBody, encode, length_generation,
            seal::content_digest16,
        };
        use diskedit_core::table::Guid;

        let clean = repair_regression_gpt_bytes();
        let last_lba = clean.len() / 512 - 1;
        let backup_header = last_lba * 512;
        let original_primary_sector = clean[512..1024].to_vec();
        let mut half_written_header = original_primary_sector.clone();
        half_written_header[16] ^= 0xFF;

        let mut primary_crc = clean.clone();
        primary_crc[512 + 16] ^= 0xFF;

        let mut backup_crc = clean.clone();
        backup_crc[backup_header + 16] ^= 0xFF;

        let mut diverge = clean.clone();
        diverge[1024 + 56] = b'Q';
        let array_crc = diskedit_core::table::crc32(&diverge[1024..1024 + 16_384]);
        diverge[512 + 88..512 + 92].copy_from_slice(&array_crc.to_le_bytes());
        fix_regression_header_crc(&mut diverge, 512);

        let sel1 = PartitionSelector::Number(1);
        for (name, bytes) in [
            ("primary header CRC", primary_crc),
            ("backup header CRC", backup_crc),
            ("copies diverge", diverge),
        ] {
            let platform = FakePlatform::with_target(bytes.clone())
                .with_occupancy(Occupancy::Idle)
                .with_content_occupancy(Occupancy::Idle);
            let add_req = Request::new(
                TargetSpec::new("memory", None),
                Command::Add(AddRequest {
                    size: 32 * 512,
                    start: None,
                    align: Alignment::Default,
                    part_number: None,
                    name: None,
                    type_guid: Some(TypeSelector::Guid(
                        Guid::parse("0FC63DAF-8483-4772-8E79-3D69D8477DE4").expect("type guid"),
                    )),
                    dry_run: true,
                }),
            )
            .with_sector_size(Some(512))
            .with_confirmation(true);
            let snap = capture_edit(&platform, &add_req).expect("capture add");
            assert!(
                matches!(
                    edit::add(&snap, &add_req),
                    Decision::Refuse(Refusal::TableDamaged { .. })
                ),
                "{name}: add must refuse TableDamaged"
            );

            let set_req = Request::new(
                TargetSpec::new("memory", Some(sel1)),
                Command::Set(SetRequest {
                    partition: sel1,
                    key: SetKey::Name,
                    value: "renamed".to_owned(),
                    state: String::new(),
                    random: false,
                    type_guid: None,
                }),
            )
            .with_sector_size(Some(512))
            .with_confirmation(true);
            let snap = capture_edit(&platform, &set_req).expect("capture set");
            assert!(
                matches!(
                    edit::set(&snap, &set_req),
                    Decision::Refuse(Refusal::TableDamaged { .. })
                ),
                "{name}: set name must refuse TableDamaged"
            );

            let layout_req = Request::new(
                TargetSpec::new("memory", None),
                Command::Layout { json: true },
            )
            .with_sector_size(Some(512));
            let layout_snap = capture(&platform, &layout_req).expect("capture layout");
            assert!(
                matches!(
                    layout::decide(&layout_snap, &layout_req),
                    Decision::Report { .. }
                ),
                "{name}: read-only layout still reports readable GPT evidence"
            );

            let preimage = Frame {
                seq: 1,
                kind: FrameKind::Preimage,
                completed: true,
                irreversible: false,
                intent: Vec::new(),
                regions: vec![Preimage {
                    offset: 512,
                    len: original_primary_sector.len() as u64,
                    digest: content_digest16(&original_primary_sector),
                    data: original_primary_sector.clone(),
                    after: half_written_header.clone(),
                }],
            };
            let intent = Frame {
                seq: 0,
                kind: FrameKind::Intent,
                completed: false,
                irreversible: false,
                intent: b"write-table".to_vec(),
                regions: Vec::new(),
            };
            let identity = Fingerprint::strong([0x42; 32]);
            let record_bytes = encode(
                &RecordBody {
                    target: identity,
                    length_generation: length_generation(bytes.len() as u64),
                    plan_digest: [0x19; 32],
                },
                &[intent, preimage],
            )
            .expect("record encodes");

            let recover_snapshot = |occupancy: Occupancy,
                                    parts: crate::app::observe::Probe<
                Vec<crate::app::observe::PartitionUsageFacts>,
            >| RecoverSnapshot {
                target: crate::app::observe::TargetFacts {
                    display: "memory".to_owned(),
                    path: "memory".into(),
                    bytes: bytes.len() as u64,
                    kind: crate::platform::TargetKind::File,
                    geometry: crate::app::observe::GeometryContext::fixed(
                        512,
                        crate::app::observe::SectorSource::ExplicitRequest,
                    )
                    .expect("512 sector"),
                    identity: Some(identity),
                    is_partition_node: Some(false),
                },
                record: RecordState {
                    directory: Some("state/images/x".into()),
                    directory_exists: true,
                    file: Some("state/images/x/record".into()),
                    bytes: Some(record_bytes.clone()),
                    unavailable: None,
                },
                occupancy,
                partition_usage: parts,
                is_partition_node: false,
            };
            let undo_req = Request::new(TargetSpec::new("memory", None), Command::Undo)
                .with_confirmation(true);
            let replay_req = Request::new(TargetSpec::new("memory", None), Command::Replay)
                .with_confirmation(true);

            let idle = recover_snapshot(Occupancy::Idle, Probe::Known(Vec::new()));
            let undo_decision = undo::decide(&idle, &undo_req);
            assert!(
                matches!(undo_decision, Decision::Execute { .. }),
                "{name}: undo with authenticated record preimage must still execute: {undo_decision:?}"
            );
            let replay_decision = replay::decide(&idle, &replay_req);
            assert!(
                matches!(replay_decision, Decision::Execute { .. }),
                "{name}: replay with authenticated record must still execute: {replay_decision:?}"
            );

            let unknown_usage = recover_snapshot(
                Occupancy::Idle,
                Probe::Unknown {
                    why: "partition usage not readable".to_owned(),
                },
            );
            assert!(
                matches!(
                    undo::decide(&unknown_usage, &undo_req),
                    Decision::Refuse(Refusal::OccupancyUnknown { .. })
                ),
                "{name}: undo keeps the Unknown occupancy fail-closed gate"
            );
            assert!(matches!(
                replay::decide(&unknown_usage, &replay_req),
                Decision::Refuse(Refusal::OccupancyUnknown { .. })
            ));
            assert_eq!(
                platform.target_bytes(),
                bytes,
                "{name}: decisions never write bytes"
            );
        }
    }

    #[test]
    fn pmbr_refuse_and_maintenance_are_decoupled_from_content_label_and_uuid() {
        use crate::platform::testing::FakePlatform;

        let base = real_ext_gpt_bytes();
        let sel1 = PartitionSelector::Number(1);

        for (case, pmbr_inconsistent) in [("PmbrRefuse", true), ("PmbrWrite", false)] {
            let mut bytes = base.clone();
            if pmbr_inconsistent {
                bytes[446 + 12..446 + 16].copy_from_slice(&50_000u32.to_le_bytes());
            } else {
                bytes[510] = 0x00;
            }
            let platform = FakePlatform::with_target(bytes.clone())
                .with_occupancy(crate::platform::Occupancy::Idle)
                .with_content_occupancy(crate::platform::Occupancy::Idle);
            for (key, value) in [
                (SetKey::Label, "DATA".to_owned()),
                (
                    SetKey::Uuid,
                    "4d4f4e4b-0000-4000-8000-000000000000".to_owned(),
                ),
            ] {
                let req = edit_request(
                    "memory",
                    sel1,
                    Command::Set(SetRequest {
                        partition: sel1,
                        key,
                        value,
                        state: String::new(),
                        random: false,
                        type_guid: None,
                    }),
                );
                let snap = crate::app::observe::capture_edit(&platform, &req).expect("capture set");
                let Some(TableFacts::Gpt { readiness, .. }) = &snap.facts else {
                    panic!("{case}: expected GPT facts");
                };
                if pmbr_inconsistent {
                    assert!(readiness.refusal_error().is_some());
                    assert_eq!(
                        snap.view.write_blocker(),
                        None,
                        "{case}: PmbrPlan::Refuse must not become a content write blocker"
                    );
                }
                let Decision::Execute { plan, .. } = super::set(&snap, &req) else {
                    panic!("{case} {key:?}: set label/uuid must execute without table repair");
                };
                assert_eq!(plan.steps().len(), 1, "{case} {key:?}");
                assert!(
                    matches!(plan.steps()[0].kind, StepKind::SetProperty { .. }),
                    "{case} {key:?}: expected SetProperty step only: {:?}",
                    plan.steps()
                );
            }

            let flag_req = edit_request(
                "memory",
                sel1,
                Command::Set(SetRequest {
                    partition: sel1,
                    key: SetKey::Flag,
                    value: "boot".to_owned(),
                    state: "off".to_owned(),
                    random: false,
                    type_guid: None,
                }),
            );
            let snap =
                crate::app::observe::capture_edit(&platform, &flag_req).expect("capture flag");
            if pmbr_inconsistent {
                let decision = super::set(&snap, &flag_req);
                let Decision::Refuse(refusal @ Refusal::TableDamaged { .. }) = decision else {
                    panic!("{case}: set flag must refuse on PmbrPlan::Refuse: {decision:?}");
                };
                assert_eq!(
                    crate::app::report::exit::exit_of_refusal(&refusal),
                    crate::app::report::exit::REFUSED
                );
            } else {
                let segments = execute_table_segments(super::set(&snap, &flag_req));
                assert!(
                    segments.iter().any(|segment| segment.region.start() == 0),
                    "{case}: real table write still merges pending PMBR maintenance: {segments:?}"
                );
            }
            assert_eq!(
                platform.target_bytes(),
                bytes,
                "{case}: decisions write nothing"
            );
        }
    }

    #[test]
    fn mbr_hidden_already_set_with_a_pending_record_is_a_conflict() {
        let mut lba0 = vec![0u8; 512];
        lba0[MBR_ENTRY_BASE + 4] = 0x1C;
        lba0[MBR_ENTRY_BASE + 8..MBR_ENTRY_BASE + 12].copy_from_slice(&2048u32.to_le_bytes());
        lba0[MBR_ENTRY_BASE + 12..MBR_ENTRY_BASE + 16].copy_from_slice(&1024u32.to_le_bytes());
        lba0[MBR_SIGNATURE_OFFSET] = 0x55;
        lba0[MBR_SIGNATURE_OFFSET + 1] = 0xAA;
        let partitions = vec![noop_partition(1, 2048, 3071)];
        let mut snapshot = noop_snapshot(
            TableView::Mbr(MbrView {
                sector_size: 512,
                partitions,
                damage: None,
                stamp_regions: vec![Region::sized(0, 512).expect("主引导扇区")],
            }),
            TableFacts::Mbr {
                lba0,
                total_lba: 4096,
            },
        );
        let request = Request::new(
            TargetSpec::new("disk.img", None),
            Command::Set(SetRequest {
                partition: PartitionSelector::Number(1),
                key: SetKey::Flag,
                value: "hidden".to_owned(),
                state: "on".to_owned(),
                random: false,
                type_guid: None,
            }),
        );
        let decision = super::set(&snapshot, &request);
        assert_pending_blocks_noop(&mut snapshot, decision);
        let decision = super::set(&snapshot, &request);
        assert!(
            matches!(decision, Decision::Refuse(Refusal::RecordConflict { .. })),
            "pending 记录存在时 hidden no-op 不得成功：{decision:?}"
        );
    }

    fn defined_entry(unique: Guid) -> PartitionEntry {
        PartitionEntry {
            partition_type_guid: Guid([0x0C; 16]),
            unique_partition_guid: unique,
            starting_lba: 2048,
            ending_lba: 3071,
            attributes: 0,
            name: diskedit_core::table::gpt::entries::PartitionName::EMPTY,
            tail: Vec::new(),
        }
    }

    #[test]
    fn derived_partuuid_is_stable_uuid_v8_and_skips_guids_already_in_the_table() {
        use super::{derive_unique, unique_partition_guid};

        let identity = Fingerprint::strong([0x42; 32]);
        let first = derive_unique(identity, 2048, 3071, 0);
        assert_eq!(first, derive_unique(identity, 2048, 3071, 0));
        assert_eq!(first.0[6] >> 4, 8, "版本位应为 UUIDv8");
        assert_eq!(first.0[8] & 0xC0, 0x80, "变体位应为 RFC 4122/9562");
        assert_ne!(first, derive_unique(identity, 2048, 3072, 0));
        assert_ne!(
            first,
            derive_unique(Fingerprint::strong([0x43; 32]), 2048, 3071, 0)
        );

        let taken = vec![defined_entry(first), PartitionEntry::EMPTY];
        let next = unique_partition_guid(identity, 2048, 3071, &taken);
        assert_ne!(next, first, "与表内已有条目重号时必须顺延序号");
        assert_eq!(next, derive_unique(identity, 2048, 3071, 1));
        assert_eq!(next, unique_partition_guid(identity, 2048, 3071, &taken));
        assert!(
            !taken
                .iter()
                .any(|entry| !entry.partition_type_guid.is_zero()
                    && entry.unique_partition_guid == next),
            "返回值不得与任何已定义条目重号"
        );
    }

    #[test]
    fn set_gpt_label_and_uuid_fall_back_to_content_property_without_panic() {
        use crate::platform::testing::FakePlatform;

        let base = real_ext_gpt_bytes();
        let sel1 = PartitionSelector::Number(1);
        for (key, value) in [
            (SetKey::Label, "DATA".to_owned()),
            (
                SetKey::Uuid,
                "4d4f4e4b-0000-4000-8000-000000000000".to_owned(),
            ),
        ] {
            let req = edit_request(
                "memory",
                sel1,
                Command::Set(SetRequest {
                    partition: sel1,
                    key,
                    value,
                    state: String::new(),
                    random: false,
                    type_guid: None,
                }),
            );
            let platform = FakePlatform::with_target(base.clone())
                .with_occupancy(Occupancy::Idle)
                .with_content_occupancy(Occupancy::Idle);
            let snap = crate::app::observe::capture_edit(&platform, &req).expect("capture set");
            let Some(TableFacts::Gpt {
                header,
                entries,
                sector_size,
                total_bytes,
                ..
            }) = &snap.facts
            else {
                panic!("expected GPT facts");
            };
            let table = diskedit_core::table::edit::GptTable {
                header: header.clone(),
                entries: entries.clone(),
                sector_size: *sector_size,
                total_bytes: *total_bytes,
            };
            let identity = snap.target.identity.expect("fake target identity");
            let Command::Set(set) = req.command() else {
                unreachable!();
            };
            let decision = super::set_gpt(&snap, set, identity, table.clone(), table, None);
            assert!(
                matches!(decision, Decision::Execute { .. }),
                "{key:?}: direct set_gpt must fall back to content_property: {decision:?}"
            );
        }
    }

    fn pmbr_refuse_base_images() -> Vec<(&'static str, Vec<u8>)> {
        use diskedit_core::policy::gpt::{PmbrError, PmbrPlan};

        let base = real_ext_gpt_bytes();
        let total_bytes = base.len() as u64;

        let mut inconsistent = base.clone();
        inconsistent[MBR_ENTRY_BASE + 12..MBR_ENTRY_BASE + 16]
            .copy_from_slice(&50_000u32.to_le_bytes());

        let mut hybrid = base.clone();
        hybrid[MBR_ENTRY_BASE + 16 + 4] = 0x83;
        hybrid[MBR_ENTRY_BASE + 16 + 8..MBR_ENTRY_BASE + 16 + 12]
            .copy_from_slice(&10_000u32.to_le_bytes());
        hybrid[MBR_ENTRY_BASE + 16 + 12..MBR_ENTRY_BASE + 16 + 16]
            .copy_from_slice(&100u32.to_le_bytes());
        hybrid[MBR_ENTRY_BASE + 12..MBR_ENTRY_BASE + 16].copy_from_slice(&30u32.to_le_bytes());

        let cases = [
            (
                "PmbrInconsistent",
                inconsistent,
                PmbrPlan::Refuse(PmbrError::Inconsistent),
            ),
            (
                "PmbrNotNormalizable",
                hybrid,
                PmbrPlan::Refuse(PmbrError::NotNormalizable),
            ),
        ];
        cases
            .into_iter()
            .map(|(name, bytes, expected)| {
                assert_eq!(
                    PmbrPlan::derive(&bytes[..512], total_bytes, 512),
                    expected,
                    "{name} must derive the expected PmbrPlan::Refuse"
                );
                (name, bytes)
            })
            .collect()
    }

    fn with_odd_entry_stride(base: &[u8]) -> Vec<u8> {
        let mut bytes = base.to_vec();
        let last_lba = bytes.len() as u64 / 512 - 1;
        let entry_size = 130u32;
        let count = 128u32;
        let array_len = count as usize * entry_size as usize;
        let mut array = vec![0u8; array_len];
        array[..128].copy_from_slice(&bytes[1024..1024 + 128]);
        let array_crc = diskedit_core::table::crc32(&array);

        for (header_at, array_lba) in [(512u64, 2u64), (last_lba * 512, last_lba - 33)] {
            let at = header_at as usize;
            bytes[at + 40..at + 48].copy_from_slice(&35u64.to_le_bytes());
            bytes[at + 48..at + 56].copy_from_slice(&(last_lba - 34).to_le_bytes());
            bytes[at + 72..at + 80].copy_from_slice(&array_lba.to_le_bytes());
            bytes[at + 84..at + 88].copy_from_slice(&entry_size.to_le_bytes());
            bytes[at + 88..at + 92].copy_from_slice(&array_crc.to_le_bytes());
            repair_fixture_header_crc(&mut bytes, at);
        }
        let primary_start = (2 * 512) as usize;
        bytes[primary_start..primary_start + array_len].copy_from_slice(&array);
        let backup_start = ((last_lba - 33) * 512) as usize;
        bytes[backup_start..backup_start + array_len].copy_from_slice(&array);
        bytes
    }

    fn four_content_only_decisions(
        platform: &crate::platform::testing::FakePlatform,
        bytes_label: &str,
    ) -> Vec<(&'static str, Decision)> {
        use crate::app::observe::{FilesystemSnapshot, PartitionFacts, ResizeRequest, SizeSpec};
        use diskedit_core::fs::{ContentKind, FsKind, MkfsKind};

        let sel1 = PartitionSelector::Number(1);
        let label_req = edit_request(
            "memory",
            sel1,
            Command::Set(SetRequest {
                partition: sel1,
                key: SetKey::Label,
                value: "DATA".to_owned(),
                state: String::new(),
                random: false,
                type_guid: None,
            }),
        );
        let uuid_req = edit_request(
            "memory",
            sel1,
            Command::Set(SetRequest {
                partition: sel1,
                key: SetKey::Uuid,
                value: "4d4f4e4b-0000-4000-8000-000000000000".to_owned(),
                state: String::new(),
                random: false,
                type_guid: None,
            }),
        );
        let label_snap = crate::app::observe::capture_edit(platform, &label_req)
            .unwrap_or_else(|error| panic!("{bytes_label} capture label: {error:?}"));
        let uuid_snap = crate::app::observe::capture_edit(platform, &uuid_req)
            .unwrap_or_else(|error| panic!("{bytes_label} capture uuid: {error:?}"));
        let part = label_snap.view.find(1).expect("partition 1 in view");
        assert_eq!(
            part.content,
            ContentKind::Filesystem(FsKind::Ext),
            "{bytes_label}: fixture must probe an ext filesystem"
        );

        let mkfs_kind = StepKind::MakeFilesystem {
            partition: 1,
            filesystem: MkfsKind::Ext4,
            label: None,
        };
        let grow_kind = StepKind::GrowFilesystem {
            partition: 1,
            filesystem: FsKind::Ext,
            bytes: part.bytes,
        };
        let mut tools = Vec::new();
        for program in mkfs_kind
            .required_programs()
            .into_iter()
            .chain(grow_kind.required_programs())
        {
            if !tools.iter().any(|(known, _)| *known == program) {
                tools.push((program, true));
            }
        }
        let fs_snapshot = FilesystemSnapshot {
            target: label_snap.target.clone(),
            view: label_snap.view.clone(),
            record: label_snap.record.clone(),
            occupancy: label_snap.occupancy.clone(),
            prior: label_snap.prior.clone(),
            is_partition_node: label_snap.is_partition_node,
            selector: Some(sel1),
            selected: Some(PartitionFacts {
                number: part.number,
                base_bytes: part.base_bytes,
                bytes: part.bytes,
                content: part.content,
            }),
            tools,
            partition_usage: label_snap.partition_usage.clone(),
            mount: None,
            stamp: label_snap.stamp,
            carrier: crate::app::observe::CarrierStatus::Absent,
        };

        let mkfs_req = edit_request(
            "memory",
            sel1,
            Command::Mkfs {
                partition: Some(sel1),
                filesystem: MkfsKind::Ext4,
                label: None,
            },
        );
        let fs_only_req = edit_request(
            "memory",
            sel1,
            Command::Resize(ResizeRequest {
                partition: Some(sel1),
                size: Some(SizeSpec::Grow),
                end: None,
                grow_to_end: false,
                align: None,
                allow_move: false,
                chunk: None,
                grow_lv: false,
                lv: None,
                no_fs: false,
                fs_only: true,
                dry_run: false,
            }),
        );

        vec![
            ("set label", super::set(&label_snap, &label_req)),
            ("set uuid", super::set(&uuid_snap, &uuid_req)),
            (
                "mkfs",
                crate::app::decide::command::mkfs::decide(&fs_snapshot, &mkfs_req),
            ),
            (
                "resize --fs-only",
                crate::app::decide::command::resize::decide_filesystem(&fs_snapshot, &fs_only_req),
            ),
        ]
    }

    #[test]
    fn pmbr_refuse_never_masks_structural_damage_for_content_only_commands() {
        use crate::platform::testing::FakePlatform;
        use diskedit_core::table::gpt::HeaderIssue;

        let sel1 = PartitionSelector::Number(1);
        for (pmbr_name, base) in pmbr_refuse_base_images() {
            // 正面对照：纯 PmbrPlan::Refuse 单独存在时，不写表内容操作仍 Execute。
            let clean_platform = FakePlatform::with_target(base.clone())
                .with_occupancy(Occupancy::Idle)
                .with_content_occupancy(Occupancy::Idle);
            let clean_edit = crate::app::observe::capture_edit(
                &clean_platform,
                &edit_request(
                    "memory",
                    sel1,
                    Command::Set(SetRequest {
                        partition: sel1,
                        key: SetKey::Label,
                        value: "DATA".to_owned(),
                        state: String::new(),
                        random: false,
                        type_guid: None,
                    }),
                ),
            )
            .expect("capture clean PmbrRefuse");
            assert_eq!(clean_edit.view.write_blocker(), None, "{pmbr_name}");
            let TableView::Gpt(gpt_view) = &clean_edit.view else {
                panic!("{pmbr_name}: expected GPT view");
            };
            assert_eq!(gpt_view.readiness.table_write_blocker(), None);
            assert!(gpt_view.readiness.refusal_error().is_some());
            for (command, decision) in four_content_only_decisions(&clean_platform, pmbr_name) {
                assert!(
                    matches!(decision, Decision::Execute { .. }),
                    "pure {pmbr_name} must not block {command}: {decision:?}"
                );
            }

            // 元数据分歧（LBA 区间相同，unadopted_entries=false）。
            let mut diverge = base.clone();
            diverge[1024 + 56] = b'Z';
            let array_crc = diskedit_core::table::crc32(&diverge[1024..1024 + 16_384]);
            diverge[512 + 88..512 + 92].copy_from_slice(&array_crc.to_le_bytes());
            repair_fixture_header_crc(&mut diverge, 512);

            // 主头 CRC 损坏、回退备份副本，主头不可解析不单独制造未采纳数组 Unknown。
            let mut primary_unreadable = base.clone();
            primary_unreadable[512 + 16] ^= 0xFF;

            let odd_stride = with_odd_entry_stride(&base);

            for (case_name, bytes, expected_issue) in [
                ("CopiesDiverge", diverge, HeaderIssue::CopiesDiverge),
                (
                    "PrimaryUnreadable",
                    primary_unreadable,
                    HeaderIssue::PrimaryUnreadable,
                ),
                (
                    "EntrySizeNotMultiple",
                    odd_stride,
                    HeaderIssue::EntrySizeNotMultiple { size: 130 },
                ),
            ] {
                let label = format!("{pmbr_name}+{case_name}");
                let platform = FakePlatform::with_target(bytes.clone())
                    .with_occupancy(Occupancy::Idle)
                    .with_content_occupancy(Occupancy::Idle);
                let label_req = edit_request(
                    "memory",
                    sel1,
                    Command::Set(SetRequest {
                        partition: sel1,
                        key: SetKey::Label,
                        value: "DATA".to_owned(),
                        state: String::new(),
                        random: false,
                        type_guid: None,
                    }),
                );
                let edit_snap = crate::app::observe::capture_edit(&platform, &label_req)
                    .unwrap_or_else(|error| panic!("{label} capture edit: {error:?}"));
                let TableView::Gpt(gpt_view) = &edit_snap.view else {
                    panic!("{label}: expected GPT view");
                };
                assert!(
                    gpt_view.issues.contains(&expected_issue),
                    "{label}: issues {:?}",
                    gpt_view.issues
                );
                assert!(
                    !gpt_view.unadopted_entries,
                    "{label}: unadopted_entries must be false"
                );
                assert!(
                    edit_snap.view.write_blocker().is_some(),
                    "{label}: write_blocker must be Some despite {pmbr_name}"
                );
                if matches!(expected_issue, HeaderIssue::EntrySizeNotMultiple { .. }) {
                    assert_eq!(gpt_view.issues, vec![expected_issue]);
                    assert!(
                        matches!(
                            edit_snap.table_partitions,
                            crate::app::observe::Probe::Unknown { .. }
                        ),
                        "{label}: 130-byte stride must keep table_partitions Unknown: {:?}",
                        edit_snap.table_partitions
                    );
                }

                for (command, decision) in four_content_only_decisions(&platform, &label) {
                    let Decision::Refuse(refusal) = &decision else {
                        panic!("{label}: {command} must refuse TableDamaged, got {decision:?}");
                    };
                    let Refusal::TableDamaged { why } = refusal else {
                        panic!("{label}: {command} must refuse TableDamaged, got {refusal:?}");
                    };
                    assert_eq!(
                        crate::app::report::exit::exit_of_refusal(refusal),
                        crate::app::report::exit::REFUSED,
                        "{label} {command}"
                    );
                    assert!(
                        !why.to_ascii_lowercase().contains("protective mbr"),
                        "{label}: {command} must report the structural reason, not PMBR refusal: {why}"
                    );
                }

                let add_req = Request::new(
                    TargetSpec::new("memory", None),
                    Command::Add(crate::app::observe::AddRequest {
                        size: 32 * 512,
                        start: None,
                        align: crate::app::observe::Alignment::None,
                        part_number: None,
                        name: None,
                        type_guid: Some(TypeSelector::Guid(Guid([0x83; 16]))),
                        dry_run: false,
                    }),
                )
                .with_sector_size(Some(512))
                .with_confirmation(true);
                let add_snap =
                    crate::app::observe::capture_edit(&platform, &add_req).expect("capture add");
                let name_req = edit_request(
                    "memory",
                    sel1,
                    Command::Set(SetRequest {
                        partition: sel1,
                        key: SetKey::Name,
                        value: "newname".to_owned(),
                        state: String::new(),
                        random: false,
                        type_guid: None,
                    }),
                );
                let name_snap = crate::app::observe::capture_edit(&platform, &name_req)
                    .expect("capture set name");
                let flag_req = edit_request(
                    "memory",
                    sel1,
                    Command::Set(SetRequest {
                        partition: sel1,
                        key: SetKey::Flag,
                        value: "boot".to_owned(),
                        state: "on".to_owned(),
                        random: false,
                        type_guid: None,
                    }),
                );
                let flag_snap = crate::app::observe::capture_edit(&platform, &flag_req)
                    .expect("capture set flag");

                for (table_command, decision) in [
                    ("add", super::add(&add_snap, &add_req)),
                    ("set name", super::set(&name_snap, &name_req)),
                    ("set flag", super::set(&flag_snap, &flag_req)),
                ] {
                    assert!(
                        matches!(decision, Decision::Refuse(Refusal::TableDamaged { .. })),
                        "{label}: table write {table_command} must refuse TableDamaged: {decision:?}"
                    );
                }
                assert_eq!(
                    platform.target_bytes(),
                    bytes,
                    "{label}: refused commands leave every target byte unchanged"
                );
            }
        }
    }
}
