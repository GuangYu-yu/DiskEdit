//! 只读诊断的执行：把检查请求变成一个可检查的设备节点并运行外部程序。
//!
//! 检查不写目标字节；镜像分区先绑定临时块设备视图，诊断结束即解除。结论由
//! [`DiagnoseResult`] 的变体表达，报告层据此映射成退出码。

use std::path::PathBuf;

use crate::app::decide::report_value::{CheckQuery, CheckTarget};
use crate::platform::{MountControl, PlatformError, ToolOutcome, ToolRunner};

/// 一次检查的结果。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DiagnoseResult {
    /// 检查完成且没有报告问题。
    Clean { message: String },
    /// 检查完成并报告了问题。
    Problems { message: String },
    /// 缺少所需程序。
    Missing { message: String },
    /// 拒绝执行：绑定检查视图或启动工具失败。
    Refused { message: String },
    /// 环境或 I/O 故障，未结论。
    Environment { message: String },
}

/// 运行一次 `check`。
pub fn run<P: ToolRunner + MountControl + ?Sized>(
    platform: &P,
    query: &CheckQuery,
) -> DiagnoseResult {
    if !platform.tool_available(query.program) {
        return DiagnoseResult::Missing {
            message: format!(
                "{} is not available on this host",
                platform.tool_name(query.program)
            ),
        };
    }
    let device = match resolve(platform, &query.target) {
        Ok(device) => device,
        Err(error) => {
            return DiagnoseResult::Refused {
                message: format!("check failed: {error}"),
            };
        }
    };
    let mut args: Vec<String> = platform
        .check_arguments(query.program)
        .iter()
        .map(|flag| (*flag).to_owned())
        .collect();
    args.push(device.device().display().to_string());
    let run = match platform.run(query.program, &args, crate::platform::TOOL_DEADLINE) {
        Ok(run) => run,
        Err(error) => {
            return DiagnoseResult::Refused {
                message: format!("check failed: {error}"),
            };
        }
    };
    let output = [run.stdout.trim(), run.stderr.trim()]
        .into_iter()
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("\n");
    match classify(&run.outcome, &output) {
        Verdict::Clean => DiagnoseResult::Clean {
            message: format!(
                "check done on partition #{} ({})",
                query.partition,
                query.content.as_str()
            ),
        },
        Verdict::Problems => DiagnoseResult::Problems {
            message: format!(
                "check reported problems on partition #{} ({}){}",
                query.partition,
                query.content.as_str(),
                suffix(&output)
            ),
        },
        Verdict::Refused => DiagnoseResult::Refused {
            message: format!(
                "check refused on partition #{} ({}) before examining the filesystem: {}",
                query.partition,
                query.content.as_str(),
                output.trim()
            ),
        },
        Verdict::Environment => DiagnoseResult::Environment {
            message: format!(
                "check failed: the tool terminated without an exit status{}",
                suffix(&output)
            ),
        },
    }
}

/// 检查结论的纯判定；消息拼装留在 [`run`]。
enum Verdict {
    Clean,
    Problems,
    Refused,
    Environment,
}

fn classify(outcome: &ToolOutcome, output: &str) -> Verdict {
    match outcome {
        ToolOutcome::Succeeded if reports_problem(output) => Verdict::Problems,
        ToolOutcome::Succeeded => Verdict::Clean,
        ToolOutcome::Failed(_) if is_pre_run_refusal(output) => Verdict::Refused,
        ToolOutcome::Failed(_) => Verdict::Problems,
        ToolOutcome::Indeterminate(_) => Verdict::Environment,
    }
}

/// 退出码 0 时也要扫的问题措辞：个别检查工具发现问题仍以 0 退出，命中这些标记按
/// 有问题处理。工具自身的退出码与措辞语义仍属 bounded-unknown，这里不声称已证实。
// report-contract: RC-DIAGNOSE-BOUNDED-UNKNOWN
fn reports_problem(output: &str) -> bool {
    const PROBLEM_MARKERS: &[&str] = &[
        "corrupt",
        "corruption",
        "damage",
        "bad block",
        "bad inode",
        "orphan",
        "errors detected",
        "error:",
        "errors:",
        "checksum",
        "wrong fs",
    ];
    let lower = output.to_ascii_lowercase();
    PROBLEM_MARKERS.iter().any(|marker| lower.contains(marker))
}

