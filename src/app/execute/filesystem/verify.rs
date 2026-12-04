//! 文件系统尺寸回读：按族选只读探针，并按方向核对目标字节数。
//!
//! 新增一种文件系统的尺寸回读只应改动本模块与纯核档案表；调度层不登记能力。

use std::path::Path;

use diskedit_core::fs::{FsKind, Program};

use super::*;
use crate::platform::{Platform, ToolOutcome, ToolRun, ToolRunner};

/// 尺寸核对的方向：扩容要求到得了目标，收缩要求不超过目标。
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum SizeDirection {
    Grow,
    Shrink,
}

/// 尺寸判据的唯一入口：按文件系统族运行只读探针，并按方向核对目标字节数。
///
/// `probe_path` 是探针要读的对象：XFS 的 `-n` 读挂载点，其余族读设备。
/// 没有只读探针的族返回 [`ExecError::Unsupported`]，绝不凭工具退出码当作成功。
pub(super) fn verify_size(
    platform: &dyn Platform,
    kind: FsKind,
    probe_path: &Path,
    expected: u64,
    direction: SizeDirection,
) -> Result<(), ExecError> {
    let path = probe_path.display().to_string();
    match kind {
        FsKind::Ext => {
            let run = probe(platform, Program::Dumpe2fs, &["-h".to_owned(), path])?;
            verify_ext_size(&run, expected)
        }
        FsKind::Ntfs => {
            let run = probe(
                platform,
                Program::Ntfsresize,
                &["--info".to_owned(), "--force".to_owned(), path],
            )?;
            verify_ntfs_size(&run, expected, direction)
        }
        FsKind::Btrfs => {
            let run = probe(
                platform,
                Program::Btrfs,
                &[
                    "inspect-internal".to_owned(),
                    "dump-super".to_owned(),
                    "-f".to_owned(),
                    path,
                ],
            )?;
            verify_btrfs_size(&run, expected, direction == SizeDirection::Shrink)
        }
        FsKind::Xfs => {
            let run = probe(platform, Program::XfsGrowfs, &["-n".to_owned(), path])?;
            verify_xfs_size(&run, expected)
        }
        FsKind::Squashfs
        | FsKind::Erofs
        | FsKind::F2fs
        | FsKind::Exfat
        | FsKind::Vfat
        | FsKind::HfsPlus
        | FsKind::Apfs
        | FsKind::Bcachefs
        | FsKind::Jfs
        | FsKind::Reiserfs
        | FsKind::Udf => Err(ExecError::Unsupported(format!(
            "no read-back size probe is available for {}",
            kind.as_str()
        ))),
    }
}

/// 运行一次只读探针；退出码非零即按"探针失败"报错，不解析半截输出。
pub(super) fn probe<P: ToolRunner + ?Sized>(
    platform: &P,
    program: Program,
    args: &[String],
) -> Result<ToolRun, ExecError> {
    let run = platform
        .run(program, args, crate::platform::TOOL_DEADLINE)
        .map_err(ExecError::from)?;
    if run.succeeded() {
        return Ok(run);
    }
    Err(ExecError::Postcondition(format!(
        "{} {}: {}",
        platform.tool_name(program),
        run.outcome_text(),
        run.stderr.trim()
    )))
}
/// 外部工具一次运行的可观察结局。
///
/// 这是"是否达成预期"的语义层：进程退出码先由平台层判成三态结局，再叠加各程序
/// 自己的成功码政策（如检查器的 1、2 表示已修复）。关键是"没跑起来"与"跑过但
/// 结局不可知"必须分开：前者可以直接报未改动，后者可能已经写了一半，只有它能
pub(super) enum ToolDisposition {
    /// 启动并达成预期（检查器的"已修复"也算）。
    Done(ToolRun),
    /// 启动并退出非零且不是可接受的成功码。
    Failed(ToolRun),
    /// 没有启动，工具不可用或无法执行。
    NotStarted(crate::platform::PlatformError),
    /// 启动了但结局不可知（被信号终止、超时或等待失败）。
    Indeterminate(ToolRun),
}

