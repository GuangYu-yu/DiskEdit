//! 搬移与复制：先按块搬数据，再整表提交，全程用一条可续跑的记录。
//!
//! 数据步不登记原像（搬移已写的数据不回滚），但要先落一条意图帧才能写；
//! 搬移每写完一块就写入一条进度帧（块游标与已写前缀摘要），续跑据此判断能否
//! 接上。表步仍走"先登记整扇区原像、再经唯一写通道落盘"的同一套约束。

use std::path::Path;

use diskedit_core::geometry::{bytes_to_sectors_exact, lba_byte_offset};
use diskedit_core::region::Region;
use diskedit_core::table::relocate::{self, ChunkSpan};

use super::digest::{Digest, Hasher, digest, read_region};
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
    let table_index = super::single_step_index(plan, "table write", |kind| {
        matches!(kind, StepKind::WriteTable { .. })
    })?;
    let table = &plan.steps()[table_index];
    let (segment_size, segments) = table_parts(table)?;
    let data_index = super::single_step_index(plan, "copy/move data", |kind| {
        matches!(
            kind,
            StepKind::MovePartition { .. } | StepKind::CopyPartition { .. }
        )
    })?;
    let data = data_step(&plan.steps()[data_index], segment_size)?;
    let sector_size = segment_size;
    if sector_size == 0 {
        return Err((
            ExecError::InvalidPlan("the table sector size is zero".to_owned()),
            false,
        ));
    }
    if data.chunk == 0 || !data.chunk.is_multiple_of(sector_size) {
        return Err((
            ExecError::InvalidPlan(
                "the relocation chunk must be a nonzero multiple of the sector size".to_owned(),
            ),
            false,
        ));
    }
    let source_end = data.source_lba.checked_add(data.sectors).ok_or_else(|| {
        (
            ExecError::InvalidPlan("the source range overflows".to_owned()),
            false,
        )
    })?;
    let dest_end = data.dest_lba.checked_add(data.sectors).ok_or_else(|| {
        (
            ExecError::InvalidPlan("the target range overflows".to_owned()),
            false,
        )
    })?;

    let mut handle = platform
        .open_target(target)
        .map_err(|error| (ExecError::from(error), false))?;
    let disk_len = handle.len();
    for (lba, end) in [(data.source_lba, source_end), (data.dest_lba, dest_end)] {
        let start = lba_byte_offset(lba, sector_size)
            .map_err(|error| (ExecError::InvalidPlan(error.to_string()), false))?;
        let needed = lba_byte_offset(end, sector_size)
            .map_err(|error| (ExecError::InvalidPlan(error.to_string()), false))?;
        if needed > disk_len || start > needed {
            return Err((
                ExecError::InvalidPlan(format!(
                    "the relocation range [{start}, {needed}) is outside the {disk_len}-byte target"
                )),
                false,
            ));
        }
    }
    let spec = RelocationSpec {
        resumable: data.resumable,
        source_lba: data.source_lba,
        sectors: data.sectors,
        dest_lba: data.dest_lba,
        chunk: data.chunk,
        sector_size,
        disk_len,
    };
    spec.checked_geometry(sector_size, disk_len)
        .map_err(|error| (ExecError::InvalidPlan(error.to_string()), false))?;
    let spec = spec.encode();
    let (mut session, recorded) = RelocateSession::prepare_for_plan(platform, target, plan, &spec)?;
    // prepare 之后盘上必有记录：接手既有记录说明上一次运行可能已经动过目标，
    // 本次新建的意图帧也已落盘。两种情形下后续失败都不能再报“未写/目标未改”。
    let mut wrote = session.adopted() || session.has_record();
    macro_rules! check {
        ($expr:expr) => {
            match $expr {
                Ok(value) => value,
                Err((error, result_wrote)) => {
                    return Err((error, wrote || result_wrote));
                }
            }
        };
    }
    let data_target = check!(
        lba_region(data.dest_lba, data.sectors, sector_size).map_err(|(error, _)| (error, false))
    );
    let resumed_preimage = session.has_resumed_table_preimage();
    // 数据步与表步都会写目标字节：搬第一块之前过同一道写前重验闸。
    // 已有表原像时，当前表可能已被写后像替换，计划时刻的 stamp/几何不再适用。
    let initial_pass = check!(
        super::preflight::table_before_preimage_gate(
            platform,
            target,
            plan,
            handle.as_ref(),
            Some(sector_size),
            super::preflight::TablePreimageCheck {
                resumed_preimage,
                preimages: session.resumed_preimages(),
                baseline: None,
                data_regions: std::slice::from_ref(&data_target),
            },
        )
        .map_err(|error| (error, false))
    );

    let layout = check!(
        relocate::layout(data.sectors, sector_size, data.shift, data.chunk).ok_or_else(|| {
            (
                ExecError::InvalidPlan("the chunk layout is degenerate".to_owned()),
                false,
            )
        })
    );
    let spans = layout.spans(data.source_lba);
    let total = u64::try_from(spans.len()).expect("块数可表示");

    let mut cursor = 0u64;
    let mut prefix_written = Vec::new();
    let mut rolling = Hasher::new();
    if let Some((recorded_cursor, recorded_digest)) = recorded {
        if recorded_cursor > total {
            return Err((
                ExecError::Record("the record's chunk cursor is past the job's end".to_owned()),
                wrote,
            ));
        }
        let prefix = check!(
            hash_prefix(
                handle.as_mut(),
                &spans,
                recorded_cursor,
                sector_size,
                data.shift,
                &mut rolling,
            )
            .map_err(|(error, _)| (error, false))
        );
        if recorded_digest != prefix.digest {
            return Err((
                ExecError::IdentityChanged(
                    "the target changed after the checkpoint and no longer matches the recorded \
                     written prefix; inspect it manually before continuing"
                        .to_owned(),
                ),
                wrote,
            ));
        }
        cursor = recorded_cursor;
        prefix_written = prefix.regions;
    }
    if session.table_registered() && cursor < total {
        return Err((
            ExecError::Record(
                "the record already holds table preimages but the copy is not finished".to_owned(),
            ),
            wrote,
        ));
    }

    // 两处引导扇区在任何目标写入之前核对：签名不符就按计划不自洽拒绝，
    // 新起点也无法放进 `HiddenSectors` 字段时同样拒绝。
    let hidden = if data.ntfs_hidden && cursor < total {
        Some(check!(
            hidden_sectors_plan(&data, sector_size, cursor, &spans, handle.as_mut())
                .map_err(|(error, _)| (error, false))
        ))
    } else {
        None
    };

    // 写阶段：本次每写成一笔目标字节即置真。
    {
        let data_number = u64::try_from(data_index).expect("步骤号可表示");
        let token = check!(session.token(data_number, &data.regions));
        let mut channel = check!(
            WriteChannel::new(
                handle.as_mut(),
                &initial_pass,
                session.id(),
                session.bound_identity(),
                token,
                data_number,
                &data.regions,
            )
            .map_err(|error| (error, wrote))
        );
        check!(
            channel
                .include_confirmed_prefix(&prefix_written)
                .map_err(|error| (error, wrote))
        );
        let skip = check!(usize::try_from(cursor).map_err(|_| {
            (
                ExecError::InvalidPlan("the resume cursor does not fit this platform".to_owned()),
                wrote,
            )
        }));
        for (index, span) in spans.iter().enumerate().skip(skip) {
            let source = check!(lba_region(span.first_lba, span.len_lba, sector_size));
            let destination = check!(shifted(span, data.shift, sector_size));
            let source_len = check!(usize::try_from(source.len()).map_err(|_| {
                (
                    ExecError::InvalidPlan("a source chunk does not fit this platform".to_owned()),
                    wrote,
                )
            }));
            let mut bytes = check!(
                channel
                    .read_exact(source.start(), source_len)
                    .map_err(|error| (error, wrote))
            );
            if let Some(hidden) = &hidden {
                check!(
                    patch_hidden_sectors(&mut bytes, span, sector_size, hidden)
                        .map_err(|error| (error, wrote))
                );
            }
            check!(channel.write(destination, &bytes).map_err(|error| {
                let uncertain = error.may_have_written();
                (error, wrote || uncertain)
            }));
            wrote = true;
            rolling.update(&bytes);
            if data.resumable {
                let durable = check!(channel.finish().map_err(|error| (error, wrote)));
                let at = u64::try_from(index + 1).expect("块下标可表示");
                check!(session.checkpoint(&durable, at, rolling.finish()));
            }
        }
        if data.resumable {
            // 分段 checkpoint 只清待读集合；表原像前仍须按最终覆盖关系核对全部
            // 数据目标，包括续跑前缀，发现 checkpoint 之后的外部改动。末块
            // checkpoint 已完成 barrier，这里不增加同步点。
            check!(channel.verify_written().map_err(|error| (error, wrote)));
        } else {
            check!(channel.finish_final().map_err(|error| (error, wrote)));
        }
    }

    // 长数据阶段之后，读当前表字节作为原像之前重新核对计划快照。续跑原像的
    // 后像/撕裂形态由随后的记录核对处理；身份与占用在此仍必须匹配。
    check!(
        super::preflight::table_before_preimage_gate(
            platform,
            target,
            plan,
            handle.as_ref(),
            Some(sector_size),
            super::preflight::TablePreimageCheck {
                resumed_preimage,
                preimages: session.resumed_preimages(),
                baseline: initial_pass.table_stamp_baseline(),
                data_regions: std::slice::from_ref(&data_target),
            },
        )
        .map_err(|error| (error, wrote))
    );
    let mut registered = Vec::with_capacity(segments.len());
    for segment in segments {
        let bytes = check!(
            read_region(handle.as_mut(), segment.region, CHUNK).map_err(|error| (error, wrote))
        );
        registered.push((segment.region, bytes, segment.bytes.clone()));
    }
    let registration = session.register_table(&registered);
    // 与表执行器同口径：register_table 的 Err 也可能留下了记录；Ok 后记录必然
    // 已登记。此后所有失败都必须按“记录残留、需要恢复”归档，而非只看数据字节。
    wrote = true;
    check!(registration);
    check!(
        session
            .verify_resumed_table(handle.as_ref(), &registered)
            .map_err(|error| (error, wrote))
    );

    let table_number = u64::try_from(table_index).expect("步骤号可表示");
    let token = check!(session.token(table_number, &table.regions));
    // 原像登记后、实际写表前再核身份、占用与表快照；数据步已改写的区间继续
    // 由基线条带掩码，表区在登记窗口内的外部改动会被拒绝。
    let pass = check!(
        super::preflight::table_before_write_gate(
            platform,
            target,
            plan,
            handle.as_ref(),
            Some(super::preflight::TablePreimageCheck {
                resumed_preimage,
                preimages: session.resumed_preimages(),
                baseline: initial_pass.table_stamp_baseline(),
                data_regions: std::slice::from_ref(&data_target),
            }),
        )
        .map_err(|error| (error, wrote))
    );
    if resumed_preimage {
        check!(
            session
                .verify_resumed_table(handle.as_ref(), &registered)
                .map_err(|error| (error, wrote))
        );
    }
    let mut channel = check!(
        WriteChannel::new(
            handle.as_mut(),
            &pass,
            session.id(),
            session.bound_identity(),
            token,
            table_number,
            &table.regions,
        )
        .map_err(|error| (error, wrote))
    );
    for segment in segments {
        check!(
            channel
                .write(segment.region, &segment.bytes)
                .map_err(|error| {
                    let uncertain = error.may_have_written();
                    (error, wrote || uncertain)
                })
        );
        wrote = true;
    }
    let durable = check!(channel.finish().map_err(|error| (error, wrote)));
    drop(channel);

    let pending_stage = super::table::pending_content_intent(plan, platform, table_index)
        .map_err(|(error, _)| (error, true))?;
    if let Some(content_intent) = pending_stage {
        session
            .commit_stage_handoff(&content_intent)
            .map_err(|(error, _)| (error, true))?;
    } else {
        match session.commit(&durable) {
            Commit::Clean => {}
            // 走到提交时目标字节必然已经写过；终态帧未落盘和记录未清理都只是
            // "写完了但没收尾"，只能报已写待恢复，不能报未写。
            Commit::RecordLeft(error) | Commit::Unfinished(error) => return Err((error, true)),
        }
    }
    match handle.refresh_partitions() {
        Ok(()) => Ok(None),
        Err(error) => Ok(Some(format!(
            "the table is committed but the kernel view did not refresh: {error}"
        ))),
    }
}

