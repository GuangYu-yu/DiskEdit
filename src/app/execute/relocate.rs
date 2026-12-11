//! 搬移与复制：先按块搬数据，再整表提交，全程用一条可续跑的记录。
//!
//! 数据步不登记原像（搬移已写的数据不回滚），但要先落一条意图帧才能写；
//! 搬移每写完一块就追加一条进度帧（块游标与已写前缀摘要），续跑据此判断能否
//! 接上。表步仍走"先登记整扇区原像、再经唯一写通道落盘"的同一套约束。

use std::path::Path;

use diskedit_core::region::Region;
use diskedit_core::table::relocate::{self, ChunkSpan};

use super::digest::{Hasher, read_region};
use super::transaction::{Commit, RelocateSession};
use super::{ExecError, Outcome, WriteChannel, failure};
use crate::app::decide::plan::step::TableSegment;
use crate::app::decide::{ConfirmedPlan, Step, StepKind};
use crate::platform::{Platform, TargetHandle};
use diskedit_core::record::RelocationSpec;

/// 读原像与摘要时分段大小。
const CHUNK: usize = 1 << 20;
/// NTFS 引导扇区里 `HiddenSectors` 的偏移。
const NTFS_HIDDEN_SECTORS_OFFSET: usize = 0x1c;
/// NTFS 引导扇区里卷总扇区数的偏移（64 位）。
const NTFS_TOTAL_SECTORS_OFFSET: usize = 0x28;
/// NTFS 引导扇区在偏移 3 处的 OEM 标识。
const NTFS_OEM_ID: &[u8; 8] = b"NTFS    ";
/// 引导扇区结束标记的偏移。
const BOOT_SIGNATURE_OFFSET: usize = 510;
/// 能容纳 NTFS 引导扇区的最小扇区字节数。
const BOOT_SECTOR_MIN: u64 = 512;

pub(super) fn run_plan(
    platform: &dyn Platform,
    target: &Path,
    plan: &ConfirmedPlan,
) -> Result<Option<String>, (ExecError, bool)> {
    execute(platform, target, plan)
}

/// 执行一份搬移/复制计划。
pub fn run(platform: &dyn Platform, target: &Path, plan: &ConfirmedPlan) -> Outcome {
    match execute(platform, target, plan) {
        Ok(Some(why)) => Outcome::committed_unsynced(why),
        Ok(None) => Outcome::completed(),
        Err((error, wrote)) => failure(error, wrote),
    }
}

/// 数据步抽出的几何。
struct DataStep {
    source_lba: u64,
    dest_lba: u64,
    sectors: u64,
    chunk: u64,
    /// 目标起点减源起点。
    shift: i64,
    /// 搬移（可续跑）还是复制（不续跑）。
    resumable: bool,
    /// 目标内容是 NTFS：搬移后把主备引导扇区的 `HiddenSectors` 改成目标起点。
    ntfs_hidden: bool,
    regions: Vec<Region>,
}

