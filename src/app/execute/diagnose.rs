//! 只读诊断的执行：把检查请求变成一个可检查的设备节点并运行外部程序。
//!
//! 检查不写目标字节；镜像分区先绑定临时块设备视图，诊断结束即解除。结论由
//! [`DiagnoseResult`] 的变体表达，报告层据此映射成退出码。

use std::path::PathBuf;

use crate::app::decide::report_value::{CheckQuery, CheckTarget};
use crate::platform::{MountControl, PlatformError, TargetIo, ToolOutcome, ToolRunner};
use diskedit_core::fingerprint::Fingerprint;
use diskedit_core::fs::{CheckGrammar, catalog};

/// 一次检查的结果。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DiagnoseResult {
    /// 检查完成且没有报告问题。
    Clean { message: String },
    /// 检查完成并报告了问题。
    Problems { message: String },
    /// 缺少所需程序。
    Missing { message: String },
    /// 工具在检查前拒绝运行，没有形成文件系统结论。
    Refused { message: String },
    /// 检查工具没有完成，或其输出不足以形成结论；目标未被认证。
    CheckUnavailable { message: String },
}

impl DiagnoseResult {
    /// 机器可读的检查状态；未完成的状态不得使用 `clean` 或 `problems`。
    pub fn status(&self) -> &'static str {
        match self {
            Self::Clean { .. } => "clean",
            Self::Problems { .. } => "problems",
            Self::Missing { .. } => "unsupported",
            Self::Refused { .. } => "refused",
            Self::CheckUnavailable { .. } => "check_unavailable",
        }
    }

    /// 工具是否实际完成了检查并给出确定结论。
    pub fn completed(&self) -> bool {
        matches!(self, Self::Clean { .. } | Self::Problems { .. })
    }

    /// 已完成检查的结论；拒绝、能力缺失与工具故障均为 `None`。
    pub fn conclusion(&self) -> Option<&'static str> {
        match self {
            Self::Clean { .. } => Some("clean"),
            Self::Problems { .. } => Some("problems"),
            Self::Missing { .. } | Self::Refused { .. } | Self::CheckUnavailable { .. } => None,
        }
    }

    /// 供文本与 JSON 共用的人读说明。
    pub fn message(&self) -> &str {
        match self {
            Self::Clean { message }
            | Self::Problems { message }
            | Self::Missing { message }
            | Self::Refused { message }
            | Self::CheckUnavailable { message } => message,
        }
    }
}

/// 运行一次 `check`。
pub fn run<P: ToolRunner + MountControl + TargetIo + ?Sized>(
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
    let target = match diskedit_core::fs::path_operand(device.device()) {
        Ok(target) => target,
        Err(error) => {
            return DiagnoseResult::Refused {
                message: format!("check refused: {error}"),
            };
        }
    };
    args.push(target);
    let run = match platform.run(query.program, &args, crate::platform::TOOL_DEADLINE) {
        Ok(run) => run,
        Err(error) => {
            return DiagnoseResult::CheckUnavailable {
                message: format!(
                    "checker did not complete; the target was not certified: could not start {}: {error}",
                    platform.tool_name(query.program)
                ),
            };
        }
    };
    let output = [run.stdout.trim(), run.stderr.trim()]
        .into_iter()
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("\n");
    let grammar = catalog::profile(query.content).check_output;
    match classify(grammar, &run.outcome, &output) {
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
        Verdict::CheckUnavailable => DiagnoseResult::CheckUnavailable {
            message: format!(
                "checker did not complete; the target was not certified: the tool failed without \
                 a recognizable filesystem problem conclusion{}",
                suffix(&output)
            ),
        },
        Verdict::Interrupted => DiagnoseResult::CheckUnavailable {
            message: format!(
                "checker did not complete; the target was not certified: the tool terminated \
                 without an exit status{}",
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
    CheckUnavailable,
    Interrupted,
}

fn classify(grammar: CheckGrammar, outcome: &ToolOutcome, output: &str) -> Verdict {
    let rules = &grammar_rules(grammar);
    match outcome {
        ToolOutcome::Succeeded if reports_problem(rules, output) => Verdict::Problems,
        // 零退出只有在输出里出现可识别的干净/进度语法或明确的否定句时才认证为
        // clean；本地化或未知格式的输出保留为 bounded-unknown，不静默判干净。
        ToolOutcome::Succeeded if recognizes_clean(rules, output) => Verdict::Clean,
        ToolOutcome::Succeeded => Verdict::CheckUnavailable,
        ToolOutcome::Failed(_) if is_pre_run_refusal(output) => Verdict::Refused,
        // 非零退出只有在输出确实报告了文件系统问题时才形成 Problems 结论。
        // 其余非零码可能来自用法、依赖或工具自身，不能反推目标损坏。
        ToolOutcome::Failed(_) if reports_problem(rules, output) => Verdict::Problems,
        ToolOutcome::Failed(_) => Verdict::CheckUnavailable,
        ToolOutcome::Indeterminate(_) => Verdict::Interrupted,
    }
}

/// 一套检查器的输出语法：否定句、问题标记与可识别的干净/进度标记。
struct GrammarRules {
    negations: &'static [&'static str],
    problems: &'static [&'static str],
    clean: &'static [&'static str],
}

