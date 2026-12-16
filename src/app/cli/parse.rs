//! 只读命令的参数解析：形态选择、选项白名单与目标后缀。
//!
//! 解析只产出 [`Request`]；任何不认识、重复或缺失的参数都变成 [`UsageError`]，
//! 由命令层统一以用法错误退出。目标上的分区是否存在不在这里判断。

#[cfg(test)]
use std::path::Path;
use std::path::PathBuf;

use diskedit_core::fs::MkfsKind;
use diskedit_core::geometry::SectorSize;
use diskedit_core::table::Guid;

use super::declare::{self, Arity};
use crate::app::observe::{
    Alignment, Command, CopyRequest, MoveRequest, PartitionSelector, Request, ResizeRequest,
    SetKey, SetRequest, SizeSpec, StartSpec, TableFormat, TargetSpec, TypeSelector,
};

/// `resize --fs-only` 不接受的几何旗标，以及每个旗标在测试里需要的取值。
///
/// 解析器的拒绝循环与测试都读这一份：新增旗标只改这里，测试不会因为漏抄而继续绿。
const FS_ONLY_REJECTED: &[(&str, Option<&str>)] = &[
    ("--align", Some("1")),
    ("--allow-move", None),
    ("--chunk", Some("1")),
    ("--dry-run", None),
    ("--end", Some("1")),
    ("--grow-lv", None),
    ("--grow-to-end", None),
    ("--lv", Some("vg/lv")),
];

/// 用法错误：外层打印到 stderr 并以 2 退出。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UsageError {
    pub message: String,
}

