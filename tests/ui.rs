//! 编译期契约：凭据、身份与令牌的禁用构造必须被编译器拒绝。
//!
//! 这里核对错误码与拒绝对象，不比较完整诊断排版。行号、下划线、辅助说明和
//! `impl` 折叠方式会随 rustc 版本变化，它们不是契约；用例是否在预期边界被拒绝才是。

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

mod support;

struct Case {
    file: &'static str,
    code: &'static str,
    /// 诊断必须提到的类型或方法，防止同一错误码来自无关位置。
    subject: &'static [&'static str],
}

const CASES: &[Case] = &[
    Case {
        file: "cleanup_permit_cannot_be_forged",
        code: "E0423",
        subject: &["CleanupPermit"],
    },
    Case {
        file: "confirmed_plan_cannot_be_cloned",
        code: "E0277",
        subject: &["ConfirmedPlan", "Clone"],
    },
    Case {
        file: "confirmed_plan_cannot_be_forged",
        code: "E0451",
        subject: &["ConfirmedPlan"],
    },
    Case {
        file: "declared_identity_cannot_be_forged",
        code: "E0423",
        subject: &["DeclaredIdentity"],
    },
    Case {
        file: "facts_are_not_option",
        code: "E0308",
        subject: &["Observation", "Option"],
    },
    Case {
        file: "gate_pass_cannot_be_forged",
        code: "E0451",
        subject: &["GatePass"],
    },
    Case {
        file: "invalid_sector_size_is_not_constructible",
        code: "E0308",
        subject: &["SectorSize", "u64"],
    },
    Case {
        file: "mint_cannot_be_constructed",
        code: "E0624",
        subject: &["Mint", "new"],
    },
    Case {
        file: "missing_fact_is_not_defaulted",
        code: "E0308",
        subject: &["Occupancy", "Probe"],
    },
    Case {
        file: "outcome_cannot_be_forged",
        code: "E0451",
        subject: &["Outcome"],
    },
    Case {
        file: "outcome_has_no_public_terminal_constructor",
        code: "E0599",
        subject: &["Outcome", "completed"],
    },
    Case {
        file: "recorded_cannot_be_cloned",
        code: "E0277",
        subject: &["Recorded", "Clone"],
    },
    Case {
        file: "role_caller_cannot_use_other_roles",
        code: "E0599",
        subject: &["RecordStore", "open_target"],
    },
    Case {
        file: "write_plan_requires_context",
        code: "E0061",
        subject: &["Plan::write"],
    },
    Case {
        file: "write_plan_rejects_unusable_identity",
        code: "E0277",
        subject: &["WriteIdentity", "Fingerprint"],
    },
];

#[test]
fn compile_failures_reject_the_intended_boundary() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let ui = root.join("tests/ui");
    assert_registry_covers_every_fixture(&ui);

    let project = prepare_project(&root, &ui);
    let output = support::process::cargo("ui-contract-check")
        .current_dir(&project)
        .args([
            "check",
            "--locked",
            "--bins",
            "--keep-going",
            "--message-format=json",
        ])
        .env("CARGO_TARGET_DIR", root.join("target/ui-contract-target"))
        .env("CARGO_NET_OFFLINE", "true")
        .output()
        .expect("运行 cargo check");

    // 全部用例都应编译失败； cargo 本身成功意味着至少一个禁用构造获得了通过。
    assert!(
        !output.status.success(),
        "至少一个编译失败用例意外通过：\n{}",
        String::from_utf8_lossy(&output.stderr)
    );

    let mut diagnostics: BTreeMap<String, Vec<Diagnostic>> = BTreeMap::new();
    for line in String::from_utf8_lossy(&output.stdout).lines() {
        let Ok(message) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        if message["reason"] != "compiler-message" || message["message"]["level"] != "error" {
            continue;
        }
        let target = message["target"]["name"].as_str().unwrap_or_default();
        let code = message["message"]["code"]["code"]
            .as_str()
            .unwrap_or_default()
            .to_owned();
        let rendered = message["message"]["rendered"]
            .as_str()
            .unwrap_or_default()
            .to_owned();
        diagnostics
            .entry(target.to_owned())
            .or_default()
            .push(Diagnostic { code, rendered });
    }

    let mut problems = Vec::new();
    for case in CASES {
        let Some(errors) = diagnostics.get(case.file) else {
            problems.push(format!(
                "{}：没有取得编译器诊断\n{}",
                case.file,
                String::from_utf8_lossy(&output.stderr)
            ));
            continue;
        };
        if errors.is_empty() {
            problems.push(format!("{}：没有编译错误", case.file));
            continue;
        }
        if let Some(unexpected) = errors.iter().find(|error| error.code != case.code) {
            problems.push(format!(
                "{}：预期 {}，出现了 {}：\n{}",
                case.file, case.code, unexpected.code, unexpected.rendered
            ));
        }
        let rendered = errors
            .iter()
            .map(|error| error.rendered.as_str())
            .collect::<String>();
        for subject in case.subject {
            if !rendered.contains(subject) {
                problems.push(format!(
                    "{}：诊断没有指向 `{subject}`：\n{rendered}",
                    case.file
                ));
            }
        }
    }
    assert!(
        problems.is_empty(),
        "编译期契约未通过：\n\n{}",
        problems.join("\n\n")
    );
}

