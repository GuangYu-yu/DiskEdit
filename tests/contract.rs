//! 命令面契约：声明的形状、进程级出口与退出码映射。

use std::collections::BTreeSet;
use std::ffi::OsString;
use std::path::PathBuf;

use diskedit::app::cli::{declare, declared_entries};
use diskedit::app::decide::Refusal;
use diskedit::app::execute::{FailureKind, Outcome};
use diskedit::app::report::exit;

mod support;

fn run(arguments: &[&str]) -> u8 {
    let args: Vec<OsString> = std::iter::once("diskedit")
        .chain(arguments.iter().copied())
        .map(OsString::from)
        .collect();
    diskedit::app::run(args)
}

/// 进程级捕获：退出码与两路输出都要能看，成因不能只靠退出码推断。
fn capture(arguments: &[&str]) -> (u8, String, String) {
    let output = support::process::diskedit("contract-cli")
        .args(arguments)
        .output()
        .expect("运行被测二进制");
    (
        u8::try_from(output.status.code().expect("子进程应正常退出")).expect("退出码在 0..=255"),
        String::from_utf8_lossy(&output.stdout).into_owned(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )
}

/// 一个确定不存在的路径；只用于"读不到"的性质，不依赖宿主身份后端。
fn missing_target() -> PathBuf {
    std::env::temp_dir().join(format!(
        "diskedit-missing-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|value| value.as_nanos())
            .unwrap_or_default()
    ))
}

/// 读不到不等于空列表：缺失目标必须拒绝，而不是降级成成功 + 空列表。拒绝文案
/// 来自本工具（`refused:`），不依赖操作系统的错误串。
#[test]
fn a_missing_target_is_not_an_empty_list() {
    let missing = missing_target();
    let path = missing.to_str().expect("临时路径可表示");
    for argv in [
        vec!["records", "list", path],
        vec!["records", "show", path],
        vec![
            "records",
            "verify",
            path,
            "00000000000000000000000000000000",
        ],
    ] {
        let (code, stdout, stderr) = capture(&argv);
        assert_eq!(
            code,
            exit::REFUSED,
            "{argv:?} 必须拒绝而不是把读不到当作空：{stderr}"
        );
        assert!(
            stdout.trim().is_empty(),
            "{argv:?} 不得输出空列表：{stdout}"
        );
        assert!(
            stderr.starts_with("refused:"),
            "{argv:?} 的拒绝成因应来自本工具：{stderr}"
        );
    }
    support::evidence::record(&support::evidence::Run {
        gate: "contract",
        anchors: &["tests/contract.rs::a_missing_target_is_not_an_empty_list"],
        executor: "cargo-test",
        acceleration: "none",
        passed: 1,
        failed: 0,
        skipped: 0,
        not_applicable: None,
        no_network: false,
    });
}

/// 显式根目录缺失时，拒绝与否不取决于宿主身份后端：只要给了根目录，就只核对
/// 根目录本身。目录不存在与被文件占住都必须拒绝。
#[test]
fn a_missing_root_is_refused_everywhere() {
    let missing = missing_target();
    let missing_text = missing.to_str().expect("临时路径可表示");
    let (code, stdout, stderr) = capture(&["records", "list", "--root", missing_text]);
    assert_eq!(code, exit::REFUSED, "{stderr}");
    assert!(stdout.trim().is_empty(), "不得输出空列表：{stdout}");
    assert!(stderr.starts_with("refused:"), "{stderr}");
    assert!(
        stderr.contains("does not exist or is not a directory"),
        "拒绝应说明根目录不成立：{stderr}"
    );

    let file = missing_target();
    std::fs::write(&file, b"not a directory").expect("占位文件可写");
    let file_text = file.to_str().expect("临时路径可表示");
    let (code, stdout, stderr) = capture(&["records", "list", "--root", file_text]);
    assert_eq!(code, exit::REFUSED, "{stderr}");
    assert!(stdout.trim().is_empty(), "不得输出空列表：{stdout}");
    assert!(stderr.starts_with("refused:"), "{stderr}");
    drop(std::fs::remove_file(&file));

    support::evidence::record(&support::evidence::Run {
        gate: "contract",
        anchors: &["tests/contract.rs::a_missing_root_is_refused_everywhere"],
        executor: "cargo-test",
        acceleration: "none",
        passed: 1,
        failed: 0,
        skipped: 0,
        not_applicable: None,
        no_network: false,
    });
}

#[test]
fn command_surface_has_sixteen_named_entries() {
    let names: Vec<&str> = declared_entries().collect();
    assert_eq!(names.len(), 16);
    let unique: BTreeSet<&str> = names.iter().copied().collect();
    assert_eq!(unique.len(), names.len(), "命令名不得重复");
    for expected in [
        "layout",
        "records list",
        "records verify",
        "records show",
        "undo",
        "replay",
        "release",
        "resize",
        "move",
        "copy",
        "delete",
        "set",
        "check",
        "mkfs",
        "new",
        "add",
    ] {
        assert!(unique.contains(expected), "命令面缺少 {expected}");
    }
}

#[test]
fn exported_surface_has_the_documented_shape() {
    let document: serde_json::Value =
        serde_json::from_str(&declare::surface_json()).expect("命令面应是合法 JSON");
    let commands = document["commands"]
        .as_array()
        .expect("命令面应有 commands 数组");
    assert_eq!(commands.len(), 16);
    for command in commands {
        assert!(command["name"].is_string());
        assert!(matches!(
            command["effect"].as_str(),
            Some("read-only" | "write")
        ));
        assert!(command["common_options"].is_array());
        let variants = command["variants"].as_array().expect("variants 应为数组");
        assert!(!variants.is_empty(), "{} 没有形态", command["name"]);
        for variant in variants {
            assert!(variant["syntax"].is_string());
            let options: BTreeSet<&str> = variant["options"]
                .as_array()
                .expect("options 数组")
                .iter()
                .map(|option| option.as_str().expect("选项名"))
                .collect();
            assert!(variant["selectors"].is_array());
            assert!(matches!(
                variant["target"].as_str(),
                Some("Any" | "Whole" | "Partition")
            ));
            assert!(variant["default"].is_boolean());
            let syntax_only: Vec<&str> = variant["syntax_only_options"]
                .as_array()
                .expect("syntax_only_options 数组")
                .iter()
                .map(|option| option.as_str().expect("选项名"))
                .collect();
            for option in &syntax_only {
                assert!(
                    !options.contains(option),
                    "{} 的 syntax_only_options 不得与已接受选项 {option} 重叠：{variant}",
                    command["name"]
                );
            }
            let domains = variant["value_domains"]
                .as_object()
                .expect("value_domains 对象");
            for (option, domain) in domains {
                assert!(
                    options.contains(option.as_str()),
                    "{} 的 value_domains 含未接受选项 {option}",
                    command["name"]
                );
                assert!(
                    domain.as_str().is_some_and(|text| !text.trim().is_empty()),
                    "{} 的 value_domains[{option}] 不得为空：{domain}",
                    command["name"]
                );
            }
            if command["name"] == "layout" {
                assert!(options.contains("--sector-size"));
                assert!(
                    !syntax_only.contains(&"--sector-size"),
                    "layout 的公共选项 --sector-size 不是 syntax-only：{variant}"
                );
                assert!(
                    !domains.contains_key("--json"),
                    "开关 --json 不应带取值域：{variant}"
                );
            }
            if command["name"] == "add" {
                assert_eq!(
                    domains.get("--start").and_then(serde_json::Value::as_str),
                    Some("LBA")
                );
            }
            if command["name"] == "copy" {
                assert_eq!(
                    domains.get("--start").and_then(serde_json::Value::as_str),
                    Some("LBA|end")
                );
            }
            if command["name"] == "move" {
                assert_eq!(
                    domains.get("--start").and_then(serde_json::Value::as_str),
                    Some("LBA|end|align")
                );
            }
        }
    }
}

#[test]
fn help_and_usage_choose_the_documented_process_codes() {
    assert_eq!(run(&[]), exit::USAGE);
    assert_eq!(run(&["--help"]), exit::SUCCESS);
    assert_eq!(run(&["-h"]), exit::SUCCESS);
    assert_eq!(run(&["help"]), exit::SUCCESS);
    assert_eq!(run(&["--version"]), exit::SUCCESS);
    assert_eq!(run(&["-V"]), exit::SUCCESS);
    assert_eq!(run(&["bogus"]), exit::USAGE);
    assert_eq!(run(&["help", "layout"]), exit::SUCCESS);
    assert_eq!(run(&["help", "records", "list"]), exit::SUCCESS);
    assert_eq!(run(&["layout", "--help"]), exit::SUCCESS);
    assert_eq!(run(&["--help", "layout"]), exit::SUCCESS);
    assert_eq!(run(&["help", "bogus"]), exit::USAGE);
    assert_eq!(run(&["help", "records"]), exit::USAGE);
}

#[test]
fn outcomes_and_refusals_map_to_the_seven_codes() {
    let codes = [
        exit::SUCCESS,
        exit::INTERNAL,
        exit::USAGE,
        exit::REFUSED,
        exit::ENVIRONMENT,
        exit::PARTIAL,
        exit::UNSUPPORTED,
    ];
    assert_eq!(codes, [0, 1, 2, 3, 4, 5, 6]);

    assert_eq!(exit::exit_of(&Outcome::completed()), exit::SUCCESS);
    assert_eq!(
        exit::exit_of(&Outcome::unwritten(FailureKind::Refused, "no")),
        exit::REFUSED
    );
    assert_eq!(
        exit::exit_of(&Outcome::unwritten(FailureKind::Unsupported, "no")),
        exit::UNSUPPORTED
    );
    assert_eq!(
        exit::exit_of(&Outcome::unwritten(FailureKind::FailedBeforeWrite, "no")),
        exit::ENVIRONMENT
    );
    assert_eq!(exit::exit_of(&Outcome::needs_recovery("no")), exit::PARTIAL);
    assert_eq!(
        exit::exit_of_refusal(&Refusal::ConfirmationRequired),
        exit::USAGE
    );
    assert_eq!(exit::exit_of_refusal(&Refusal::TableMissing), exit::REFUSED);
    assert_eq!(
        exit::exit_of_refusal(&Refusal::PlatformCannotRunTools {
            why: "no tools on this host".to_owned()
        }),
        exit::UNSUPPORTED
    );
}
