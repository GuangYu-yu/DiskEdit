//! 命令行：声明命令面、渲染帮助、解析用法并驱动一次只读判定。
//!
//! 命令面只有一张表（[`declare`]）；帮助与命令面导出都读它。进程级出口（帮助、
//! 版本、用法错误）在这里固定；具体命令的解析、观察、判定与渲染由各子模块承担。

pub mod declare;
pub mod parse;

use std::ffi::OsString;

use crate::app::decide::{self, Decision};
use crate::app::execute;
use crate::app::observe::{self, Command};
use crate::app::report::{self, exit};
use crate::platform::{self, MountControl, Platform, RecordStore, TargetIo, ToolRunner};

pub use declare::declared_entries;

/// 运行一次命令行调用，返回退出码。宿主端口在这里选定。
pub fn dispatch(args: impl IntoIterator<Item = OsString>) -> u8 {
    dispatch_with(&platform::host(), args)
}

/// 以给定端口运行一次命令行调用。测试用它注入假端口，生产路径只经 [`dispatch`]。
pub fn dispatch_with(platform: &dyn Platform, args: impl IntoIterator<Item = OsString>) -> u8 {
    let argv: Vec<String> = args
        .into_iter()
        .skip(1)
        .map(|argument| argument.to_string_lossy().into_owned())
        .collect();

    if argv.first().is_some_and(|first| first == "help") {
        return help_topic(&argv[1..]);
    }
    if let Some(position) = argv
        .iter()
        .position(|argument| argument == "--help" || argument == "-h")
    {
        let mut rest = argv.clone();
        rest.remove(position);
        return help_topic(&rest);
    }
    if argv.len() == 1 && (argv[0] == "--version" || argv[0] == "-V") {
        println!("diskedit {}", crate::version::VERSION);
        return exit::SUCCESS;
    }

    match parse::parse(&argv) {
        Ok(request) => run(platform, &request),
        Err(error) => {
            eprintln!("diskedit: {}", error.message);
            usage()
        }
    }
}

