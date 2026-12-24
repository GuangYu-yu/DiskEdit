//! 命令面声明：16 个入口、各自的调用形态、选项白名单、取值域与约束。
//!
//! 帮助、用法校验、命令面 JSON 与生成的参考文档都读这同一张表；
//! 声明与实现不一致时，守卫用例会直接失败。声明只写数据，不含任何目标事实。

use crate::app::observe::Request;

use super::parse::{
    UsageError, parse_add, parse_check, parse_copy, parse_delete, parse_layout, parse_mkfs,
    parse_move, parse_new, parse_records, parse_release, parse_replay, parse_resize, parse_set,
    parse_undo,
};

/// 命令在顶层帮助里的分组。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Group {
    Everyday,
    LowLevel,
}

/// 命令对目标的影响：会不会产生持久状态。
///
/// 确认、平台能力和生成的命令参考都读同一个字段，不另设"哪些命令会写"的
/// 清单。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Effect {
    /// 不产生持久状态：既不写目标字节，也不建、改、删恢复记录。
    ReadOnly,
    /// 会写目标字节或恢复记录；执行前必须由用户确认。
    Write,
}

impl Effect {
    pub fn is_write(self) -> bool {
        matches!(self, Self::Write)
    }

    /// 写入前必须拿到 `--yes`；`--dry-run` 形态由解析器按形态放宽。
    pub fn needs_confirmation(self) -> bool {
        self.is_write()
    }

    /// 导出到命令面 JSON 的稳定文本。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ReadOnly => "read-only",
            Self::Write => "write",
        }
    }
}

/// 一个形态的确认要求。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Confirmation {
    /// 只读命令，无确认要求，也不必写 `--yes`。
    None,
    /// 执行前必须给出 `--yes`。
    Required,
    /// 执行前必须给出 `--yes`；带 `--dry-run` 的预览不需要确认。
    WaivedByDryRun,
}

impl Confirmation {
    pub fn describe(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Required => "required (`--yes`)",
            Self::WaivedByDryRun => "required (`--yes`); `--dry-run` needs no confirmation",
        }
    }
}

/// 一个形态对目标后缀的要求。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TargetSuffix {
    /// 带不带 `:N` 都可以。
    Any,
    /// 必须不带 `:N`。
    Whole,
    /// 必须带 `:N`（或 `:last`）。
    Partition,
}

/// 形态判定项：某个旗标出现、某个位置参数等于字面量，或目标后缀形态。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Selector {
    Flag(&'static str),
    Positional { index: usize, literal: &'static str },
    Target(TargetSuffix),
}

impl Selector {
    /// 导出到命令面 JSON 的稳定文本。
    pub fn describe(self) -> String {
        match self {
            Self::Flag(flag) => format!("flag:{flag}"),
            Self::Positional { index, literal } => format!("pos:{index}={literal}"),
            Self::Target(target) => format!("target:{}", target_name(target)),
        }
    }
}

/// 选项的取值形状与可接受的取值域。
///
/// 解析器用它做白名单与值域校验，文档生成器用它渲染占位符；两者读同一处。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Domain {
    /// 开关，不带值。
    Switch,
    /// 表类型字面量：`gpt` 或 `mbr`。
    TableFormat,
    /// 对齐策略字面量：`mib` 或 `none`。
    Alignment,
    /// 十进制整数；`placeholder` 是帮助/参考中的显示名，范围由 `min`/`max` 给出。
    Integer {
        placeholder: &'static str,
        min: u64,
        max: Option<u64>,
    },
    /// 起始位置：十进制 LBA，或列出的字面量词（如 `end`、`align`）。
    Start(&'static [&'static str]),
    /// 由命令解析器进一步解释的取值，显示为 `placeholder`。
    Parsed(&'static str),
}

impl Domain {
    /// 选项是否需要跟一个值。
    pub fn arity(self) -> Arity {
        match self {
            Self::Switch => Arity::Switch,
            Self::TableFormat
            | Self::Alignment
            | Self::Integer { .. }
            | Self::Start(_)
            | Self::Parsed(_) => Arity::Value,
        }
    }

    /// 帮助与参考文档里的取值域文本。
    pub fn display(self) -> String {
        match self {
            Self::Switch => String::new(),
            Self::TableFormat => "gpt|mbr".to_owned(),
            Self::Alignment => "mib|none".to_owned(),
            Self::Integer { placeholder, .. } | Self::Parsed(placeholder) => placeholder.to_owned(),
            Self::Start(words) => {
                let mut parts = vec!["LBA"];
                parts.extend(words.iter().copied());
                parts.join("|")
            }
        }
    }
}

/// 选项的取值是否需要跟一个值。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Arity {
    /// 选项后面必须跟一个值。
    Value,
    /// 选项不带值。
    Switch,
}

/// 一个选项的声明：名字、取值域与参考说明。
#[derive(Clone, Copy, Debug)]
pub struct OptionDef {
    pub name: &'static str,
    pub domain: Domain,
    pub description: &'static str,
}