fn execute(
    platform: &dyn Platform,
    target: &Path,
    plan: &ConfirmedPlan,
) -> Result<Option<String>, (ExecError, bool)> {
    // 本函数只取首条表步与首条数据步，其余步骤会被静默忽略；决定层已保证搬移计划
    // 至多一条数据步与一条表步，这里再用仅 debug/test 生效的断言自证这条不变量。
    debug_assert!(
        plan.steps()
            .iter()
            .filter(|step| matches!(step.kind, StepKind::WriteTable { .. }))
            .count()
            <= 1,
        "a relocation plan must contain at most one table write step; the first would be \
         executed and the rest silently ignored"
    );
    debug_assert!(
        plan.steps()
            .iter()
            .filter(|step| matches!(
                step.kind,
                StepKind::MovePartition { .. } | StepKind::CopyPartition { .. }
            ))
            .count()
            <= 1,
        "a relocation plan must contain at most one data step; the first would be executed and \
         the rest silently ignored"
    );
    let (table_index, table) = plan
        .steps()
        .iter()
        .enumerate()
        .find(|(_, step)| matches!(step.kind, StepKind::WriteTable { .. }))
        .ok_or_else(|| {
            (
                ExecError::InvalidPlan("the plan has no table write step".to_owned()),
                false,
            )
        })?;
    let (segment_size, segments) = table_parts(table)?;
    let data = data_step(plan, segment_size)?;
    let data_index = plan
        .steps()
        .iter()
        .position(|step| {
            matches!(
                step.kind,
                StepKind::MovePartition { .. } | StepKind::CopyPartition { .. }
            )
        })
        .ok_or_else(|| {
            (
                ExecError::InvalidPlan("the plan has no copy step".to_owned()),
                false,
            )
        })?;
    let sector_size = segment_size;
    let source_bytes = data
        .source_lba
        .checked_add(data.sectors)
        .and_then(|end| end.checked_mul(sector_size))
        .ok_or_else(|| {
            (
                ExecError::InvalidPlan("the source range overflows".to_owned()),
                false,
            )
        })?;
    let dest_bytes = data
        .dest_lba
        .checked_add(data.sectors)
        .and_then(|end| end.checked_mul(sector_size))
        .ok_or_else(|| {
            (
                ExecError::InvalidPlan("the target range overflows".to_owned()),
                false,
            )
        })?;

    let mut handle = platform
        .open_target(target)
        .map_err(|error| (ExecError::from(error), false))?;
    let needed = source_bytes.max(dest_bytes).max(segment_size);
    if handle.len() < needed {
        return Err((
            ExecError::Io(format!(
                "the target holds {} bytes but the job needs {needed}",
                handle.len()
            )),
            false,
        ));
    }
    let spec = RelocationSpec {
        resumable: data.resumable,
        source_lba: data.source_lba,
        sectors: data.sectors,
        dest_lba: data.dest_lba,
        chunk: data.chunk,
        sector_size,
        disk_len: handle.len(),
    }
    .encode();
    let (mut session, recorded) =
        RelocateSession::prepare(platform, plan.identity(), plan.request_digest(), &spec)?;
    // 接手了盘上既有记录（意图/进度/原像任一帧）只说明上一次运行可能已经写过目标：
    // 意图帧在写前闸之前就落盘，因此记录存在本身不能证明目标未被写；进度帧/原像帧
    // 则对应此前的实际写入。故接手即按"可能已写"算。
    let continued = session.adopted();
    // `prepare` 之后、目标字节写下之前的失败出口只有这一个：本次没写目标字节，
    // 但盘上的续跑记录说明上一次运行可能已经动过它，这时不能再报"目标未改"。
    let fail = |error: ExecError| (error, continued);
    // 数据步与表步都会写目标字节：搬第一块之前过同一道写前重验闸。
    let pass = super::preflight::gate(platform, target, plan, handle.as_ref(), Some(sector_size))
        .map_err(fail)?;

    let layout =
        relocate::layout(data.sectors, sector_size, data.shift, data.chunk).ok_or_else(|| {
            fail(ExecError::InvalidPlan(
                "the chunk layout is degenerate".to_owned(),
            ))
        })?;
    let spans = layout.spans(data.source_lba);
    let total = u64::try_from(spans.len()).expect("块数可表示");

    let mut cursor = 0u64;
    if let Some((recorded_cursor, recorded_digest)) = recorded {
        if recorded_cursor > total {
            return Err(fail(ExecError::Record(
                "the record's chunk cursor is past the job's end".to_owned(),
            )));
        }
        let mut prefix = Hasher::new();
        hash_prefix(
            handle.as_mut(),
            &spans,
            recorded_cursor,
            sector_size,
            data.shift,
            &mut prefix,
        )
        .map_err(|(error, _)| fail(error))?;
        match relocate::resume(Some((recorded_cursor, recorded_digest)), prefix.finish()) {
            relocate::Resume::Start => cursor = 0,
            relocate::Resume::Continue { cursor: at } => cursor = at,
            relocate::Resume::Mismatch => {
                let overlaps =
                    relocate::relocation_overlaps(data.shift.unsigned_abs(), data.sectors);
                if overlaps {
                    return Err(fail(ExecError::Record(
                        "the target prefix does not match the record's written prefix; a \
                         self-overlapping move cannot restart without rereading overwritten \
                         source bytes — inspect and release the record"
                            .to_owned(),
                    )));
                }
                cursor = 0;
            }
        }
    }
    if session.table_registered() && cursor < total {
        return Err(fail(ExecError::Record(
            "the record already holds table preimages but the copy is not finished".to_owned(),
        )));
    }

    // 两处引导扇区在任何目标写入之前核对：签名不符就按计划不自洽拒绝，
    // 新起点也无法放进 `HiddenSectors` 字段时同样拒绝。
    let hidden = if data.ntfs_hidden && cursor < total {
        Some(
            hidden_sectors_plan(&data, sector_size, cursor, &spans, handle.as_mut())
                .map_err(|(error, _)| fail(error))?,
        )
    } else {
        None
    };

    // 写阶段：续跑记录说明目标上可能已有上一次运行写下的块，`wrote` 的初值因此
    // 取 `continued`，此后本会话每写成一笔再置真。
    let mut wrote = continued;
    if cursor < total {
        let data_number = u64::try_from(data_index).expect("步骤号可表示");
        let token = session
            .token(data_number, &data.regions)
            .map_err(|(error, _)| (error, wrote))?;
        let mut channel = WriteChannel::new(
            handle.as_mut(),
            &pass,
            session.id(),
            session.bound_identity(),
            token,
            data_number,
            &data.regions,
        )
        .map_err(|error| (error, wrote))?;
        let mut rolling = Hasher::new();
        hash_prefix_in_channel(
            &channel,
            &spans,
            cursor,
            sector_size,
            data.shift,
            &mut rolling,
        )
        .map_err(|(error, _)| (error, wrote))?;
        for (index, span) in spans.iter().enumerate().skip(usize_from(cursor)) {
            let source = lba_region(span.first_lba, span.len_lba, sector_size)
                .map_err(|(error, _)| (error, wrote))?;
            let destination =
                shifted(span, data.shift, sector_size).map_err(|(error, _)| (error, wrote))?;
            let mut bytes = channel
                .read_exact(source.start(), usize_from(source.len()))
                .map_err(|error| (error, wrote))?;
            if let Some(hidden) = &hidden {
                patch_hidden_sectors(&mut bytes, span, sector_size, hidden);
            }
            channel.write(destination, &bytes).map_err(|error| {
                let uncertain = error.may_have_written();
                (error, wrote || uncertain)
            })?;
            wrote = true;
            rolling.update(&bytes);
            if data.resumable {
                let at = u64::try_from(index + 1).expect("块下标可表示");
                session
                    .checkpoint(at, rolling.finish())
                    .map_err(|(error, _)| (error, wrote))?;
            }
        }
        channel.barrier().map_err(|error| (error, wrote))?;
        channel.verify_written().map_err(|error| (error, wrote))?;
    }

    let mut registered = Vec::with_capacity(segments.len());
    for segment in segments {
        let bytes =
            read_region(handle.as_mut(), segment.region, CHUNK).map_err(|error| (error, wrote))?;
        registered.push((segment.region, bytes, segment.bytes.clone()));
    }
    session
        .register_table(&registered)
        .map_err(|(error, _)| (error, wrote))?;

    let table_number = u64::try_from(table_index).expect("步骤号可表示");
    let token = session
        .token(table_number, &table.regions)
        .map_err(|(error, _)| (error, wrote))?;
    let mut channel = WriteChannel::new(
        handle.as_mut(),
        &pass,
        session.id(),
        session.bound_identity(),
        token,
        table_number,
        &table.regions,
    )
    .map_err(|error| (error, wrote))?;
    for segment in segments {
        channel
            .write(segment.region, &segment.bytes)
            .map_err(|error| {
                let uncertain = error.may_have_written();
                (error, wrote || uncertain)
            })?;
        wrote = true;
    }
    channel.barrier().map_err(|error| (error, wrote))?;
    super::postcondition::verify(&channel).map_err(|error| (error, wrote))?;
    drop(channel);

    match session.commit() {
        Commit::Clean => {}
        // 走到提交时目标字节必然已经写过；终态帧未落盘和记录未清理都只是
        // "写完了但没收尾"，只能报已写待恢复，不能报未写。
        Commit::RecordLeft(error) | Commit::Unfinished(error) => return Err((error, true)),
    }
    match handle.refresh_partitions() {
        Ok(()) => Ok(None),
        Err(error) => Ok(Some(format!(
            "the table is committed but the kernel view did not refresh: {error}"
        ))),
    }
}