/// 非零退出里区分"运行前拒绝"与"检查发现问题"。
///
/// fsck 类工具在真正检查之前就可能拒绝运行（目标已挂载、设备忙、无权限、参数
/// 不认），这些不是文件系统问题。它们的退出码与"发现问题"常常相同，只能依据
/// 工具落盘的诊断措辞区分；无任何输出也按拒绝处理（没有检查证据就不是问题结论）。
fn is_pre_run_refusal(output: &str) -> bool {
    if output.trim().is_empty() {
        return true;
    }
    const MARKERS: &[&str] = &[
        "is mounted",
        "already mounted",
        "device is busy",
        "is busy",
        "permission denied",
        "operation not permitted",
        "could not open",
        "cannot open",
        "no such file or directory",
        "not a valid",
        "bad magic",
        "invalid argument",
        "usage:",
    ];
    let lower = output.to_ascii_lowercase();
    MARKERS.iter().any(|marker| lower.contains(marker))
}

/// 检查句柄：块设备视图或既有分区设备。
struct Device {
    path: PathBuf,
    binding: Option<crate::platform::LoopBinding>,
}

impl Device {
    fn device(&self) -> &std::path::Path {
        match &self.binding {
            Some(binding) => binding.device(),
            None => &self.path,
        }
    }
}

fn resolve<P: MountControl + ?Sized>(
    platform: &P,
    target: &CheckTarget,
) -> Result<Device, PlatformError> {
    match target {
        CheckTarget::PartitionDevice { disk, number } => Ok(Device {
            path: platform.partition_device(disk, *number)?,
            binding: None,
        }),
        CheckTarget::ImageRegion { path, offset, len } => Ok(Device {
            path: path.clone(),
            binding: Some(platform.bind_loop(path, *offset, *len)?),
        }),
    }
}

fn suffix(output: &str) -> String {
    if output.is_empty() {
        String::new()
    } else {
        format!(": {output}")
    }
}

#[cfg(test)]
mod tests {
    use super::{Verdict, classify, is_pre_run_refusal, reports_problem};
    use crate::platform::ToolOutcome;

    #[test]
    fn refusal_markers_split_from_reported_problems() {
        assert!(is_pre_run_refusal(""), "无输出按拒绝处理");
        assert!(
            is_pre_run_refusal("ERROR: sda1 is mounted"),
            "已挂载是运行前拒绝"
        );
        assert!(
            is_pre_run_refusal("check: xvda: not a valid btrfs filesystem"),
            "非该文件系统是运行前拒绝"
        );
        assert!(
            !is_pre_run_refusal("Pass 1: Checking inodes, blocks, and sizes\nInode 12: ..."),
            "真正的检查诊断属于问题"
        );
    }

    #[test]
    fn zero_exit_with_a_problem_marker_is_still_problems() {
        assert!(reports_problem("Pass 1: corrupt filesystem found"));
        assert!(reports_problem("ERROR: checksum mismatch on volume"));
        assert!(matches!(
            classify(&ToolOutcome::Succeeded, "check: corrupt volume found"),
            Verdict::Problems
        ));
    }

    #[test]
    fn clean_zero_exit_output_is_clean() {
        assert!(!reports_problem(
            "Pass 1: Checking inodes, blocks, and sizes\nClean"
        ));
        assert!(matches!(
            classify(
                &ToolOutcome::Succeeded,
                "Pass 1: Checking inodes, blocks, and sizes"
            ),
            Verdict::Clean
        ));
    }

    #[test]
    fn benign_words_in_a_clean_report_do_not_become_problems() {
        // 干净输出里出现 `missing`/`failed` 这类宽泛词不能判成 Problems。
        let clean = "Pass 1: 0 missing blocks; an optional attribute check failed to report";
        assert!(!reports_problem(clean));
        assert!(matches!(
            classify(&ToolOutcome::Succeeded, clean),
            Verdict::Clean
        ));
    }
}