/// 全部选项及其取值域。名字必须与 [`COMMANDS`] 里出现的选项一一对应。
pub const OPTIONS: &[OptionDef] = &[
    OptionDef {
        name: "--alias",
        domain: Domain::Parsed("NAME"),
        description: "name a block device without WWN, EUI or repeatable serial (nbd, rbd, dm, md); accepted by write commands and by records show/list/verify for locating and verifying that target's record. Images and devices with an identity of their own reject it",
    },
    OptionDef {
        name: "--align",
        domain: Domain::Alignment,
        description: "placement alignment: `mib` rounds an explicit start up to the next 1 MiB boundary or a computed resize end down to one; `none` keeps the given LBA (default)",
    },
    OptionDef {
        name: "--allow-move",
        domain: Domain::Switch,
        description: "explicitly allow relocating blocking partitions; it does not relocate anything unless a blocking range exists",
    },
    OptionDef {
        name: "--chunk",
        domain: Domain::Integer {
            placeholder: "MiB",
            min: 1,
            max: Some(64),
        },
        description: "resume granularity in MiB, 1..=64; default 4 for new jobs",
    },
    OptionDef {
        name: "--discard-replay",
        domain: Domain::Switch,
        description: "waive the refusal raised when the record still has a replayable or unknown range or holds an unfinished move cursor; waiving a cursor abandons automatic cursor resume, so after waiving inspect the target before any rerun and never restart a self-overlapping move blindly from zero; it does not delete the archive or erase the target",
    },
    OptionDef {
        name: "--dry-run",
        domain: Domain::Switch,
        description: "print the plan and stop before the first write; no --yes needed",
    },
    OptionDef {
        name: "--end",
        domain: Domain::Integer {
            placeholder: "LBA",
            min: 0,
            max: None,
        },
        description: "new end LBA for in-place resizing",
    },
    OptionDef {
        name: "--fs-only",
        domain: Domain::Switch,
        description: "resize only the filesystem: grow it into its partition, or through a mountpoint; mutually exclusive with --no-fs and --table-only",
    },
    OptionDef {
        name: "--grow-lv",
        domain: Domain::Switch,
        description: "also grow the LV: the one named by --lv, else the only LV; implied by --lv",
    },
    OptionDef {
        name: "--grow-to-end",
        domain: Domain::Switch,
        description: "pin the end at the last usable LBA (fill semantics)",
    },
    OptionDef {
        name: "--json",
        domain: Domain::Switch,
        description: "print structured output instead of text: per-partition detail for layout, the check conclusion for check",
    },
    OptionDef {
        name: "--keep-partuuid",
        domain: Domain::Switch,
        description: "reuse the source PARTUUID instead of generating a new one",
    },
    OptionDef {
        name: "--label",
        domain: Domain::Parsed("S"),
        description: "filesystem label (omitted means an empty label, not a default)",
    },
    OptionDef {
        name: "--lv",
        domain: Domain::Parsed("NAME"),
        description: "the LV to grow; implies --grow-lv",
    },
    OptionDef {
        name: "--name",
        domain: Domain::Parsed("S"),
        description: "entry name for the partition this command creates",
    },
    OptionDef {
        name: "--no-fs",
        domain: Domain::Switch,
        description: "resize only: skip the filesystem step of the grown partition; equivalent to --table-only and mutually exclusive with --fs-only",
    },
    OptionDef {
        name: "--overwrite-data",
        domain: Domain::Switch,
        description: "accept overwriting bytes an existing partition holds",
    },
    OptionDef {
        name: "--part-number",
        domain: Domain::Integer {
            placeholder: "N",
            min: 1,
            max: Some(u32::MAX as u64),
        },
        description: "1-based entry slot; it must be empty",
    },
    OptionDef {
        name: "--root",
        domain: Domain::Parsed("ROOT"),
        description: "records list: scan a record container directory instead of a target's record; mutually exclusive with TARGET",
    },
    OptionDef {
        name: "--random",
        domain: Domain::Switch,
        description: "ask the target to generate a new value",
    },
    OptionDef {
        name: "--sector-size",
        domain: Domain::Parsed("N"),
        description: "logical sector size override for raw images (power of two, at most 65536)",
    },
    OptionDef {
        name: "--start",
        domain: Domain::Start(&["end", "align"]),
        description: "new start: an LBA; `end` packs the partition end at the last usable LBA; `align` moves the current start to the next 1 MiB boundary (`move` only; `copy` accepts `end`, `add` takes an LBA only)",
    },
    OptionDef {
        name: "--table",
        domain: Domain::TableFormat,
        description: "partition table type: gpt (default) or mbr",
    },
    OptionDef {
        name: "--table-only",
        domain: Domain::Switch,
        description: "positive alias of --no-fs: change only the partition table; mutually exclusive with --fs-only",
    },
    OptionDef {
        name: "--type-guid",
        domain: Domain::Parsed("GUID|0xNN"),
        description: "required by `add`: GPT type GUID text or MBR type byte 0xNN; with `set flag`, explicitly sets the type while changing the flag, while omission preserves the current type",
    },
    OptionDef {
        name: "--yes",
        domain: Domain::Switch,
        description: "acknowledge a write before it starts",
    },
];

/// 一个选项的声明；未声明时返回 `None`。
pub fn option(name: &str) -> Option<&'static OptionDef> {
    OPTIONS.iter().find(|definition| definition.name == name)
}

/// 一个选项的取值形状；未声明时返回 `None`。
pub fn arity(option_name: &str) -> Option<Arity> {
    option(option_name).map(|definition| definition.domain.arity())
}

/// 一条命令声明的形态级约束。
#[derive(Clone, Copy, Debug)]
pub enum Constraint {
    /// 两个选项不能同时出现。
    Exclusive(&'static str, &'static str),
    /// 给出第一个选项会让解析器启用第二个选项。
    Implies(&'static str, &'static str),
    /// 两个选项是同一请求字段的等价写法。
    Equivalent(&'static str, &'static str),
    /// 选项必须出现。
    Requires(&'static str),
    /// 选项只有在存在指定下标的定位参数时才成立。
    NeedsPositional(&'static str, usize),
    /// 选项不能与指定下标的定位参数（`what` 描述该参数）同时出现。
    ForbidsPositional(&'static str, usize, &'static str),
}

/// 形态的位置参数数量范围。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Positionals {
    pub min: usize,
    pub max: usize,
}

const fn positionals(min: usize, max: usize) -> Positionals {
    Positionals { min, max }
}

/// 一个命令的一种调用形态。
#[derive(Clone, Copy, Debug)]
pub struct Variant {
    /// `diskedit {name} ` 之后的部分。
    pub syntax: &'static str,
    /// 形态自己的选项；命令级公共选项另见 [`CommandDef::common_options`]。
    pub options: &'static [&'static str],
    /// 导出到命令面 JSON 的判别项，用来唯一区分同一命令的各形态；运行时由
    /// 解析器按实际参数分流。空表示没有判别项。
    pub selects: &'static [Selector],
    pub target: TargetSuffix,
    /// 无判别项命中时采用这一形态；每个命令至多一个。
    pub default: bool,
    /// 形态收下的位置参数数量范围。
    pub positionals: Positionals,
    /// 覆盖命令选项通用取值域的形态级值域（例如 `--start` 按命令收窄）。
    pub domains: &'static [(&'static str, Domain)],
    /// 该形态实际做什么的简短说明。
    pub effect: &'static str,
    /// 该形态的最小合法命令行（不含程序名），供帮助、参考与声明普查读取。
    pub examples: &'static [&'static str],
}

