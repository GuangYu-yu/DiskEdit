//! `undo` 与 `replay` 的执行器：持锁、锁内重探身份、按记录改目标。
//!
//! 准入顺序：取记录目录锁 → 锁内重探身份 → 锁内重读记录 → 再按纯恢复器的结论
//! 动作。两个入口写的是记录里的同一对字节中的一侧：`undo` 写回原像，`replay`
//! 写回表区的写后字节，把已搬移作业的表步补完。先做只读判定：当前字节必须是
//! 本工具写后的样子、停在写前/写后之间的唯一断点，或已经是目标字节；三者之外
//! 一律拒绝并保留记录，绝不覆盖外部改动。判定通过后逆序写入并读回核对。清理先
//! 回读再删除、删除后对目录 `fsync`。`release` 复用这里的锁内现场准备与错误归档。

use std::path::{Path, PathBuf};

use diskedit_core::fingerprint::Fingerprint;
use diskedit_core::record::{
    CleanupPermit, Disposition, Frame, FrameKind, RecoveryExpectation, recover,
};
use diskedit_core::region::Region;

use super::transaction::LOCK_FILE;
use super::{ExecError, FailureKind, Outcome};
use crate::app::decide::{ConfirmedPlan, StepKind};
use crate::app::observe::RecoverMode;
use crate::app::observe::records::{RECORD_FILE, hex16};
use crate::platform::{Platform, TargetHandle, TargetIo};

/// 执行一份已确认的回滚计划。
pub fn run(platform: &dyn Platform, target: &Path, plan: &ConfirmedPlan) -> Outcome {
    match execute(platform, target, plan) {
        Ok(outcome) => outcome,
        Err((error, wrote)) => failure(error, wrote),
    }
}

fn execute(
    platform: &dyn Platform,
    target: &Path,
    plan: &ConfirmedPlan,
) -> Result<Outcome, (ExecError, bool)> {
    let mode = mode_of(plan)?;
    match mode {
        RecoverMode::Undo | RecoverMode::ReplayTableOnly => {}
        RecoverMode::Release { .. } => {
            return Err((
                ExecError::InvalidPlan("the plan asks for a release, not a rollback".to_owned()),
                false,
            ));
        }
    }
    let site = prepare(platform, target, plan)?;
    let Some(bytes) = site.bytes else {
        // 记录在执行层取锁前被清理：已无事可做。
        return Ok(Outcome::completed());
    };
    let identity = plan.identity();
    let total_bytes = platform
        .open_target_read_only(target)
        .map_err(|error| (ExecError::from(error), false))?
        .len();
    rollback(
        platform,
        target,
        &site.file,
        bytes,
        identity,
        mode,
        total_bytes,
    )
}

/// 锁内现场：记录目录、记录文件与记录字节。回放与放弃共用这一段准入。
pub(super) struct Site {
    /// 记录目录（含锁文件）。
    pub(super) directory: PathBuf,
    /// 记录文件路径。
    pub(super) file: PathBuf,
    /// 锁内读到的记录字节；没有记录时为 `None`。
    pub(super) bytes: Option<Vec<u8>>,
    /// 记录目录上的独占锁；生命周期覆盖整个写路径，不能只活到准入结束。
    _lock: Box<dyn crate::platform::StateLock>,
}

/// 锁内现场准入：建目录、取锁、重探身份、读记录。
pub(super) fn prepare(
    platform: &dyn Platform,
    target: &Path,
    plan: &ConfirmedPlan,
) -> Result<Site, (ExecError, bool)> {
    let identity = plan.identity();
    let root = platform.state_root().ok_or_else(|| {
        (
            ExecError::Record("the host has no state directory".to_owned()),
            false,
        )
    })?;
    // 记录目录按目标身份派生；锁与记录同目录。
    let directory: PathBuf = root.join("images").join(hex16(identity));
    platform
        .create_directory_all(&directory)
        .map_err(|error| (ExecError::from(error), false))?;
    let lock = platform
        .lock_state(&directory.join(LOCK_FILE))
        .map_err(|error| (ExecError::from(error), false))?;
    // 持锁后重探身份，计划指向的对象必须仍是当前对象。
    if !super::identity_still_matches(platform, target, identity) {
        return Err((
            ExecError::IdentityChanged("target identity changed after planning".to_owned()),
            false,
        ));
    }
    let file = directory.join(RECORD_FILE);
    let bytes = crate::app::observe::records::read_bytes(platform, &file)
        .map_err(|error| (ExecError::from(error), false))?;
    Ok(Site {
        directory,
        file,
        bytes,
        _lock: lock,
    })
}

