//! 只读诊断的执行：把检查请求变成一个可检查的设备节点并运行外部程序。
//!
//! 检查不写目标字节；镜像分区先绑定临时块设备视图，交回报告前显式解除绑定。
//! 结论由 [`DiagnoseResult`] 的变体表达，报告层据此映射成退出码；临时 loop
//! 解绑未证成功时不认证目标，统一给出 `CheckUnavailable`。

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
    /// 检查工具没有完成、其输出不足以形成结论，或临时 loop 解绑未证成功；目标未被认证。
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
///
/// 镜像分区一旦建立临时 loop 绑定，所有后续失败与正常结论都先交回内部闭块汇总，
/// 再在返回前显式调用一次 [`MountControl::release_loop`]。解绑未证成功时覆盖原
/// 结论返回 [`DiagnoseResult::CheckUnavailable`]，不声称目标已认证或检查结论成立。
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
    let mut device = match resolve(platform, &query.target) {
        Ok(device) => device,
        Err(ResolveFailure::Refused(error)) => {
            return DiagnoseResult::Refused {
                message: format!("check failed: {error}"),
            };
        }
        Err(ResolveFailure::Unavailable(message)) => {
            return DiagnoseResult::CheckUnavailable {
                message: format!(
                    "checker did not complete; the target was not certified: {message}"
                ),
            };
        }
    };
    let loop_node = device
        .binding
        .as_ref()
        .map(|binding| binding.device().to_path_buf());
    let result = (|| {
        if let Some(binding) = &device.binding
            && let CheckTarget::ImageRegion {
                path,
                identity,
                offset,
                len,
            } = &query.target
        {
            let expected = match snapshot_identity(*identity, "image") {
                Ok(expected) => expected,
                Err(error) => {
                    return DiagnoseResult::Refused {
                        message: format!("check failed: {error}"),
                    };
                }
            };
            if let Err(error) = platform.verify_loop_binding(binding, path, expected, *offset, *len)
            {
                return DiagnoseResult::Refused {
                    message: format!("check failed: {error}"),
                };
            }
        }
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
            crate::platform::Launched::Started(run) => run,
            crate::platform::Launched::Unstarted(error) => {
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
                    "check refused on partition #{} ({}) before examining the filesystem{}",
                    query.partition,
                    query.content.as_str(),
                    suffix(&output)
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
    })();
    if let Some(binding) = device.binding.take() {
        let node = loop_node.unwrap_or_else(|| device.path.clone());
        if let Err(error) = platform.release_loop(binding) {
            let tool = platform.tool_name(diskedit_core::fs::LOSETUP_STEP.program);
            return DiagnoseResult::CheckUnavailable {
                message: format!(
                    "temporary loop detach was not confirmed after check; a loop mapping on {} may \
                     remain attached and the target was not certified; inspect loop mappings and, \
                     if {} is still attached to this target, detach it manually with {tool} -d {} \
                     before retrying (detach error: {error})",
                    node.display(),
                    node.display(),
                    node.display()
                ),
            };
        }
    }
    result
}

/// 检查结论的纯判定；消息拼装留在 [`run`]。
enum Verdict {
    Clean,
    Problems,
    Refused,
    CheckUnavailable,
    Interrupted,
}

/// 按工具登记的退出码契约与输出终态语法分类。
///
/// 输入结局不明先判中断；行首锚定的拒绝诊断（拒绝短语起行，或诊断前缀后的
/// 短语里含拒绝短语）判拒绝。退出码契约判拒绝或问题时直接采用；判干净时，输出里的
/// 问题行优先于干净结论，否定句只消去它自身登记的整段文字，不能吞掉同一行
/// 其余问题证据，没有明确终态语法则不认证干净。退出码不足以定论时，问题证据
/// 判问题，其余一律保留为 bounded-unknown，附带上限内的原始输出尾段。
// report-contract: RC-DIAGNOSE-BOUNDED-UNKNOWN
fn classify(grammar: CheckGrammar, outcome: &ToolOutcome, output: &str) -> Verdict {
    let rules = catalog::check_rules(grammar);
    match outcome {
        ToolOutcome::Indeterminate(_) => Verdict::Interrupted,
        ToolOutcome::Succeeded | ToolOutcome::Failed(_) => {
            if output_has_anchored_refusal(&rules, output) {
                return Verdict::Refused;
            }
            let exit_class = match outcome {
                ToolOutcome::Succeeded => catalog::CheckExitClass::Clean,
                ToolOutcome::Failed(code) => rules.exit.class(*code),
                ToolOutcome::Indeterminate(_) => unreachable!("已单独处理"),
            };
            match exit_class {
                catalog::CheckExitClass::Refused => Verdict::Refused,
                catalog::CheckExitClass::Problems => Verdict::Problems,
                catalog::CheckExitClass::Clean => {
                    if output_reports_problem(&rules, output) {
                        Verdict::Problems
                    } else if output_has_clean_final(&rules, output) {
                        Verdict::Clean
                    } else {
                        Verdict::CheckUnavailable
                    }
                }
                catalog::CheckExitClass::Unknown => {
                    if output_reports_problem(&rules, output) {
                        Verdict::Problems
                    } else {
                        Verdict::CheckUnavailable
                    }
                }
            }
        }
    }
}