#[allow(clippy::too_many_arguments)]
const fn variant(
    syntax: &'static str,
    options: &'static [&'static str],
    selects: &'static [Selector],
    target: TargetSuffix,
    default: bool,
    positionals: Positionals,
    domains: &'static [(&'static str, Domain)],
    effect: &'static str,
    examples: &'static [&'static str],
) -> Variant {
    Variant {
        syntax,
        options,
        selects,
        target,
        default,
        positionals,
        domains,
        effect,
        examples,
    }
}

/// 一条命令的解析器：读取该命令冒号后的参数，产出请求或用法错误。
pub type Parser = fn(&[String]) -> Result<Request, UsageError>;

/// 一条命令的全部声明。
#[derive(Clone, Copy, Debug)]
pub struct CommandDef {
    pub name: &'static str,
    pub parse: Parser,
    pub group: Group,
    pub summary: &'static str,
    pub variants: &'static [Variant],
    pub common_options: &'static [&'static str],
    /// 位置参数里按值收下、即使以 `-` 开头也不当旗标的槽位（SIZE 的 `-1G` 形态）。
    pub hyphen_values: &'static [usize],
    pub effect: Effect,
    /// 命令级互斥、依赖与位置参数约束。
    pub constraints: &'static [Constraint],
    /// 参考文档与帮助里对契约的逐条说明。
    pub notes: &'static [&'static str],
}

impl CommandDef {
    /// 该命令声明的全部选项：形态选项与公共选项的并集，按名字排序。
    ///
    /// 解析的扫描白名单、帮助的选项列表与生成的参考文档都读这一个并集；
    /// 形态级白名单由 [`CommandDef::accepts_in`] 从同一份声明判定。
    pub fn options(&self) -> Vec<&'static str> {
        let mut options: Vec<&'static str> = self.common_options.to_vec();
        for variant in self.variants {
            for option in variant.options {
                if !options.contains(option) {
                    options.push(option);
                }
            }
        }
        options.sort_unstable();
        options
    }

    /// 该命令是否声明了这个选项（任一形态或公共选项）。
    pub fn accepts(&self, flag: &str) -> bool {
        self.common_options.contains(&flag)
            || self
                .variants
                .iter()
                .any(|variant| variant.options.contains(&flag))
    }

    /// 某个形态的白名单：形态自己的选项加命令级公共选项。
    pub fn accepts_in(&self, variant: &Variant, flag: &str) -> bool {
        self.common_options.contains(&flag) || variant.options.contains(&flag)
    }

    /// 某个形态里一个选项的取值域：形态覆盖优先，否则取选项声明。
    pub fn option_domain(&self, variant: &Variant, option_name: &str) -> Option<Domain> {
        if let Some((_, domain)) = variant
            .domains
            .iter()
            .find(|(name, _)| *name == option_name)
        {
            return Some(*domain);
        }
        option(option_name).map(|definition| definition.domain)
    }

    /// 该命令某选项在全部接受它的形态里的取值域显示文本。
    ///
    /// 各形态可以收窄同一选项的取值域；帮助按命令列出选项，因此必须取这些
    /// 形态声明域的并集，不能显示解析器会拒绝的字面量。
    pub fn option_display(&self, option_name: &str) -> String {
        if arity(option_name) != Some(Arity::Value) {
            return "—".to_owned();
        }
        let mut domains: Vec<Domain> = Vec::new();
        for variant in self.variants {
            if !self.accepts_in(variant, option_name) {
                continue;
            }
            if let Some(domain) = self.option_domain(variant, option_name)
                && !domains.contains(&domain)
            {
                domains.push(domain);
            }
        }
        let Some(first) = domains.first().copied() else {
            return "—".to_owned();
        };
        if domains.iter().all(|domain| *domain == first) {
            return first.display();
        }
        if domains
            .iter()
            .all(|domain| matches!(domain, Domain::Start(_)))
        {
            let mut parts = vec!["LBA"];
            for domain in domains {
                if let Domain::Start(words) = domain {
                    for word in words {
                        if !parts.contains(word) {
                            parts.push(word);
                        }
                    }
                }
            }
            return parts.join("|");
        }
        let mut parts: Vec<String> = Vec::new();
        for domain in domains {
            let text = domain.display();
            if !parts.contains(&text) {
                parts.push(text);
            }
        }
        parts.join("|")
    }

    /// 某个形态是否声明了 `--dry-run`；只有这些形态可以免确认预览。
    pub fn variant_accepts_dry_run(&self, variant: &Variant) -> bool {
        self.accepts_in(variant, "--dry-run")
    }

    /// 某个形态的确认要求；只读命令不接受确认选项。
    pub fn confirmation(&self, variant: &Variant) -> Confirmation {
        match self.effect {
            Effect::ReadOnly => Confirmation::None,
            Effect::Write if self.variant_accepts_dry_run(variant) => Confirmation::WaivedByDryRun,
            Effect::Write => Confirmation::Required,
        }
    }

    /// 选项 `flag` 是否蕴含 `implied`（读取声明的 `Implies` 约束）。
    pub fn implies(&self, flag: &str, implied: &str) -> bool {
        self.constraints.iter().any(|constraint| {
            matches!(constraint, Constraint::Implies(when, then) if *when == flag && *then == implied)
        })
    }
}