fn data_step(plan: &ConfirmedPlan, sector_size: u64) -> Result<DataStep, (ExecError, bool)> {
    for step in plan.steps() {
        match &step.kind {
            StepKind::MovePartition {
                source_lba,
                offset_sectors,
                chunk,
                ntfs_hidden,
                ..
            } => {
                let dest = i128::from(*source_lba) + i128::from(*offset_sectors);
                let dest_lba = u64::try_from(dest).map_err(|_| {
                    (
                        ExecError::InvalidPlan("the move target LBA is out of range".to_owned()),
                        false,
                    )
                })?;
                let regions = step.regions.clone();
                let sectors = regions.first().map(|region| region.len()).unwrap_or(0);
                if sectors == 0 || sector_size == 0 {
                    return Err((
                        ExecError::InvalidPlan("the move step declares no region".to_owned()),
                        false,
                    ));
                }
                return Ok(DataStep {
                    source_lba: *source_lba,
                    dest_lba,
                    sectors: sectors / sector_size,
                    chunk: *chunk,
                    shift: *offset_sectors,
                    resumable: true,
                    ntfs_hidden: *ntfs_hidden,
                    regions,
                });
            }
            StepKind::CopyPartition {
                source_lba,
                start_lba,
                sectors,
                chunk,
                ..
            } => {
                let shift = i128::from(*start_lba) - i128::from(*source_lba);
                let shift = i64::try_from(shift).map_err(|_| {
                    (
                        ExecError::InvalidPlan("the copy shift is out of range".to_owned()),
                        false,
                    )
                })?;
                return Ok(DataStep {
                    source_lba: *source_lba,
                    dest_lba: *start_lba,
                    sectors: *sectors,
                    chunk: *chunk,
                    shift,
                    resumable: false,
                    ntfs_hidden: false,
                    regions: step.regions.clone(),
                });
            }
            StepKind::Inspect
            | StepKind::Check { .. }
            | StepKind::ListRecords
            | StepKind::VerifyRecord { .. }
            | StepKind::ScanRecords
            | StepKind::WriteTable { .. }
            | StepKind::SetProperty { .. }
            | StepKind::MakeFilesystem { .. }
            | StepKind::GrowFilesystem { .. }
            | StepKind::ShrinkFilesystem { .. }
            | StepKind::GrowFilesystemOnline { .. }
            | StepKind::ShrinkFilesystemOnline { .. }
            | StepKind::RebuildSwap { .. }
            | StepKind::LvmPvShrink { .. }
            | StepKind::LvmGrowChain { .. }
            | StepKind::RefreshKernelView { .. }
            | StepKind::RecoverRecords { .. } => {}
        }
    }
    Err((
        ExecError::InvalidPlan("the plan has no relocation step".to_owned()),
        false,
    ))
}