/// 执行一条已解析的请求。
fn run(platform: &dyn Platform, request: &observe::Request) -> u8 {
    // 平台能力门：写命令在碰目标之前就被拦下。
    //
    // 判定只读 [`declare`] 的 effect 与端口的 `supports_writes`，不看命令名，
    // 也不在别处另写一份"哪些命令会写"的清单。`--dry-run` 形态不写盘，照常运行。
    let command = request.command();
    if declare::effect_of(command.entry_name()).is_write()
        && !command.is_dry_run()
        && !platform.supports_writes()
    {
        eprintln!(
            "unsupported: writing a target needs a {} host; this host can inspect images but \
             cannot write them",
            platform::WRITING_HOSTS.join(" or ")
        );
        return exit::UNSUPPORTED;
    }

    let decision = match request.command() {
        Command::RecordsList { root: Some(root) } => match scan_root(platform, root) {
            Ok(decision) => decision,
            Err(code) => return code,
        },
        Command::RecordsList { root: None } if request.target_spec().is_none() => {
            decide::plan::records::list(None, platform.state_root())
        }
        Command::Layout { .. } => match observe_or_exit(platform, request, observe::capture) {
            Ok(snapshot) => decide::command::layout::decide(&snapshot, request),
            Err(code) => return code,
        },
        Command::Check { partition } => {
            match observe_or_exit(platform, request, observe::capture) {
                Ok(snapshot) => decide::admission::check::decide(&snapshot, *partition),
                Err(code) => return code,
            }
        }
        Command::RecordsShow => {
            match observe_or_exit(platform, request, observe::capture_record_site) {
                Ok(snapshot) => decide::plan::records::show(&snapshot),
                Err(code) => return code,
            }
        }
        Command::RecordsList { root: None } => {
            match observe_or_exit(platform, request, observe::capture_records) {
                Ok(snapshot) => decide::plan::records::list(Some(&snapshot), platform.state_root()),
                Err(code) => return code,
            }
        }
        Command::RecordsVerify { token } => {
            match observe_or_exit(platform, request, observe::capture_records) {
                Ok(snapshot) => decide::plan::records::verify(&snapshot, token),
                Err(code) => return code,
            }
        }
        Command::New { .. } => match observe_or_exit(platform, request, observe::capture_new) {
            Ok(snapshot) => decide::command::new::decide(&snapshot, request),
            Err(code) => return code,
        },
        Command::Add(_) => match observe_or_exit(platform, request, observe::capture_edit) {
            Ok(snapshot) => decide::command::edit::add(&snapshot, request),
            Err(code) => return code,
        },
        Command::Delete { .. } => match observe_or_exit(platform, request, observe::capture_edit) {
            Ok(snapshot) => decide::command::edit::delete(&snapshot, request),
            Err(code) => return code,
        },
        Command::Set(_) => match observe_or_exit(platform, request, observe::capture_edit) {
            Ok(snapshot) => decide::command::edit::set(&snapshot, request),
            Err(code) => return code,
        },
        Command::Move(_) => match observe_or_exit(platform, request, observe::capture_edit) {
            Ok(snapshot) => decide::command::edit::move_partition(&snapshot, request),
            Err(code) => return code,
        },
        Command::Copy(_) => match observe_or_exit(platform, request, observe::capture_edit) {
            Ok(snapshot) => decide::command::edit::copy_partition(&snapshot, request),
            Err(code) => return code,
        },
        Command::Mkfs { .. } => {
            match observe_or_exit(platform, request, observe::capture_filesystem) {
                Ok(snapshot) => decide::command::mkfs::decide(&snapshot, request),
                Err(code) => return code,
            }
        }
        // `--fs-only` 的两种形态消费文件系统现场；分区几何形态消费完整快照。
        Command::Resize(resize) if resize.fs_only => {
            match observe_or_exit(platform, request, observe::capture_filesystem) {
                Ok(snapshot) => decide::command::resize::decide_filesystem(&snapshot, request),
                Err(code) => return code,
            }
        }
        Command::Resize(_) => match observe_or_exit(platform, request, observe::capture_resize) {
            Ok(snapshot) => decide::command::resize::decide(&snapshot, request),
            Err(code) => return code,
        },
        Command::Undo => match observe_or_exit(platform, request, observe::capture_recover) {
            Ok(snapshot) => decide::admission::undo::decide(&snapshot, request),
            Err(code) => return code,
        },
        Command::Replay => match observe_or_exit(platform, request, observe::capture_recover) {
            Ok(snapshot) => decide::admission::replay::decide(&snapshot, request),
            Err(code) => return code,
        },
        Command::Release { .. } => {
            match observe_or_exit(platform, request, observe::capture_recover) {
                Ok(snapshot) => decide::admission::release::decide(&snapshot, request),
                Err(code) => return code,
            }
        }
    };
    conclude(platform, request, decision)
}

/// `records list --root`：先证明根是可读目录，再交给判定层。
fn scan_root(platform: &dyn RecordStore, root: &std::path::Path) -> Result<Decision, u8> {
    if !platform.is_directory(root) {
        eprintln!(
            "refused: {} does not exist or is not a directory",
            root.display()
        );
        return Err(exit::REFUSED);
    }
    let files = match platform.list_record_entries(root, observe::records::RECORD_FILE) {
        Ok(files) => files,
        Err(error) => {
            eprintln!("error: cannot scan {}: {error}", root.display());
            return Err(exit::ENVIRONMENT);
        }
    };
    let records: Vec<(std::path::PathBuf, Vec<u8>)> = {
        let mut records = Vec::new();
        for file in files {
            // 读失败或"不是恢复文件"都不能当作"没有记录"跳过：否则扫描会把
            // 不完整的结果报告成完整。
            match platform.read_record(&file) {
                Ok(crate::platform::RecordEntry::Contents(bytes)) => records.push((file, bytes)),
                Ok(crate::platform::RecordEntry::Absent) => {
                    eprintln!("error: {} disappeared while scanning", file.display());
                    return Err(exit::ENVIRONMENT);
                }
                Ok(crate::platform::RecordEntry::NotARecoveryFile) => {
                    eprintln!("error: {} is not a recovery file", file.display());
                    return Err(exit::ENVIRONMENT);
                }
                Err(error) => {
                    eprintln!("error: cannot read {}: {error}", file.display());
                    return Err(exit::ENVIRONMENT);
                }
            }
        }
        records
    };
    Ok(decide::plan::records::scan_with(root, &records))
}