/// 全部命令声明，顺序即帮助与命令面的顺序。
pub const COMMANDS: &[CommandDef] = &[
    CommandDef {
        name: "layout",
        parse: parse_layout,
        group: Group::Everyday,
        summary: "show the partition table and per-partition layout",
        variants: &[variant(
            "<TARGET> [--sector-size N] [--json]",
            &["--json"],
            &[],
            TargetSuffix::Whole,
            true,
            positionals(1, 1),
            &[],
            "print the partition table and per-partition layout; no bytes written",
            &[
                "layout disk.img",
                "layout disk.img --sector-size 4096 --json",
            ],
        )],
        common_options: &["--sector-size"],
        hyphen_values: &[],
        effect: Effect::ReadOnly,
        constraints: &[],
        notes: &[],
    },
    CommandDef {
        name: "records list",
        parse: parse_records,
        group: Group::Everyday,
        summary: "list recovery record directory entries",
        variants: &[variant(
            "[TARGET] [--root ROOT]",
            &["--root"],
            &[],
            TargetSuffix::Whole,
            true,
            positionals(0, 1),
            &[],
            "list record entries from TARGET's record directory, --root or the host state root; no bytes written",
            &[
                "records list disk.img",
                "records list --root /path/to/state",
            ],
        )],
        common_options: &["--alias"],
        hyphen_values: &[],
        effect: Effect::ReadOnly,
        constraints: &[
            Constraint::NeedsPositional("--alias", 0),
            Constraint::ForbidsPositional("--root", 0, "a target"),
        ],
        notes: &[
            "Give either TARGET or `--root ROOT`, never both; with neither, the host state root is scanned. `--alias NAME` locates a target that has no identity of its own and requires TARGET.",
            "Record IDs are 32 hexadecimal characters, accepted in either case and normalised to lower case. `records list`, `records show` and `records verify` are read-only and create, change or delete no record and no target bytes.",
        ],
    },
    CommandDef {
        name: "records verify",
        parse: parse_records,
        group: Group::Everyday,
        summary: "verify one recovery record",
        variants: &[variant(
            "<TARGET> <ID>",
            &[],
            &[],
            TargetSuffix::Whole,
            true,
            positionals(2, 2),
            &[],
            "verify one record ID against the target; no bytes written",
            &["records verify disk.img 00000000000000000000000000000000"],
        )],
        common_options: &["--alias"],
        hyphen_values: &[],
        effect: Effect::ReadOnly,
        constraints: &[Constraint::NeedsPositional("--alias", 0)],
        notes: &[
            "The record ID is 32 hexadecimal characters, accepted in either case and normalised to lower case; any other form is a usage error.",
        ],
    },
    CommandDef {
        name: "records show",
        parse: parse_records,
        group: Group::Everyday,
        summary: "show the recovery record site of a target",
        variants: &[variant(
            "<TARGET>",
            &[],
            &[],
            TargetSuffix::Whole,
            true,
            positionals(1, 1),
            &[],
            "report whether the record site is absent, unfinished, rollbackable, replayable, foreign or damaged; no bytes written",
            &[
                "records show disk.img",
                "records show disk.img --alias nbd0",
            ],
        )],
        common_options: &["--alias"],
        hyphen_values: &[],
        effect: Effect::ReadOnly,
        constraints: &[],
        notes: &[
            "The report's verdict follows the record's recovery guidance (`undo`, `replay`, `release` or rerunning the original command for an unfinished move cursor with a recorded chunk cursor); follow that verdict before writing. `--alias NAME` must be the same declared name used to address a target without an identity of its own.",
        ],
    },
    CommandDef {
        name: "undo",
        parse: parse_undo,
        group: Group::Everyday,
        summary: "roll back the recorded write and remove the recovery record",
        variants: &[variant(
            "<TARGET> --yes",
            &[],
            &[],
            TargetSuffix::Whole,
            true,
            positionals(1, 1),
            &[],
            "write back the recorded pre-images of a complete matching record and remove the record",
            &["undo disk.img --yes"],
        )],
        common_options: &["--alias", "--sector-size", "--yes"],
        hyphen_values: &[],
        effect: Effect::Write,
        constraints: &[],
        notes: &[
            "Only a complete, matching record with registered pre-images is rolled back; a missing, replaced or damaged record is reported without pretending a rollback happened. Content writes made by external tools are not rolled back.",
        ],
    },
    CommandDef {
        name: "replay",
        parse: parse_replay,
        group: Group::Everyday,
        summary: "replay the recorded table regions of a completed move",
        variants: &[variant(
            "<TARGET> --yes",
            &[],
            &[],
            TargetSuffix::Whole,
            true,
            positionals(1, 1),
            &[],
            "write the recorded post-write table regions forward and remove the record",
            &["replay disk.img --yes"],
        )],
        common_options: &["--alias", "--sector-size", "--yes"],
        hyphen_values: &[],
        effect: Effect::Write,
        constraints: &[],
        notes: &[
            "`replay` writes forward from the recorded post-write state and removes the record; it is not a rollback. Only table regions recorded by the completed move are replayed.",
        ],
    },
    CommandDef {
        name: "release",
        parse: parse_release,
        group: Group::Everyday,
        summary: "give up a recovery record and keep the writes it describes",
        variants: &[variant(
            "<TARGET> [--discard-replay] --yes",
            &["--discard-replay"],
            &[],
            TargetSuffix::Whole,
            true,
            positionals(1, 1),
            &[],
            "keep the current target bytes and archive the record in the same directory as record.<N>.abandoned",
            &["release disk.img --yes"],
        )],
        common_options: &["--alias", "--sector-size", "--yes"],
        hyphen_values: &[],
        effect: Effect::Write,
        constraints: &[],
        notes: &[
            "On success the target bytes are unchanged and the record is archived in the same directory as `record.<N>.abandoned`; an archived record is no longer an active record for `undo`, `replay` or `release`.",
            "`--discard-replay` waives only the refusal raised while the record still has a replayable or unknown range or holds an unfinished move cursor; waiving a cursor abandons automatic cursor resume, so after waiving inspect the target before any rerun and never restart a self-overlapping move blindly from zero. It does not delete the archive or erase the target.",
        ],
    },
    CommandDef {
        name: "resize",
        parse: parse_resize,
        group: Group::Everyday,
        summary: "resize a partition and its filesystem",
        variants: &[
            variant(
                "<TARGET>[:N] <SIZE> [--align mib|none] [--allow-move] [--chunk N] [--dry-run] [--grow-lv] [--lv NAME] [--no-fs|--table-only] --yes",
                &[
                    "--align",
                    "--allow-move",
                    "--chunk",
                    "--dry-run",
                    "--grow-lv",
                    "--lv",
                    "--no-fs",
                    "--sector-size",
                    "--table-only",
                ],
                &[],
                TargetSuffix::Any,
                true,
                positionals(2, 2),
                &[],
                "resize the partition table and then the filesystem/PV unless --no-fs or --table-only; --dry-run previews",
                &[
                    "resize disk.img:2 +256M --table-only --dry-run",
                    "resize disk.img:3 grow --allow-move --yes",
                ],
            ),
            variant(
                "<TARGET>:N --end LBA [--align mib|none] [--allow-move] [--chunk N] [--dry-run] [--grow-lv] [--lv NAME] [--no-fs|--table-only] --yes",
                &[
                    "--align",
                    "--allow-move",
                    "--chunk",
                    "--dry-run",
                    "--end",
                    "--grow-lv",
                    "--lv",
                    "--no-fs",
                    "--sector-size",
                    "--table-only",
                ],
                &[Selector::Flag("--end")],
                TargetSuffix::Partition,
                false,
                positionals(1, 1),
                &[],
                "set the partition end LBA (rounded down by --align) and resize content unless --no-fs or --table-only; --dry-run previews",
                &["resize disk.img:2 --end 1048576 --align mib --dry-run"],
            ),
            variant(
                "<TARGET>:N --grow-to-end [--align mib|none] [--allow-move] [--chunk N] [--dry-run] [--grow-lv] [--lv NAME] [--no-fs|--table-only] --yes",
                &[
                    "--align",
                    "--allow-move",
                    "--chunk",
                    "--dry-run",
                    "--grow-lv",
                    "--grow-to-end",
                    "--lv",
                    "--no-fs",
                    "--sector-size",
                    "--table-only",
                ],
                &[Selector::Flag("--grow-to-end")],
                TargetSuffix::Partition,
                false,
                positionals(1, 1),
                &[],
                "extend the partition to the last usable LBA and resize content unless --no-fs or --table-only; --dry-run previews",
                &[
                    "resize disk.img:2 --grow-to-end --dry-run",
                    "resize disk.img:2 --grow-to-end --grow-lv --lv vg/data --yes",
                ],
            ),
            variant(
                "<TARGET>:N --fs-only --yes",
                &["--fs-only", "--sector-size"],
                &[
                    Selector::Flag("--fs-only"),
                    Selector::Target(TargetSuffix::Partition),
                ],
                TargetSuffix::Partition,
                false,
                positionals(1, 1),
                &[],
                "grow the filesystem into its existing partition; no table bytes written",
                &["resize disk.img:2 --fs-only --yes"],
            ),
            variant(
                "<MOUNTPOINT> [BYTES] --fs-only --yes",
                &["--fs-only"],
                &[
                    Selector::Flag("--fs-only"),
                    Selector::Target(TargetSuffix::Whole),
                ],
                TargetSuffix::Whole,
                false,
                positionals(1, 2),
                &[],
                "grow the mounted filesystem through its mountpoint; no table bytes written",
                &["resize /mnt/data 20G --fs-only --yes"],
            ),
        ],
        common_options: &["--alias", "--yes"],
        hyphen_values: &[1],
        effect: Effect::Write,
        constraints: &[
            Constraint::Exclusive("--fs-only", "--no-fs"),
            Constraint::Exclusive("--fs-only", "--table-only"),
            Constraint::Exclusive("--end", "--grow-to-end"),
            Constraint::Implies("--lv", "--grow-lv"),
            Constraint::Equivalent("--table-only", "--no-fs"),
        ],
        notes: &[
            "`--no-fs` and `--table-only` are equivalent: change only the partition table. Both are mutually exclusive with `--fs-only`.",
            "`--lv NAME` implies `--grow-lv`; no other option is implied. `--allow-move` is an explicit authorisation to relocate blocking partitions, not a default move.",
            "`--align mib|none`: an explicit start for `move`/`copy`/`add` rounds up to the next 1 MiB boundary; a computed end for `resize` rounds down to one.",
            "Relative sizes (`+N`, `-N`, `+N%`, `-N%`) are relative to the current size on a normal run; resuming the same interrupted argv keeps the absolute target bound to the first intent instead of growing the already changed size again.",
        ],
    },
    CommandDef {
        name: "move",
        parse: parse_move,
        group: Group::Everyday,
        summary: "relocate a partition",
        variants: &[variant(
            "<TARGET>:N --start <LBA|end|align> [--align mib|none] [--chunk N] --yes",
            &["--align", "--chunk", "--start"],
            &[],
            TargetSuffix::Partition,
            true,
            positionals(1, 1),
            &[("--start", Domain::Start(&["end", "align"]))],
            "relocate partition data and rewrite the entry and filesystem start metadata",
            &["move disk.img:2 --start 2048 --yes"],
        )],
        common_options: &["--alias", "--sector-size", "--yes"],
        hyphen_values: &[],
        effect: Effect::Write,
        constraints: &[Constraint::Requires("--start")],
        notes: &[
            "`--start end` packs the partition so its end sits at the last usable LBA; `--start align` rounds the current start up to the next 1 MiB boundary. An explicit start rounds up under `--align`.",
        ],
    },
    CommandDef {
        name: "copy",
        parse: parse_copy,
        group: Group::Everyday,
        summary: "copy a partition to a new location and add its entry",
        variants: &[variant(
            "<TARGET>:N --start <LBA|end> [--align mib|none] [--chunk N] [--name S] [--keep-partuuid] --yes",
            &["--align", "--chunk", "--keep-partuuid", "--name", "--start"],
            &[],
            TargetSuffix::Partition,
            true,
            positionals(1, 1),
            &[("--start", Domain::Start(&["end"]))],
            "copy partition data to a new location and add a new entry",
            &["copy disk.img:1 --start 2048 --yes"],
        )],
        common_options: &["--alias", "--sector-size", "--yes"],
        hyphen_values: &[],
        effect: Effect::Write,
        constraints: &[Constraint::Requires("--start")],
        notes: &[
            "`--start` takes an LBA or `end`; `align` is rejected at parse time because a copy has no existing start to align. `--start end` packs the new entry against the last usable LBA, and an explicit start rounds up under `--align`.",
        ],
    },
    CommandDef {
        name: "delete",
        parse: parse_delete,
        group: Group::Everyday,
        summary: "delete a partition entry",
        variants: &[variant(
            "<TARGET>:N --yes",
            &[],
            &[],
            TargetSuffix::Partition,
            true,
            positionals(1, 1),
            &[],
            "remove the partition entry",
            &["delete disk.img:2 --yes"],
        )],
        common_options: &["--alias", "--sector-size", "--yes"],
        hyphen_values: &[],
        effect: Effect::Write,
        constraints: &[],
        notes: &[],
    },
    CommandDef {
        name: "set",
        parse: parse_set,
        group: Group::Everyday,
        summary: "set a partition or filesystem attribute",
        variants: &[
            variant(
                "<TARGET>:N name S --yes",
                &[],
                &[Selector::Positional {
                    index: 1,
                    literal: "name",
                }],
                TargetSuffix::Partition,
                false,
                positionals(3, 3),
                &[],
                "set the partition entry name",
                &["set disk.img:1 name data --yes"],
            ),
            variant(
                "<TARGET>:N label S --yes",
                &[],
                &[Selector::Positional {
                    index: 1,
                    literal: "label",
                }],
                TargetSuffix::Partition,
                false,
                positionals(3, 3),
                &[],
                "set the filesystem label through the family's write template",
                &["set disk.img:1 label root --yes"],
            ),
            variant(
                "<TARGET>:N uuid [U] --yes [--random]",
                &["--random"],
                &[Selector::Positional {
                    index: 1,
                    literal: "uuid",
                }],
                TargetSuffix::Partition,
                false,
                positionals(2, 3),
                &[],
                "set an explicit UUID or generate a new one",
                &["set disk.img:1 uuid --random --yes"],
            ),
            variant(
                "<TARGET>:N flag F on|off --yes [--type-guid GUID|0xNN]",
                &["--type-guid"],
                &[Selector::Positional {
                    index: 1,
                    literal: "flag",
                }],
                TargetSuffix::Partition,
                false,
                positionals(4, 4),
                &[],
                "set or clear a partition flag, preserving the type unless --type-guid is given",
                &["set disk.img:1 flag hidden on --yes"],
            ),
            variant(
                "<TARGET>:N type GUID|0xNN --yes",
                &[],
                &[Selector::Positional {
                    index: 1,
                    literal: "type",
                }],
                TargetSuffix::Partition,
                false,
                positionals(3, 3),
                &[],
                "change only the partition type",
                &["set disk.img:1 type 0x83 --yes"],
            ),
        ],
        common_options: &["--alias", "--sector-size", "--yes"],
        hyphen_values: &[],
        effect: Effect::Write,
        constraints: &[Constraint::ForbidsPositional(
            "--random",
            2,
            "an explicit UUID value",
        )],
        notes: &[
            "`--type-guid` applies to `set flag` (and to `add`); `--random` applies to `set uuid` and cannot be combined with an explicit UUID value.",
        ],
    },
    CommandDef {
        name: "check",
        parse: parse_check,
        group: Group::Everyday,
        summary: "check the filesystem in a partition",
        variants: &[variant(
            "<TARGET>:N [--json]",
            &["--json"],
            &[],
            TargetSuffix::Partition,
            true,
            positionals(1, 1),
            &[],
            "run the filesystem checker through the family's registered tool; no bytes written",
            &["check disk.img:1", "check disk.img:1 --json"],
        )],
        common_options: &["--sector-size"],
        hyphen_values: &[],
        effect: Effect::ReadOnly,
        constraints: &[],
        notes: &[],
    },
    CommandDef {
        name: "mkfs",
        parse: parse_mkfs,
        group: Group::Everyday,
        summary: "create a filesystem in a partition",
        variants: &[variant(
            "<TARGET>:N <FS> --yes [--label S]",
            &["--label"],
            &[],
            TargetSuffix::Partition,
            true,
            positionals(2, 2),
            &[],
            "create a new filesystem, overwriting any existing content in the partition",
            &["mkfs disk.img:1 ext4 --yes"],
        )],
        common_options: &["--alias", "--sector-size", "--yes"],
        hyphen_values: &[],
        effect: Effect::Write,
        constraints: &[],
        notes: &[],
    },
    CommandDef {
        name: "new",
        parse: parse_new,
        group: Group::LowLevel,
        summary: "create a fresh partition table",
        variants: &[variant(
            "<TARGET> [--table gpt|mbr] --yes [--overwrite-data]",
            &["--table", "--overwrite-data"],
            &[],
            TargetSuffix::Whole,
            true,
            positionals(1, 1),
            &[],
            "create a fresh partition table",
            &["new disk.img --table gpt --yes"],
        )],
        common_options: &["--alias", "--sector-size", "--yes"],
        hyphen_values: &[],
        effect: Effect::Write,
        constraints: &[],
        notes: &[],
    },
    CommandDef {
        name: "add",
        parse: parse_add,
        group: Group::LowLevel,
        summary: "add a partition; --type-guid is required",
        variants: &[variant(
            "<TARGET> SIZE --type-guid GUID|0xNN [--start LBA] [--align mib|none] [--part-number N] [--name S] [--dry-run] --yes",
            &[
                "--align",
                "--dry-run",
                "--name",
                "--part-number",
                "--start",
                "--type-guid",
            ],
            &[],
            TargetSuffix::Whole,
            true,
            positionals(2, 2),
            &[("--start", Domain::Start(&[]))],
            "add one partition entry at the requested or first fitting location",
            &["add disk.img 1M --type-guid 0FC63DAF-8483-4772-8E79-3D69D8477DE4 --dry-run"],
        )],
        common_options: &["--alias", "--sector-size", "--yes"],
        hyphen_values: &[],
        effect: Effect::Write,
        constraints: &[],
        notes: &[
            "`--start` takes an LBA only; use `--align mib|none` to align the landing spot. `--type-guid` is required: omitting it is refused by the decision layer, including in `--dry-run`.",
        ],
    },
];