/// 表写步骤的二元组：扇区大小与分段；写前摘要由统一闸自行取用。
type TableWrite<'a> = (u64, &'a [TableSegment]);

fn table_parts(step: &Step) -> Result<TableWrite<'_>, (ExecError, bool)> {
    match &step.kind {
        StepKind::WriteTable {
            segment_size,
            segments,
            ..
        } => Ok((*segment_size, segments)),
        StepKind::Inspect
        | StepKind::Check { .. }
        | StepKind::ListRecords
        | StepKind::VerifyRecord { .. }
        | StepKind::ScanRecords
        | StepKind::SetProperty { .. }
        | StepKind::MakeFilesystem { .. }
        | StepKind::GrowFilesystem { .. }
        | StepKind::ShrinkFilesystem { .. }
        | StepKind::GrowFilesystemOnline { .. }
        | StepKind::ShrinkFilesystemOnline { .. }
        | StepKind::RebuildSwap { .. }
        | StepKind::CopyPartition { .. }
        | StepKind::LvmPvShrink { .. }
        | StepKind::LvmGrowChain { .. }
        | StepKind::MovePartition { .. }
        | StepKind::RefreshKernelView { .. }
        | StepKind::RecoverRecords { .. } => Err((
            ExecError::InvalidPlan("the step is not a table write".to_owned()),
            false,
        )),
    }
}