pub(super) fn mode_of(plan: &ConfirmedPlan) -> Result<RecoverMode, (ExecError, bool)> {
    plan.steps()
        .iter()
        .find_map(|step| match &step.kind {
            StepKind::RecoverRecords { mode } => Some(*mode),
            StepKind::Inspect
            | StepKind::Check { .. }
            | StepKind::ListRecords
            | StepKind::VerifyRecord { .. }
            | StepKind::ScanRecords
            | StepKind::WriteTable { .. }
            | StepKind::AddPartition { .. }
            | StepKind::DeletePartition { .. }
            | StepKind::ResizePartition { .. }
            | StepKind::SetProperty { .. }
            | StepKind::MakeFilesystem { .. }
            | StepKind::GrowFilesystem { .. }
            | StepKind::ShrinkFilesystem { .. }
            | StepKind::RebuildSwap { .. }
            | StepKind::GrowFilesystemOnline { .. }
            | StepKind::ShrinkFilesystemOnline { .. }
            | StepKind::CopyPartition { .. }
            | StepKind::LvmPvShrink { .. }
            | StepKind::LvmGrowChain { .. }
            | StepKind::MovePartition { .. }
            | StepKind::RefreshKernelView { .. } => None,
        })
        .ok_or_else(|| {
            (
                ExecError::InvalidPlan("the plan has no recovery step".to_owned()),
                false,
            )
        })
}

fn rollback(
    platform: &dyn Platform,
    target: &Path,
    file: &Path,
    bytes: Vec<u8>,
    identity: Fingerprint,
    mode: RecoverMode,
    total_bytes: u64,
) -> Result<Outcome, (ExecError, bool)> {
    match recover(&bytes, RecoveryExpectation::new(identity, total_bytes)) {
        // 文件存在而字节为空：不是"没有记录"，其布局与目标身份都读不出来。
        Disposition::Absent => Err((
            ExecError::Record(format!(
                "the record at {} is empty — its layout and target cannot be read",
                file.display()
            )),
            false,
        )),
        // `permit` 由恢复器在证明目标未被写后签发；这里只能凭它跳过回写。
        Disposition::Discard { permit, .. } => {
            discard(platform, file, &bytes, permit).map_err(|error| (error, false))?;
            Ok(Outcome::completed())
        }
        Disposition::Foreign { magic } => Err((
            ExecError::Record(format!(
                "record was not written by this implementation: {:?}",
                String::from_utf8_lossy(&magic)
            )),
            false,
        )),
        Disposition::Manual { why } => Err((ExecError::Record(why.to_string()), false)),
        Disposition::Restore { frames, .. } | Disposition::Resume { frames, .. } => {
            // 已执行过不可逆步骤（外部建卷/改数据区）的记录没有完整原像，`undo`
            // 不能把它当成可回滚：那会把"外部动作已发生"悄悄清掉。彻底放弃走
            // `release`。
            if mode == RecoverMode::Undo && frames.iter().any(|frame| frame.irreversible) {
                return Err((
                    ExecError::Record(
                        "the record contains an irreversible step; build/format or data writes \
                         cannot be rolled back — use `release` to abandon it explicitly"
                            .to_owned(),
                    ),
                    false,
                ));
            }
            let items = preimages(&frames).map_err(|error| (error, false))?;
            // 数据步已经不可逆地搬过，记录里却没有表区写后字节：向前无处完成，退回
            // 旧表又会让唯一的完整副本失去指向。这条记录只能重跑同一命令补齐，或
            // 显式放弃。
            if mode == RecoverMode::ReplayTableOnly
                && items.is_empty()
                && frames.iter().any(|frame| frame.irreversible)
            {
                return Err((
                    ExecError::Record(
                        "the move copied data but the record holds no table write to \
                         complete; rerun the same command to finish it, or use `release` \
                         to abandon the record"
                            .to_owned(),
                    ),
                    false,
                ));
            }
            // 能证明目标未写的空原像记录，恢复器已判成 `Discard`；走到这里的空
            // 原像记录无法证明目标未被写，不能静默清掉。
            if items.is_empty() {
                return Err((
                    ExecError::Record(
                        "the record holds no restorable preimage; keep it for inspection and \
                         use `release` only after confirming the target's state"
                            .to_owned(),
                    ),
                    false,
                ));
            }
            let payload = match mode {
                RecoverMode::Undo => Payload::Original,
                RecoverMode::ReplayTableOnly => {
                    if items.iter().any(|item| item.after.is_empty()) {
                        return Err((
                            ExecError::Record(
                                "the record holds a table preimage without the bytes this tool \
                                 wrote there; the table write cannot be completed"
                                    .to_owned(),
                            ),
                            false,
                        ));
                    }
                    Payload::After
                }
                RecoverMode::Release { .. } => {
                    unreachable!("release is rejected before the record is read")
                }
            };
            let pending =
                admit_restore(platform, target, &items, payload).map_err(|error| (error, false))?;
            let wrote = if pending {
                restore(platform, target, &items, payload)?
            } else {
                false
            };
            clear(platform, file, &bytes).map_err(|error| (error, wrote))?;

            Ok(match mode {
                RecoverMode::Undo => Outcome::rolled_back(),
                RecoverMode::ReplayTableOnly => Outcome::completed(),
                RecoverMode::Release { .. } => unreachable!("已在上面排除"),
            })
        }
    }
}