/// 逐行扫描问题证据：从行中删去登记的否定句片段后再查问题标记，
/// 因此 "no errors detected: corruption in inode" 仍会命中 corruption。
fn output_reports_problem(rules: &catalog::CheckRules, output: &str) -> bool {
    output.lines().any(|line| {
        let mut remaining = line.to_ascii_lowercase();
        for negation in rules.negations {
            remaining = remaining.replace(negation, " ");
        }
        rules
            .problems
            .iter()
            .any(|marker| remaining.contains(marker))
    })
}

/// 行首锚定的拒绝诊断：拒绝短语起行，或常见诊断前缀后的短语里含拒绝标记；
/// 文件名等行内文本偶然包含拒绝词不构成拒绝。
fn output_has_anchored_refusal(rules: &catalog::CheckRules, output: &str) -> bool {
    const DIAGNOSTIC_PREFIXES: &[&str] = &["error:", "warning:", "fatal:"];
    output.lines().any(|raw| {
        let line = raw.trim().to_ascii_lowercase();
        if rules.refusals.iter().any(|marker| line.starts_with(marker)) {
            return true;
        }
        DIAGNOSTIC_PREFIXES.iter().any(|prefix| {
            line.strip_prefix(prefix)
                .is_some_and(|rest| rules.refusals.iter().any(|marker| rest.contains(marker)))
        })
    })
}

/// 明确干净终态：某个登记否定句出现，或同一行满足一组完整终态标记。
fn output_has_clean_final(rules: &catalog::CheckRules, output: &str) -> bool {
    if output.trim().is_empty() {
        return false;
    }
    output.lines().any(|line| {
        let lower = line.to_ascii_lowercase();
        if rules.negations.iter().any(|phrase| lower.contains(phrase)) {
            return true;
        }
        let mut remaining = lower;
        for negation in rules.negations {
            remaining = remaining.replace(negation, " ");
        }
        rules
            .clean_final
            .iter()
            .any(|group| group.iter().all(|marker| remaining.contains(marker)))
    })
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

/// 检查前目标解析失败：启动前 `Unstarted`/身份不符等前置拒绝，或 `losetup` 启动后失败/结局不明（内核残留映射未经证明排除）。
enum ResolveFailure {
    Refused(PlatformError),
    Unavailable(String),
}

impl From<PlatformError> for ResolveFailure {
    fn from(error: PlatformError) -> Self {
        Self::Refused(error)
    }
}

fn resolve<P: MountControl + TargetIo + ?Sized>(
    platform: &P,
    target: &CheckTarget,
) -> Result<Device, ResolveFailure> {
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
                ))
                .into());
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
            let _expected = snapshot_identity(*identity, "image")?;
            if *len == 0 {
                return Err(
                    PlatformError::parse("the snapshot image region has zero length").into(),
                );
            }
            let binding = match platform.bind_loop(path, *offset, *len) {
                crate::platform::Launched::Unstarted(error) => {
                    return Err(ResolveFailure::Refused(error));
                }
                crate::platform::Launched::Started(crate::platform::LoopBindOutcome::Failed(
                    error,
                )) => {
                    // losetup 启动后非零退出只证明退出码非零，不能排除内核残留映射，保守报 check_unavailable。
                    return Err(ResolveFailure::Unavailable(format!(
                        "loop binding failed with non-zero exit for {}: {error}; a loop mapping may \
                         remain attached — inspect and detach any leftover loop mapping \
                         before retrying",
                        path.display()
                    )));
                }
                crate::platform::Launched::Started(crate::platform::LoopBindOutcome::Bound(
                    binding,
                )) => binding,
                crate::platform::Launched::Started(
                    crate::platform::LoopBindOutcome::Indeterminate(reason, detail),
                ) => {
                    let suffix = if detail.is_empty() {
                        String::new()
                    } else {
                        format!(": {detail}")
                    };
                    return Err(ResolveFailure::Unavailable(format!(
                        "loop binding outcome is unknown for {}: {reason}; a loop mapping may \
                         remain attached — inspect and detach any leftover loop mapping \
                         before retrying{suffix}",
                        path.display()
                    )));
                }
            };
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