/// 按名字查声明；`records` 的子命令用空格拼接。
pub fn find(name: &str) -> Option<&'static CommandDef> {
    COMMANDS.iter().find(|command| command.name == name)
}

/// 顶层命令名对应的解析器；`records` 的三个子命令共用同一个解析器。
pub fn parser_for(command: &str) -> Option<Parser> {
    COMMANDS
        .iter()
        .find(|entry| entry.name.split(' ').next() == Some(command))
        .map(|entry| entry.parse)
}

/// 某个入口会不会写；未声明的名字按写处理。
///
/// 这是唯一安全的缺省方向：名字对不上时宁可按写处理，让命令要求确认并检查
/// 宿主能力，也不放行一次来源不明的写入。
pub fn effect_of(name: &str) -> Effect {
    find(name).map_or(Effect::Write, |command| command.effect)
}

/// 某个入口是否已声明为写命令；未声明的名字返回假。
///
/// 与 [`effect_of`] 的方向相反，用于判断某个入口是否需要能写目标的宿主；
/// 未声明的名字（帮助、未知子命令）不算写命令。
pub fn is_write_entry(name: &str) -> bool {
    find(name).is_some_and(|command| command.effect.is_write())
}

/// 全部入口名，按声明顺序。
pub fn declared_entries() -> impl Iterator<Item = &'static str> {
    COMMANDS.iter().map(|command| command.name)
}