fn lba_region(lba: u64, sectors: u64, sector_size: u64) -> Result<Region, (ExecError, bool)> {
    lba.checked_mul(sector_size)
        .and_then(|offset| sectors.checked_mul(sector_size).map(|len| (offset, len)))
        .and_then(|(offset, len)| Region::sized(offset, len).ok())
        .ok_or_else(|| {
            (
                ExecError::InvalidPlan("a relocation region overflows".to_owned()),
                false,
            )
        })
}

fn shifted(span: &ChunkSpan, shift: i64, sector_size: u64) -> Result<Region, (ExecError, bool)> {
    let dest = i128::from(span.first_lba) + i128::from(shift);
    let lba = u64::try_from(dest).map_err(|_| {
        (
            ExecError::InvalidPlan("a destination LBA is out of range".to_owned()),
            false,
        )
    })?;
    lba_region(lba, span.len_lba, sector_size)
}

/// 一次 NTFS 搬移要改写的两处引导扇区（源 LBA）与新起点值。
struct HiddenSectors {
    /// 写进 `HiddenSectors` 字段的新起点。
    value: u32,
    /// 主引导扇区的源 LBA。
    primary: u64,
    /// 卷尾备份引导扇区的源 LBA。
    backup: u64,
}

/// 核对 NTFS 引导扇区并求出两处位置；调用发生在本次运行的任何目标写入之前。
///
/// 主扇区给出卷总扇区数，备份扇区落在卷尾；两处签名任一不符即拒绝。
/// 备份块已写在记录里的前缀中时，签名在它被复制的那次核对过，这里不再重读。
fn hidden_sectors_plan(
    data: &DataStep,
    sector_size: u64,
    cursor: u64,
    spans: &[ChunkSpan],
    target: &mut dyn TargetHandle,
) -> Result<HiddenSectors, (ExecError, bool)> {
    if sector_size < BOOT_SECTOR_MIN {
        return Err((
            ExecError::InvalidPlan(format!(
                "a {sector_size}-byte sector cannot hold an NTFS boot sector"
            )),
            false,
        ));
    }
    let value = u32::try_from(data.dest_lba).map_err(|_| {
        (
            ExecError::InvalidPlan(
                "the new partition start exceeds the NTFS HiddenSectors field".to_owned(),
            ),
            false,
        )
    })?;
    let primary = read_boot_sector(target, data.source_lba, sector_size, "primary")?;
    let total = u64::from_le_bytes(
        primary[NTFS_TOTAL_SECTORS_OFFSET..NTFS_TOTAL_SECTORS_OFFSET + 8]
            .try_into()
            .expect("引导扇区至少 512 字节"),
    );
    if total == 0 || total > data.sectors {
        return Err((
            ExecError::InvalidPlan(format!(
                "the NTFS volume declares {total} sectors but the step moves {}",
                data.sectors
            )),
            false,
        ));
    }
    let backup = data.source_lba.checked_add(total - 1).ok_or_else(|| {
        (
            ExecError::InvalidPlan("the NTFS volume end overflows the LBA range".to_owned()),
            false,
        )
    })?;
    let backup_span = spans
        .iter()
        .position(|span| {
            span.first_lba <= backup && backup < span.first_lba.saturating_add(span.len_lba)
        })
        .ok_or_else(|| {
            (
                ExecError::InvalidPlan(
                    "the NTFS volume end lies outside the moved range".to_owned(),
                ),
                false,
            )
        })?;
    if u64::try_from(backup_span).expect("块下标可表示") >= cursor {
        read_boot_sector(target, backup, sector_size, "backup")?;
    }
    Ok(HiddenSectors {
        value,
        primary: data.source_lba,
        backup,
    })
}

