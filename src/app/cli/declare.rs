//! 命令面声明：16 个入口、各自的调用形态与选项白名单。
//!
//! 帮助、用法校验与命令面 JSON 都读这同一张表；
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
}

const fn variant(
    syntax: &'static str,
    options: &'static [&'static str],
    selects: &'static [Selector],
    target: TargetSuffix,
    default: bool,
) -> Variant {
    Variant {
        syntax,
        options,
        selects,
        target,
        default,
    }
}

/// 选项是否需要跟一个值。
///
/// 解析器据此把声明过的选项分成"带值"与"开关"两组；文档的数量列也读这一处，
/// 因此新增选项时不会出现"解析收下、帮助却写成另一个形状"的分叉。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Arity {
    /// 选项后面必须跟一个值。
    Value,
    /// 选项不带值。
    Switch,
}

/// 全部选项及其取值形状。名字必须与 [`COMMANDS`] 里出现的选项一一对应。
pub const OPTIONS: &[(&str, Arity)] = &[
    ("--alias", Arity::Value),
    ("--align", Arity::Value),
    ("--allow-move", Arity::Switch),
    ("--chunk", Arity::Value),
    ("--discard-replay", Arity::Switch),
    ("--dry-run", Arity::Switch),
    ("--end", Arity::Value),
    ("--fs-only", Arity::Switch),
    ("--grow-lv", Arity::Switch),
    ("--grow-to-end", Arity::Switch),
    ("--json", Arity::Switch),
    ("--keep-partuuid", Arity::Switch),
    ("--label", Arity::Value),
    ("--lv", Arity::Value),
    ("--name", Arity::Value),
    ("--no-fs", Arity::Switch),
    ("--overwrite-data", Arity::Switch),
    ("--part-number", Arity::Value),
    ("--root", Arity::Value),
    ("--random", Arity::Switch),
    ("--sector-size", Arity::Value),
    ("--start", Arity::Value),
    ("--table", Arity::Value),
    ("--type-guid", Arity::Value),
    ("--yes", Arity::Switch),
];

/// 一个选项的取值形状；未声明时返回 `None`。
pub fn arity(option: &str) -> Option<Arity> {
    OPTIONS
        .iter()
        .find(|(name, _)| *name == option)
        .map(|(_, arity)| *arity)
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
}