fn data_step(step: &Step, sector_size: u64) -> Result<DataStep, (ExecError, bool)> {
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
            let region_bytes = regions.first().map(|region| region.len()).unwrap_or(0);
            let sectors = bytes_to_sectors_exact(region_bytes, sector_size).map_err(|error| {
                (
                    ExecError::InvalidPlan(format!("the move region: {error}")),
                    false,
                )
            })?;
            if sectors == 0 {
                return Err((
                    ExecError::InvalidPlan("the move step declares no region".to_owned()),
                    false,
                ));
            }
            Ok(DataStep {
                source_lba: *source_lba,
                dest_lba,
                sectors,
                chunk: *chunk,
                shift: *offset_sectors,
                resumable: true,
                ntfs_hidden: *ntfs_hidden,
                regions,
            })
        }
        StepKind::CopyPartition {
            source_lba,
            start_lba,
            sectors,
            chunk,
            ntfs_hidden,
            ..
        } => {
            let shift = i128::from(*start_lba) - i128::from(*source_lba);
            let shift = i64::try_from(shift).map_err(|_| {
                (
                    ExecError::InvalidPlan("the copy shift is out of range".to_owned()),
                    false,
                )
            })?;
            Ok(DataStep {
                source_lba: *source_lba,
                dest_lba: *start_lba,
                sectors: *sectors,
                chunk: *chunk,
                shift,
                resumable: false,
                ntfs_hidden: *ntfs_hidden,
                regions: step.regions.clone(),
            })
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
        | StepKind::RecoverRecords { .. } => Err((
            ExecError::InvalidPlan("the relocation index does not point to a data step".to_owned()),
            false,
        )),
    }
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

