//! 文件系统尺寸回读：按族选只读探针，并按方向核对目标字节数。
//!
//! 新增一种文件系统的尺寸回读只应改动本模块与纯核档案表；调度层不登记能力。

use crate::app::execute::ExecError;

use std::path::{Path, PathBuf};

use diskedit_core::fs::{
    ContentKind, FsKind, ProbeTarget, Program, SizeParse, SizeReadback, catalog, path_operand,
};

use crate::app::observe::content::{
    ext_geometry, leading_field, ntfs_cluster_size, ntfs_current_size, xfs_geometry,
};
use crate::platform::{Launched, MountControl, ToolOutcome, ToolRun, ToolRunner};

/// 尺寸核对的方向：扩容要求到得了目标，收缩要求不超过目标。
#[derive(Clone, Copy, PartialEq, Eq)]
pub(in crate::app::execute) enum SizeDirection {
    Grow,
    Shrink,
}

/// 尺寸判据的唯一入口：按档案登记的探针回读，并按方向核对目标字节数。
///
/// 探针、旗标、解析策略与读取对象都来自 [`catalog::Profile::size_readback`]；
/// 本模块不按族名判断。没有只读探针的族返回 [`ExecError::Unsupported`]，绝不凭
/// 工具退出码当作成功。
pub(in crate::app::execute) fn verify_size<P: ToolRunner + ?Sized>(
    platform: &P,
    kind: FsKind,
    device: &Path,
    mounted: Option<&Path>,
    expected: u64,
    direction: SizeDirection,
) -> Result<(), ExecError> {
    let (run, parse) = run_size_probe(platform, kind, device, mounted)?;
    match parse {
        SizeParse::ExtGeometry => verify_ext_size(&run, expected),
        SizeParse::NtfsVolume => verify_ntfs_size(&run, expected, direction),
        SizeParse::BtrfsSuperblock => {
            verify_btrfs_size(&run, expected, direction == SizeDirection::Shrink)
        }
        SizeParse::XfsDataGeometry => verify_xfs_size(&run, expected),
    }
}

/// 按档案登记的读取对象为尺寸回读准备挂载点：按设备读取的族不需要挂载点，
/// 按挂载点读取的族必须从平台反查到唯一挂载点，未挂载或无法反查即失败。
pub(in crate::app::execute) fn size_probe_mount<P: ToolRunner + MountControl + ?Sized>(
    platform: &P,
    kind: FsKind,
    device: &Path,
) -> Result<Option<PathBuf>, ExecError> {
    let readback = catalog::profile(ContentKind::Filesystem(kind)).size_readback;
    let Some((_, _, _, target)) = readback.probe() else {
        return Err(ExecError::Unsupported(format!(
            "no read-back size probe is available for {}",
            kind.as_str()
        )));
    };
    match target {
        ProbeTarget::Device => Ok(None),
        ProbeTarget::MountPoint => match platform.device_mount_point(device) {
            Ok(Some(point)) => Ok(Some(point)),
            Ok(None) => Err(ExecError::Postcondition(format!(
                "{} is not mounted; its size probe reads a mount point and cannot verify the resize",
                device.display()
            ))),
            Err(error) => Err(ExecError::from(error)),
        },
    }
}

/// 用族档案登记的只读探针读回当前文件系统几何 `(blocks, block_size)`。
///
/// 语法解析来自纯核的 [`diskedit_core::fs::geometry::probe_geometry`]，与来宾
/// 报表共用同一份解析，供宿主独立核对载体回报。
pub(super) fn read_size_geometry<P: ToolRunner + ?Sized>(
    platform: &P,
    kind: FsKind,
    device: &Path,
    mounted: Option<&Path>,
) -> Result<(u64, u64), ExecError> {
    let (run, parse) = run_size_probe(platform, kind, device, mounted)?;
    diskedit_core::fs::geometry::probe_geometry(parse, &run.stdout).ok_or_else(|| {
        ExecError::Postcondition(format!(
            "the {} size probe did not report a usable filesystem geometry",
            kind.as_str()
        ))
    })
}