/// 一条待回写的原像：区间、原始字节与本步写后字节。
struct Preimage {
    region: Region,
    data: Vec<u8>,
    after: Vec<u8>,
}

/// 从记录帧里取出表写步骤登记的原像。
///
/// 不可逆帧来自文件系统或数据搬移步骤：它们的区间即使携带写后字节，也不是表区
/// 原像，回放时必须跳过。合法性由 core 的同一条谓词判定。
fn preimages(frames: &[Frame]) -> Result<Vec<Preimage>, ExecError> {
    let mut out = Vec::new();
    for frame in frames
        .iter()
        .filter(|frame| frame.kind == FrameKind::Preimage && !frame.irreversible)
    {
        for region in &frame.regions {
            if region.data.is_empty() {
                continue;
            }
            region.verify().map_err(|error| {
                ExecError::Record(format!("the recorded preimage is not replayable: {error}"))
            })?;
            let span = Region::sized(region.offset, region.len).map_err(|_| {
                ExecError::Record("the recorded preimage region is out of range".to_owned())
            })?;
            out.push(Preimage {
                region: span,
                data: region.data.clone(),
                after: region.after.clone(),
            });
        }
    }
    Ok(out)
}

/// 当前字节相对原像/写后字节的归类。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RecordedWrite {
    /// 已是本步写后的样子。
    After,
    /// 已是原文。
    Original,
    /// 本工具的写在区间内停下。
    Torn { cut: usize },
}

impl RecordedWrite {
    /// 前缀与后缀分别计算；一次写只留一个切点。
    fn of(now: &[u8], after: &[u8], pre: &[u8]) -> Option<Self> {
        if now == after {
            return Some(Self::After);
        }
        if now == pre {
            return Some(Self::Original);
        }
        if after.is_empty() || now.len() != after.len() || now.len() != pre.len() {
            return None;
        }
        let prefix =
            |of: &[u8], front: &[u8]| of.iter().zip(front).take_while(|(a, b)| a == b).count();
        let suffix = |of: &[u8], back: &[u8]| {
            of.iter()
                .zip(back.iter().rev())
                .take_while(|(a, b)| a == b)
                .count()
        };
        let fits = |p: usize, s: usize, len: usize| p + s >= len;
        let forward = (prefix(after, now), suffix(pre, now));
        let backward = (prefix(pre, now), suffix(after, now));
        match (
            fits(forward.0, forward.1, now.len()),
            fits(backward.0, backward.1, now.len()),
        ) {
            (true, true) if backward.0 > forward.0 => Some(Self::Torn { cut: backward.0 }),
            (true, _) => Some(Self::Torn { cut: forward.0 }),
            (false, true) => Some(Self::Torn { cut: backward.0 }),
            (false, false) => None,
        }
    }
}

/// 一次写只在一个位置停下；两处断点意味着盘面被外部改过。
#[derive(Default)]
struct TearLog {
    first: Option<u64>,
    conflict: bool,
}

impl TearLog {
    fn record(&mut self, at: u64) -> Result<(), u64> {
        let Some(first) = self.first else {
            self.first = Some(at);
            return Ok(());
        };
        if self.conflict || first != at {
            self.conflict = true;
            return Err(first);
        }
        Ok(())
    }
}

/// 把逆序回放中原先写过的区间叠加到读出字节上。
fn read_virtual(
    mut read: impl FnMut(u64, usize) -> Result<Vec<u8>, ExecError>,
    offset: u64,
    len: usize,
    patches: &[(u64, Vec<u8>)],
) -> Result<Vec<u8>, ExecError> {
    let mut buffer = read(offset, len)?;
    for (patch_at, patch) in patches {
        let patch_end = patch_at.saturating_add(patch.len() as u64);
        let overlap_start = (*patch_at).max(offset);
        let overlap_end = patch_end.min(offset + len as u64);
        if overlap_start >= overlap_end {
            continue;
        }
        let copy = (overlap_end - overlap_start) as usize;
        let from = (overlap_start - patch_at) as usize;
        let to = (overlap_start - offset) as usize;
        buffer[to..to + copy].copy_from_slice(&patch[from..from + copy]);
    }
    Ok(buffer)
}