/// 采集失败直接折算成进程出口。
fn observe_or_exit<P: ?Sized, T>(
    platform: &P,
    request: &observe::Request,
    capture: fn(&P, &observe::Request) -> Result<T, observe::CaptureError>,
) -> Result<T, u8> {
    capture(platform, request).map_err(|error| capture_failed(request, error))
}

/// 观察失败：只读命令把打不开的目标当作拒绝。
fn capture_failed(request: &observe::Request, error: observe::CaptureError) -> u8 {
    let error = match error {
        observe::CaptureError::DeclaredIdentityNotApplicable => {
            eprintln!(
                "diskedit: --alias applies only to block devices with no readable WWN, EUI or \
                 repeatable serial; images and identified devices are addressed by their own identity"
            );
            return usage();
        }
        observe::CaptureError::SectorSizeOnBlockDevice => {
            eprintln!(
                "diskedit: --sector-size applies to image files only; a block device's logical \
                 sector size is reported by the kernel (BLKSSZGET) and cannot be overridden"
            );
            return exit::REFUSED;
        }
        observe::CaptureError::SectorSizeUnknown => {
            eprintln!(
                "refused: the target does not report a logical sector size and none was \
                 declared — pass --sector-size"
            );
            return exit::REFUSED;
        }
        observe::CaptureError::UnsupportedSector { bytes } => {
            eprintln!(
                "unsupported: the target's sector size {bytes} is outside the supported set \
                 (512..=65536, powers of two) — geometry cannot be constructed"
            );
            return exit::UNSUPPORTED;
        }
        // 宿主本身不提供这项能力：不是目标拒绝，而是平台不支持。
        observe::CaptureError::Platform(platform::PlatformError::NotSupported(why)) => {
            eprintln!("unsupported: {why}");
            return exit::UNSUPPORTED;
        }
        other @ (observe::CaptureError::Platform(_)
        | observe::CaptureError::NoTarget
        | observe::CaptureError::Identity(_)
        | observe::CaptureError::TooSmall { .. }
        | observe::CaptureError::Unreadable { .. }) => other,
    };
    let why = match &error {
        observe::CaptureError::Platform(error) => error.to_string(),
        observe::CaptureError::NoTarget => "the command needs a target".to_owned(),
        observe::CaptureError::Identity(error) => error.to_string(),
        observe::CaptureError::TooSmall { .. } => error.to_string(),
        observe::CaptureError::Unreadable { why } => why.clone(),
        observe::CaptureError::UnsupportedSector { .. } => unreachable!("上面已处理"),
        observe::CaptureError::SectorSizeUnknown => unreachable!("上面已处理"),
        observe::CaptureError::DeclaredIdentityNotApplicable => unreachable!("上面已处理"),
        observe::CaptureError::SectorSizeOnBlockDevice => unreachable!("上面已处理"),
    };
    match request.command() {
        // 装不下一个扇区的目标对 `check` 等于没有分区表；对 `layout` 是读失败。
        Command::Check { .. } if matches!(error, observe::CaptureError::TooSmall { .. }) => {
            refuse(&decide::Refusal::TableMissing)
        }
        // `check` 已经进入执行阶段：目标字节读不出来是环境故障，不是拒绝。
        // 打开失败仍按拒绝处理。
        Command::Check { .. } if matches!(error, observe::CaptureError::Unreadable { .. }) => {
            eprintln!("error: {why}");
            exit::ENVIRONMENT
        }
        Command::Layout { .. }
        | Command::RecordsList { .. }
        | Command::RecordsShow
        | Command::RecordsVerify { .. }
        | Command::Resize(_)
        | Command::Move(_)
        | Command::Copy(_)
        | Command::Delete { .. }
        | Command::Set(_)
        | Command::Check { .. }
        | Command::Mkfs { .. }
        | Command::Undo
        | Command::Replay
        | Command::Release { .. }
        | Command::New { .. }
        | Command::Add(_) => {
            eprintln!("refused: {why}");
            exit::REFUSED
        }
    }
}