/// 该程序的退出码是否表示成功。检查器的 1 与 2 是"已修复/已修复需重启"，
/// 校验通过的命令在脏文件系统上会给出这两个码。
pub(super) fn exit_is_clean(program: Program, code: i32) -> bool {
    if let Program::E2fsck = program {
        return (0..=2).contains(&code);
    }
    code == 0
}

pub(super) fn run_outcome(
    program: Program,
    result: crate::platform::PlatformResult<ToolRun>,
) -> ToolDisposition {
    match result {
        Err(error) => ToolDisposition::NotStarted(error),
        Ok(run) => match run.outcome {
            ToolOutcome::Succeeded => ToolDisposition::Done(run),
            ToolOutcome::Failed(code) if exit_is_clean(program, code) => ToolDisposition::Done(run),
            ToolOutcome::Failed(_) => ToolDisposition::Failed(run),
            ToolOutcome::Indeterminate(_) => ToolDisposition::Indeterminate(run),
        },
    }
}

/// 从文件系统尺寸探针的输出读块数与块大小。
pub(super) fn ext_geometry(stdout: &str) -> Option<(u64, u64)> {
    let mut count = None;
    let mut size = None;
    for line in stdout.lines() {
        if let Some(rest) = line.strip_prefix("Block count:") {
            count = rest.split_whitespace().next().and_then(|t| t.parse().ok());
        } else if let Some(rest) = line.strip_prefix("Block size:") {
            size = rest.split_whitespace().next().and_then(|t| t.parse().ok());
        }
    }
    count.zip(size)
}

/// 回读核对：文件系统必须长到目标字节数（按块的整数倍对齐）。
pub(super) fn verify_ext_size(run: &ToolRun, expected: u64) -> Result<(), ExecError> {
    let (count, size) = ext_geometry(&run.stdout).ok_or_else(|| {
        ExecError::Postcondition("the filesystem probe did not report the geometry".to_owned())
    })?;
    let total = count
        .checked_mul(size)
        .ok_or_else(|| ExecError::Postcondition("the filesystem geometry overflows".to_owned()))?;
    if total > expected || expected - total >= size {
        return Err(ExecError::Postcondition(format!(
            "the filesystem is {total} bytes, not the expected {expected} bytes rounded to its {size}-byte blocks"
        )));
    }
    Ok(())
}

/// XFS 只读几何探针输出的 `data` 行：`bsize=N blocks=M`。内部日志落在数据区内，
/// 因此数据区块数乘块大小就是文件系统覆盖的字节数。
pub(super) fn verify_xfs_size(run: &ToolRun, expected: u64) -> Result<(), ExecError> {
    let (blocks, block_size) = xfs_geometry(&run.stdout).ok_or_else(|| {
        ExecError::Postcondition("the XFS probe did not report the data geometry".to_owned())
    })?;
    let total = blocks
        .checked_mul(block_size)
        .ok_or_else(|| ExecError::Postcondition("the filesystem geometry overflows".to_owned()))?;
    if total > expected || expected - total >= block_size {
        return Err(ExecError::Postcondition(format!(
            "the filesystem is {total} bytes, not the expected {expected} bytes rounded to its \
             {block_size}-byte blocks"
        )));
    }
    Ok(())
}

pub(super) fn xfs_geometry(text: &str) -> Option<(u64, u64)> {
    text.lines().find_map(|line| {
        let mut tokens = line.split_whitespace();
        if tokens.next()? != "data" {
            return None;
        }
        let mut blocks = None;
        let mut block_size = None;
        for token in tokens {
            if let Some(value) = token.strip_prefix("blocks=") {
                blocks = value.trim_end_matches(',').parse().ok();
            }
            if let Some(value) = token.strip_prefix("bsize=") {
                block_size = value.trim_end_matches(',').parse().ok();
            }
        }
        Some((blocks?, block_size?))
    })
}