/// 原始输出的尾段上限：未完成结论保留可复核的末尾证据，但不把整份输出写入报告。
const OUTPUT_TAIL_CHARS: usize = 1024;

fn suffix(output: &str) -> String {
    let trimmed = output.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let total = trimmed.chars().count();
    let tail: String = if total <= OUTPUT_TAIL_CHARS {
        trimmed.to_owned()
    } else {
        let start = trimmed
            .char_indices()
            .nth(total - OUTPUT_TAIL_CHARS)
            .map(|(index, _)| index)
            .unwrap_or(0);
        format!("…{}", &trimmed[start..])
    };
    format!(": {tail}")
}

#[cfg(test)]
mod tests {
    use super::{DiagnoseResult, Verdict, classify, output_reports_problem, suffix};
    use crate::platform::ToolOutcome;
    use diskedit_core::fs::{CheckGrammar, catalog};

    fn e2fsck_rules() -> catalog::CheckRules {
        catalog::check_rules(CheckGrammar::E2fsck)
    }

    #[test]
    fn refusal_markers_split_from_reported_problems() {
        assert!(matches!(
            classify(CheckGrammar::E2fsck, &ToolOutcome::Failed(8), ""),
            Verdict::CheckUnavailable
        ));
        assert!(matches!(
            classify(
                CheckGrammar::E2fsck,
                &ToolOutcome::Failed(1),
                "ERROR: sda1 is mounted"
            ),
            Verdict::Refused
        ));
        assert!(matches!(
            classify(
                CheckGrammar::XfsRepair,
                &ToolOutcome::Failed(2),
                "log has dirty log; unable to proceed"
            ),
            Verdict::Refused
        ));
        assert!(matches!(
            classify(
                CheckGrammar::E2fsck,
                &ToolOutcome::Failed(4),
                "Pass 1: Checking inodes, blocks, and sizes\nInode 12: ..."
            ),
            Verdict::Problems
        ));
    }