/// 回写完成后的整段字节：先写的条目后叠加，因此逆序覆盖。
fn image_of(preimages: &[Preimage], payload: Payload) -> Result<Vec<(u64, Vec<u8>)>, ExecError> {
    let mut image: Vec<(u64, Vec<u8>)> = Vec::new();
    for item in preimages.iter().rev() {
        let offset = item.region.start();
        let mut merged = item.bytes(payload).to_vec();
        let end = offset + merged.len() as u64;
        // 让新段覆盖已有段的重叠部分。
        let mut next: Vec<(u64, Vec<u8>)> = Vec::with_capacity(image.len() + 1);
        for (at, bytes) in &image {
            let other_end = at + bytes.len() as u64;
            if other_end <= offset || *at >= end {
                next.push((*at, bytes.clone()));
                continue;
            }
            if *at < offset {
                next.push((*at, bytes[..(offset - at) as usize].to_vec()));
            }
            if other_end > end {
                next.push((end, bytes[(end - at) as usize..].to_vec()));
            }
        }
        next.push((offset, std::mem::take(&mut merged)));
        next.sort_by_key(|(at, _)| *at);
        image = next;
    }
    Ok(image)
}

fn target_matches_image(
    mut read: impl FnMut(u64, usize) -> Result<Vec<u8>, ExecError>,
    image: &[(u64, Vec<u8>)],
) -> Result<bool, ExecError> {
    for (offset, expected) in image {
        if read(*offset, expected.len())? != *expected {
            return Ok(false);
        }
    }
    Ok(true)
}

/// 只用一侧字节回写：原像（回滚）或写后字节（向前完成）。
#[derive(Clone, Copy, Debug)]
enum Payload {
    /// 写前字节。
    Original,
    /// 写后字节。
    After,
}

impl Preimage {
    /// 这一侧要落盘的字节。
    fn bytes(&self, payload: Payload) -> &[u8] {
        match payload {
            Payload::Original => &self.data,
            Payload::After => &self.after,
        }
    }
}

/// 只读判定"盘面是否还需要回写"。返回 `true` 表示至少一条要写。
///
/// 每条的当前字节必须是原像、写后字节，或停在两者之间唯一断点的撕裂值；
/// 其余情况说明盘面被外部改过，拒绝并保留记录。
fn admit_restore<P: TargetIo + ?Sized>(
    platform: &P,
    target: &Path,
    preimages: &[Preimage],
    payload: Payload,
) -> Result<bool, ExecError> {
    if preimages.is_empty() {
        return Ok(false);
    }
    let handle = platform.open_target_read_only(target)?;
    let image = image_of(preimages, payload)?;
    if target_matches_image(|at, len| read_exact(handle.as_ref(), at, len), &image)? {
        return Ok(false);
    }
    let mut patches: Vec<(u64, Vec<u8>)> = Vec::new();
    let mut tears = TearLog::default();
    let mut pending = false;
    for item in preimages.iter().rev() {
        let offset = item.region.start();
        let wanted = item.bytes(payload);
        let now = read_virtual(
            |at, len| read_exact(handle.as_ref(), at, len),
            offset,
            wanted.len(),
            &patches,
        )?;
        if now != wanted {
            let torn = match RecordedWrite::of(&now, &item.after, &item.data) {
                Some(RecordedWrite::After) => None,
                Some(RecordedWrite::Torn { cut }) => Some(cut),
                Some(RecordedWrite::Original) => {
                    // 盘面仍是原像，而要落的字节是写后字节：这条必须写。
                    pending = true;
                    patches.push((offset, wanted.to_vec()));
                    continue;
                }
                None => {
                    return Err(ExecError::Record(format!(
                        "target bytes at [{}..{}) no longer hold the recorded preimage or the bytes this tool wrote there — the disk changed outside this tool; restoring would overwrite that change (B24)",
                        item.region.start(),
                        item.region.end()
                    )));
                }
            };
            if let Some(cut) = torn
                && let Err(first) = tears.record(offset + cut as u64)
            {
                return Err(ExecError::Record(format!(
                    "an interrupted write shows up at offset {first} and again at offset {} — one write stops in one place, so two separate break points mean the disk changed outside this tool; refusing to restore (B24)",
                    offset + cut as u64
                )));
            }
            pending = true;
        }
        patches.push((offset, wanted.to_vec()));
    }
    Ok(pending)
}