/// 空值有已声明语义的选项：`mkfs --label ""` 表示空卷标，`add`/`copy --name ""`
/// 表示无名条目或清除源名称；其他取值选项的空值按用法错误拒绝。
pub fn allows_empty_value(option_name: &str) -> bool {
    matches!(option_name, "--label" | "--name")
}

/// 命令面 JSON：供守卫用例逐项核对命令声明。
///
/// 结构固定为 `{"commands":[{"name","effect","common_options","variants":[...]}]}`；
/// 每个形态带 `syntax`、`options`、`selectors`、`target`、`default`、
/// `syntax_only_options`、`positionals`、`value_domains`、`confirmation`、
/// `effect` 与 `examples`。
pub fn surface_json() -> String {
    let commands: Vec<serde_json::Value> = COMMANDS
        .iter()
        .map(|command| {
            let variants: Vec<serde_json::Value> = command
                .variants
                .iter()
                .map(|variant| {
                    let mut options: Vec<String> = variant
                        .options
                        .iter()
                        .map(|name| (*name).to_owned())
                        .chain(command.common_options.iter().map(|name| (*name).to_owned()))
                        .collect();
                    options.sort();
                    options.dedup();

                    let mut selectors: Vec<String> = variant
                        .selects
                        .iter()
                        .map(|selector| selector.describe())
                        .collect();
                    selectors.sort();

                    let mut mentioned: Vec<String> = options_in_syntax(variant.syntax);
                    mentioned.retain(|option| !options.contains(option));
                    mentioned.sort();
                    mentioned.dedup();

                    let mut domains = serde_json::Map::new();
                    for name in &options {
                        if let Some(domain) = command.option_domain(variant, name)
                            && domain.arity() == Arity::Value
                        {
                            domains
                                .insert(name.clone(), serde_json::Value::String(domain.display()));
                        }
                    }

                    serde_json::json!({
                        "syntax": variant.syntax,
                        "options": options,
                        "selectors": selectors,
                        "target": target_name(variant.target),
                        "default": variant.default,
                        "syntax_only_options": mentioned,
                        "positionals": {
                            "min": variant.positionals.min,
                            "max": variant.positionals.max,
                        },
                        "value_domains": domains,
                        "confirmation": command.confirmation(variant).describe(),
                        "effect": variant.effect,
                        "examples": variant.examples,
                    })
                })
                .collect();

            let mut common: Vec<&str> = command.common_options.to_vec();
            common.sort();

            let constraints: Vec<String> = command
                .constraints
                .iter()
                .map(|constraint| match constraint {
                    Constraint::Exclusive(first, second) => {
                        format!("exclusive:{first},{second}")
                    }
                    Constraint::Implies(when, then) => format!("implies:{when}->{then}"),
                    Constraint::Equivalent(first, second) => {
                        format!("equivalent:{first}={second}")
                    }
                    Constraint::Requires(option) => format!("requires:{option}"),
                    Constraint::NeedsPositional(option, index) => {
                        format!("needs-positional:{option}@{index}")
                    }
                    Constraint::ForbidsPositional(option, index, _) => {
                        format!("forbids-positional:{option}@{index}")
                    }
                })
                .collect();

            serde_json::json!({
                "name": command.name,
                "effect": command.effect.as_str(),
                "common_options": common,
                "constraints": constraints,
                "notes": command.notes,
                "variants": variants,
            })
        })
        .collect();

    let document = serde_json::json!({ "commands": commands });
    serde_json::to_string_pretty(&document).expect("命令面只含静态数据，序列化不会失败")
}