impl UsageError {
    fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

/// 确认门：写命令在解析期必须拿到 `--yes`。
///
/// "哪些命令需要确认"只由命令面声明的 effect 回答；`--dry-run` 形态不写盘，由
/// 调用方把 `dry_run` 传进来放宽。解析器各自声明可接受的选项，但不得另行决定
/// 何时需要确认——那样每加一条写命令都要记得补一处。
fn confirm_gate(tokens: &Tokens, name: &str, dry_run: bool) -> Result<(), UsageError> {
    if !dry_run
        && crate::app::cli::declare::effect_of(name).needs_confirmation()
        && !tokens.has("--yes")
    {
        return Err(UsageError::new(format!("`{name}` needs --yes")));
    }
    Ok(())
}

/// 按命令面声明扫描参数：收下哪些选项来自 [`declare::CommandDef::options`]，
/// 取值形状来自 [`declare::arity`]。本文件不维护第二份白名单。
fn command_tokens(args: &[String], name: &str) -> Result<Tokens, UsageError> {
    let command =
        declare::find(name).ok_or_else(|| UsageError::new(format!("unknown command `{name}`")))?;
    let mut values: Vec<&str> = Vec::new();
    let mut switches: Vec<&str> = Vec::new();
    for option in command.options() {
        match declare::arity(option) {
            Some(Arity::Value) => values.push(option),
            Some(Arity::Switch) => switches.push(option),
            None => {
                return Err(UsageError::new(format!(
                    "option `{option}` of `{name}` has no declared shape"
                )));
            }
        }
    }
    // 哪些位置参数按值收下以 `-` 开头的相对尺寸，由命令声明给出；其余位置上的
    // 单横线记号是旗标笔误。
    Tokens::scan(args, name, &values, &switches, command.hyphen_values)
}

/// 解析一条命令：路由与解析器都取自命令面声明。
pub fn parse(args: &[String]) -> Result<Request, UsageError> {
    let Some(command) = args.first() else {
        return Err(UsageError::new("missing command"));
    };
    let rest = &args[1..];
    match declare::parser_for(command) {
        Some(parser) => parser(rest),
        None => Err(UsageError::new(format!("unknown command `{command}`"))),
    }
}

pub(super) fn parse_layout(args: &[String]) -> Result<Request, UsageError> {
    let tokens = command_tokens(args, "layout")?;
    let target = one_target(&tokens, "layout")?;
    if target.partition.is_some() {
        return Err(UsageError::new(
            "layout takes a whole target — drop the :N suffix",
        ));
    }
    Ok(Request::new(
        target,
        Command::Layout {
            json: tokens.has("--json"),
        },
    )
    .with_sector_size(sector_size(&tokens)?))
}

pub(super) fn parse_records(args: &[String]) -> Result<Request, UsageError> {
    let Some(subcommand) = args.first() else {
        return Err(UsageError::new("records needs list, verify or show"));
    };
    match subcommand.as_str() {
        "list" => {
            let tokens = command_tokens(&args[1..], "records list")?;
            let root = tokens.value("--root").map(PathBuf::from);
            if root.is_some() {
                // `--root` 形态扫描一个记录容器目录，与目标形态互斥。
                if !tokens.positionals.is_empty() {
                    return Err(UsageError::new("give either a target or --root, not both"));
                }
                if tokens.has("--alias") {
                    return Err(UsageError::new(
                        "`--alias` names a target; give TARGET or drop the option",
                    ));
                }
                return Ok(Request::without_target(Command::RecordsList { root }));
            }
            let target = optional_target(&tokens)?;
            if let Some(target) = &target
                && target.partition.is_some()
            {
                return Err(UsageError::new("records list does not accept a selector"));
            }
            if target.is_none() && tokens.has("--alias") {
                return Err(UsageError::new(
                    "`--alias` names a target; give TARGET or drop the option",
                ));
            }
            Ok(match target {
                Some(target) => Request::new(target, Command::RecordsList { root: None }),
                None => Request::without_target(Command::RecordsList { root: None }),
            }
            .with_alias(alias(&tokens)))
        }
        "verify" => {
            let tokens = command_tokens(&args[1..], "records verify")?;
            if tokens.positionals.len() != 2 {
                return Err(UsageError::new("records verify needs <TARGET> <ID>"));
            }
            let target = target_spec(&tokens.positionals[0])?;
            if target.partition.is_some() {
                return Err(UsageError::new(
                    "records verify does not accept a partition selector",
                ));
            }
            let token = record_token(&tokens.positionals[1])?;
            Ok(Request::new(target, Command::RecordsVerify { token }).with_alias(alias(&tokens)))
        }
        "show" => {
            let tokens = command_tokens(&args[1..], "records show")?;
            let target = one_target(&tokens, "records show")?;
            if target.partition.is_some() {
                return Err(UsageError::new(
                    "records show does not accept a partition selector",
                ));
            }
            Ok(Request::new(target, Command::RecordsShow).with_alias(alias(&tokens)))
        }
        other => Err(UsageError::new(format!(
            "unknown records subcommand `{other}`"
        ))),
    }
}

pub(super) fn parse_check(args: &[String]) -> Result<Request, UsageError> {
    let tokens = command_tokens(args, "check")?;
    let target = one_target(&tokens, "check")?;
    let partition = target
        .partition
        .ok_or_else(|| UsageError::new("check needs <TARGET>:N"))?;
    Ok(Request::new(
        target,
        Command::Check {
            partition,
            json: tokens.has("--json"),
        },
    )
    .with_sector_size(sector_size(&tokens)?))
}

pub(super) fn parse_mkfs(args: &[String]) -> Result<Request, UsageError> {
    let tokens = command_tokens(args, "mkfs")?;
    confirm_gate(&tokens, "mkfs", false)?;
    if tokens.positionals.len() != 2 {
        return Err(UsageError::new("mkfs needs <TARGET>:N <FS>"));
    }
    let target = target_spec(&tokens.positionals[0])?;
    let name = &tokens.positionals[1];
    let filesystem = MkfsKind::parse(name).ok_or_else(|| {
        UsageError::new(format!(
            "unknown filesystem `{name}` — use one of ext2, ext3, ext4, xfs, btrfs, f2fs, vfat, exfat, ntfs, swap, lvm2_pv"
        ))
    })?;
    let command = Command::Mkfs {
        partition: target.partition,
        filesystem,
        label: tokens.value("--label").map(str::to_owned),
    };
    Ok(Request::new(target, command)
        .with_sector_size(sector_size(&tokens)?)
        .with_alias(alias(&tokens))
        .with_confirmation(true))
}

/// `undo`/`replay`/`release`：三个恢复入口，各自回滚、回放或放弃记录。
pub(super) fn parse_undo(args: &[String]) -> Result<Request, UsageError> {
    let tokens = command_tokens(args, "undo")?;
    confirm_gate(&tokens, "undo", false)?;
    let target = one_target(&tokens, "undo")?;
    if target.partition.is_some() {
        return Err(UsageError::new(
            "`undo` handles the whole target's record — drop the :N selector",
        ));
    }
    Ok(Request::new(target, Command::Undo)
        .with_sector_size(sector_size(&tokens)?)
        .with_alias(alias(&tokens))
        .with_confirmation(true))
}

pub(super) fn parse_replay(args: &[String]) -> Result<Request, UsageError> {
    let tokens = command_tokens(args, "replay")?;
    confirm_gate(&tokens, "replay", false)?;
    let target = one_target(&tokens, "replay")?;
    if target.partition.is_some() {
        return Err(UsageError::new(
            "`replay` handles the whole target's record — drop the :N selector",
        ));
    }
    Ok(Request::new(target, Command::Replay)
        .with_sector_size(sector_size(&tokens)?)
        .with_alias(alias(&tokens))
        .with_confirmation(true))
}

pub(super) fn parse_release(args: &[String]) -> Result<Request, UsageError> {
    let tokens = command_tokens(args, "release")?;
    confirm_gate(&tokens, "release", false)?;
    let target = one_target(&tokens, "release")?;
    if target.partition.is_some() {
        return Err(UsageError::new(
            "`release` handles the whole target's record — drop the :N selector",
        ));
    }
    Ok(Request::new(
        target,
        Command::Release {
            discard_replay: tokens.has("--discard-replay"),
        },
    )
    .with_sector_size(sector_size(&tokens)?)
    .with_alias(alias(&tokens))
    .with_confirmation(true))
}

/// `resize`：分区与文件系统一起扩缩；SIZE、`--end` 与 `--grow-to-end` 三选一。
/// `--fs-only` 走文件系统形态：离线 `<TARGET>:N`，或挂载点在线 `<MOUNTPOINT> [BYTES]`。
pub(super) fn parse_resize(args: &[String]) -> Result<Request, UsageError> {
    let tokens = command_tokens(args, "resize")?;
    let fs_only = tokens.has("--fs-only");
    let no_fs = tokens.has("--no-fs");
    // 两者一起给出时用户意图自相矛盾：一个只动文件系统，一个又要求不动文件系统。
    // 收下旗标再静默丢弃其中一个会让命令行与实际行为不一致，按用法错误拒绝。
    if fs_only && no_fs {
        return Err(UsageError::new(
            "--fs-only and --no-fs are mutually exclusive",
        ));
    }
    if fs_only {
        return parse_resize_fs_only(&tokens);
    }
    let dry_run = tokens.has("--dry-run");
    confirm_gate(&tokens, "resize", dry_run)?;
    if tokens.positionals.is_empty() || tokens.positionals.len() > 2 {
        return Err(UsageError::new(
            "resize needs <TARGET>[:N] <SIZE>, or <TARGET>:N --end LBA / --grow-to-end",
        ));
    }
    let target = target_spec(&tokens.positionals[0])?;
    let partition = target.partition;
    let size = tokens
        .positionals
        .get(1)
        .map(|raw| parse_size_spec(raw))
        .transpose()?;
    let end = tokens
        .value("--end")
        .map(|raw| {
            raw.parse::<u64>()
                .map_err(|_| UsageError::new(format!("`{raw}` is not an LBA")))
        })
        .transpose()?;
    let grow_to_end = tokens.has("--grow-to-end");
    if end.is_some() && grow_to_end {
        return Err(UsageError::new(
            "--end and --grow-to-end are mutually exclusive",
        ));
    }
    if size.is_some() && (end.is_some() || grow_to_end) {
        return Err(UsageError::new(
            "give either a SIZE or --end/--grow-to-end, not both",
        ));
    }
    if size.is_none() && end.is_none() && !grow_to_end {
        return Err(UsageError::new(
            "resize needs a SIZE, --end or --grow-to-end",
        ));
    }
    if partition.is_none() && (end.is_some() || grow_to_end) {
        return Err(UsageError::new(
            "`resize` --end and --grow-to-end need :N (the partition to resize)",
        ));
    }
    let align = match alignment(&tokens)? {
        Alignment::Mib => Some(1u64 << 20),
        Alignment::Default | Alignment::None => None,
    };
    let lv = tokens.value("--lv").map(str::to_owned);
    let grow_lv = tokens.has("--grow-lv");
    if lv.is_some() && !grow_lv {
        return Err(UsageError::new(
            "`--lv` only applies together with `--grow-lv`",
        ));
    }
    let command = Command::Resize(ResizeRequest {
        partition,
        size,
        end,
        grow_to_end,
        align,
        allow_move: tokens.has("--allow-move"),
        chunk: chunk_bytes(&tokens)?,
        grow_lv,
        lv,
        no_fs: tokens.has("--no-fs"),
        fs_only: false,
        dry_run,
    });
    Ok(Request::new(target, command)
        .with_sector_size(sector_size(&tokens)?)
        .with_alias(alias(&tokens))
        .with_confirmation(tokens.has("--yes")))
}

/// `resize --fs-only`：只动文件系统。离线形态 `<TARGET>:N`（长满分区），或
/// 挂载点在线形态 `<MOUNTPOINT> [BYTES]`；两者都不接受分区几何旗标。
fn parse_resize_fs_only(tokens: &Tokens) -> Result<Request, UsageError> {
    confirm_gate(tokens, "resize", false)?;
    for &(flag, _) in FS_ONLY_REJECTED {
        if tokens.has(flag) {
            return Err(UsageError::new(format!(
                "`--fs-only` does not accept `{flag}`"
            )));
        }
    }
    if tokens.positionals.is_empty() || tokens.positionals.len() > 2 {
        return Err(UsageError::new(
            "resize --fs-only needs <TARGET>:N or <MOUNTPOINT> [BYTES]",
        ));
    }
    let target = target_spec(&tokens.positionals[0])?;
    let partition = target.partition;
    if partition.is_none() && tokens.has("--sector-size") {
        return Err(UsageError::new(
            "--sector-size only applies to image targets — a mountpoint form takes no sector size",
        ));
    }
    if partition.is_some() && tokens.positionals.len() > 1 {
        return Err(UsageError::new(
            "a size only applies to the mountpoint form — offline --fs-only grows the filesystem into its partition",
        ));
    }
    let bytes = tokens
        .positionals
        .get(1)
        .map(|raw| absolute_size(raw))
        .transpose()?;
    let command = Command::Resize(ResizeRequest {
        partition,
        size: bytes.map(SizeSpec::Absolute),
        end: None,
        grow_to_end: false,
        align: None,
        allow_move: false,
        chunk: None,
        grow_lv: false,
        lv: None,
        no_fs: tokens.has("--no-fs"),
        fs_only: true,
        dry_run: false,
    });
    Ok(Request::new(target, command)
        .with_sector_size(sector_size(tokens)?)
        .with_alias(alias(tokens))
        .with_confirmation(true))
}

/// `resize` 的 SIZE：绝对、`+N`/`-N`、`+N%`/`-N%` 与 `grow`。
fn parse_size_spec(raw: &str) -> Result<SizeSpec, UsageError> {
    if raw == "grow" {
        return Ok(SizeSpec::Grow);
    }
    if let Some(percent) = raw.strip_suffix('%') {
        let (grow, digits) = match percent.strip_prefix('+') {
            Some(rest) => (true, rest),
            None => match percent.strip_prefix('-') {
                Some(rest) => (false, rest),
                None => {
                    return Err(UsageError::new("a percentage SIZE needs a leading + or -"));
                }
            },
        };
        let (num, denom) = decimal(digits)
            .ok_or_else(|| UsageError::new(format!("`{raw}` is not a percentage")))?;
        return Ok(SizeSpec::Percent { grow, num, denom });
    }
    if let Some(rest) = raw.strip_prefix('+') {
        return Ok(SizeSpec::Delta {
            grow: true,
            bytes: absolute_size(rest)?,
        });
    }
    if let Some(rest) = raw.strip_prefix('-') {
        return Ok(SizeSpec::Delta {
            grow: false,
            bytes: absolute_size(rest)?,
        });
    }
    Ok(SizeSpec::Absolute(absolute_size(raw)?))
}

pub(super) fn parse_new(args: &[String]) -> Result<Request, UsageError> {
    let tokens = command_tokens(args, "new")?;
    confirm_gate(&tokens, "new", false)?;
    let target = one_target(&tokens, "new")?;
    if target.partition.is_some() {
        return Err(UsageError::new(
            "new takes a whole target — drop the :N suffix",
        ));
    }
    let table = match tokens.value("--table") {
        None | Some("gpt") => TableFormat::Gpt,
        Some("mbr") => TableFormat::Mbr,
        Some(other) => {
            return Err(UsageError::new(format!(
                "bad value `{other}` for --table (gpt|mbr)"
            )));
        }
    };
    let command = Command::New {
        table,
        overwrite: tokens.has("--overwrite-data"),
    };
    Ok(Request::new(target, command)
        .with_sector_size(sector_size(&tokens)?)
        .with_alias(alias(&tokens))
        .with_confirmation(true))
}

pub(super) fn parse_add(args: &[String]) -> Result<Request, UsageError> {
    let tokens = command_tokens(args, "add")?;
    let dry_run = tokens.has("--dry-run");
    confirm_gate(&tokens, "add", dry_run)?;
    if tokens.positionals.len() != 2 {
        return Err(UsageError::new("add needs <TARGET> <SIZE>"));
    }
    let target = target_spec(&tokens.positionals[0])?;
    if target.partition.is_some() {
        return Err(UsageError::new(
            "add writes the partition table — drop the :N suffix",
        ));
    }
    let size = absolute_size(&tokens.positionals[1])?;
    let align = match tokens.value("--align") {
        None => Alignment::Default,
        Some("mib") => Alignment::Mib,
        Some("none") => Alignment::None,
        Some(other) => {
            return Err(UsageError::new(format!(
                "bad value `{other}` for --align (mib|none)"
            )));
        }
    };
    let start = tokens.value("--start").map(parse_start).transpose()?;
    let part_number = tokens
        .value("--part-number")
        .map(parse_part_number)
        .transpose()?;
    let type_guid = tokens
        .value("--type-guid")
        .map(parse_type_selector)
        .transpose()?;
    let name = tokens.value("--name").map(str::to_owned);
    let command = Command::Add(crate::app::observe::AddRequest {
        size,
        start,
        align,
        part_number,
        name,
        type_guid,
        dry_run,
    });
    Ok(Request::new(target, command)
        .with_sector_size(sector_size(&tokens)?)
        .with_alias(alias(&tokens))
        .with_confirmation(tokens.has("--yes")))
}

pub(super) fn parse_delete(args: &[String]) -> Result<Request, UsageError> {
    let tokens = command_tokens(args, "delete")?;
    confirm_gate(&tokens, "delete", false)?;
    let target = one_target(&tokens, "delete")?;
    let Some(partition) = target.partition else {
        return Err(UsageError::new(
            "`delete` needs a partition: write <TARGET>:N",
        ));
    };
    Ok(Request::new(target, Command::Delete { partition })
        .with_sector_size(sector_size(&tokens)?)
        .with_alias(alias(&tokens))
        .with_confirmation(true))
}

pub(super) fn parse_set(args: &[String]) -> Result<Request, UsageError> {
    let tokens = command_tokens(args, "set")?;
    confirm_gate(&tokens, "set", false)?;
    if tokens.positionals.len() < 2 {
        return Err(UsageError::new(
            "set needs <TARGET>:N <PROPERTY> [VALUE] [on|off]",
        ));
    }
    let target = target_spec(&tokens.positionals[0])?;
    let Some(partition) = target.partition else {
        return Err(UsageError::new("`set` needs a partition: write <TARGET>:N"));
    };
    let Some(key) = SetKey::from_text(&tokens.positionals[1]) else {
        return Err(UsageError::new(format!(
            "unknown property `{}` for `set` — use name, label, uuid, flag or type",
            tokens.positionals[1]
        )));
    };
    let extras = &tokens.positionals[2..];
    let (value, state) = match key {
        SetKey::Name | SetKey::Label | SetKey::Type => {
            if extras.is_empty() {
                return Err(UsageError::new(format!(
                    "`set {}` needs a value",
                    key.as_str()
                )));
            }
            if extras.len() > 1 {
                return Err(UsageError::new(format!(
                    "`set {}` takes no state argument — only `set flag` does",
                    key.as_str()
                )));
            }
            (extras[0].clone(), String::new())
        }
        SetKey::Uuid => {
            if extras.len() > 1 {
                return Err(UsageError::new("`set uuid` takes at most one value"));
            }
            (extras.first().cloned().unwrap_or_default(), String::new())
        }
        SetKey::Flag => {
            if extras.len() != 2 {
                return Err(UsageError::new("`set flag` needs <NAME> <on|off>"));
            }
            (extras[0].clone(), extras[1].clone())
        }
    };
    let type_guid = tokens
        .value("--type-guid")
        .map(parse_type_selector)
        .transpose()?;
    if type_guid.is_some() && key != SetKey::Flag {
        return Err(UsageError::new(
            "`--type-guid` applies to `add` and `set flag`; use `set type` to change only the type",
        ));
    }
    if tokens.has("--random") && key != SetKey::Uuid {
        return Err(UsageError::new("`--random` only applies to `set uuid`"));
    }
    if key == SetKey::Uuid && tokens.has("--random") && !value.is_empty() {
        return Err(UsageError::new(
            "`set uuid` takes a value or --random, not both",
        ));
    }
    let command = Command::Set(SetRequest {
        partition,
        key,
        value,
        state,
        random: tokens.has("--random"),
        type_guid,
    });
    Ok(Request::new(target, command)
        .with_sector_size(sector_size(&tokens)?)
        .with_alias(alias(&tokens))
        .with_confirmation(true))
}

pub(super) fn parse_move(args: &[String]) -> Result<Request, UsageError> {
    let tokens = command_tokens(args, "move")?;
    confirm_gate(&tokens, "move", false)?;
    let target = one_target(&tokens, "move")?;
    let Some(partition) = target.partition else {
        return Err(UsageError::new(
            "`move` needs a partition: write <TARGET>:N",
        ));
    };
    let Some(raw) = tokens.value("--start") else {
        return Err(UsageError::new("`move` needs --start <LBA|end|align>"));
    };
    let command = Command::Move(MoveRequest {
        partition,
        start: parse_start(raw)?,
        align: alignment(&tokens)?,
        chunk: chunk_bytes(&tokens)?,
    });
    Ok(Request::new(target, command)
        .with_sector_size(sector_size(&tokens)?)
        .with_alias(alias(&tokens))
        .with_confirmation(true))
}

pub(super) fn parse_copy(args: &[String]) -> Result<Request, UsageError> {
    let tokens = command_tokens(args, "copy")?;
    confirm_gate(&tokens, "copy", false)?;
    let target = one_target(&tokens, "copy")?;
    let Some(partition) = target.partition else {
        return Err(UsageError::new(
            "`copy` needs a partition: write <TARGET>:N",
        ));
    };
    let Some(raw) = tokens.value("--start") else {
        return Err(UsageError::new("`copy` needs --start <LBA|end>"));
    };
    let command = Command::Copy(CopyRequest {
        partition,
        start: parse_start(raw)?,
        align: alignment(&tokens)?,
        chunk: chunk_bytes(&tokens)?,
        name: tokens.value("--name").map(str::to_owned),
        keep_partuuid: tokens.has("--keep-partuuid"),
    });
    Ok(Request::new(target, command)
        .with_sector_size(sector_size(&tokens)?)
        .with_alias(alias(&tokens))
        .with_confirmation(true))
}

/// `--align` 的取值；未给出时按不对齐。
fn alignment(tokens: &Tokens) -> Result<Alignment, UsageError> {
    match tokens.value("--align") {
        None => Ok(Alignment::Default),
        Some("mib") => Ok(Alignment::Mib),
        Some("none") => Ok(Alignment::None),
        Some(other) => Err(UsageError::new(format!(
            "bad value `{other}` for --align (mib|none)"
        ))),
    }
}

/// `--chunk` 以 MiB 计，取值 1..=64；返回字节数。
fn chunk_bytes(tokens: &Tokens) -> Result<Option<u64>, UsageError> {
    let Some(raw) = tokens.value("--chunk") else {
        return Ok(None);
    };
    let mib: u64 = raw
        .parse()
        .map_err(|_| UsageError::new(format!("`{raw}` is not a chunk size in MiB")))?;
    if !(1..=64).contains(&mib) {
        return Err(UsageError::new("--chunk must be in 1..=64 MiB"));
    }
    Ok(Some(mib << 20))
}

fn parse_start(raw: &str) -> Result<StartSpec, UsageError> {
    match raw {
        "end" => Ok(StartSpec::End),
        "align" => Ok(StartSpec::Align),
        _ => raw
            .parse::<u64>()
            .map(StartSpec::Lba)
            .map_err(|_| UsageError::new(format!("`{raw}` is not an LBA or end|align"))),
    }
}

fn parse_part_number(raw: &str) -> Result<u32, UsageError> {
    let number: u32 = raw
        .parse()
        .map_err(|_| UsageError::new(format!("`{raw}` is not a partition number")))?;
    if number == 0 {
        return Err(UsageError::new("partition numbers start at 1"));
    }
    Ok(number)
}

fn parse_type_selector(raw: &str) -> Result<TypeSelector, UsageError> {
    if let Some(byte) = raw
        .strip_prefix("0x")
        .or_else(|| raw.strip_prefix("0X"))
        .filter(|digits| !digits.is_empty() && digits.len() <= 2)
        .and_then(|digits| u8::from_str_radix(digits, 16).ok())
    {
        return Ok(TypeSelector::Mbr(byte));
    }
    Guid::parse(raw)
        .map(TypeSelector::Guid)
        .ok_or_else(|| UsageError::new(format!("`{raw}` is not a GUID or 0xNN type byte")))
}

/// `add` 只接受绝对字节数；相对写法（+32M、-32M、32%）没有可参照的前值。
fn absolute_size(raw: &str) -> Result<u64, UsageError> {
    if raw.starts_with('+') || raw.starts_with('-') || raw.ends_with('%') {
        return Err(UsageError::new(
            "add needs an absolute SIZE (e.g. 512M) — relative forms are not accepted",
        ));
    }
    let (value, unit) = match raw.as_bytes().last() {
        Some(b'k' | b'K') => (&raw[..raw.len() - 1], 1u64 << 10),
        Some(b'm' | b'M') => (&raw[..raw.len() - 1], 1u64 << 20),
        Some(b'g' | b'G') => (&raw[..raw.len() - 1], 1u64 << 30),
        Some(b't' | b'T') => (&raw[..raw.len() - 1], 1u64 << 40),
        _ => (raw, 1),
    };
    let Some(bytes) = decimal(value).and_then(|(num, denom)| {
        (num as u128)
            .checked_mul(unit as u128)?
            .checked_div(denom as u128)
            .filter(|bytes| *bytes <= u64::MAX as u128)
            .map(|bytes| bytes as u64)
    }) else {
        return Err(UsageError::new(format!("`{raw}` is not a size")));
    };
    Ok(bytes)
}

fn decimal(text: &str) -> Option<(u64, u64)> {
    if text.is_empty() || text.ends_with('.') {
        return None;
    }
    let (int_part, frac_part) = text.split_once('.').unwrap_or((text, ""));
    if (int_part.is_empty() && frac_part.is_empty())
        || !int_part.bytes().all(|byte| byte.is_ascii_digit())
        || !frac_part.bytes().all(|byte| byte.is_ascii_digit())
        || frac_part.len() > 18
    {
        return None;
    }
    let denom = 10u64.checked_pow(frac_part.len() as u32)?;
    let int: u64 = if int_part.is_empty() {
        0
    } else {
        int_part.parse().ok()?
    };
    let frac: u64 = if frac_part.is_empty() {
        0
    } else {
        frac_part.parse().ok()?
    };
    let num = (u128::from(int))
        .checked_mul(u128::from(denom))?
        .checked_add(u128::from(frac))
        .filter(|num| *num <= u128::from(u64::MAX))?;
    Some((num as u64, denom))
}

fn one_target(tokens: &Tokens, command: &str) -> Result<TargetSpec, UsageError> {
    if tokens.positionals.len() != 1 {
        return Err(UsageError::new(format!(
            "{command} needs exactly one target"
        )));
    }
    target_spec(&tokens.positionals[0])
}

fn optional_target(tokens: &Tokens) -> Result<Option<TargetSpec>, UsageError> {
    match tokens.positionals.len() {
        0 => Ok(None),
        1 => Ok(Some(target_spec(&tokens.positionals[0])?)),
        _ => Err(UsageError::new("too many targets")),
    }
}

fn target_spec(raw: &str) -> Result<TargetSpec, UsageError> {
    // 盘符冒号属于路径；只有其后的另一个冒号才可能是分区选择器。
    // 因此 `C:1`、`C:last` 是驱动器相对路径；要选择名为 `C` 的镜像分区，
    // 使用 `./C:1`。
    if has_windows_drive_prefix(raw) && !raw.get(2..).is_some_and(|rest| rest.contains(':')) {
        return Ok(TargetSpec::new(raw, None));
    }
    let Some((path, suffix)) = raw.rsplit_once(':') else {
        return Ok(TargetSpec::new(raw, None));
    };
    let numeric = !suffix.is_empty() && suffix.bytes().all(|byte| byte.is_ascii_digit());
    if (suffix == "last" || numeric) && path.is_empty() {
        return Err(UsageError::new("target path is empty"));
    }
    if suffix == "last" {
        return Ok(TargetSpec::new(path, Some(PartitionSelector::Last)));
    }
    if numeric {
        let number = match suffix.parse::<u32>() {
            Ok(0) => return Err(UsageError::new("partition numbers start at 1")),
            Ok(number) => number,
            Err(_) => {
                return Err(UsageError::new(format!(
                    "partition number `{suffix}` is too large"
                )));
            }
        };
        return Ok(TargetSpec::new(
            path,
            Some(PartitionSelector::Number(number)),
        ));
    }
    Ok(TargetSpec::new(raw, None))
}

/// Windows 盘符后的第一个冒号属于路径，包括 `C:disk.img` 这类驱动器相对路径。
/// 该判断不依赖编译目标，保证非 Windows 交叉构建采用同一套语法。
fn has_windows_drive_prefix(raw: &str) -> bool {
    let bytes = raw.as_bytes();
    bytes.first().is_some_and(u8::is_ascii_alphabetic) && bytes.get(1) == Some(&b':')
}

fn record_token(raw: &str) -> Result<String, UsageError> {
    if raw.len() == 32 && raw.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        Ok(raw.to_ascii_lowercase())
    } else {
        Err(UsageError::new(
            "record id must be 32 hexadecimal characters",
        ))
    }
}

