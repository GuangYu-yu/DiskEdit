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
use crate::app::report::{
    self,
    exit::{self, CliExit},
};
use crate::platform::{self, MountControl, Platform, RecordStore, TargetIo, ToolRunner};

pub use declare::declared_entries;

/// 运行一次命令行调用，返回退出码。宿主端口在这里选定。
pub fn dispatch(args: impl IntoIterator<Item = OsString>) -> u8 {
    dispatch_with(&platform::host(), args)
}

/// 以给定端口运行一次命令行调用。测试用它注入假端口，生产路径只经 [`dispatch`]。
pub fn dispatch_with(platform: &dyn Platform, args: impl IntoIterator<Item = OsString>) -> u8 {
    let mut argv: Vec<String> = Vec::new();
    for argument in args.into_iter().skip(1) {
        match argument.into_string() {
            Ok(argument) => argv.push(argument),
            Err(_) => {
                eprintln!("diskedit: arguments must be valid UTF-8");
                return usage();
            }
        }
    }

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
        return exit::exit_of_process(CliExit::Success);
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
        return exit::exit_of_process(CliExit::Unsupported);
    }

    let decision = match request.command() {
        Command::RecordsList { root: Some(root) } => match scan_root(platform, root) {
            Ok(decision) => decision,
            Err(code) => return code,
        },
        Command::RecordsList { root: None } if request.target_spec().is_none() => {
            match platform.state_root() {
                Some(root) => match scan_root(platform, &root) {
                    Ok(decision) => decision,
                    Err(code) => return code,
                },
                None => Decision::Refuse(decide::Refusal::RecordUnavailable {
                    why: "this host has no state directory".to_owned(),
                }),
            }
        }
        Command::Layout { .. } => match observe_or_exit(platform, request, observe::capture) {
            Ok(snapshot) => decide::command::layout::decide(&snapshot, request),
            Err(code) => return code,
        },
        Command::Check { partition, .. } => {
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
                Ok(snapshot) => decide::plan::records::list(&snapshot, platform.state_root()),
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
    scan_root_to(
        platform,
        root,
        &mut std::io::stdout(),
        &mut std::io::stderr(),
    )
}

/// 部分报告与扫描错误分别写入调用方提供的输出流。
fn scan_root_to(
    platform: &dyn RecordStore,
    root: &std::path::Path,
    partial_output: &mut impl std::io::Write,
    error_output: &mut impl std::io::Write,
) -> Result<Decision, u8> {
    use decide::plan::records::ScannedRecord;
    use observe::records::ScanError;

    if !platform.is_directory(root) {
        writeln!(
            error_output,
            "refused: {} does not exist or is not a directory",
            root.display()
        )
        .expect("扫描错误应可写入标准错误");
        return Err(exit_of_scan(ScanError::NotDirectory));
    }
    let listing = match platform.list_record_entries(root, observe::records::RECORD_FILE) {
        Ok(listing) => listing,
        Err(error) => {
            writeln!(
                error_output,
                "error: cannot scan {}: {error}",
                root.display()
            )
            .expect("扫描错误应可写入标准错误");
            return Err(exit_of_scan(ScanError::Enumerate));
        }
    };
    if let Some(error) = &listing.error {
        writeln!(
            error_output,
            "error: incomplete scan of {}: {error}",
            root.display()
        )
        .expect("扫描错误应可写入标准错误");
    } else if !listing.complete {
        writeln!(
            error_output,
            "error: incomplete scan of {}: directory listing did not complete",
            root.display()
        )
        .expect("扫描错误应可写入标准错误");
    }
    let mut records = Vec::new();
    let mut read_failed = false;
    for file in &listing.entries {
        // 读失败或"不是恢复文件"都保留为一行，不能当作"没有记录"消失。
        match platform.read_record(file) {
            Ok(crate::platform::RecordEntry::Contents(bytes)) => {
                records.push(ScannedRecord::Contents {
                    path: file.clone(),
                    bytes,
                });
            }
            Ok(crate::platform::RecordEntry::Absent) => {
                let why = "record disappeared while scanning".to_owned();
                writeln!(error_output, "error: {}: {why}", file.display())
                    .expect("扫描错误应可写入标准错误");
                records.push(ScannedRecord::Unreadable {
                    path: file.clone(),
                    why,
                });
                read_failed = true;
            }
            Ok(crate::platform::RecordEntry::NotARecoveryFile) => {
                writeln!(
                    error_output,
                    "error: {} is not a recovery file",
                    file.display()
                )
                .expect("扫描错误应可写入标准错误");
                records.push(ScannedRecord::NotRecoveryFile { path: file.clone() });
                read_failed = true;
            }
            Err(error) => {
                let why = format!("cannot read record: {error}");
                writeln!(
                    error_output,
                    "error: cannot read {}: {error}",
                    file.display()
                )
                .expect("扫描错误应可写入标准错误");
                records.push(ScannedRecord::Unreadable {
                    path: file.clone(),
                    why,
                });
                read_failed = true;
            }
        }
    }
    let mut decision = decide::plan::records::scan_with(
        root,
        &records,
        listing.complete && listing.error.is_none(),
    );
    if let Some(error) = &listing.error
        && let Decision::Report {
            report: decide::Report::Records(report),
            ..
        } = &mut decision
        && report.error.is_none()
    {
        // 纯判定函数只表达条目错误；遍历错误由 CLI 的扫描事实补入报告，
        // 已经存在的条目错误保持原样，不把两种故障混成一种。
        report.error = Some(error.clone());
    }
    let incomplete = read_failed || !listing.complete || listing.error.is_some();
    if incomplete {
        // 失败前保留已经得到的部分结构化报告；遍历错误已在上面单独说明。
        if let Decision::Report {
            report: decide::Report::Records(report),
            ..
        } = &decision
        {
            writeln!(partial_output, "{}", report::json::records_report(report))
                .expect("部分记录报告应可写入标准输出");
        }
        let error = if read_failed {
            ScanError::ReadEntry
        } else {
            ScanError::Enumerate
        };
        return Err(exit_of_scan(error));
    }
    Ok(decision)
}

/// 采集失败直接折算成进程出口。
fn observe_or_exit<P: ?Sized, T>(
    platform: &P,
    request: &observe::Request,
    capture: fn(&P, &observe::Request) -> Result<T, observe::CaptureError>,
) -> Result<T, u8> {
    capture(platform, request).map_err(|error| capture_failed(request, error))
}

/// `records list --root` 的扫描失败：根目录拒绝与条目读取故障分开归类。
fn exit_of_scan(error: observe::records::ScanError) -> u8 {
    use observe::records::ScanError;

    match error {
        ScanError::NotDirectory => exit::REFUSED,
        ScanError::Enumerate | ScanError::ReadEntry => exit::ENVIRONMENT,
    }
}

/// 观察阶段的采集失败；命令上下文只影响 `check` 的既有归类。
fn exit_of_capture(request: &observe::Request, error: &observe::CaptureError) -> u8 {
    use observe::CaptureError;

    match error {
        CaptureError::DeclaredIdentityNotApplicable => exit::USAGE,
        CaptureError::SectorSizeOnBlockDevice
        | CaptureError::SectorSizeUnknown
        | CaptureError::AmbiguousSector { .. }
        | CaptureError::NoTarget
        | CaptureError::Identity(_)
        | CaptureError::TooSmall { .. } => exit::REFUSED,
        CaptureError::UnsupportedSector { .. }
        | CaptureError::Platform(platform::PlatformError::NotSupported(_)) => exit::UNSUPPORTED,
        CaptureError::Platform(_) => exit::REFUSED,
        CaptureError::Unreadable { .. } => match request.command() {
            Command::Check { .. } => exit::ENVIRONMENT,
            Command::Layout { .. }
            | Command::RecordsList { .. }
            | Command::RecordsShow
            | Command::RecordsVerify { .. }
            | Command::Resize(_)
            | Command::Move(_)
            | Command::Copy(_)
            | Command::Delete { .. }
            | Command::Set(_)
            | Command::Mkfs { .. }
            | Command::Undo
            | Command::Replay
            | Command::Release { .. }
            | Command::New { .. }
            | Command::Add(_) => exit::REFUSED,
        },
    }
}

/// 观察失败：只读命令把打不开的目标当作拒绝。
fn capture_failed(request: &observe::Request, error: observe::CaptureError) -> u8 {
    let code = exit_of_capture(request, &error);
    match &error {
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
        }
        observe::CaptureError::UnsupportedSector { bytes } => {
            eprintln!(
                "unsupported: the target's sector size {bytes} is outside the supported set \
                 (512..=65536, powers of two) — geometry cannot be constructed"
            );
        }
        observe::CaptureError::Platform(platform::PlatformError::NotSupported(why)) => {
            eprintln!("unsupported: {why}");
        }
        _ if matches!(request.command(), Command::Check { .. })
            && matches!(error, observe::CaptureError::TooSmall { .. }) =>
        {
            // 装不下一个扇区的目标对 `check` 等于没有分区表。
            return refuse(&decide::Refusal::TableMissing);
        }
        observe::CaptureError::Unreadable { why }
            if matches!(request.command(), Command::Check { .. }) =>
        {
            eprintln!("error: {why}");
        }
        other @ (observe::CaptureError::Platform(_)
        | observe::CaptureError::NoTarget
        | observe::CaptureError::Identity(_)
        | observe::CaptureError::TooSmall { .. }
        | observe::CaptureError::Unreadable { .. }
        | observe::CaptureError::AmbiguousSector { .. }
        | observe::CaptureError::SectorSizeUnknown) => {
            let prefix = if exit::is_unsupported(code) {
                "unsupported"
            } else {
                "refused"
            };
            eprintln!("{prefix}: {other}");
        }
    }
    code
}