impl CommandDef {
    /// 该命令声明的全部选项：形态选项与公共选项的并集，按名字排序。
    ///
    /// 解析的白名单、帮助的选项列表与生成的参考文档都读这一个并集。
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
        )],
        common_options: &["--sector-size"],
        hyphen_values: &[],
        effect: Effect::ReadOnly,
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
        )],
        common_options: &["--alias"],
        hyphen_values: &[],
        effect: Effect::ReadOnly,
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
        )],
        common_options: &["--alias"],
        hyphen_values: &[],
        effect: Effect::ReadOnly,
    },
    CommandDef {
        name: "records show",
        parse: parse_records,
        group: Group::Everyday,
        summary: "show the recovery record site of a target",
        variants: &[variant("<TARGET>", &[], &[], TargetSuffix::Whole, true)],
        common_options: &["--alias"],
        hyphen_values: &[],
        effect: Effect::ReadOnly,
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
        )],
        common_options: &["--alias", "--sector-size", "--yes"],
        hyphen_values: &[],
        effect: Effect::Write,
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
        )],
        common_options: &["--alias", "--sector-size", "--yes"],
        hyphen_values: &[],
        effect: Effect::Write,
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
        )],
        common_options: &["--alias", "--sector-size", "--yes"],
        hyphen_values: &[],
        effect: Effect::Write,
    },
    CommandDef {
        name: "resize",
        parse: parse_resize,
        group: Group::Everyday,
        summary: "resize a partition and its filesystem",
        variants: &[
            variant(
                "<TARGET>[:N] <SIZE> [--allow-move] [--chunk N] [--grow-lv] [--lv NAME] [--no-fs] --yes",
                &["--allow-move", "--chunk", "--dry-run", "--grow-lv", "--lv"],
                &[],
                TargetSuffix::Any,
                true,
            ),
            variant(
                "<TARGET>:N --end LBA [--align A] [--no-fs] --yes",
                &["--dry-run", "--end", "--align"],
                &[Selector::Flag("--end")],
                TargetSuffix::Partition,
                false,
            ),
            variant(
                "<TARGET>:N --grow-to-end [--align A] [--no-fs] --yes",
                &["--dry-run", "--grow-to-end", "--align"],
                &[Selector::Flag("--grow-to-end")],
                TargetSuffix::Partition,
                false,
            ),
            variant(
                "<TARGET>:N --fs-only --yes",
                &["--fs-only"],
                &[
                    Selector::Flag("--fs-only"),
                    Selector::Target(TargetSuffix::Partition),
                ],
                TargetSuffix::Partition,
                false,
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
            ),
        ],
        common_options: &["--no-fs", "--alias", "--sector-size", "--yes"],
        hyphen_values: &[1],
        effect: Effect::Write,
    },
    CommandDef {
        name: "move",
        parse: parse_move,
        group: Group::Everyday,
        summary: "relocate a partition",
        variants: &[variant(
            "<TARGET>:N --start <LBA|end|align> [--chunk N] --yes [--align A]",
            &["--align", "--chunk", "--start"],
            &[],
            TargetSuffix::Partition,
            true,
        )],
        common_options: &["--alias", "--sector-size", "--yes"],
        hyphen_values: &[],
        effect: Effect::Write,
    },
    CommandDef {
        name: "copy",
        parse: parse_copy,
        group: Group::Everyday,
        summary: "copy a partition to a new location and add its entry",
        variants: &[variant(
            "<TARGET>:N --start <LBA|end> [--chunk N] --yes [--align A] [--name S] [--keep-partuuid]",
            &["--align", "--chunk", "--keep-partuuid", "--name", "--start"],
            &[],
            TargetSuffix::Partition,
            true,
        )],
        common_options: &["--alias", "--sector-size", "--yes"],
        hyphen_values: &[],
        effect: Effect::Write,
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
        )],
        common_options: &["--alias", "--sector-size", "--yes"],
        hyphen_values: &[],
        effect: Effect::Write,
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
            ),
            variant(
                "<TARGET>:N uuid [U] --yes [--random]",
                &[],
                &[Selector::Positional {
                    index: 1,
                    literal: "uuid",
                }],
                TargetSuffix::Partition,
                false,
            ),
            variant(
                "<TARGET>:N flag F on|off --yes [--type-guid G]",
                &["--type-guid"],
                &[Selector::Positional {
                    index: 1,
                    literal: "flag",
                }],
                TargetSuffix::Partition,
                false,
            ),
            variant(
                "<TARGET>:N type GUID|0xXX --yes",
                &[],
                &[Selector::Positional {
                    index: 1,
                    literal: "type",
                }],
                TargetSuffix::Partition,
                false,
            ),
        ],
        common_options: &["--alias", "--random", "--sector-size", "--yes"],
        hyphen_values: &[],
        effect: Effect::Write,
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
        )],
        common_options: &["--sector-size"],
        hyphen_values: &[],
        effect: Effect::ReadOnly,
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
        )],
        common_options: &["--alias", "--sector-size", "--yes"],
        hyphen_values: &[],
        effect: Effect::Write,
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
        )],
        common_options: &["--alias", "--sector-size", "--yes"],
        hyphen_values: &[],
        effect: Effect::Write,
    },
    CommandDef {
        name: "add",
        parse: parse_add,
        group: Group::LowLevel,
        summary: "add a partition; --type-guid is required",
        variants: &[variant(
            "<TARGET> SIZE --type-guid G [--start LBA] [--align A] [--part-number N] [--name S] [--dry-run] --yes",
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
        )],
        common_options: &["--alias", "--sector-size", "--yes"],
        hyphen_values: &[],
        effect: Effect::Write,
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

/// 命令面 JSON：供守卫用例逐项核对命令声明。
///
/// 结构固定为 `{"commands":[{"name","effect","common_options","variants":[...]}]}`；
/// 每个形态带 `syntax`、`options`、`selectors`、`target`、`default` 与
/// `syntax_only_options`。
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
                        .collect();
                    options.sort();

                    let mut selectors: Vec<String> = variant
                        .selects
                        .iter()
                        .map(|selector| selector.describe())
                        .collect();
                    selectors.sort();

                    let mut mentioned: Vec<String> = options_in_syntax(variant.syntax);
                    mentioned.retain(|option| !variant.options.contains(&option.as_str()));
                    mentioned.sort();
                    mentioned.dedup();

                    serde_json::json!({
                        "syntax": variant.syntax,
                        "options": options,
                        "selectors": selectors,
                        "target": target_name(variant.target),
                        "default": variant.default,
                        "syntax_only_options": mentioned,
                    })
                })
                .collect();

            let mut common: Vec<&str> = command.common_options.to_vec();
            common.sort();

            serde_json::json!({
                "name": command.name,
                "effect": command.effect.as_str(),
                "common_options": common,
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

/// 语法串里出现的选项，去掉 `--yes`。
fn options_in_syntax(syntax: &str) -> Vec<String> {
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
        for (option, _) in OPTIONS {
            assert!(
                COMMANDS.iter().any(|command| command.accepts(option)),
                "选项 {option} 声明了形状，却没有任何命令使用"
            );
        }
    }

    #[test]
    fn add_declares_its_type_as_required() {
        let add = find("add").expect("add 已声明");
        assert!(add.summary.contains("--type-guid is required"));
        let syntax = add.variants[0].syntax;
        assert!(syntax.contains("SIZE --type-guid G "), "{syntax}");
        assert!(!syntax.contains("[--type-guid G]"), "{syntax}");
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
        for (option, _) in OPTIONS {
            assert!(!seen.contains(option), "选项 {option} 重复声明");
            seen.push(*option);
        }
    }
}
