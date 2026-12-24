//! 探测裸 `bool` 的消费方向 Census。
//!
//! `tool_available` / `filesystem_ready` / `is_directory` 仍返回裸 `bool`：其中
//! 前两者的不可用结论与目录标记按各自语义消费。本闸登记 `src/` 里每一个消费点及其允许的形态，
//! 保证 `false` 只流向报错、拒绝、降级或采集入三态快照；新增一处"探测不可用就继续写"
//! 的裸用会因为不在登记表里而报红。
//!
//! 形态按代码结构判定，不按一行里出现某个词判定：
//!
//! - `NegatedErr`：`!platform.<probe>(...)` 作为守卫，分支返回 `Err`/拒绝/缺失结果。
//! - `TupleCollected`：结果收进 `(program, bool)` 采集元组，由判定层把 `false` 落成工具缺失。
//! - `MatchGuard`：匹配守卫为真才走原生路径，否则降级载体或报不支持。
//! - `CapabilityArgument`：作为 `capability_refusal(` 的入参，块设备且不可用时拒绝。
//! - `KindPredicate`：`&& platform.<probe>(...)` 参与目标形态分类，不进入占用/可用判断。
//! - `DirectoryFlag`：目录是否存在的标记；记录是否可读由 `read_record` 的 `Err` 落不可用。

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

mod support;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Probe {
    ToolAvailable,
    FilesystemReady,
    IsDirectory,
}