/// 读一个扇区并核对它是 NTFS 引导扇区。
fn read_boot_sector(
    target: &mut dyn TargetHandle,
    lba: u64,
    sector_size: u64,
    what: &str,
) -> Result<Vec<u8>, (ExecError, bool)> {
    let region = lba_region(lba, 1, sector_size)?;
    let bytes = read_region(target, region, CHUNK).map_err(|error| (error, false))?;
    if !is_ntfs_boot_sector(&bytes) {
        return Err((
            ExecError::InvalidPlan(format!(
                "the {what} boot sector at LBA {lba} is not an NTFS boot sector; \
                 HiddenSectors is left unchanged"
            )),
            false,
        ));
    }
    Ok(bytes)
}

/// 该扇区是否带 NTFS 引导扇区标识：偏移 3 的 OEM 标识与末尾的引导标记。
fn is_ntfs_boot_sector(sector: &[u8]) -> bool {
    if sector.len() < BOOT_SIGNATURE_OFFSET + 2 {
        return false;
    }
    &sector[3..3 + NTFS_OEM_ID.len()] == NTFS_OEM_ID
        && &sector[BOOT_SIGNATURE_OFFSET..BOOT_SIGNATURE_OFFSET + 2] == b"\x55\xaa"
}

/// 把本块里落在主或备份引导扇区的 `HiddenSectors` 写成新起点。
///
/// 块按源 LBA 划分，目标块由源块加位移得到，因此两处位置也按源 LBA 判断。
fn patch_hidden_sectors(
    bytes: &mut [u8],
    span: &ChunkSpan,
    sector_size: u64,
    hidden: &HiddenSectors,
) {
    let sector = usize_from(sector_size);
    for lba in [hidden.primary, hidden.backup] {
        if lba < span.first_lba || lba >= span.first_lba.saturating_add(span.len_lba) {
            continue;
        }
        let at = usize_from(lba - span.first_lba) * sector + NTFS_HIDDEN_SECTORS_OFFSET;
        bytes[at..at + 4].copy_from_slice(&hidden.value.to_le_bytes());
    }
}

/// 把目标里按拷贝顺序已写的 `upto` 个块重新摘要，用于续跑比对。
fn hash_prefix(
    handle: &mut dyn TargetHandle,
    spans: &[ChunkSpan],
    upto: u64,
    sector_size: u64,
    shift: i64,
    hasher: &mut Hasher,
) -> Result<(), (ExecError, bool)> {
    for span in spans.iter().take(usize_from(upto)) {
        let region = shifted(span, shift, sector_size)?;
        let bytes = read_region(handle, region, CHUNK).map_err(|error| (error, false))?;
        hasher.update(&bytes);
    }
    Ok(())
}

fn hash_prefix_in_channel(
    channel: &WriteChannel<'_>,
    spans: &[ChunkSpan],
    upto: u64,
    sector_size: u64,
    shift: i64,
    hasher: &mut Hasher,
) -> Result<(), (ExecError, bool)> {
    for span in spans.iter().take(usize_from(upto)) {
        let region = shifted(span, shift, sector_size)?;
        let bytes = channel
            .read_exact(region.start(), usize_from(region.len()))
            .map_err(|error| (error, false))?;
        hasher.update(&bytes);
    }
    Ok(())
}

fn usize_from(value: u64) -> usize {
    usize::try_from(value).unwrap_or(usize::MAX)
}