/// 各检查器共用的否定句；命中这些整行时即使含有 `errors detected` 也不判问题。
const COMMON_NEGATIONS: &[&str] = &[
    "no errors detected",
    "0 errors detected",
    "no errors found",
    "0 errors found",
    "no problems",
    "0 problems",
    "no corruption",
    "no errors",
];

/// 各检查器共用的问题措辞。逐行判断，否定行优先跳过。
const COMMON_PROBLEMS: &[&str] = &[
    "corrupt",
    "corruption",
    "damage",
    "damaged",
    "bad block",
    "bad inode",
    "bad ",
    "orphan",
    "errors detected",
    "error:",
    "errors:",
    "checksum",
    "wrong fs",
    "invalid",
    "failed",
];

fn grammar_rules(grammar: CheckGrammar) -> GrammarRules {
    match grammar {
        CheckGrammar::E2fsck => GrammarRules {
            negations: COMMON_NEGATIONS,
            problems: &[
                "corrupt",
                "corruption",
                "damage",
                "bad block",
                "bad inode",
                "bad ",
                "orphan",
                "errors detected",
                "error:",
                "errors:",
                "checksum",
                "wrong fs",
                "unattached",
                "duplicate",
                "illegal",
                "invalid",
                "inode ",
                "should be",
            ],
            clean: &["pass ", "checking", "clean", " files,", " blocks", " done"],
        },
        CheckGrammar::XfsRepair => GrammarRules {
            negations: COMMON_NEGATIONS,
            problems: COMMON_PROBLEMS,
            clean: &[
                "phase ",
                "checking",
                "no modify flag set",
                "done",
                "clean",
                "superblock",
                "root inode",
            ],
        },
        CheckGrammar::BtrfsCheck => GrammarRules {
            negations: COMMON_NEGATIONS,
            problems: COMMON_PROBLEMS,
            clean: &[
                "opening filesystem",
                "checking filesystem",
                "uuid:",
                "found ",
                "bytes used",
                "btrfs check",
                "checking ",
                "done",
            ],
        },
        CheckGrammar::NtfsFix => GrammarRules {
            negations: COMMON_NEGATIONS,
            problems: &[
                "error",
                "corrupt",
                "damage",
                "damaged",
                "bad ",
                "invalid",
                "failed",
                "missing",
                "dirty",
                "not clean",
            ],
            clean: &[
                "ntfs volume version",
                "mounting volume",
                " ok",
                "volume is clean",
            ],
        },
        CheckGrammar::FsckVfat => GrammarRules {
            negations: COMMON_NEGATIONS,
            problems: &[
                "error",
                "corrupt",
                "damage",
                "damaged",
                "bad ",
                "invalid",
                "failed",
                "unable",
                "differ",
                "orphan",
                "reclaimed",
                "broken",
            ],
            clean: &["files,", "clusters", "clean", "boot sector", "checking"],
        },
        CheckGrammar::FsckExfat => GrammarRules {
            negations: COMMON_NEGATIONS,
            problems: COMMON_PROBLEMS,
            clean: &[
                "exfatprogs",
                "clean",
                "files,",
                "clusters",
                "checking",
                "done",
            ],
        },
        CheckGrammar::None => GrammarRules {
            negations: &[],
            problems: COMMON_PROBLEMS,
            clean: &[],
        },
    }
}