/// 把判定结果落到进程出口。
fn conclude(platform: &dyn Platform, request: &observe::Request, decision: Decision) -> u8 {
    match decision {
        Decision::Refuse(refusal) => refuse(&refusal),
        Decision::Report { report, .. } => match report {
            decide::Report::Check(query) => {
                let Command::Check { json, .. } = request.command() else {
                    return exit::exit_of_process(CliExit::Internal);
                };
                check(platform, &query, *json)
            }
            // `layout` 的输出形态由请求里的 `--json` 选择。
            decide::Report::Layout(report) => {
                let Command::Layout { json } = request.command() else {
                    return exit::exit_of_process(CliExit::Internal);
                };
                let text = if *json {
                    report::json::layout(&report)
                } else {
                    report::text::layout(&report)
                };
                println!("{text}");
                exit::exit_of_process(CliExit::Success)
            }
            decide::Report::Show(report) => {
                println!("{}", report::text::show(&report));
                exit::exit_of_process(CliExit::Success)
            }
            other @ (decide::Report::Records(_)
            | decide::Report::Resize(_)
            | decide::Report::Add(_)) => match report::render(&other) {
                Some(report::Rendered::Json(text)) | Some(report::Rendered::Text(text)) => {
                    println!("{text}");
                    exit::exit_of_process(CliExit::Success)
                }
                None => exit::exit_of_process(CliExit::Internal),
            },
        },
        Decision::Execute { plan, note } => write(platform, request, plan, note),
        Decision::Unchanged { note } => {
            println!("{note}");
            exit::exit_of_process(CliExit::Success)
        }
    }
}