fn run_size_probe<P: ToolRunner + ?Sized>(
    platform: &P,
    kind: FsKind,
    device: &Path,
    mounted: Option<&Path>,
) -> Result<(ToolRun, SizeParse), ExecError> {
    let profile = catalog::profile(ContentKind::Filesystem(kind));
    let readback: SizeReadback = profile.size_readback;
    let Some((program, flags, parse, target)) = readback.probe() else {
        return Err(ExecError::Unsupported(format!(
            "no read-back size probe is available for {}",
            kind.as_str()
        )));
    };
    let probe_path = match target {
        ProbeTarget::Device => device,
        ProbeTarget::MountPoint => mounted.ok_or_else(|| {
            ExecError::InvalidPlan(
                "the size probe reads a mount point but no mount was established".to_owned(),
            )
        })?,
    };
    let mut args = flags
        .iter()
        .map(|flag| (*flag).to_owned())
        .collect::<Vec<_>>();
    args.push(path_operand(probe_path).map_err(|error| ExecError::InvalidPlan(error.to_string()))?);
    let run = probe(platform, program, &args)?;
    Ok((run, parse))
}

/// 运行一次只读探针；退出码非零即按"探针失败"报错，不解析半截输出。
pub(super) fn probe<P: ToolRunner + ?Sized>(
    platform: &P,
    program: Program,
    args: &[String],
) -> Result<ToolRun, ExecError> {
    let run = match platform.run(program, args, crate::platform::TOOL_DEADLINE) {
        Launched::Started(run) => run,
        Launched::Unstarted(error) => return Err(ExecError::from(error)),
    };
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
/// 结局不可知"必须分开：前者可以直接报未改动，后者可能已经写了一半，只有
/// [`ToolDisposition::Indeterminate`] 能表达这种差别。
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

/// 该程序的退出码是否表示成功。策略由程序身份本身给出。
pub(super) fn exit_is_clean(program: Program, code: i32) -> bool {
    program.exit_is_clean(code)
}

pub(super) fn run_outcome(program: Program, result: Launched<ToolRun>) -> ToolDisposition {
    match result {
        Launched::Unstarted(error) => ToolDisposition::NotStarted(error),
        Launched::Started(run) => match run.outcome {
            ToolOutcome::Succeeded => ToolDisposition::Done(run),
            ToolOutcome::Failed(code) if exit_is_clean(program, code) => ToolDisposition::Done(run),
            ToolOutcome::Failed(_) => ToolDisposition::Failed(run),
            ToolOutcome::Indeterminate(_) => ToolDisposition::Indeterminate(run),
        },
    }
}

/// 回读核对：文件系统必须长到目标字节数（按块的整数倍对齐）。
pub(super) fn verify_ext_size(run: &ToolRun, expected: u64) -> Result<(), ExecError> {
    let (count, size) = ext_geometry(&run.stdout).ok_or_else(|| {
        ExecError::Postcondition("the filesystem probe did not report the geometry".to_owned())
    })?;
    if count == 0 || size == 0 {
        return Err(ExecError::Postcondition(
            "the filesystem probe reported zero blocks or a zero block size".to_owned(),
        ));
    }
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
    if blocks == 0 || block_size == 0 {
        return Err(ExecError::Postcondition(
            "the XFS probe reported zero blocks or a zero block size".to_owned(),
        ));
    }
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
    if total == 0 || unit == 0 {
        return Err(ExecError::Postcondition(
            "the btrfs superblock probe reported a zero size or sectorsize".to_owned(),
        ));
    }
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
    if total == 0 {
        return Err(ExecError::Postcondition(
            "the ntfs info probe reported a zero volume size".to_owned(),
        ));
    }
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

#[cfg(test)]
mod tests {
    use std::path::Path;

    use diskedit_core::fs::{FsKind, Program, ProgramKind};

    use super::super::testing::{Probe, geometry};
    use super::*;
    use crate::app::execute::ExecError;
    use crate::platform::{IndeterminateReason, ToolOutcome, ToolRun};

    #[test]
    fn size_checks_run_the_family_probe_and_enforce_the_direction() {
        let device = Path::new("target-with-prefix");

        let ext = Probe::with(&geometry(100, 1024));
        assert!(
            verify_size(
                &ext,
                FsKind::Ext,
                device,
                None,
                100 * 1024,
                SizeDirection::Grow
            )
            .is_ok()
        );
        assert_eq!(
            ext.calls(),
            vec![(
                Program::from_kind(ProgramKind::Dumpe2fs),
                vec!["-h".to_owned(), "target-with-prefix".to_owned()]
            )]
        );

        let short = Probe::with(&geometry(100, 1024));
        assert!(
            verify_size(
                &short,
                FsKind::Ext,
                device,
                None,
                100 * 1024 + 1024,
                SizeDirection::Grow
            )
            .is_err()
        );

        let ntfs = Probe::with(
            "Current volume size: 104857600 bytes (105 MB)\nCluster size               : 4096 bytes\n",
        );
        assert!(
            verify_size(
                &ntfs,
                FsKind::Ntfs,
                device,
                None,
                104_857_600,
                SizeDirection::Grow
            )
            .is_ok()
        );
        assert_eq!(
            ntfs.calls()[0].0,
            Program::from_kind(ProgramKind::Ntfsresize)
        );

        let btrfs = Probe::with("sectorsize             4096\ntotal_bytes            104857600\n");
        assert!(
            verify_size(
                &btrfs,
                FsKind::Btrfs,
                device,
                None,
                104_857_600,
                SizeDirection::Shrink
            )
            .is_ok()
        );
        assert_eq!(btrfs.calls()[0].0, Program::from_kind(ProgramKind::Btrfs));

        let mount = Path::new("/mnt");
        let xfs = Probe::with("data     bsize=4096 blocks=25600\n");
        assert!(
            verify_size(
                &xfs,
                FsKind::Xfs,
                device,
                Some(mount),
                4096 * 25600,
                SizeDirection::Grow
            )
            .is_ok()
        );
        assert_eq!(
            xfs.calls(),
            vec![(
                Program::from_kind(ProgramKind::XfsGrowfs),
                vec!["-n".to_owned(), "/mnt".to_owned()]
            )]
        );
    }

    #[test]
    fn a_family_without_a_probe_is_unsupported_not_success() {
        let probe = Probe::default();
        let error = verify_size(
            &probe,
            FsKind::F2fs,
            Path::new("target-with-prefix"),
            None,
            1 << 20,
            SizeDirection::Grow,
        )
        .expect_err("没有探针必须报错");
        assert!(matches!(error, ExecError::Unsupported(_)), "{error:?}");
        assert!(probe.calls().is_empty(), "没有探针时不得调用工具");
    }

    #[test]
    fn ntfs_shrink_readback_requires_current_volume_size() {
        let run = ToolRun {
            outcome: ToolOutcome::Succeeded,
            stdout: "Current volume size: 104857600 bytes (105 MB)\n".to_owned(),
            stderr: String::new(),
        };
        assert!(
            verify_ntfs_size(&run, 104_857_600, SizeDirection::Shrink).is_ok(),
            "恰好相等应通过"
        );
        assert!(
            verify_ntfs_size(&run, 104_857_599, SizeDirection::Shrink).is_err(),
            "卷仍大于请求值应拒绝"
        );
        let missing = ToolRun {
            outcome: ToolOutcome::Succeeded,
            stdout: "Volume: data\n".to_owned(),
            stderr: String::new(),
        };
        assert!(
            verify_ntfs_size(&missing, 104_857_600, SizeDirection::Shrink).is_err(),
            "字段缺失必须拒绝而不猜"
        );
    }

    #[test]
    fn ntfs_grow_readback_requires_the_volume_to_reach_the_partition() {
        let run = ToolRun {
            outcome: ToolOutcome::Succeeded,
            stdout: "Current volume size: 104857600 bytes (105 MB)\n\
                     Cluster size               : 4096 bytes\n"
                .to_owned(),
            stderr: String::new(),
        };
        assert!(
            verify_ntfs_size(&run, 104_857_600, SizeDirection::Grow).is_ok(),
            "长到分区末尾应通过"
        );
        assert!(
            verify_ntfs_size(&run, 104_857_600 + 2048, SizeDirection::Grow).is_ok(),
            "落在分配单元内应通过"
        );
        assert!(
            verify_ntfs_size(&run, 104_857_600 + 4096, SizeDirection::Grow).is_err(),
            "仍短一个分配单元应拒绝"
        );
        assert!(
            verify_ntfs_size(&run, 104_857_599, SizeDirection::Grow).is_err(),
            "卷大于目标应拒绝"
        );
    }

    #[test]
    fn write_class_programs_are_named_and_bounded_by_the_token() {
        use diskedit_core::fs::Access;
        // 执行器只经 Program 身份调用外部工具。写类工具都带写令牌参数，且文件系统
        // 改写后以尺寸探针回读核对；只读探针不改变目标。
        assert_eq!(
            Program::from_kind(ProgramKind::Dumpe2fs).access(),
            Access::ReadOnly
        );
        for program in [
            Program::from_kind(ProgramKind::E2fsck),
            Program::from_kind(ProgramKind::Resize2fs),
            Program::from_kind(ProgramKind::Mke2fs),
        ] {
            assert_eq!(
                program.access(),
                Access::WritesTarget,
                "{program:?} 写目标，必须在写令牌包围下执行"
            );
        }
        let filled = ToolRun {
            outcome: ToolOutcome::Succeeded,
            stdout: "Block count:   16\nBlock size:    512\n".to_owned(),
            stderr: String::new(),
        };
        assert!(verify_ext_size(&filled, 16 * 512).is_ok());
    }

    #[test]
    fn a_tool_without_an_exit_status_is_indeterminate() {
        use crate::platform::PlatformError;

        let done = ToolRun {
            outcome: ToolOutcome::Succeeded,
            stdout: String::new(),
            stderr: String::new(),
        };
        assert!(matches!(
            run_outcome(
                Program::from_kind(ProgramKind::Resize2fs),
                Launched::Started(done.clone())
            ),
            ToolDisposition::Done(_)
        ));

        let failed = ToolRun {
            outcome: ToolOutcome::Failed(1),
            ..done.clone()
        };
        assert!(matches!(
            run_outcome(
                Program::from_kind(ProgramKind::Resize2fs),
                Launched::Started(failed)
            ),
            ToolDisposition::Failed(_)
        ));

        let signalled = ToolRun {
            outcome: ToolOutcome::Indeterminate(IndeterminateReason::Signaled),
            ..done
        };
        assert!(matches!(
            run_outcome(
                Program::from_kind(ProgramKind::Resize2fs),
                Launched::Started(signalled)
            ),
            ToolDisposition::Indeterminate(_)
        ));

        assert!(matches!(
            run_outcome(
                Program::from_kind(ProgramKind::Resize2fs),
                Launched::Unstarted(PlatformError::not_supported("no tool"))
            ),
            ToolDisposition::NotStarted(_)
        ));
    }

    #[test]
    fn a_repaired_filesystem_is_a_success_and_a_later_failure_is_partial() {
        // 脏 ext 上检查器会报 1（已修复）；那是成功，修复本身已写目标。
        let repaired = ToolRun {
            outcome: ToolOutcome::Failed(1),
            stdout: String::new(),
            stderr: String::new(),
        };
        assert!(matches!(
            run_outcome(
                Program::from_kind(ProgramKind::E2fsck),
                Launched::Started(repaired)
            ),
            ToolDisposition::Done(_)
        ));
        // 4 表示存在未修复的错误：不得当作修复成功。
        let uncorrected = ToolRun {
            outcome: ToolOutcome::Failed(4),
            stdout: String::new(),
            stderr: String::new(),
        };
        assert!(matches!(
            run_outcome(
                Program::from_kind(ProgramKind::E2fsck),
                Launched::Started(uncorrected)
            ),
            ToolDisposition::Failed(_)
        ));
        assert!(exit_is_clean(Program::from_kind(ProgramKind::E2fsck), 2));
        assert!(!exit_is_clean(
            Program::from_kind(ProgramKind::Resize2fs),
            1
        ));
    }

    #[test]
    fn the_size_readback_accepts_only_a_filled_filesystem() {
        let filled = ToolRun {
            outcome: ToolOutcome::Succeeded,
            stdout: "Block count:              12288\nBlock size:               4096\n".to_owned(),
            stderr: String::new(),
        };
        assert!(verify_ext_size(&filled, 12288 * 4096).is_ok());
        // 比目标小了一整块以上：没有长满。
        assert!(verify_ext_size(&filled, 12288 * 4096 + 4096).is_err());
        // 超出目标：不得接受。
        assert!(verify_ext_size(&filled, 12288 * 4096 - 4096).is_err());
        // 输出里没有几何：无法核对，按错误交回。
        let silent = ToolRun {
            outcome: ToolOutcome::Succeeded,
            stdout: String::new(),
            stderr: String::new(),
        };
        assert!(verify_ext_size(&silent, 4096).is_err());
    }

    #[test]
    fn a_btrfs_shrink_only_requires_the_filesystem_to_fit() {
        let superblock = ToolRun {
            outcome: ToolOutcome::Succeeded,
            stdout: "total_bytes\t\t  104857600\nsectorsize\t\t\t4096\n".to_owned(),
            stderr: String::new(),
        };
        // 收缩：只要不大于请求值就成立，内核可能缩到更小的可用尺寸。
        assert!(verify_btrfs_size(&superblock, 104857600, true).is_ok());
        assert!(verify_btrfs_size(&superblock, 209715200, true).is_ok());
        // 仍比请求值大：分区不能缩进去。
        assert!(verify_btrfs_size(&superblock, 52428800, true).is_err());
        // 扩容：必须覆盖到区间末端（允许最后一个 sectorsize 内的取整）。
        assert!(verify_btrfs_size(&superblock, 104857600, false).is_ok());
        assert!(verify_btrfs_size(&superblock, 104857600 + 4095, false).is_ok());
        assert!(verify_btrfs_size(&superblock, 104857600 + 4096, false).is_err());
        assert!(verify_btrfs_size(&superblock, 104857600 - 4096, false).is_err());
        // 输出里没有超级块字段：无法核对，按错误交回。
        let silent = ToolRun {
            outcome: ToolOutcome::Succeeded,
            stdout: String::new(),
            stderr: String::new(),
        };
        assert!(verify_btrfs_size(&silent, 104857600, true).is_err());
    }

    #[test]
    fn an_xfs_grow_is_verified_by_the_data_geometry() {
        // 真实探针输出形态：data 行给出块大小与块数。
        let probe = ToolRun {
            outcome: ToolOutcome::Succeeded,
            stdout: "meta-data=loop0p1              isize=512    agcount=5, agsize=20480 blks\n\
                     data     =                       bsize=4096   blocks=102139, imaxpct=25\n\
                     naming   =version 2              bsize=4096   ascii-ci=0, ftype=1\n\
                     log      =internal log           bsize=4096   blocks=16384, version=2\n"
                .to_owned(),
            stderr: String::new(),
        };
        let total = 102139 * 4096;
        assert!(verify_xfs_size(&probe, total).is_ok());
        // 分区末尾最多差一个块：仍算长到位。
        assert!(verify_xfs_size(&probe, total + 4095).is_ok());
        assert!(verify_xfs_size(&probe, total + 4096).is_err());
        assert!(verify_xfs_size(&probe, total - 4096).is_err());
        // 输出里没有 data 行：不能凭工具退出码当作成功。
        let silent = ToolRun {
            outcome: ToolOutcome::Succeeded,
            stdout: String::new(),
            stderr: String::new(),
        };
        assert!(verify_xfs_size(&silent, total).is_err());
        assert!(xfs_geometry("log =internal log bsize=4096 blocks=16384").is_none());
    }
}