/// 退出码 0 时也要扫的问题措辞：个别检查工具发现问题仍以 0 退出，命中这些标记
/// 按有问题处理。否定行优先跳过，避免把 "No errors detected" 判成问题；各工具的
/// 措辞与本地化输出仍属 bounded-unknown，未识别时由调用方返回未完成结论。
// report-contract: RC-DIAGNOSE-BOUNDED-UNKNOWN
fn reports_problem(rules: &GrammarRules, output: &str) -> bool {
    output.lines().any(|line| {
        let lower = line.to_ascii_lowercase();
        if rules.negations.iter().any(|phrase| lower.contains(phrase)) {
            return false;
        }
        rules.problems.iter().any(|marker| lower.contains(marker))
    })
}

fn recognizes_clean(rules: &GrammarRules, output: &str) -> bool {
    if output.trim().is_empty() {
        return false;
    }
    output.lines().any(|line| {
        let lower = line.to_ascii_lowercase();
        rules.negations.iter().any(|phrase| lower.contains(phrase))
            || rules.clean.iter().any(|marker| lower.contains(marker))
    })
}

/// 非零退出里区分"运行前拒绝"与"检查发现问题"。
///
/// fsck 类工具在真正检查之前就可能拒绝运行（目标已挂载、设备忙、无权限、参数
/// 不认），这些不是文件系统问题。它们的退出码与"发现问题"常常相同，只能依据
/// 工具落盘的诊断措辞区分；无任何输出不能证明检查已完成，交由未完成结论处理。
fn is_pre_run_refusal(output: &str) -> bool {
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

fn resolve<P: MountControl + TargetIo + ?Sized>(
    platform: &P,
    target: &CheckTarget,
) -> Result<Device, PlatformError> {
    match target {
        CheckTarget::PartitionDevice {
            disk,
            disk_identity,
            number,
            start,
            len,
        } => {
            let expected = snapshot_identity(*disk_identity, "disk")?;
            let handle = platform.open_target_read_only(disk)?;
            let opened = handle.identity()?;
            if opened.strength() != diskedit_core::fingerprint::Strength::Strong
                || !expected.matches(opened)
            {
                return Err(PlatformError::parse(format!(
                    "{} is no longer the whole disk captured by the snapshot",
                    disk.display()
                )));
            }
            let disk_rdev = handle.block_device_number().ok_or_else(|| {
                PlatformError::parse(format!(
                    "the opened whole disk {} provides no device number for partition verification",
                    disk.display()
                ))
            })?;
            let verified =
                platform.open_verified_partition(disk, Some(disk_rdev), *number, *start, *len)?;
            Ok(Device {
                path: verified,
                binding: None,
            })
        }
        CheckTarget::ImageRegion {
            path,
            identity,
            offset,
            len,
        } => {
            let expected = snapshot_identity(*identity, "image")?;
            if *len == 0 {
                return Err(PlatformError::parse(
                    "the snapshot image region has zero length",
                ));
            }
            let binding = platform.bind_loop(path, *offset, *len)?;
            platform.verify_loop_binding(&binding, path, expected, *offset, *len)?;
            Ok(Device {
                path: path.clone(),
                binding: Some(binding),
            })
        }
    }
}

/// 快照中的设备事实身份；声明名或不可用身份不能证明检查对象仍是同一设备。
fn snapshot_identity(
    identity: Option<Fingerprint>,
    what: &str,
) -> Result<Fingerprint, PlatformError> {
    let Some(identity) = identity else {
        return Err(PlatformError::not_supported(format!(
            "the snapshot carries no provable {what} identity; refusing to run the checker on \
             an unverified object"
        )));
    };
    if identity.try_strong().is_none() {
        return Err(PlatformError::not_supported(format!(
            "the snapshot {what} identity is not a device-fact identity; refusing to run the \
             checker on an unverified object"
        )));
    }
    Ok(identity)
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
    use super::{
        DiagnoseResult, Verdict, classify, grammar_rules, is_pre_run_refusal, reports_problem,
    };
    use crate::platform::ToolOutcome;
    use diskedit_core::fs::CheckGrammar;

    fn e2fsck() -> super::GrammarRules {
        grammar_rules(CheckGrammar::E2fsck)
    }

    #[test]
    fn refusal_markers_split_from_reported_problems() {
        assert!(!is_pre_run_refusal(""), "无输出不能证明是运行前拒绝");
        assert!(matches!(
            classify(CheckGrammar::E2fsck, &ToolOutcome::Failed(1), ""),
            Verdict::CheckUnavailable
        ));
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
        assert!(reports_problem(
            &e2fsck(),
            "Pass 1: corrupt filesystem found"
        ));
        assert!(reports_problem(
            &e2fsck(),
            "ERROR: checksum mismatch on volume"
        ));
        assert!(matches!(
            classify(
                CheckGrammar::E2fsck,
                &ToolOutcome::Succeeded,
                "check: corrupt volume found"
            ),
            Verdict::Problems
        ));
    }

    #[test]
    fn clean_zero_exit_output_is_clean() {
        assert!(!reports_problem(
            &e2fsck(),
            "Pass 1: Checking inodes, blocks, and sizes\nClean"
        ));
        assert!(matches!(
            classify(
                CheckGrammar::E2fsck,
                &ToolOutcome::Succeeded,
                "Pass 1: Checking inodes, blocks, and sizes"
            ),
            Verdict::Clean
        ));
    }

    #[test]
    fn zero_exit_with_empty_output_is_not_certified_clean() {
        for grammar in [
            CheckGrammar::E2fsck,
            CheckGrammar::XfsRepair,
            CheckGrammar::BtrfsCheck,
            CheckGrammar::NtfsFix,
            CheckGrammar::FsckVfat,
            CheckGrammar::FsckExfat,
        ] {
            assert!(
                matches!(
                    classify(grammar, &ToolOutcome::Succeeded, ""),
                    Verdict::CheckUnavailable
                ),
                "{grammar:?}: 空输出不得认证为干净"
            );
            assert!(
                matches!(
                    classify(grammar, &ToolOutcome::Succeeded, "  \n\t"),
                    Verdict::CheckUnavailable
                ),
                "{grammar:?}: 纯空白输不得出认证为干净"
            );
        }
    }

    #[test]
    fn tool_failure_without_problem_evidence_is_unavailable_not_problems() {
        for output in [
            "dependency missing: helper program not found",
            "unsupported option for this filesystem",
            "fsck terminated unexpectedly",
        ] {
            assert!(
                matches!(
                    classify(CheckGrammar::E2fsck, &ToolOutcome::Failed(7), output),
                    Verdict::CheckUnavailable
                ),
                "{output}"
            );
        }
        assert!(matches!(
            classify(
                CheckGrammar::E2fsck,
                &ToolOutcome::Failed(4),
                "corruption found in inode 12"
            ),
            Verdict::Problems
        ));
        assert!(matches!(
            classify(
                CheckGrammar::E2fsck,
                &ToolOutcome::Indeterminate(crate::platform::IndeterminateReason::TimedOut),
                "pass 1"
            ),
            Verdict::Interrupted
        ));
    }

    #[test]
    fn an_interrupted_tool_is_reported_as_unavailable() {
        let result = DiagnoseResult::CheckUnavailable {
            message: "checker did not complete; the target was not certified: the tool terminated without an exit status".to_owned(),
        };
        assert_eq!(result.status(), "check_unavailable");
        assert!(!result.completed());
        assert_eq!(result.conclusion(), None);
        let json = crate::app::report::json::check(&result);
        let value: serde_json::Value = serde_json::from_str(&json).expect("检查 JSON 可解析");
        assert_eq!(value["status"], "check_unavailable");
        assert_eq!(value["completed"], false);
        assert!(value["conclusion"].is_null());
    }

    #[test]
    fn unavailable_and_refused_render_without_a_certified_conclusion() {
        let unavailable = DiagnoseResult::CheckUnavailable {
            message: "checker did not complete; the target was not certified".to_owned(),
        };
        assert!(!unavailable.completed());
        assert_eq!(unavailable.conclusion(), None);
        let json = crate::app::report::json::check(&unavailable);
        let value: serde_json::Value = serde_json::from_str(&json).expect("检查 JSON 可解析");
        assert_eq!(value["status"], "check_unavailable");
        assert_eq!(value["completed"], false);
        assert!(value["conclusion"].is_null());
        assert_eq!(value["certified"], false);
        let text = crate::app::report::text::check(&unavailable);
        assert!(text.contains("checker did not complete"), "{text}");
        assert!(!text.contains("clean:"));
        assert!(!text.contains("problems:"));
    }

    #[test]
    fn negation_lines_are_never_reported_as_problems() {
        for output in [
            "No errors detected",
            "0 errors detected",
            "No errors found",
            "Pass 1: Checking inodes\n0 errors detected\n",
        ] {
            assert!(!reports_problem(&e2fsck(), output), "{output}");
            assert!(
                matches!(
                    classify(CheckGrammar::E2fsck, &ToolOutcome::Succeeded, output),
                    Verdict::Clean
                ),
                "{output}"
            );
        }
    }

    #[test]
    fn localized_zero_exit_output_is_not_silently_clean() {
        let localized = "Vérification terminée : aucun problème";
        assert!(
            matches!(
                classify(CheckGrammar::E2fsck, &ToolOutcome::Succeeded, localized),
                Verdict::CheckUnavailable
            ),
            "unrecognized/localized output must not be silently classified clean"
        );
    }

    #[test]
    fn check_grammar_samples_classify_negations_clean_and_errors_red() {
        let samples: &[(CheckGrammar, &str, &str)] = &[
            (
                CheckGrammar::E2fsck,
                "e2fsck 1.47.0\nPass 1: Checking inodes, blocks, and sizes\nNo errors detected\n",
                "Inode 12, i_blocks is 8, should be 0.  Fix? no\n",
            ),
            (
                CheckGrammar::XfsRepair,
                "Phase 1 - find and verify superblock...\nPhase 7 - verify and correct link counts...\ndone\n",
                "Phase 3 - checking directory entries...\nbad directory entry found\n",
            ),
            (
                CheckGrammar::BtrfsCheck,
                "Opening filesystem to check...\nChecking filesystem on /dev/sda1\nfound 1234 bytes used\n",
                "ERROR: corrupt leaf: checksum mismatch\n",
            ),
            (
                CheckGrammar::NtfsFix,
                "NTFS volume version 3.1.\nMounting volume... OK\n",
                "NTFS partition is dirty. Run ntfsfix.\n",
            ),
            (
                CheckGrammar::FsckVfat,
                "fsck.fat 4.2\n/dev/sda1: 2 files, 10/100 clusters\nNo errors detected\n",
                "fsck.fat 4.2\nFATs differ but appear to be intact.\n",
            ),
            (
                CheckGrammar::FsckExfat,
                "exfatprogs version : 1.2.2\n/dev/sda1: clean, 2/100 files, 10/1000 clusters\n",
                "exfatprogs version : 1.2.2\nchecksum mismatch in directory\n",
            ),
        ];
        for (grammar, clean, error) in samples {
            assert!(
                !reports_problem(&grammar_rules(*grammar), clean),
                "{grammar:?}: {clean}"
            );
            assert!(
                matches!(
                    classify(*grammar, &ToolOutcome::Succeeded, clean),
                    Verdict::Clean
                ),
                "{grammar:?}: {clean}"
            );
            assert!(
                reports_problem(&grammar_rules(*grammar), error),
                "{grammar:?}: {error}"
            );
            assert!(
                matches!(
                    classify(*grammar, &ToolOutcome::Failed(1), error),
                    Verdict::Problems
                ),
                "{grammar:?}: {error}"
            );
        }
    }

    #[test]
    fn benign_words_in_a_clean_report_do_not_become_problems() {
        // 干净输出里出现 `missing`/`failed` 这类宽泛词不能判成 Problems。
        let clean = "Pass 1: 0 missing blocks; an optional attribute check failed to report";
        assert!(!reports_problem(&e2fsck(), clean));
        assert!(matches!(
            classify(CheckGrammar::E2fsck, &ToolOutcome::Succeeded, clean),
            Verdict::Clean
        ));
    }
}