/// 拒绝的统一出口。
fn refuse(refusal: &decide::Refusal) -> u8 {
    let code = exit::exit_of_refusal(refusal);
    let prefix = if exit::is_unsupported(code) {
        "unsupported"
    } else if exit::is_usage(code) {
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
    if let Some(result) = outcome.recovery() {
        let text = report::text::recovery_result(result, outcome.reason());
        if exit::is_success(code) {
            println!("{text}");
        } else if exit::is_partial(code) {
            eprintln!("{}", report::text::recovery(&text));
        } else {
            eprintln!("{}: {text}", exit::failure_prefix(code));
        }
        return code;
    }
    if exit::is_success_state(outcome.state()) {
        println!("{note}");
        if let Some(boundary) = report::text::success_verification_note(&plan) {
            println!("{boundary}");
        }
    } else if let Some(reason) = outcome.reason() {
        if exit::is_partial(code) {
            eprintln!("{}", report::text::recovery(reason));
        } else {
            eprintln!("{}: {reason}", exit::failure_prefix(code));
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
    use diskedit_core::evidence::{Observation, Source};
    use diskedit_core::fingerprint::Fingerprint;
    match observe::snapshot::probe_identity(platform, path) {
        Err(error) => Observation::unknown(error.to_string()),
        Ok(Some(fingerprint)) => Observation::known(fingerprint, Source::new("platform.identity")),
        Ok(None) => match declared {
            Some(name) => Observation::known(Fingerprint::declared(name), Source::new("--alias")),
            None => Observation::not_applicable("the target gives no comparable identity"),
        },
    }
}

/// 只读检查：执行层给出结论，退出码只经报告层映射。
fn check<P: ToolRunner + MountControl + crate::platform::TargetIo + ?Sized>(
    platform: &P,
    query: &decide::report_value::CheckQuery,
    json: bool,
) -> u8 {
    let result = execute::diagnose::run(platform, query);
    let code = exit::exit_of_diagnose(&result);
    if json {
        println!("{}", report::json::check(&result));
        return code;
    }
    let text = report::text::check(&result);
    if exit::is_success(code) {
        println!("{text}");
    } else {
        eprintln!("{text}");
        if matches!(result, execute::diagnose::DiagnoseResult::Refused { .. }) {
            eprintln!("— this run changed no persistent state");
        }
    }
    code
}

/// 一个帮助主题：空为顶层帮助，命令名可含空格（`records list`）。
fn help_topic(words: &[String]) -> u8 {
    if words.is_empty() {
        print_help();
        return exit::exit_of_process(CliExit::Success);
    }
    let name = words.join(" ");
    match declare::find(&name) {
        Some(command) => {
            print_command_help(command);
            exit::exit_of_process(CliExit::Success)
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
    if !command.notes.is_empty() {
        println!();
        for note in command.notes {
            println!("  {note}");
        }
    }
    let options = command.options();
    if !options.is_empty() {
        println!();
        println!("options:");
        for option in options {
            let display = command.option_display(option);
            if declare::arity(option) == Some(declare::Arity::Value) {
                println!("    {option} {display}");
            } else {
                println!("    {option}");
            }
        }
    }
    let examples: Vec<&str> = command
        .variants
        .iter()
        .flat_map(|variant| variant.examples.iter().copied())
        .collect();
    if !examples.is_empty() {
        println!();
        println!("examples:");
        for example in examples {
            println!("    diskedit {example}");
        }
    }
}

/// 用法错误：打到 stderr，退出 2。
fn usage() -> u8 {
    eprintln!("diskedit - disk / image editor");
    for command in declare::COMMANDS {
        eprintln!("  {:14} {}", command.name, command.summary);
    }
    exit::exit_of_process(CliExit::Usage)
}

#[cfg(test)]
mod exit_mapping_tests {
    use super::*;
    use observe::records::ScanError;

    #[test]
    fn scan_errors_keep_their_existing_exit_codes() {
        assert_eq!(exit_of_scan(ScanError::NotDirectory), exit::REFUSED);
        assert_eq!(exit_of_scan(ScanError::Enumerate), exit::ENVIRONMENT);
        assert_eq!(exit_of_scan(ScanError::ReadEntry), exit::ENVIRONMENT);
    }

    struct ScanStore {
        listing: crate::platform::RecordListing,
        directory: bool,
    }

    impl crate::platform::PlatformRole for ScanStore {}

    impl RecordStore for ScanStore {
        fn state_root(&self) -> Option<std::path::PathBuf> {
            Some(std::path::PathBuf::from("/state"))
        }

        fn is_directory(&self, _path: &std::path::Path) -> bool {
            self.directory
        }

        fn list_record_entries(
            &self,
            _root: &std::path::Path,
            _name: &str,
        ) -> crate::platform::PlatformResult<crate::platform::RecordListing> {
            Ok(self.listing.clone())
        }

        fn read_record(
            &self,
            _path: &std::path::Path,
        ) -> crate::platform::PlatformResult<crate::platform::RecordEntry> {
            Ok(crate::platform::RecordEntry::Contents(b"partial".to_vec()))
        }

        fn write_record(
            &self,
            _path: &std::path::Path,
            _bytes: &[u8],
        ) -> crate::platform::PlatformResult<()> {
            unreachable!("扫描测试不写记录")
        }

        fn create_record(
            &self,
            _path: &std::path::Path,
            _bytes: &[u8],
        ) -> crate::platform::PlatformResult<()> {
            unreachable!("扫描测试不建记录")
        }

        fn remove_record(&self, _path: &std::path::Path) -> crate::platform::PlatformResult<()> {
            unreachable!("扫描测试不删记录")
        }

        fn rename_record(
            &self,
            _from: &std::path::Path,
            _to: &std::path::Path,
        ) -> crate::platform::PlatformResult<()> {
            unreachable!("扫描测试不改名记录")
        }

        fn lock_state(
            &self,
            _path: &std::path::Path,
        ) -> crate::platform::PlatformResult<Box<dyn crate::platform::StateLock>> {
            unreachable!("扫描测试不取状态锁")
        }
    }

    fn scan_store(complete: bool, error: Option<&str>) -> ScanStore {
        ScanStore {
            directory: true,
            listing: crate::platform::RecordListing {
                entries: vec![std::path::PathBuf::from("/state/images/aa/record")],
                complete,
                error: error.map(str::to_owned),
            },
        }
    }

    #[test]
    fn an_incomplete_listing_keeps_partial_json_and_exits_as_enumeration_failure() {
        for (complete, error) in [(false, None), (true, Some("directory read failed"))] {
            let store = scan_store(complete, error);
            let mut stdout = Vec::new();
            let mut stderr = Vec::new();
            let code = scan_root_to(
                &store,
                std::path::Path::new("/state"),
                &mut stdout,
                &mut stderr,
            )
            .expect_err("不完整遍历不得作为成功决定返回");
            assert_eq!(code, exit::ENVIRONMENT);
            let stderr = String::from_utf8(stderr).expect("错误文本是 UTF-8");
            assert!(
                stderr.contains("incomplete scan of /state"),
                "必须按遍历不完整报告环境失败：{stderr}"
            );
            let document: serde_json::Value =
                serde_json::from_slice(&stdout).expect("部分报告必须是单个 JSON 文档");
            assert_eq!(document["complete"], false);
            assert_eq!(document["records"].as_array().expect("数组").len(), 1);
            match error {
                Some(message) => {
                    assert_eq!(document["error"], message, "{document}");
                    assert!(stderr.contains(message), "{stderr}");
                }
                None => assert!(
                    document.get("error").is_none(),
                    "没有遍历错误详情时不得伪造条目读取错误：{document}"
                ),
            }
        }
    }

    #[test]
    fn a_complete_listing_without_errors_remains_a_successful_scan() {
        let store = scan_store(true, None);
        let decision = scan_root(&store, std::path::Path::new("/state"))
            .expect("完整枚举且条目可读时不得产生环境失败");
        assert!(matches!(
            decision,
            Decision::Report {
                report: decide::Report::Records(_),
                ..
            }
        ));
    }

    #[test]
    fn a_missing_scan_root_keeps_the_refusal_exit() {
        let mut store = scan_store(true, None);
        store.directory = false;
        assert!(matches!(
            scan_root(&store, std::path::Path::new("/missing")),
            Err(code) if code == exit::REFUSED
        ));
    }

    #[test]
    fn capture_errors_keep_usage_refusal_and_environment_classes() {
        let request = observe::Request::without_target(Command::RecordsList { root: None });
        assert_eq!(
            exit_of_capture(
                &request,
                &observe::CaptureError::DeclaredIdentityNotApplicable
            ),
            exit::USAGE
        );
        assert_eq!(
            exit_of_capture(&request, &observe::CaptureError::NoTarget),
            exit::REFUSED
        );
        assert_eq!(
            exit_of_capture(
                &request,
                &observe::CaptureError::UnsupportedSector { bytes: 4096 }
            ),
            exit::UNSUPPORTED
        );
    }
}