/// 把判定结果落到进程出口。
fn conclude(platform: &dyn Platform, request: &observe::Request, decision: Decision) -> u8 {
    match decision {
        Decision::Refuse(refusal) => refuse(&refusal),
        Decision::Report { report, .. } => match report {
            decide::Report::Check(query) => check(platform, &query),
            // `layout` 的输出形态由请求里的 `--json` 选择。
            decide::Report::Layout(report) => {
                let Command::Layout { json } = request.command() else {
                    return exit::INTERNAL;
                };
                let text = if *json {
                    report::json::layout(&report)
                } else {
                    report::text::layout(&report)
                };
                println!("{text}");
                exit::SUCCESS
            }
            decide::Report::Show(report) => {
                println!("{}", report::text::show(&report));
                exit::SUCCESS
            }
            other @ (decide::Report::Records(_)
            | decide::Report::Resize(_)
            | decide::Report::Add(_)) => match report::render(&other) {
                Some(report::Rendered::Json(text)) | Some(report::Rendered::Text(text)) => {
                    println!("{text}");
                    exit::SUCCESS
                }
                None => exit::INTERNAL,
            },
        },
        Decision::Execute { plan, note } => write(platform, request, plan, note),
        Decision::Unchanged { note } => {
            println!("{note}");
            exit::SUCCESS
        }
    }
}

/// 拒绝的统一出口。
fn refuse(refusal: &decide::Refusal) -> u8 {
    let code = exit::exit_of_refusal(refusal);
    let prefix = if code == exit::UNSUPPORTED {
        "unsupported"
    } else if code == exit::USAGE {
        "diskedit"
    } else {
        "refused"
    };
    eprintln!("{prefix}: {}", refusal.describe());
    eprintln!("— {}", refusal.next_step());
    code
}

/// 写命令：确认计划、执行并汇报终态。
fn write(
    platform: &dyn Platform,
    request: &observe::Request,
    plan: decide::Plan,
    note: String,
) -> u8 {
    let Some(path) = request.target() else {
        return usage();
    };
    // 在线形态的确认对象是承载挂载的整盘，而不是挂载点目录本身。
    let identity_path = plan
        .steps()
        .iter()
        .find_map(|step| step.kind.online_disk())
        .unwrap_or(path);
    let current = observe_identity(platform, identity_path, request.alias());
    let plan = match decide::confirm(plan, request.confirmed(), &current) {
        Ok(plan) => plan,
        Err(refusal) => return refuse(&refusal),
    };
    let outcome = execute::run(platform, path, &plan);
    let code = exit::exit_of(&outcome);
    if outcome.succeeded() {
        println!("{note}");
    } else if let Some(reason) = outcome.reason() {
        if code == exit::PARTIAL {
            eprintln!("{}", report::text::recovery(reason));
        } else {
            let prefix = if code == exit::REFUSED {
                "refused"
            } else {
                "error"
            };
            eprintln!("{prefix}: {reason}");
        }
    }
    code
}