    #[test]
    fn zero_exit_with_a_problem_marker_is_still_problems() {
        assert!(output_reports_problem(
            &e2fsck_rules(),
            "Pass 1: corrupt filesystem found"
        ));
        assert!(output_reports_problem(
            &e2fsck_rules(),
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
        // 否定句只消去自身登记的片段，同一行剩余的问题证据仍然命中。
        assert!(output_reports_problem(
            &e2fsck_rules(),
            "No errors detected: corruption in inode 12"
        ));
        assert!(matches!(
            classify(
                CheckGrammar::E2fsck,
                &ToolOutcome::Succeeded,
                "No errors detected: corruption in inode 12"
            ),
            Verdict::Problems
        ));
    }

    #[test]
    fn final_state_grammar_certifies_clean_instead_of_progress_words() {
        let final_summary = "/dev/loop0: 11/16384 files (0.0% non-contiguous), 1037/16384 blocks\n";
        assert!(!output_reports_problem(&e2fsck_rules(), final_summary));
        assert!(matches!(
            classify(
                CheckGrammar::E2fsck,
                &ToolOutcome::Succeeded,
                &format!("Pass 1: Checking inodes, blocks, and sizes\n{final_summary}")
            ),
            Verdict::Clean
        ));
        assert!(matches!(
            classify(
                CheckGrammar::E2fsck,
                &ToolOutcome::Succeeded,
                "Pass 1: Checking inodes, blocks, and sizes"
            ),
            Verdict::CheckUnavailable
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
                "{grammar:?}: 纯空白输出不得认证为干净"
            );
        }
    }

    #[test]
    fn tool_failure_without_problem_evidence_is_bounded_unknown() {
        for output in [
            "dependency missing: helper program not found",
            "unsupported option for this filesystem",
            "fsck terminated unexpectedly",
        ] {
            assert!(
                matches!(
                    classify(CheckGrammar::E2fsck, &ToolOutcome::Failed(8), output),
                    Verdict::CheckUnavailable
                ),
                "{output}"
            );
        }
        // e2fsck 退出位掩码里的 1/2/4 位按工具契约证明发现错误，即使输出本地化。
        assert!(matches!(
            classify(
                CheckGrammar::E2fsck,
                &ToolOutcome::Failed(4),
                "Vérification terminée : erreurs non corrigées"
            ),
            Verdict::Problems
        ));
        assert!(matches!(
            classify(
                CheckGrammar::E2fsck,
                &ToolOutcome::Failed(16),
                "usage text without marker"
            ),
            Verdict::Refused
        ));
        // xfs_repair -n 退出 1 可能是损坏也可能是运行错误，没有问题证据按未完成处理。
        assert!(matches!(
            classify(
                CheckGrammar::XfsRepair,
                &ToolOutcome::Failed(1),
                "unrecognized runtime diagnostic"
            ),
            Verdict::CheckUnavailable
        ));
        assert!(matches!(
            classify(
                CheckGrammar::XfsRepair,
                &ToolOutcome::Failed(1),
                "Phase 3 - checking directory entries...\nbad directory entry found"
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
            "0 errors found",
            "No problems\nNo corruption",
            "Pass 1: Checking inodes\n0 errors detected\n",
        ] {
            assert!(!output_reports_problem(&e2fsck_rules(), output), "{output}");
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
    fn localized_zero_exit_output_without_final_state_grammar_stays_unknown() {
        let localized = "Vérification terminée : aucun problème";
        assert!(
            matches!(
                classify(CheckGrammar::E2fsck, &ToolOutcome::Succeeded, localized),
                Verdict::CheckUnavailable
            ),
            "unrecognized output must not be silently classified clean"
        );
    }

    #[test]
    fn check_grammar_samples_classify_final_states_clean_and_errors_red() {
        let samples: &[(CheckGrammar, u32, &str, &str)] = &[
            (
                CheckGrammar::E2fsck,
                4,
                "e2fsck 1.47.0\nPass 1: Checking inodes, blocks, and sizes\n/dev/sda1: 11/16384 files (0.0% non-contiguous), 1037/16384 blocks\n",
                "Inode 12, i_blocks is 8, should be 0.  Fix? no\n",
            ),
            (
                CheckGrammar::XfsRepair,
                1,
                "Phase 1 - find and verify superblock...\ndone\nNo modify flag set, skipping filesystem flush and exiting.\n",
                "Phase 3 - checking directory entries...\nbad directory entry found\n",
            ),
            (
                CheckGrammar::BtrfsCheck,
                1,
                "Opening filesystem to check...\nChecking filesystem on /dev/sda1\nfound 1234 bytes used, no error found\n",
                "ERROR: corrupt leaf: checksum mismatch\n",
            ),
            (
                CheckGrammar::NtfsFix,
                1,
                "NTFS volume version 3.1.\nMounting volume... OK\nNTFS partition /dev/sda1 was processed successfully.\n",
                "NTFS partition is dirty. Run ntfsfix.\n",
            ),
            (
                CheckGrammar::FsckVfat,
                1,
                "fsck.fat 4.2\n/dev/sda1: 0 files, 0/16343 clusters\n",
                "fsck.fat 4.2\nFATs differ but appear to be intact.\n",
            ),
            (
                CheckGrammar::FsckExfat,
                1,
                "exfatprogs version : 1.3.2\n/dev/sda1: clean. directories 1, files 0\n",
                "exfatprogs version : 1.3.2\nchecksum mismatch in directory\n",
            ),
        ];
        for (grammar, problem_code, clean, error) in samples {
            assert!(
                !output_reports_problem(&catalog::check_rules(*grammar), clean),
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
                output_reports_problem(&catalog::check_rules(*grammar), error),
                "{grammar:?}: {error}"
            );
            assert!(
                matches!(
                    classify(*grammar, &ToolOutcome::Failed(*problem_code as i32), error),
                    Verdict::Problems
                ),
                "{grammar:?}: {error}"
            );
        }
    }

    #[test]
    fn benign_words_in_a_clean_report_do_not_become_problems() {
        let progress = "Pass 1: 0 missing blocks; an optional attribute check failed to report";
        assert!(!output_reports_problem(&e2fsck_rules(), progress));
        assert!(
            matches!(
                classify(CheckGrammar::E2fsck, &ToolOutcome::Succeeded, progress),
                Verdict::CheckUnavailable
            ),
            "只有进度措辞不能认证为干净"
        );
        let clean = format!(
            "{progress}\n/dev/sda1: 11/16384 files (0.0% non-contiguous), 1037/16384 blocks\n"
        );
        assert!(matches!(
            classify(CheckGrammar::E2fsck, &ToolOutcome::Succeeded, &clean),
            Verdict::Clean
        ));
    }

    #[test]
    fn indeterminate_loop_binding_is_check_unavailable_not_refused() {
        use crate::app::decide::report_value::{CheckQuery, CheckTarget};
        use crate::platform::testing::{FakePlatform, IDENTITY};
        use crate::platform::{IndeterminateReason, Launched, LoopBindOutcome};
        use diskedit_core::fs::{ContentKind, FsKind, ProgramKind};

        let platform = FakePlatform::default();
        platform
            .loop_replies
            .lock()
            .unwrap()
            .push_back(Launched::Started(LoopBindOutcome::Indeterminate(
                IndeterminateReason::TimedOut,
                "loop attach timed out".to_owned(),
            )));
        let query = CheckQuery {
            program: diskedit_core::fs::Program::from_kind(ProgramKind::E2fsck),
            partition: 1,
            content: ContentKind::Filesystem(FsKind::Ext),
            target: CheckTarget::ImageRegion {
                path: std::path::PathBuf::from("disk.img"),
                identity: Some(IDENTITY),
                offset: 0,
                len: 8192,
            },
        };
        let result = super::run(&platform, &query);
        assert!(
            matches!(result, DiagnoseResult::CheckUnavailable { .. }),
            "loop 结局不明不能声称无持久状态改变：{result:?}"
        );
        assert_eq!(result.status(), "check_unavailable");
        assert_eq!(crate::app::report::exit::exit_of_diagnose(&result), 3);
        assert_eq!(result.conclusion(), None);
        assert!(
            result.message().contains("leftover loop mapping"),
            "{result:?}"
        );
        assert!(
            !result.message().contains("changed no persistent state"),
            "{result:?}"
        );
        let json = crate::app::report::json::check(&result);
        let value: serde_json::Value = serde_json::from_str(&json).expect("JSON 可解析");
        assert_eq!(value["status"], "check_unavailable");
        assert_eq!(value["completed"], false);
        let text = crate::app::report::text::check(&result);
        assert!(text.starts_with("check_unavailable:"), "{text}");
        assert!(!text.contains("refused:"), "{text}");

        let failed_platform = FakePlatform::default();
        failed_platform
            .loop_replies
            .lock()
            .unwrap()
            .push_back(Launched::Started(LoopBindOutcome::Failed(
                crate::platform::PlatformError::not_applicable("losetup exited with code 1"),
            )));
        let failed = super::run(&failed_platform, &query);
        assert!(
            matches!(failed, DiagnoseResult::CheckUnavailable { .. }),
            "losetup 启动后非零退出仅凭退出码不能排除残留映射，须报 check_unavailable：{failed:?}"
        );
        assert_eq!(failed.status(), "check_unavailable");
        assert_eq!(crate::app::report::exit::exit_of_diagnose(&failed), 3);
        assert_eq!(failed.conclusion(), None);
        assert!(failed.message().contains("code 1"), "{failed:?}");
        assert!(
            failed.message().contains("leftover loop mapping"),
            "{failed:?}"
        );
        assert!(
            !failed.message().contains("changed no persistent state"),
            "{failed:?}"
        );
        let failed_json: serde_json::Value =
            serde_json::from_str(&crate::app::report::json::check(&failed)).expect("JSON 可解析");
        assert_eq!(failed_json["status"], "check_unavailable");
        assert!(crate::app::report::text::check(&failed).starts_with("check_unavailable:"));

        let unstarted_platform = FakePlatform::default();
        unstarted_platform
            .loop_replies
            .lock()
            .unwrap()
            .push_back(Launched::Unstarted(
                crate::platform::PlatformError::not_applicable("losetup could not be spawned"),
            ));
        let refused = super::run(&unstarted_platform, &query);
        assert!(
            matches!(refused, DiagnoseResult::Refused { .. }),
            "losetup 未启动的 Unstarted 失败保持前置拒绝：{refused:?}"
        );
        assert_eq!(refused.status(), "refused");
        assert_eq!(crate::app::report::exit::exit_of_diagnose(&refused), 3);
    }

    #[test]
    fn unresolved_output_keeps_a_bounded_raw_tail() {
        let long = "x".repeat(5000);
        let tail = suffix(&long);
        assert!(tail.starts_with(": …"), "{tail}");
        assert!(tail.chars().count() <= super::OUTPUT_TAIL_CHARS + 3);
        assert_eq!(suffix("  "), "");
    }

    #[test]
    fn e2fsck_problem_exit_with_refusal_words_in_entry_name_is_problems() {
        use crate::app::decide::report_value::{CheckQuery, CheckTarget};
        use crate::platform::testing::{FakePlatform, IDENTITY};
        use crate::platform::{Launched, LoopBindOutcome, LoopBinding, ToolRun};
        use diskedit_core::fs::{ContentKind, FsKind, Program, ProgramKind};

        let output = "e2fsck 1.47.0 (26-Feb-2023)\n\
                      Pass 1: Checking inodes, blocks, and sizes\n\
                      Pass 2: Checking directory structure\n\
                      Entry 'foo cannot open bar' in / (12) has an incorrect filetype (was 1, should be 2).\n\
                      Pass 3: Checking directory connectivity\n\
                      Pass 4: Checking reference counts\n\
                      Pass 5: Checking group summary information";
        assert!(matches!(
            classify(CheckGrammar::E2fsck, &ToolOutcome::Failed(4), output),
            Verdict::Problems
        ));
        assert!(matches!(
            classify(
                CheckGrammar::E2fsck,
                &ToolOutcome::Failed(8),
                "Entry 'foo cannot open bar' in / (12)"
            ),
            Verdict::CheckUnavailable
        ));

        let platform = FakePlatform {
            loop_verify_ok: true,
            ..FakePlatform::default()
        };
        platform
            .loop_replies
            .lock()
            .unwrap()
            .push_back(Launched::Started(LoopBindOutcome::Bound(LoopBinding::new(
                std::path::PathBuf::from("/dev/loop-check"),
            ))));
        platform.replies.lock().unwrap().push_back(ToolRun {
            outcome: ToolOutcome::Failed(4),
            stdout: output.to_owned(),
            stderr: String::new(),
        });
        let query = CheckQuery {
            program: Program::from_kind(ProgramKind::E2fsck),
            partition: 1,
            content: ContentKind::Filesystem(FsKind::Ext),
            target: CheckTarget::ImageRegion {
                path: std::path::PathBuf::from("disk.img"),
                identity: Some(IDENTITY),
                offset: 0,
                len: 8192,
            },
        };
        let result = super::run(&platform, &query);
        assert!(
            matches!(result, DiagnoseResult::Problems { .. }),
            "问题码下文件名里的拒绝词不得判成拒绝：{result:?}"
        );
        assert_eq!(result.status(), "problems");
        assert!(result.completed());
        assert_eq!(crate::app::report::exit::exit_of_diagnose(&result), 3);
        let json: serde_json::Value =
            serde_json::from_str(&crate::app::report::json::check(&result)).expect("JSON 可解析");
        assert_eq!(json["status"], "problems");
        assert_eq!(json["completed"], true);
        assert_eq!(json["conclusion"], "problems");
    }

    #[test]
    fn vfat_refusal_exit_outranks_geometry_error_problem_words() {
        assert!(matches!(
            classify(
                CheckGrammar::FsckVfat,
                &ToolOutcome::Failed(2),
                "geometry error"
            ),
            Verdict::Refused
        ));
    }

    #[test]
    fn e2fsck_usage_error_exit_outranks_invalid_parameter_problem_words() {
        assert!(matches!(
            classify(
                CheckGrammar::E2fsck,
                &ToolOutcome::Failed(16),
                "invalid parameter"
            ),
            Verdict::Refused
        ));
    }

    #[test]
    fn refusal_words_match_at_line_start_or_after_a_diagnostic_prefix() {
        assert!(matches!(
            classify(
                CheckGrammar::E2fsck,
                &ToolOutcome::Failed(8),
                "error: cannot open the device: permission denied"
            ),
            Verdict::Refused
        ));
        assert!(matches!(
            classify(
                CheckGrammar::E2fsck,
                &ToolOutcome::Failed(1),
                "ERROR: sda1 is mounted"
            ),
            Verdict::Refused
        ));
    }
}