struct Diagnostic {
    code: String,
    rendered: String,
}

/// 用例目录与登记表一一对应；旧的逐字快照不得残留。
fn assert_registry_covers_every_fixture(ui: &Path) {
    let mut registered = BTreeSet::new();
    for case in CASES {
        assert!(
            registered.insert(case.file.to_owned()),
            "重复登记用例 {}",
            case.file
        );
        assert!(
            ui.join(format!("{}.rs", case.file)).is_file(),
            "登记的用例不存在：{}",
            case.file
        );
    }

    let mut present = BTreeSet::new();
    for entry in std::fs::read_dir(ui).expect("读取 UI 用例目录") {
        let path = entry.expect("UI 用例条目可读").path();
        match path.extension().and_then(|extension| extension.to_str()) {
            Some("rs") => {
                let stem = path.file_stem().expect("用例有文件名").to_string_lossy();
                present.insert(stem.into_owned());
            }
            Some("stderr") => panic!(
                "{} 是已淘汰的逐字诊断快照；错误码与拒绝对象由 ui.rs 登记",
                path.display()
            ),
            _ => {}
        }
    }
    let missing: Vec<&String> = present.difference(&registered).collect();
    let stale: Vec<&String> = registered.difference(&present).collect();
    assert!(
        missing.is_empty() && stale.is_empty(),
        "UI 用例与登记表不一致：未登记 {missing:?}，已失效 {stale:?}"
    );
}

/// 生成一个只包含这些二进制目标的临时 crate。源文件复制后逐字编译，避免把
/// `tests/ui` 误当成普通集成测试目标，也不让外层 workspace 接管它。
fn prepare_project(root: &Path, ui: &Path) -> PathBuf {
    let project = root.join("target/ui-contract");
    drop(std::fs::remove_dir_all(&project));
    let source = project.join("src/bin");
    std::fs::create_dir_all(&source).expect("创建 UI 检查工程");

    let root_text = toml_path(root);
    let core = root.join("crates/core");
    let core_text = toml_path(&core);
    let mut manifest = format!(
        "[package]\nname = \"ui-contract\"\nversion = \"0.0.0\"\nedition = \"2024\"\n\
         [workspace]\n\
         [dependencies]\n\
         diskedit = {{ package = \"DiskEdit\", path = \"{root_text}\" }}\n\
         diskedit-core = {{ path = \"{core_text}\" }}\n"
    );
    for case in CASES {
        std::fs::copy(
            ui.join(format!("{}.rs", case.file)),
            source.join(format!("{}.rs", case.file)),
        )
        .expect("复制 UI 用例");
        manifest.push_str(&format!(
            "\n[[bin]]\nname = \"{}\"\npath = \"src/bin/{}.rs\"\n",
            case.file, case.file
        ));
    }
    std::fs::write(project.join("Cargo.toml"), manifest).expect("写入 UI 检查清单");
    // 临时工程复用外层已解析的依赖版本。根 lock 作为版本种子拷入；cargo tree 依据索引摘要
    // 解析并写出规范化 lock（补临时根包条目、按保留锁定版本收敛），不像 cargo metadata 那样
    // 下载解析图中未被外层构建编译过的 lock 包 .crate 文件。随后 check --locked 禁止再改选版。
    std::fs::copy(root.join("Cargo.lock"), project.join("Cargo.lock"))
        .expect("复制仓库 Cargo.lock 到 UI 检查工程");
    let resolve = support::process::cargo("ui-contract-tree")
        .current_dir(&project)
        .args(["tree", "--offline", "--prefix", "none"])
        .env("CARGO_NET_OFFLINE", "true")
        .output()
        .expect("离线规范化 UI 检查工程 lock");
    assert!(
        resolve.status.success(),
        "无法在离线状态下复用根 Cargo.lock：\n{}",
        String::from_utf8_lossy(&resolve.stderr)
    );
    project
}

/// TOML 基本字符串中的路径：反斜杠、引号与控制字符必须转义。
fn toml_path(path: &Path) -> String {
    let text = path.to_str().expect("仓库路径应为 UTF-8");
    text.replace('\\', "\\\\").replace('"', "\\\"")
}