impl Probe {
    fn call_marker(self) -> &'static str {
        match self {
            Probe::ToolAvailable => ".tool_available(",
            Probe::FilesystemReady => ".filesystem_ready(",
            Probe::IsDirectory => ".is_directory(",
        }
    }

    fn name(self) -> &'static str {
        match self {
            Probe::ToolAvailable => "tool_available",
            Probe::FilesystemReady => "filesystem_ready",
            Probe::IsDirectory => "is_directory",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Form {
    NegatedErr,
    TupleCollected,
    MatchGuard,
    CapabilityArgument,
    KindPredicate,
    DirectoryFlag,
}

struct Site {
    path: &'static str,
    probe: Probe,
    form: Form,
    /// 定位该消费点的稳定片段（去注释/字面量后的代码里仍须出现）。
    anchor: &'static str,
}

/// 全部已知消费点。平台 trait 定义与各实现里的 `fn <probe>(...)` 是探测本体，不计入。
const SITES: &[Site] = &[
    // tool_available —— 取反即报错/缺失
    Site {
        path: "src/app/lvm/mod.rs",
        probe: Probe::ToolAvailable,
        form: Form::NegatedErr,
        anchor: "!platform.tool_available(program)",
    },
    Site {
        path: "src/app/execute/diagnose.rs",
        probe: Probe::ToolAvailable,
        form: Form::NegatedErr,
        anchor: "!platform.tool_available(query.program)",
    },
    // tool_available —— 匹配守卫：真走原生，否则降级载体/不支持
    Site {
        path: "src/app/execute/filesystem/online.rs",
        probe: Probe::ToolAvailable,
        form: Form::MatchGuard,
        anchor: "if platform.tool_available(program)",
    },
    // tool_available —— 采集进 (program, bool) 元组
    Site {
        path: "src/app/observe/edit.rs",
        probe: Probe::ToolAvailable,
        form: Form::TupleCollected,
        anchor: ".map(|program| (program, platform.tool_available(program)))",
    },
    Site {
        path: "src/app/observe/filesystem.rs",
        probe: Probe::ToolAvailable,
        form: Form::TupleCollected,
        anchor: ".map(|program| (program, platform.tool_available(program)))",
    },
    Site {
        path: "src/app/observe/filesystem.rs",
        probe: Probe::ToolAvailable,
        form: Form::TupleCollected,
        anchor: ".map(|program| (program, platform.tool_available(program)))",
    },
    Site {
        path: "src/app/observe/resize.rs",
        probe: Probe::ToolAvailable,
        form: Form::TupleCollected,
        anchor: ".map(|program| (program, platform.tool_available(program)))",
    },
    Site {
        path: "src/app/observe/resize.rs",
        probe: Probe::ToolAvailable,
        form: Form::TupleCollected,
        anchor: ".map(|program| (program, platform.tool_available(program)))",
    },
    Site {
        path: "src/app/observe/resize.rs",
        probe: Probe::ToolAvailable,
        form: Form::TupleCollected,
        anchor: "tools.push((program, platform.tool_available(program)))",
    },
    Site {
        path: "src/app/readback.rs",
        probe: Probe::ToolAvailable,
        form: Form::NegatedErr,
        anchor: "!platform.tool_available(program)",
    },
    Site {
        path: "src/app/execute/filesystem/mod.rs",
        probe: Probe::ToolAvailable,
        form: Form::NegatedErr,
        anchor: "!platform.tool_available(probe_program)",
    },
    Site {
        path: "src/app/execute/filesystem/mod.rs",
        probe: Probe::ToolAvailable,
        form: Form::NegatedErr,
        anchor: "!platform.tool_available(read_program)",
    },
    // filesystem_ready —— 只作 capability_refusal 入参
    Site {
        path: "src/app/execute/filesystem/mod.rs",
        probe: Probe::FilesystemReady,
        form: Form::CapabilityArgument,
        anchor: "platform.filesystem_ready(target)",
    },
    // is_directory —— 取反报错
    Site {
        path: "src/app/cli/mod.rs",
        probe: Probe::IsDirectory,
        form: Form::NegatedErr,
        anchor: "!platform.is_directory(root)",
    },
    // is_directory —— 形态分类谓词
    Site {
        path: "src/app/observe/filesystem.rs",
        probe: Probe::IsDirectory,
        form: Form::KindPredicate,
        anchor: "&& platform.is_directory(path)",
    },
    Site {
        path: "src/app/observe/resize.rs",
        probe: Probe::IsDirectory,
        form: Form::KindPredicate,
        anchor: "&& platform.is_directory(path)",
    },
    // is_directory —— 记录目录存在标记
    Site {
        path: "src/app/observe/records.rs",
        probe: Probe::IsDirectory,
        form: Form::DirectoryFlag,
        anchor: "let directory_exists = platform.is_directory(&directory)",
    },
];

#[test]
fn every_probe_consumer_is_registered_in_a_refusal_direction() {
    let base = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut errors = Vec::new();
    let sources = support::rust_sources(base, false, &mut errors)
        .unwrap_or_else(|errors| panic!("{}", errors.join("\n")));
    audit(&sources, base).unwrap_or_else(|errors| panic!("{}", errors.join("\n")));
}

fn audit(sources: &[(PathBuf, String)], base: &Path) -> Result<(), Vec<String>> {
    let mut errors = Vec::new();

    // 登记表按 (文件, 探针) 归集。
    let mut registered: BTreeMap<(&str, Probe), Vec<&Site>> = BTreeMap::new();
    for site in SITES {
        registered
            .entry((site.path, site.probe))
            .or_default()
            .push(site);
    }

    for (path, source) in sources {
        let code = support::code_only(source);
        let relative = path
            .strip_prefix(base)
            .unwrap_or(path)
            .to_string_lossy()
            .replace('\\', "/");

        for probe in [
            Probe::ToolAvailable,
            Probe::FilesystemReady,
            Probe::IsDirectory,
        ] {
            let actual = count_platform_calls(&code, probe);
            let expected = registered
                .get(&(relative.as_str(), probe))
                .map(|sites| sites.len())
                .unwrap_or(0);

            if actual != expected {
                errors.push(format!(
                    "{} 的 {} 消费点登记 {} 处，源码实际 {} 处；新增裸用必须先登记其拒绝/降级形态",
                    relative,
                    probe.name(),
                    expected,
                    actual
                ));
                continue;
            }

            // 已登记的每一处都要能在代码里找到自己的锚点；锚点缺失说明形态漂移。
            if let Some(sites) = registered.get(&(relative.as_str(), probe)) {
                for site in sites {
                    if !code.contains(site.anchor) {
                        errors.push(format!(
                            "{} 的 {} 登记形态 {:?}，但代码里找不到锚点 `{}`",
                            relative,
                            probe.name(),
                            site.form,
                            site.anchor
                        ));
                    }
                }
            }
        }
    }

    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors)
    }
}

/// 统计 `platform.<probe>(...)` 调用；排除 `fn <probe>(...)` 定义本体。
fn count_platform_calls(code: &str, probe: Probe) -> usize {
    let marker = probe.call_marker();
    let mut count = 0;
    let mut from = 0;
    while let Some(at) = code[from..].find(marker) {
        let absolute = from + at;
        let before = code[..absolute].chars().next_back();
        let is_definition = before == Some('n') && code[..absolute].ends_with("fn ");
        if !is_definition {
            count += 1;
        }
        from = absolute + marker.len();
    }
    count
}