/// `--sector-size` 的允许集合就是几何层接受的那一组：这里不另立一份清单，
/// 否则解析会收下几何层随后拒绝的值。
fn sector_size(tokens: &Tokens) -> Result<Option<u64>, UsageError> {
    let Some(raw) = tokens.value("--sector-size") else {
        return Ok(None);
    };
    let size: u64 = raw
        .parse()
        .map_err(|_| UsageError::new(format!("`{raw}` is not a sector size")))?;
    match SectorSize::new(size) {
        Ok(sector) => Ok(Some(sector.bytes())),
        Err(_) => {
            let allowed: Vec<String> = SectorSize::ALLOWED
                .iter()
                .map(|bytes| bytes.to_string())
                .collect();
            Err(UsageError::new(format!(
                "`{raw}` is not a sector size — use one of {}",
                allowed.join(", ")
            )))
        }
    }
}

fn alias(tokens: &Tokens) -> Option<String> {
    tokens.value("--alias").map(str::to_owned)
}

/// 一次扫描得到的原始参数。
struct Tokens {
    positionals: Vec<String>,
    options: Vec<(String, String)>,
}

impl Tokens {
    fn scan(
        args: &[String],
        command: &str,
        value_flags: &[&str],
        bool_flags: &[&str],
        hyphen_slots: &[usize],
    ) -> Result<Self, UsageError> {
        let mut positionals = Vec::new();
        let mut options: Vec<(String, String)> = Vec::new();
        let mut index = 0;
        let mut literal_only = false;
        while index < args.len() {
            let argument = &args[index];
            if literal_only {
                positionals.push(argument.clone());
                index += 1;
                continue;
            }
            if argument == "--" {
                literal_only = true;
                index += 1;
                continue;
            }
            if let Some(flag) = argument.strip_prefix("--") {
                let (name, inline) = match flag.split_once('=') {
                    Some((name, value)) => (format!("--{name}"), Some(value.to_owned())),
                    None => (argument.clone(), None),
                };
                if bool_flags.contains(&name.as_str()) {
                    if inline.is_some() {
                        return Err(UsageError::new(format!("{name} takes no value")));
                    }
                    push_option(&mut options, name, String::new())?;
                } else if value_flags.contains(&name.as_str()) {
                    let value = match inline {
                        Some(value) => value,
                        None => {
                            index += 1;
                            let value = args
                                .get(index)
                                .cloned()
                                .ok_or_else(|| UsageError::new(format!("{name} needs a value")))?;
                            // 值旗标的取值不得是另一个旗标：`--name --align=none` 是
                            // 漏写取值，不是把 `--align=none` 当成名字。需要以 `-`
                            // 开头的值时用 `--name=--value` 的内联形式。
                            if value.starts_with('-') && value != "-" {
                                return Err(UsageError::new(format!("{name} needs a value")));
                            }
                            value
                        }
                    };
                    if value.is_empty() && !option_allows_empty(command, &name) {
                        return Err(UsageError::new(format!(
                            "{name} requires a non-empty value"
                        )));
                    }
                    push_option(&mut options, name, value)?;
                } else {
                    return Err(UsageError::new(format!("unknown option `{name}`")));
                }
                index += 1;
                continue;
            }
            // 单横线记号只在 SIZE 槽位或 `--` 之后才是值；其余位置是旗标笔误，
            // 必须在打开目标之前以用法错误拒绝。
            if argument.starts_with('-')
                && argument != "-"
                && !hyphen_slots.contains(&positionals.len())
            {
                return Err(UsageError::new(format!("unknown flag `{argument}`")));
            }
            positionals.push(argument.clone());
            index += 1;
        }
        Ok(Self {
            positionals,
            options,
        })
    }