/// 锁外观测身份；执行器会在持锁后再次核对。
///
/// 身份的唯一判定入口是 [`observe::snapshot::probe_identity`]：`--alias` 声明的名字
/// 只在目标自身无法给出 Strong 身份时生效，且此时它就是这个目标的身份。探测本身
/// 失败时结果是"未知"，不能被声明名填成已知事实——否则读故障会被当成可继续写入
/// 的依据。块设备上的确认也不会因自动身份不适用而错报"身份不可证明"。
fn observe_identity(
    platform: &dyn TargetIo,
    path: &std::path::Path,
    declared: Option<&str>,
) -> diskedit_core::evidence::Observation<diskedit_core::fingerprint::Fingerprint> {
    use diskedit_core::evidence::{Generation, Observation, Source};
    use diskedit_core::fingerprint::Fingerprint;
    match observe::snapshot::probe_identity(platform, path) {
        Err(error) => Observation::unknown(error.to_string()),
        Ok(Some(fingerprint)) => Observation::known(
            fingerprint,
            Source::new("platform.identity"),
            Generation::FIRST,
        ),
        Ok(None) => match declared {
            Some(name) => Observation::known(
                Fingerprint::declared(name),
                Source::new("--alias"),
                Generation::FIRST,
            ),
            None => Observation::not_applicable("the target gives no comparable identity"),
        },
    }
}

/// 只读检查：执行层给出结论变体，这里映射退出码。
fn check<P: ToolRunner + MountControl + ?Sized>(
    platform: &P,
    query: &decide::report_value::CheckQuery,
) -> u8 {
    match execute::diagnose::run(platform, query) {
        execute::diagnose::DiagnoseResult::Clean { message } => {
            println!("{message}");
            exit::SUCCESS
        }
        execute::diagnose::DiagnoseResult::Problems { message } => {
            eprintln!("{message}");
            exit::REFUSED
        }
        execute::diagnose::DiagnoseResult::Missing { message } => {
            eprintln!("unsupported: {message}");
            exit::UNSUPPORTED
        }
        execute::diagnose::DiagnoseResult::Refused { message } => {
            eprintln!("refused: {message}");
            eprintln!("— this run changed no persistent state");
            exit::REFUSED
        }
        execute::diagnose::DiagnoseResult::Environment { message } => {
            eprintln!("error: {message}");
            exit::ENVIRONMENT
        }
    }
}

/// 一个帮助主题：空为顶层帮助，命令名可含空格（`records list`）。
fn help_topic(words: &[String]) -> u8 {
    if words.is_empty() {
        print_help();
        return exit::SUCCESS;
    }
    let name = words.join(" ");
    match declare::find(&name) {
        Some(command) => {
            print_command_help(command);
            exit::SUCCESS
        }
        None => usage(),
    }
}

/// 顶层帮助：按分组列出入口与全部形态。
fn print_help() {
    println!("diskedit - disk / image editor");
    for group in [declare::Group::Everyday, declare::Group::LowLevel] {
        println!();
        println!(
            "{}",
            match group {
                declare::Group::Everyday => "Commands:",
                declare::Group::LowLevel => "Low-level:",
            }
        );
        for command in declare::COMMANDS
            .iter()
            .filter(|command| command.group == group)
        {
            println!("  {:14} {}", command.name, command.summary);
            for variant in command.variants {
                println!("      diskedit {} {}", command.name, variant.syntax);
            }
        }
    }
}

/// 单个命令的帮助；与顶层帮助读同一张声明表。
fn print_command_help(command: &declare::CommandDef) {
    for variant in command.variants {
        println!("diskedit {} {}", command.name, variant.syntax);
    }
    println!();
    println!("  {}", command.summary);
    let options = command.options();
    if !options.is_empty() {
        println!();
        println!("options:");
        for option in options {
            println!("    {option}");
        }
    }
}

/// 用法错误：打到 stderr，退出 2。
fn usage() -> u8 {
    eprintln!("diskedit - disk / image editor");
    for command in declare::COMMANDS {
        eprintln!("  {:14} {}", command.name, command.summary);
    }
    exit::USAGE
}
