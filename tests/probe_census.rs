//! R9 探测裸 bool 的消费方向 Census。
//!
//! `tool_available` / `filesystem_ready` / `is_directory` / `is_partition_node` 仍返回
//! 裸 `bool`：探测失败折成 `false`。本闸登记 `src/` 里每一个消费点及其允许的形态，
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
//! - `SnapshotCapture`：`let <field> = platform.<probe>(...)` 采集进快照字段。
//! - `DirectoryFlag`：目录是否存在的标记；记录是否可读由 `read_record` 的 `Err` 落不可用。
//! - `DecisionGuard`：读快照字段 `snapshot.is_partition_node`，为真即返回拒绝。
//! - `EligibilityGuard`：读快照字段参与资格排除，不满足资格返回 `None`。

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

mod support;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Probe {
    ToolAvailable,
    FilesystemReady,
    IsDirectory,
    IsPartitionNode,
}

impl Probe {
    fn call_marker(self) -> &'static str {
        match self {
            Probe::ToolAvailable => ".tool_available(",
            Probe::FilesystemReady => ".filesystem_ready(",
            Probe::IsDirectory => ".is_directory(",
            Probe::IsPartitionNode => ".is_partition_node(",
        }
    }

    fn name(self) -> &'static str {
        match self {
            Probe::ToolAvailable => "tool_available",
            Probe::FilesystemReady => "filesystem_ready",
            Probe::IsDirectory => "is_directory",
            Probe::IsPartitionNode => "is_partition_node",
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
    SnapshotCapture,
    DirectoryFlag,
    DecisionGuard,
    EligibilityGuard,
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
        anchor: "vec![(program, platform.tool_available(program))]",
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
        anchor: "tools.push((program, platform.tool_available(program)))",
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
    // is_partition_node —— 采集进快照字段
    Site {
        path: "src/app/observe/edit.rs",
        probe: Probe::IsPartitionNode,
        form: Form::SnapshotCapture,
        anchor: "let is_partition_node = platform.is_partition_node(&target.path)",
    },
    Site {
        path: "src/app/observe/filesystem.rs",
        probe: Probe::IsPartitionNode,
        form: Form::SnapshotCapture,
        anchor: "let is_partition_node = platform.is_partition_node(&target.path)",
    },
    Site {
        path: "src/app/observe/new.rs",
        probe: Probe::IsPartitionNode,
        form: Form::SnapshotCapture,
        anchor: "let is_partition_node = platform.is_partition_node(&target.path)",
    },
    Site {
        path: "src/app/observe/snapshot.rs",
        probe: Probe::IsPartitionNode,
        form: Form::SnapshotCapture,
        anchor: "let is_partition_node = platform.is_partition_node(&target.path)",
    },
    Site {
        path: "src/app/observe/resize.rs",
        probe: Probe::IsPartitionNode,
        form: Form::SnapshotCapture,
        anchor: "let is_partition_node = platform.is_partition_node(&target.path)",
    },
    // is_partition_node —— 快照字段在判定层守卫/资格排除
    Site {
        path: "src/app/decide/command/edit.rs",
        probe: Probe::IsPartitionNode,
        form: Form::DecisionGuard,
        anchor: "if snapshot.is_partition_node",
    },
    Site {
        path: "src/app/decide/command/new.rs",
        probe: Probe::IsPartitionNode,
        form: Form::DecisionGuard,
        anchor: "if snapshot.is_partition_node",
    },
    Site {
        path: "src/app/decide/admission/undo.rs",
        probe: Probe::IsPartitionNode,
        form: Form::DecisionGuard,
        anchor: "if snapshot.is_partition_node",
    },
    Site {
        path: "src/app/decide/command/filesystem.rs",
        probe: Probe::IsPartitionNode,
        form: Form::DecisionGuard,
        anchor: "if snapshot.is_partition_node",
    },
    Site {
        path: "src/app/decide/command/resize/mod.rs",
        probe: Probe::IsPartitionNode,
        form: Form::DecisionGuard,
        anchor: "if snapshot.is_partition_node",
    },
    Site {
        path: "src/app/decide/command/resize/pv.rs",
        probe: Probe::IsPartitionNode,
        form: Form::EligibilityGuard,
        anchor: "snapshot.is_partition_node",
    },
];

#[test]
fn every_probe_consumer_is_registered_in_a_refusal_direction() {
    let base = Path::new(env!("CARGO_MANIFEST_DIR"));
    let sources = rust_sources(base).unwrap_or_else(|errors| panic!("{}", errors.join("\n")));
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
            Probe::IsPartitionNode,
        ] {
            let call_occurrences = count_platform_calls(&code, probe);
            let field_occurrences = if probe == Probe::IsPartitionNode {
                count_snapshot_field_reads(&code)
            } else {
                0
            };
            let expected = registered
                .get(&(relative.as_str(), probe))
                .map(|sites| sites.len())
                .unwrap_or(0);
            let actual = call_occurrences + field_occurrences;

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

/// 统计快照字段读取 `snapshot.is_partition_node`（不带调用括号）。
fn count_snapshot_field_reads(code: &str) -> usize {
    let marker = ".is_partition_node";
    let mut count = 0;
    let mut from = 0;
    while let Some(at) = code[from..].find(marker) {
        let absolute = from + at;
        let after = code[absolute + marker.len()..].chars().next();
        // 字段读取后面不是 `(`；`platform.is_partition_node(` 已计入平台调用。
        if after != Some('(') {
            count += 1;
        }
        from = absolute + marker.len();
    }
    count
}

/// 生产源码：`src` 与各 crate 的 `src`；读不到任何一处都是错误，不当作空。
fn rust_sources(base: &Path) -> Result<Vec<(PathBuf, String)>, Vec<String>> {
    let mut errors = Vec::new();
    let roots = support::root_src_and_crate_srcs(base, &mut errors);
    let mut files = support::collect_text(&roots, &support::WalkOptions::rust_text_track_errors())?;
    files.sort_by(|left, right| left.0.cmp(&right.0));
    Ok(files)
}