    fn has(&self, name: &str) -> bool {
        self.options.iter().any(|(option, _)| option == name)
    }

    fn value(&self, name: &str) -> Option<&str> {
        self.options
            .iter()
            .find(|(option, _)| option == name)
            .map(|(_, value)| value.as_str())
    }
}

/// 空卷标表示无卷标；`add --name ""` 建立无名条目，`copy --name ""` 清除源名称。
/// 其他取值选项没有已声明的空值语义。
fn option_allows_empty(command: &str, name: &str) -> bool {
    matches!(
        (command, name),
        ("mkfs", "--label") | ("add" | "copy", "--name")
    )
}

fn push_option(
    options: &mut Vec<(String, String)>,
    name: String,
    value: String,
) -> Result<(), UsageError> {
    if options.iter().any(|(existing, _)| *existing == name) {
        return Err(UsageError::new(format!("{name} given more than once")));
    }
    options.push((name, value));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 每个声明的入口都要有一条最小 argv：解析成功，且产出的枚举变体对回同一条声明。
    #[test]
    fn every_declared_entry_routes_to_its_own_parser() {
        use std::collections::BTreeSet;

        let samples: &[(&[&str], &str)] = &[
            (&["layout", "disk.img"], "layout"),
            (&["records", "list", "disk.img"], "records list"),
            (
                &[
                    "records",
                    "verify",
                    "disk.img",
                    "AABBCCDDEEFF00112233445566778899",
                ],
                "records verify",
            ),
            (&["records", "show", "disk.img"], "records show"),
            (
                &["resize", "disk.img:1", "--grow-to-end", "--yes"],
                "resize",
            ),
            (&["move", "disk.img:2", "--start", "5000", "--yes"], "move"),
            (&["copy", "disk.img:1", "--start", "5000", "--yes"], "copy"),
            (&["delete", "disk.img:1", "--yes"], "delete"),
            (&["set", "disk.img:1", "label", "x", "--yes"], "set"),
            (&["check", "disk.img:2"], "check"),
            (&["mkfs", "disk.img:1", "ext4", "--yes"], "mkfs"),
            (&["undo", "disk.img", "--yes"], "undo"),
            (&["replay", "disk.img", "--yes"], "replay"),
            (&["release", "disk.img", "--yes"], "release"),
            (&["new", "disk.img", "--yes"], "new"),
            (
                &[
                    "add",
                    "disk.img",
                    "1M",
                    "--type-guid",
                    "0FC63DAF-8483-4772-8E79-3D69D8477DE4",
                    "--yes",
                ],
                "add",
            ),
        ];
        let covered: BTreeSet<&str> = samples.iter().map(|(_, entry)| *entry).collect();
        let declared: BTreeSet<&str> = declare::declared_entries().collect();
        assert_eq!(covered, declared, "每个声明入口都要有一条样本");
        for (words, entry) in samples {
            let request = parse_words(words)
                .unwrap_or_else(|error| panic!("{entry} 的最小 argv 应解析成功：{error:?}"));
            assert_eq!(
                request.command().entry_name(),
                *entry,
                "{words:?} 走到了别的解析器"
            );
        }
    }

    fn parse_words(words: &[&str]) -> Result<Request, UsageError> {
        let args: Vec<String> = words.iter().map(|word| (*word).to_owned()).collect();
        parse(&args)
    }

    /// 只有声明过的 SIZE 槽位按值收下 `-1G`；其余位置上的单横线记号仍是旗标笔误。
    #[test]
    fn a_declared_size_slot_keeps_a_negative_sign() {
        let request =
            parse_words(&["resize", "disk.img:1", "-1G", "--yes"]).expect("shrink parses");
        let crate::app::observe::Command::Resize(resize) = request.command() else {
            panic!("resize 走到了别的命令");
        };
        assert_eq!(
            resize.size,
            Some(SizeSpec::Delta {
                grow: false,
                bytes: 1 << 30,
            })
        );
        let error = parse_words(&["layout", "-x"]).expect_err("a stray hyphen is a flag typo");
        assert_eq!(error.message, "unknown flag `-x`");
    }

    #[test]
    fn fs_only_rejects_every_geometry_flag() {
        // 拒绝循环里的每个旗标都要真的被拒绝，否则 `--fs-only` 会带着几何参数
        // 静默走文件系统分支。
        // 拒绝循环与解析器共用同一份旗标表：新增旗标只改表，测试不会漏抄。
        for &(flag, value) in FS_ONLY_REJECTED {
            let mut words = vec!["resize", "disk.img:1", "--fs-only", "--yes", flag];
            if let Some(value) = value {
                words.push(value);
            }
            let error = parse_words(&words)
                .err()
                .unwrap_or_else(|| panic!("`{flag}` 应被 `--fs-only` 拒绝"));
            assert!(
                error.message.contains(flag),
                "`{flag}` 的拒绝文案应点名该旗标：{}",
                error.message
            );
        }
    }

    #[test]
    fn fs_only_and_no_fs_are_mutually_exclusive() {
        // 两个旗标一个要求只动文件系统、一个要求不动文件系统：必须拒绝，
        // 不能收下 `--no-fs` 后在 fs-only 分支里静默丢掉用户意图。
        let error = parse_words(&["resize", "disk.img:1", "--fs-only", "--no-fs", "--yes"])
            .expect_err("互斥旗标必须拒绝");
        assert!(error.message.contains("--fs-only"), "{}", error.message);
        assert!(error.message.contains("--no-fs"), "{}", error.message);
    }

    #[test]
    fn layout_accepts_whole_target_and_sector_size() {
        let request = parse_words(&["layout", "disk.img", "--sector-size", "4096"]).expect("合法");
        assert_eq!(request.sector_size(), Some(4096));
        assert!(matches!(request.command(), Command::Layout { json: false }));
        assert!(request.partition_selector().is_none());
    }

    #[test]
    fn check_json_uses_the_existing_structured_output_option() {
        let request = parse_words(&["check", "disk.img:1", "--json"]).expect("合法");
        assert!(matches!(
            request.command(),
            Command::Check { json: true, .. }
        ));
    }

    #[test]
    fn layout_json_selects_the_structured_detail() {
        let request = parse_words(&["layout", "disk.img", "--json"]).expect("合法");
        assert!(matches!(request.command(), Command::Layout { json: true }));
    }

    #[test]
    fn layout_rejects_a_selector() {
        assert!(parse_words(&["layout", "disk.img:1"]).is_err());
    }

    #[test]
    fn sector_size_must_be_a_large_power_of_two() {
        for bad in ["0", "123", "256"] {
            assert!(parse_words(&["layout", "disk.img", "--sector-size", bad]).is_err());
        }
        for good in ["512", "1024", "4096"] {
            assert!(parse_words(&["layout", "disk.img", "--sector-size", good]).is_ok());
        }
    }

    #[test]
    fn sector_size_accepts_exactly_the_geometry_set() {
        // 允许集合只由几何层给出：几何层拒绝的值，解析也必须拒绝；否则同一个
        // `--sector-size` 会在解析通过、打开时按"不支持的扇区尺寸"退 6。
        for bytes in SectorSize::ALLOWED {
            let word = bytes.to_string();
            assert!(
                parse_words(&["layout", "disk.img", "--sector-size", &word]).is_ok(),
                "{bytes} 在几何允许集合内，解析不应拒绝"
            );
        }
        for bad in ["520", "131072", "65535"] {
            assert!(
                parse_words(&["layout", "disk.img", "--sector-size", bad]).is_err(),
                "{bad} 不在几何允许集合内，解析必须拒绝"
            );
        }
    }

    #[test]
    fn resize_forms_without_their_required_argument_are_usage_errors() {
        // 扩容的三种形态各有必需参数：SIZE、`--end LBA`、`--grow-to-end` 加 `:N`。
        for words in [
            &["resize", "disk.img:1", "--yes"][..],
            &["resize", "disk.img", "--yes"][..],
            &["resize", "disk.img", "1G", "--grow-to-end", "--yes"][..],
            &["resize", "disk.img", "--grow-to-end", "--yes"][..],
            &["resize", "disk.img", "--end", "4096", "--yes"][..],
            &["resize", "--fs-only", "--yes"][..],
            &["resize", "disk.img:1", "1G", "--fs-only", "--yes"][..],
        ] {
            assert!(
                parse_words(words).is_err(),
                "缺必需参数的形态必须拒绝：{words:?}"
            );
        }
        // `--end` 与 `--grow-to-end` 缺少取值也是用法错误。
        let error = parse_words(&["resize", "disk.img:1", "--end"]).expect_err("缺值必须拒绝");
        assert!(error.message.contains("needs a value"), "{error:?}");
        // 完整形态通过。
        assert!(parse_words(&["resize", "disk.img:1", "--grow-to-end", "--yes"]).is_ok());
    }

    #[test]
    fn the_option_whitelist_comes_from_the_declared_surface() {
        // 每个命令收下的选项集合必须恰好等于命令面声明的并集：解析器直接使用
        // 这份声明，多收或少收一条都会让这条红。
        for command in declare::COMMANDS {
            let declared = command.options();
            for option in &declared {
                let mut args = vec![(*option).to_owned()];
                if declare::arity(option) == Some(Arity::Value) {
                    args.push("0".to_owned());
                }
                assert!(
                    command_tokens(&args, command.name).is_ok(),
                    "{} 声明了 {option}，解析却不收",
                    command.name
                );
            }
            for option in declare::OPTIONS.iter().map(|(name, _)| *name) {
                if declared.contains(&option) {
                    continue;
                }
                let mut args = vec![option.to_owned()];
                if declare::arity(option) == Some(Arity::Value) {
                    args.push("0".to_owned());
                }
                assert!(
                    command_tokens(&args, command.name).is_err(),
                    "{} 没声明 {option}，解析却收下了",
                    command.name
                );
            }
        }
    }

    #[test]
    fn fractional_sizes_convert_to_exact_bytes_without_truncating() {
        // 9.5G = 9.5 × 2^30 字节（K/M/G/T 为二进制单位，即 2 的幂），不截断成 9G。
        assert_eq!(absolute_size("9.5G").unwrap(), 9 * (1 << 30) + (1 << 29));
        assert_eq!(absolute_size("512M").unwrap(), 512 * (1 << 20));
        assert_eq!(absolute_size("1024").unwrap(), 1024);
        // 小数最多 18 位，按整数分子/分母精确换算；不足一字节的余额向下取整。
        assert_eq!(absolute_size("1.000000000000000001G").unwrap(), 1 << 30);
        assert!(absolute_size("1.0000000000000000001G").is_err());
        // add 的绝对尺寸不接受相对写法。
        for bad in ["+32M", "-32M", "32%", "abc", "1.2.3G"] {
            assert!(absolute_size(bad).is_err(), "{bad} 不应被接受");
        }
    }

    #[test]
    fn target_suffix_accepts_selectors_and_windows_drive_paths() {
        let request = parse_words(&["check", "disk.img:last"]).expect("last 选择器");
        assert_eq!(request.partition_selector(), Some(PartitionSelector::Last));
        let request = parse_words(&["check", "disk.img:2"]).expect("数字选择器");
        assert_eq!(
            request.partition_selector(),
            Some(PartitionSelector::Number(2))
        );

        let request =
            parse_words(&["layout", "disk.img:xyz"]).expect("未知非数字后缀是完整字面路径");
        assert_eq!(request.target(), Some(Path::new("disk.img:xyz")));
        assert_eq!(request.partition_selector(), None);
        let request = parse_words(&["layout", ":xyz"]).expect("空前缀未知后缀仍是字面路径");
        assert_eq!(request.target(), Some(Path::new(":xyz")));
        assert_eq!(request.partition_selector(), None);
        let request =
            parse_words(&["layout", "disk.img:999999x"]).expect("数字前缀加未知字母仍是字面路径");
        assert_eq!(request.target(), Some(Path::new("disk.img:999999x")));
        assert_eq!(request.partition_selector(), None);
        let request = parse_words(&["layout", "disk.img:+1"]).expect("+1 不是 ASCII 十进制选择器");
        assert_eq!(request.target(), Some(Path::new("disk.img:+1")));
        assert_eq!(request.partition_selector(), None);
        let request = parse_words(&["layout", ""]).expect("整个空 TARGET 留给观察层拒绝");
        assert_eq!(request.target(), Some(Path::new("")));
        assert!(parse_words(&["layout", "disk.img:0"]).is_err());
        assert!(parse_words(&["layout", "disk.img:4294967296"]).is_err());
        assert!(parse_words(&["layout", ":0"]).is_err());
        assert!(parse_words(&["layout", ":4294967296"]).is_err());
        assert!(parse_words(&["layout", ":last"]).is_err());
        assert!(parse_words(&["layout", "disk.img:last"]).is_err());

        for raw in [
            r"C:\disk.img",
            "C:/disk.img",
            "C:disk.img",
            "C:1",
            "C:last",
            "C:0",
        ] {
            let request = parse_words(&["layout", raw]).expect("Windows 盘符不是选择器");
            assert_eq!(request.target(), Some(Path::new(raw)));
            assert_eq!(request.partition_selector(), None);
        }
        for raw in [r"C:\disk.img:2", "C:disk.img:last"] {
            let request = parse_words(&["check", raw]).expect("盘符路径后的选择器仍可识别");
            assert!(request.target_spec().is_some_and(|target| {
                target.partition
                    == Some(if raw.ends_with(":last") {
                        PartitionSelector::Last
                    } else {
                        PartitionSelector::Number(2)
                    })
            }));
        }
        let request = parse_words(&["check", "./C:1"]).expect("非盘符路径仍可选择分区");
        assert_eq!(
            request.partition_selector(),
            Some(PartitionSelector::Number(1))
        );
    }

    #[cfg(unix)]
    #[test]
    fn an_existing_colon_filename_stays_a_literal_target() {
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("时钟晚于纪元")
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "diskedit-colon-target:{}-{unique}.img",
            std::process::id()
        ));
        std::fs::write(&path, []).expect("创建含冒号的真实文件名");
        struct RemoveOnDrop(PathBuf);
        impl Drop for RemoveOnDrop {
            fn drop(&mut self) {
                drop(std::fs::remove_file(&self.0));
            }
        }
        let _cleanup = RemoveOnDrop(path.clone());
        let raw = path.to_str().expect("临时路径为 UTF-8");
        let request = parse_words(&["layout", raw]).expect("真实存在的冒号文件名应保留");
        assert_eq!(request.target(), Some(path.as_path()));
        assert_eq!(request.partition_selector(), None);
    }

    #[cfg(unix)]
    #[test]
    fn existing_colon_files_do_not_shadow_valid_partition_selectors() {
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("时钟晚于纪元")
            .as_nanos();
        let directory = std::env::temp_dir().join(format!(
            "diskedit-selector-priority-{}-{unique}",
            std::process::id()
        ));
        std::fs::create_dir_all(&directory).expect("创建临时目录");
        struct RemoveDir(PathBuf);
        impl Drop for RemoveDir {
            fn drop(&mut self) {
                drop(std::fs::remove_dir_all(&self.0));
            }
        }
        let _cleanup = RemoveDir(directory.clone());
        let base = directory.join("base.img");
        let numeric = directory.join("base.img:1");
        let last = directory.join("base.img:last");
        std::fs::write(&base, b"base").expect("创建基础路径");
        std::fs::write(&numeric, b"numeric colon file").expect("创建数字冒号文件");
        std::fs::write(&last, b"last colon file").expect("创建 last 冒号文件");

        let base_raw = base.to_str().expect("临时路径为 UTF-8");
        let numeric_raw = format!("{base_raw}:1");
        let request = parse_words(&["check", &numeric_raw]).expect("数字后缀是选择器");
        assert_eq!(request.target(), Some(base.as_path()));
        assert_eq!(
            request.partition_selector(),
            Some(PartitionSelector::Number(1))
        );
        let last_raw = format!("{base_raw}:last");
        let request = parse_words(&["check", &last_raw]).expect("last 后缀是选择器");
        assert_eq!(request.target(), Some(base.as_path()));
        assert_eq!(request.partition_selector(), Some(PartitionSelector::Last));

        // 解析层直接拒绝禁止选择器的写命令，不会进入打开或创建冒号文件的执行路径。
        for argv in [
            vec!["new", numeric_raw.as_str(), "--yes"],
            vec!["add", numeric_raw.as_str(), "1M", "--yes"],
        ] {
            let error = parse_words(&argv).expect_err("整盘写命令不得接受分区选择器");
            assert!(
                error.message.contains("drop the :N suffix"),
                "{argv:?}: {}",
                error.message
            );
        }
        assert_eq!(
            std::fs::read(&numeric).expect("冒号文件仍在"),
            b"numeric colon file"
        );
        assert_eq!(
            std::fs::read(&last).expect("last 冒号文件仍在"),
            b"last colon file"
        );
    }

    #[cfg(unix)]
    #[test]
    fn an_unknown_colon_suffix_is_literal_when_both_paths_exist() {
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("时钟晚于纪元")
            .as_nanos();
        let directory = std::env::temp_dir().join(format!(
            "diskedit-colon-ambiguity-{}-{unique}",
            std::process::id()
        ));
        std::fs::create_dir_all(&directory).expect("创建临时目录");
        struct RemoveDir(PathBuf);
        impl Drop for RemoveDir {
            fn drop(&mut self) {
                drop(std::fs::remove_dir_all(&self.0));
            }
        }
        let _cleanup = RemoveDir(directory.clone());
        let base = directory.join("base.img");
        let colon = directory.join("base.img:unknown");
        std::fs::write(&base, []).expect("创建去后缀路径");
        std::fs::write(&colon, []).expect("创建完整冒号路径");
        let raw = colon.to_str().expect("临时路径为 UTF-8");
        let request = parse_words(&["layout", raw]).expect("未知后缀不产生歧义");
        assert_eq!(request.target(), Some(colon.as_path()));
        assert_eq!(request.partition_selector(), None);
    }

    #[test]
    fn empty_option_values_use_the_declared_whitelist() {
        for argv in [
            &["layout", "disk.img", "--sector-size="][..],
            &["layout", "disk.img", "--sector-size", ""][..],
        ] {
            let error = parse_words(argv).expect_err("普通选项的空值必须拒绝");
            assert!(
                error
                    .message
                    .contains("--sector-size requires a non-empty value"),
                "{}",
                error.message
            );
        }

        let request = parse_words(&["mkfs", "disk.img:1", "ext4", "--label=", "--yes"])
            .expect("空文件系统标签是合法语义");
        assert!(matches!(
            request.command(),
            Command::Mkfs { label: Some(label), .. } if label.is_empty()
        ));
        assert!(
            parse_words(&[
                "add",
                "disk.img",
                "1M",
                "--type-guid",
                "0FC63DAF-8483-4772-8E79-3D69D8477DE4",
                "--name=",
                "--yes",
            ])
            .is_ok()
        );
        assert!(
            parse_words(&[
                "copy",
                "disk.img:1",
                "--start",
                "5000",
                "--name",
                "",
                "--yes",
            ])
            .is_ok()
        );
    }

    #[test]
    fn records_verify_requires_a_hex_id() {
        assert!(parse_words(&["records", "verify", "disk.img", "zz"]).is_err());
        let request = parse_words(&[
            "records",
            "verify",
            "disk.img",
            "AABBCCDDEEFF00112233445566778899",
        ])
        .expect("合法");
        assert!(matches!(
            request.command(),
            Command::RecordsVerify { token } if token == "aabbccddeeff00112233445566778899"
        ));
    }

    #[test]
    fn unknown_options_and_duplicates_are_usage_errors() {
        assert!(parse_words(&["layout", "disk.img", "--bogus"]).is_err());
        assert!(
            parse_words(&[
                "layout",
                "disk.img",
                "--sector-size",
                "512",
                "--sector-size",
                "4096"
            ])
            .is_err()
        );
    }

    #[test]
    fn check_needs_a_partition() {
        assert!(parse_words(&["check", "disk.img"]).is_err());
        assert!(parse_words(&["check", "disk.img:2"]).is_ok());
    }

    #[test]
    fn move_needs_a_partition_a_start_and_yes() {
        assert!(parse_words(&["move", "disk.img:1", "--start", "5000"]).is_err());
        assert!(parse_words(&["move", "disk.img", "--start", "5000", "--yes"]).is_err());
        assert!(parse_words(&["move", "disk.img:1", "--yes"]).is_err());
        let request =
            parse_words(&["move", "disk.img:2", "--start", "5000", "--yes"]).expect("合法");
        assert!(matches!(
            request.command(),
            Command::Move(m) if m.start == StartSpec::Lba(5000)
        ));
    }

    #[test]
    fn chunk_is_mebibytes_in_range() {
        for bad in ["0", "65", "x"] {
            assert!(
                parse_words(&[
                    "move",
                    "disk.img:1",
                    "--start",
                    "5000",
                    "--chunk",
                    bad,
                    "--yes"
                ])
                .is_err()
            );
        }
        let request = parse_words(&[
            "move",
            "disk.img:1",
            "--start",
            "5000",
            "--chunk",
            "8",
            "--yes",
        ])
        .expect("合法");
        assert!(matches!(request.command(), Command::Move(m) if m.chunk == Some(8 << 20)));
    }

    #[test]
    fn set_value_properties_take_exactly_one_value_argument() {
        for (key, value) in [("name", "x"), ("label", "x"), ("type", "0x83")] {
            let request = parse_words(&["set", "disk.img:1", key, value, "--yes"])
                .unwrap_or_else(|error| panic!("`set {key}` 的单值形式应通过：{error:?}"));
            assert_eq!(request.command().entry_name(), "set");

            for extra in ["off", ""] {
                let error = parse_words(&["set", "disk.img:1", key, value, extra, "--yes"])
                    .expect_err("状态位置参数必须按用法错误拒绝");
                assert!(
                    error.message.contains("takes no state argument"),
                    "`set {key}` 的拒绝文案应点名多余状态参数：{}",
                    error.message
                );
            }
            let error = parse_words(&["set", "disk.img:1", key, "--yes"])
                .expect_err("缺少取值必须按用法错误拒绝");
            assert!(
                error.message.contains("needs a value"),
                "`set {key}` 缺值文案应保持：{}",
                error.message
            );
        }

        assert!(
            parse_words(&["set", "disk.img:1", "flag", "hidden", "on", "--yes"]).is_ok(),
            "`set flag` 仍需恰好两段状态参数"
        );
        for words in [
            &["set", "disk.img:1", "flag", "hidden", "--yes"][..],
            &["set", "disk.img:1", "flag", "hidden", "on", "off", "--yes"][..],
        ] {
            assert!(
                parse_words(words).is_err(),
                "`set flag` 的状态参数数量不对必须拒绝：{words:?}"
            );
        }
    }

    #[test]
    fn copy_parses_name_and_keep_partuuid() {
        let request = parse_words(&[
            "copy",
            "disk.img:1",
            "--start",
            "5000",
            "--name",
            "clone",
            "--keep-partuuid",
            "--yes",
        ])
        .expect("合法");
        match request.command() {
            Command::Copy(copy) => {
                assert_eq!(copy.name.as_deref(), Some("clone"));
                assert!(copy.keep_partuuid);
            }
            Command::Layout { .. }
            | Command::RecordsList { .. }
            | Command::RecordsVerify { .. }
            | Command::RecordsShow
            | Command::Resize(_)
            | Command::Move(_)
            | Command::Delete { .. }
            | Command::Set(_)
            | Command::Check { .. }
            | Command::Mkfs { .. }
            | Command::Undo
            | Command::Replay
            | Command::Release { .. }
            | Command::New { .. }
            | Command::Add(_) => panic!("expected copy"),
        }
    }
}