fn target_name(target: TargetSuffix) -> &'static str {
    match target {
        TargetSuffix::Any => "Any",
        TargetSuffix::Whole => "Whole",
        TargetSuffix::Partition => "Partition",
    }
}

/// 语法串里出现的选项，去掉 `--yes`；供文档生成器核对形态语法与声明一致。
pub fn options_in_syntax(syntax: &str) -> Vec<String> {
    let bytes = syntax.as_bytes();
    let mut found = Vec::new();
    let mut index = 0;
    while index + 2 < bytes.len() {
        if bytes[index] == b'-' && bytes[index + 1] == b'-' {
            let start = index;
            let mut end = index + 2;
            while end < bytes.len() && (bytes[end].is_ascii_alphanumeric() || bytes[end] == b'-') {
                end += 1;
            }
            let token = &syntax[start..end];
            if token.len() > 2 && token != "--yes" {
                found.push(token.to_owned());
            }
            index = end;
        } else {
            index += 1;
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 首段相同的入口必须共用一个解析器；否则 `parser_for` 取先声明的那个会静默走错。
    #[test]
    fn each_top_level_name_resolves_to_one_parser() {
        use std::collections::BTreeMap;

        let mut resolved: BTreeMap<&str, Parser> = BTreeMap::new();
        for command in COMMANDS {
            let token = command.name.split(' ').next().expect("命令名非空");
            match resolved.get(token) {
                None => {
                    resolved.insert(token, command.parse);
                }
                Some(parser) => assert!(
                    std::ptr::fn_addr_eq(*parser, command.parse),
                    "{token} 的入口指向了不同的解析器"
                ),
            }
        }
        for token in resolved.keys() {
            assert!(parser_for(token).is_some(), "{token} 没有解析器");
        }
    }

    #[test]
    fn every_command_declares_a_default_variant_at_most_once() {
        for command in COMMANDS {
            let defaults = command
                .variants
                .iter()
                .filter(|variant| variant.default)
                .count();
            assert!(defaults <= 1, "{} 声明了多个默认形态", command.name);
        }
    }

    #[test]
    fn option_whitelists_are_unique_within_one_list() {
        for command in COMMANDS {
            let lists = std::iter::once(command.common_options)
                .chain(command.variants.iter().map(|variant| variant.options));
            for list in lists {
                let mut seen = Vec::new();
                for option in list {
                    assert!(
                        !seen.contains(option),
                        "{} 在同一白名单里重复声明选项 {option}",
                        command.name
                    );
                    seen.push(*option);
                }
            }
        }
    }

    #[test]
    fn syntax_scan_ignores_yes_and_keeps_other_flags() {
        assert_eq!(
            options_in_syntax("<TARGET>:N --grow [--sector-size N] --yes"),
            ["--grow", "--sector-size"]
        );
        assert_eq!(options_in_syntax("<TARGET> --yes"), Vec::<String>::new());
        assert_eq!(
            options_in_syntax("[--no-fs|--table-only] --yes"),
            ["--no-fs", "--table-only"]
        );
    }

    #[test]
    fn every_declared_option_has_a_shape_and_is_used() {
        for command in COMMANDS {
            for option in command.options() {
                assert!(
                    arity(option).is_some(),
                    "{} 的选项 {option} 没有声明取值形状",
                    command.name
                );
            }
        }
        for definition in OPTIONS {
            assert!(
                COMMANDS
                    .iter()
                    .any(|command| command.accepts(definition.name)),
                "选项 {} 声明了形状，却没有任何命令使用",
                definition.name
            );
        }
    }

    #[test]
    fn add_declares_its_type_as_required() {
        let add = find("add").expect("add 已声明");
        assert!(add.summary.contains("--type-guid is required"));
        let syntax = add.variants[0].syntax;
        assert!(syntax.contains("SIZE --type-guid GUID|0xNN "), "{syntax}");
        assert!(!syntax.contains("[--type-guid GUID|0xNN]"), "{syntax}");
    }

    #[test]
    fn exported_selectors_distinguish_every_variant() {
        let document: serde_json::Value =
            serde_json::from_str(&surface_json()).expect("命令面应是合法 JSON");
        for command in document["commands"].as_array().expect("commands 数组") {
            let name = command["name"].as_str().expect("命令名");
            let mut seen: Vec<Vec<String>> = Vec::new();
            for variant in command["variants"].as_array().expect("variants 数组") {
                let selectors: Vec<String> = variant["selectors"]
                    .as_array()
                    .expect("selectors 数组")
                    .iter()
                    .map(|selector| selector.as_str().expect("选择器为字符串").to_owned())
                    .collect();
                assert!(
                    !seen.contains(&selectors),
                    "{name} 的形态 `{}` 与其他形态共享同一组 selectors：{selectors:?}",
                    variant["syntax"].as_str().unwrap_or_default()
                );
                seen.push(selectors);
            }
        }
    }

    #[test]
    fn the_option_shapes_are_unique() {
        let mut seen = Vec::new();
        for definition in OPTIONS {
            assert!(
                !seen.contains(&definition.name),
                "选项 {} 重复声明",
                definition.name
            );
            seen.push(definition.name);
        }
    }

    #[test]
    fn variant_option_overrides_name_declared_literals() {
        for command in COMMANDS {
            for variant in command.variants {
                for (option, _) in variant.domains {
                    assert!(
                        command.accepts_in(variant, option),
                        "{} 的形态 `{}` 覆盖了不属于该形态的选项 {option} 的取值域",
                        command.name,
                        variant.syntax
                    );
                }
            }
        }
    }
}