/// btrfs 超级块里的 `total_bytes` 与 `sectorsize`：前者是文件系统总尺寸、后者是放置单元。
/// 扩容要求 `total_bytes` 落在 `[expected - sectorsize, expected]` 内；收缩只要求不大于
/// `expected`（内核可能缩到比请求更小的可用尺寸）。解析失败不猜默认值。
pub(super) fn verify_btrfs_size(
    run: &ToolRun,
    expected: u64,
    shrink: bool,
) -> Result<(), ExecError> {
    let total = leading_field(&run.stdout, "total_bytes").ok_or_else(|| {
        ExecError::Postcondition("the btrfs superblock probe did not report total_bytes".to_owned())
    })?;
    let unit = leading_field(&run.stdout, "sectorsize").ok_or_else(|| {
        ExecError::Postcondition("the btrfs superblock probe did not report sectorsize".to_owned())
    })?;
    let unit = unit.max(1);
    if shrink {
        if total > expected {
            return Err(ExecError::Postcondition(format!(
                "the filesystem is still {total} bytes, more than the requested {expected} bytes"
            )));
        }
        return Ok(());
    }
    if total > expected || expected - total >= unit {
        return Err(ExecError::Postcondition(format!(
            "the filesystem is {total} bytes, not the expected {expected} bytes rounded to its {unit}-byte sectors"
        )));
    }
    Ok(())
}

/// `dump-super` 输出的行首字段：只接受行首的 `name` 加空白再加十进制数。
/// 不带行首锚定会同时命中 `dev_item.total_bytes` 与备份超级块的同名字段。
pub(super) fn leading_field(text: &str, name: &str) -> Option<u64> {
    text.lines().find_map(|line| {
        let rest = line.strip_prefix(name)?;
        let first = rest.chars().next()?;
        if !first.is_ascii_whitespace() {
            return None;
        }
        rest.split_whitespace().next()?.parse().ok()
    })
}

/// NTFS 的对称回读：只读卷信息探针的 `Current volume size` 必须到位。
///
/// 收缩要求不大于请求值（工具可能缩到略小于请求的可用尺寸）；扩容要求不小于
/// 目标并落在卷的分配单元内，避免"工具退 0 而卷还是旧的"被当作成功。
pub(super) fn verify_ntfs_size(
    run: &ToolRun,
    expected: u64,
    direction: SizeDirection,
) -> Result<(), ExecError> {
    let total = ntfs_current_size(&run.stdout).ok_or_else(|| {
        ExecError::Postcondition(
            "the ntfs info probe did not report \"Current volume size\"".to_owned(),
        )
    })?;
    if direction == SizeDirection::Shrink {
        if total > expected {
            return Err(ExecError::Postcondition(format!(
                "the filesystem is still {total} bytes, more than the requested {expected} bytes"
            )));
        }
        return Ok(());
    }
    let unit = ntfs_cluster_size(&run.stdout).ok_or_else(|| {
        ExecError::Postcondition(
            "the ntfs info probe did not report \"Cluster size\"; the grow target cannot be \
             verified against the volume's allocation unit"
                .to_owned(),
        )
    })?;
    if unit == 0 {
        return Err(ExecError::Postcondition(
            "the ntfs info probe reported a zero cluster size".to_owned(),
        ));
    }
    if total > expected || expected - total >= unit {
        return Err(ExecError::Postcondition(format!(
            "the filesystem is {total} bytes, not the expected {expected} bytes rounded to its \
             {unit}-byte clusters"
        )));
    }
    Ok(())
}

/// 卷信息探针的 `Current volume size: <bytes> bytes (...)` 行取值。
pub(super) fn ntfs_current_size(text: &str) -> Option<u64> {
    text.lines().find_map(|line| {
        let rest = line.trim().strip_prefix("Current volume size:")?;
        rest.split_whitespace().next()?.parse().ok()
    })
}

/// 卷信息探针的 `Cluster size : <bytes> bytes` 行取值；缺失时不猜默认值。
pub(super) fn ntfs_cluster_size(text: &str) -> Option<u64> {
    text.lines().find_map(|line| {
        let (name, rest) = line.trim().split_once(':')?;
        if name.trim() != "Cluster size" {
            return None;
        }
        rest.split_whitespace().next()?.parse().ok()
    })
}