/// 逆序写入选定的一侧字节，随后按并集图像读回核对。首个字节写出去之后的任何失败都按待恢复报告。
fn restore<P: TargetIo + ?Sized>(
    platform: &P,
    target: &Path,
    preimages: &[Preimage],
    payload: Payload,
) -> Result<bool, (ExecError, bool)> {
    let mut handle = platform
        .open_target(target)
        .map_err(|error| (ExecError::from(error), false))?;
    let declared: Vec<Region> = preimages.iter().map(|item| item.region).collect();
    // 恢复写入也走唯一写通道：原始写原语只留在通道内部，授权来自记录里的字节。
    let mut channel = super::WriteChannel::for_recovery(handle.as_mut(), &declared);
    let mut patches: Vec<(u64, Vec<u8>)> = Vec::new();
    let mut wrote = false;
    for item in preimages.iter().rev() {
        let offset = item.region.start();
        let wanted = item.bytes(payload);
        let now = read_virtual(
            |at, len| channel.read_exact(at, len),
            offset,
            wanted.len(),
            &patches,
        )
        .map_err(|error| (error, wrote))?;
        if now == wanted {
            patches.push((offset, wanted.to_vec()));
            continue;
        }
        // 判定与写之间不再留窗口：这里重新按同一判据核对。
        if RecordedWrite::of(&now, &item.after, &item.data).is_none() {
            return Err((
                ExecError::Record(format!(
                    "target bytes at [{}..{}) changed while restoring — refusing to overwrite the foreign edit (B24)",
                    item.region.start(),
                    item.region.end()
                )),
                wrote,
            ));
        }
        channel
            .write(item.region, wanted)
            .map_err(|error| (error, wrote))?;
        wrote = true;
        patches.push((offset, wanted.to_vec()));
    }
    channel.barrier().map_err(|error| (error, wrote))?;
    let image = image_of(preimages, payload).map_err(|error| (error, wrote))?;
    if !target_matches_image(|at, len| channel.read_exact(at, len), &image)
        .map_err(|error| (error, wrote))?
    {
        return Err((
            ExecError::Io(
                "the restore wrote the recorded bytes but the target holds different bytes"
                    .to_owned(),
            ),
            wrote,
        ));
    }
    Ok(wrote)
}

/// 从目标读满 `len` 字节；短读按环境故障处理。
fn read_exact(handle: &dyn TargetHandle, offset: u64, len: usize) -> Result<Vec<u8>, ExecError> {
    let mut buffer = vec![0u8; len];
    let mut filled = 0usize;
    while filled < len {
        let read = handle.read_at(offset + filled as u64, &mut buffer[filled..])?;
        if read == 0 {
            return Err(ExecError::Io(format!(
                "target ended before {len} bytes could be read at {offset}"
            )));
        }
        filled += read;
    }
    Ok(buffer)
}

/// 清理：回读必须仍是同一份记录，才删除并对目录 `fsync`。
/// 不回写目标，直接删除记录。
///
/// 只有恢复器签发的 [`CleanupPermit`] 才能调用，避免新增调用方绕过"证明未写"。
fn discard(
    platform: &dyn Platform,
    file: &Path,
    expected: &[u8],
    _permit: CleanupPermit,
) -> Result<(), ExecError> {
    clear(platform, file, expected)
}

fn clear(platform: &dyn Platform, file: &Path, expected: &[u8]) -> Result<(), ExecError> {
    let current = crate::app::observe::records::read_bytes(platform, file)?;
    if current.as_deref() != Some(expected) {
        return Err(ExecError::Record(
            "the record changed before it could be cleaned up".to_owned(),
        ));
    }
    platform.remove_record(file)?;
    Ok(())
}

/// 把执行错误归档为可报告的终态。
pub(super) fn failure(error: ExecError, wrote: bool) -> Outcome {
    if wrote {
        return Outcome::needs_recovery(error.to_string());
    }
    let kind = match &error {
        ExecError::Unsupported(_) => FailureKind::Unsupported,
        ExecError::Record(_)
        | ExecError::IdentityChanged(_)
        | ExecError::InvalidPlan(_)
        | ExecError::Occupied(_)
        | ExecError::UsageUnknown(_) => FailureKind::Refused,
        ExecError::Platform(_) | ExecError::Io(_) => FailureKind::FailedBeforeWrite,
        ExecError::Postcondition(_) | ExecError::Injected(_) => FailureKind::Internal,
    };
    Outcome::unwritten(kind, error.to_string())
}

#[cfg(test)]
mod tests;