/// 核对尚未复制的 NTFS 引导扇区并求出两处位置；调用发生在本次剩余块写入之前。
///
/// 主扇区给出卷总扇区数，备份扇区落在卷尾。已经位于续跑前缀中的源扇区可能已被
/// 自重叠搬移覆盖，只能从它的目标副本读取；其签名与内容已由前缀摘要核对。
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
    let primary_span = span_containing(spans, data.source_lba).ok_or_else(|| {
        (
            ExecError::InvalidPlan(
                "the NTFS primary boot sector lies outside the moved range".to_owned(),
            ),
            false,
        )
    })?;
    let primary = if source_lba_is_copied(spans, cursor, data.source_lba)? {
        let destination = shifted(primary_span, data.shift, sector_size)?;
        let relative = data.source_lba - primary_span.first_lba;
        let offset = destination
            .start()
            .checked_add(relative.checked_mul(sector_size).ok_or_else(|| {
                (
                    ExecError::InvalidPlan("the NTFS primary offset overflows".to_owned()),
                    false,
                )
            })?)
            .ok_or_else(|| {
                (
                    ExecError::InvalidPlan("the NTFS primary offset overflows".to_owned()),
                    false,
                )
            })?;
        let bytes = read_region(
            target,
            Region::sized(offset, sector_size).map_err(|_| {
                (
                    ExecError::InvalidPlan("the NTFS primary region is invalid".to_owned()),
                    false,
                )
            })?,
            CHUNK,
        )
        .map_err(|error| (error, false))?;
        if !is_ntfs_boot_sector(&bytes) {
            return Err((
                ExecError::Record(
                    "the copied primary boot sector does not match the verified resume prefix"
                        .to_owned(),
                ),
                false,
            ));
        }
        bytes
    } else {
        read_boot_sector(target, data.source_lba, sector_size, "primary")?
    };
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
    span_containing(spans, backup).ok_or_else(|| {
        (
            ExecError::InvalidPlan("the NTFS volume end lies outside the moved range".to_owned()),
            false,
        )
    })?;
    if !source_lba_is_copied(spans, cursor, backup)? {
        read_boot_sector(target, backup, sector_size, "backup")?;
    }
    Ok(HiddenSectors {
        value,
        primary: data.source_lba,
        backup,
    })
}

/// 返回包含给定源 LBA 的块；块顺序就是实际拷贝顺序。
fn span_containing(spans: &[ChunkSpan], lba: u64) -> Option<&ChunkSpan> {
    spans
        .iter()
        .find(|span| span.first_lba <= lba && lba < span.first_lba.saturating_add(span.len_lba))
}

/// 该源 LBA 是否位于已完成的前 `cursor` 个拷贝块中。
fn source_lba_is_copied(
    spans: &[ChunkSpan],
    cursor: u64,
    lba: u64,
) -> Result<bool, (ExecError, bool)> {
    let completed = usize_from(cursor).map_err(|error| (error, false))?;
    Ok(spans
        .iter()
        .take(completed)
        .any(|span| span.first_lba <= lba && lba < span.first_lba.saturating_add(span.len_lba)))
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
) -> Result<(), ExecError> {
    let sector = usize_from(sector_size)?;
    for lba in [hidden.primary, hidden.backup] {
        if lba < span.first_lba || lba >= span.first_lba.saturating_add(span.len_lba) {
            continue;
        }
        let relative = usize_from(lba - span.first_lba)?;
        let at = relative
            .checked_mul(sector)
            .and_then(|at| at.checked_add(NTFS_HIDDEN_SECTORS_OFFSET))
            .ok_or_else(|| ExecError::InvalidPlan("the NTFS field offset overflows".to_owned()))?;
        let field = bytes.get_mut(at..at + 4).ok_or_else(|| {
            ExecError::InvalidPlan("the NTFS field lies outside the chunk".to_owned())
        })?;
        field.copy_from_slice(&hidden.value.to_le_bytes());
    }
    Ok(())
}

/// 目标前缀的逐块内容摘要与跨块滚动摘要。
struct PrefixDigests {
    regions: Vec<(Region, Digest)>,
    digest: Digest,
}

/// 读取目标前缀并生成续跑比对与最终图像核对所需的摘要。
fn hash_prefix(
    handle: &mut dyn TargetHandle,
    spans: &[ChunkSpan],
    upto: u64,
    sector_size: u64,
    shift: i64,
    hasher: &mut Hasher,
) -> Result<PrefixDigests, (ExecError, bool)> {
    let upto = usize_from(upto).map_err(|error| (error, false))?;
    let mut written = Vec::with_capacity(upto);
    for span in spans.iter().take(upto) {
        let region = shifted(span, shift, sector_size)?;
        let bytes = read_region(handle, region, CHUNK).map_err(|error| (error, false))?;
        hasher.update(&bytes);
        written.push((region, digest(&bytes)));
    }
    Ok(PrefixDigests {
        regions: written,
        digest: hasher.finish(),
    })
}

fn usize_from(value: impl Into<u128>) -> Result<usize, ExecError> {
    let value = value.into();
    usize::try_from(value)
        .map_err(|_| ExecError::InvalidPlan(format!("{value} does not fit this platform's usize")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn copied_source_lba_boundaries_follow_the_chunk_cursor() {
        let spans = [
            ChunkSpan {
                first_lba: 3000,
                len_lba: 2,
            },
            ChunkSpan {
                first_lba: 3002,
                len_lba: 2,
            },
            ChunkSpan {
                first_lba: 3004,
                len_lba: 2,
            },
        ];
        for cursor in [0, 1, 2, 3, 99] {
            for lba in 2999..3007 {
                let expected = spans.iter().take(cursor).any(|span| {
                    span.first_lba <= lba && lba < span.first_lba.saturating_add(span.len_lba)
                });
                assert_eq!(
                    source_lba_is_copied(&spans, cursor as u64, lba).expect("测试游标适合当前平台"),
                    expected,
                    "cursor={cursor}, lba={lba}"
                );
            }
        }
        for (cursor, lba, expected) in [
            (0, 3000, false),
            (1, 3000, true),
            (1, 3001, true),
            (1, 3002, false),
            (2, 3004, false),
            (3, 3005, true),
            (3, 3006, false),
        ] {
            assert_eq!(
                source_lba_is_copied(&spans, cursor, lba).expect("测试游标适合当前平台"),
                expected
            );
        }
        assert_eq!(
            span_containing(&spans, 3001).map(|span| span.first_lba),
            Some(3000)
        );
        assert_eq!(span_containing(&spans, 3006), None);
    }

    #[test]
    fn checked_usize_conversion_refuses_values_beyond_the_target() {
        assert_eq!(usize_from(0u64).ok(), Some(0));
        assert_eq!(usize_from(512u64).ok(), Some(512));
        assert!(usize_from(u128::MAX).is_err());
        #[cfg(target_pointer_width = "32")]
        assert!(usize_from(u128::from(u32::MAX) + 1).is_err());
    }
}
