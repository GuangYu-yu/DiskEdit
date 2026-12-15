//! 命令面的进程级契约：帮助文本、选项语法与缺参拒绝。
//!
//! 这些断言只经过真实二进制与声明表，不复制解析实现；每条用例都核对退出码、
//! 文案点名与目标字节未变。

mod fixtures;
mod support;

use std::path::Path;

use diskedit::app::cli::declare::COMMANDS;

/// 以隔离的记录根运行一次命令行。
fn run(argv: &[&str]) -> (i32, String, String) {
    let output = support::process::diskedit("cli-surface")
        .args(argv)
        .output()
        .unwrap_or_else(|error| panic!("运行 {argv:?} 失败: {error}"));
    (
        output.status.code().expect("子进程应正常退出"),
        String::from_utf8_lossy(&output.stdout).into_owned(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )
}

fn words(name: &str) -> Vec<&str> {
    name.split_whitespace().collect()
}

/// 一份只属于本用例的空白镜像。
fn blank(directory: &str) -> String {
    fixtures::prepare();
    let base = Path::new("target/fixtures/surface").join(directory);
    std::fs::create_dir_all(&base).expect("用例目录可建");
    let image = base.join("disk.img");
    std::fs::copy(Path::new(fixtures::S2_BASE).join("blank.img"), &image).expect("空白夹具可复制");
    image.to_string_lossy().into_owned()
}

fn bytes(path: &str) -> Vec<u8> {
    std::fs::read(path).expect("镜像可读")
}

#[test]
fn every_help_entry_point_renders_the_same_text() {
    for command in COMMANDS {
        let name = words(command.name);
        let mut by_help = vec!["help"];
        by_help.extend(&name);
        let mut by_flag = name.clone();
        by_flag.push("--help");
        let mut by_leading_flag = vec!["--help"];
        by_leading_flag.extend(&name);

        let (code, first, stderr) = run(&by_help);
        assert_eq!(code, 0, "`help {}` 应成功：{stderr}", command.name);
        for argv in [&by_flag[..], &by_leading_flag[..]] {
            let (code, text, stderr) = run(argv);
            assert_eq!(code, 0, "{argv:?} 应成功：{stderr}");
            assert_eq!(text, first, "{argv:?} 与 `help` 主题的文本必须一致");
        }
        let head = first.lines().next().unwrap_or_default();
        assert!(
            head.starts_with(&format!("diskedit {} ", command.name)),
            "{} 的帮助首行没有点名自身：{head}",
            command.name
        );
    }
}

#[test]
fn top_level_help_lists_every_declared_entry() {
    let (code, stdout, stderr) = run(&["--help"]);
    assert_eq!(code, 0, "{stderr}");
    for command in COMMANDS {
        assert!(
            stdout.contains(&format!("\n  {} ", command.name)),
            "顶层帮助缺少 {}：{stdout}",
            command.name
        );
    }
    assert!(
        !stdout.contains("__worker"),
        "隐藏入口不得出现在帮助里：{stdout}"
    );
}

#[test]
fn help_documents_every_declared_option() {
    for command in COMMANDS {
        let mut argv = vec!["help"];
        argv.extend(words(command.name));
        let (code, stdout, stderr) = run(&argv);
        assert_eq!(code, 0, "{stderr}");
        for option in command.options() {
            assert!(
                stdout.contains(option),
                "{} 的帮助没有列出 {option}：{stdout}",
                command.name
            );
        }
    }
}

#[test]
fn help_never_mentions_cylinder_geometry() {
    let mut text = run(&["--help"]).1;
    for command in COMMANDS {
        let mut argv = vec!["help"];
        argv.extend(words(command.name));
        text.push_str(&run(&argv).1);
    }
    let lowered = text.to_ascii_lowercase();
    for forbidden in ["cylinder", "cylinders", "chs"] {
        assert!(
            !lowered.contains(forbidden),
            "帮助出现柱面几何：{forbidden}"
        );
    }
}

#[test]
fn duplicate_flags_are_rejected_without_touching_the_target() {
    let image = blank("duplicate");
    let before = bytes(&image);

    let (code, _stdout, stderr) = run(&["layout", &image, "--json", "--json"]);
    assert_eq!(code, 2, "重复开关必须拒绝：{stderr}");
    assert!(stderr.contains("--json given more than once"), "{stderr}");

    let (code, _stdout, stderr) = run(&[
        "layout",
        &image,
        "--sector-size",
        "512",
        "--sector-size",
        "4096",
    ]);
    assert_eq!(code, 2, "重复取值班必须拒绝：{stderr}");
    assert!(stderr.contains("given more than once"), "{stderr}");

    let (code, _stdout, _stderr) = run(&[
        "copy",
        "disk.img:1",
        "--start",
        "2048",
        "--start=4096",
        "--yes",
    ]);
    assert_eq!(code, 2, "同一选项的两种写法也不能重复");

    let (code, _stdout, stderr) = run(&["new", &image, "--yes", "--yes"]);
    assert_eq!(code, 2, "重复确认开关按同一规则拒绝：{stderr}");
    assert_eq!(bytes(&image), before, "解析拒绝不得改动目标");
}

#[test]
fn a_flag_the_command_does_not_consume_is_rejected() {
    let image = blank("unconsumed");
    let before = bytes(&image);
    let (code, _stdout, stderr) = run(&["layout", &image, "--yes"]);
    assert_eq!(code, 2, "不消费的旗标必须拒绝：{stderr}");
    assert!(stderr.contains("unknown option `--yes`"), "{stderr}");
    assert_eq!(bytes(&image), before);
}

#[test]
fn option_syntax_equals_and_terminator() {
    let image = blank("syntax");
    let (code, spaced, stderr) = run(&["layout", &image, "--sector-size", "512"]);
    assert_eq!(code, 0, "{stderr}");
    let (code, joined, stderr) = run(&["layout", &image, "--sector-size=512"]);
    assert_eq!(code, 0, "内联写法等价：{stderr}");
    assert_eq!(joined, spaced);

    let (code, _stdout, stderr) = run(&["layout", &image, "--json=1"]);
    assert_eq!(code, 2, "开关带值是笔误：{stderr}");
    assert!(stderr.contains("--json takes no value"), "{stderr}");

    let (code, _stdout, stderr) = run(&["layout", "-x"]);
    assert_eq!(code, 2, "单横线笔误必须在打开目标前拒绝：{stderr}");
    assert!(stderr.contains("unknown flag `-x`"), "{stderr}");

    // `--` 之后一律是位置参数：同一个记号从旗标笔误变成目标路径。
    let (code, _stdout, stderr) = run(&["layout", "--", "-x"]);
    assert_eq!(code, 3, "`--` 之后应作为目标处理：{stderr}");
    assert!(stderr.contains("refused"), "{stderr}");

    let (code, stdout, stderr) = run(&["--version"]);
    assert_eq!(code, 0, "{stderr}");
    assert_eq!(
        stdout.trim(),
        format!("diskedit {}", env!("CARGO_PKG_VERSION"))
    );
}

#[test]
fn missing_option_values_are_named() {
    fixtures::prepare();
    let image = "disk.img";
    let cases: &[(&[&str], &str)] = &[
        (&["layout", image, "--sector-size"], "--sector-size"),
        (&["new", image, "--table"], "--table"),
        (
            &[
                "add",
                image,
                "1M",
                "--type-guid",
                "0FC63DAF-8483-4772-8E79-3D69D8477DE4",
                "--start",
            ],
            "--start",
        ),
        (
            &["move", "disk.img:1", "--start", "2048", "--chunk"],
            "--chunk",
        ),
        (
            &["copy", "disk.img:1", "--start", "2048", "--name"],
            "--name",
        ),
        (&["resize", "disk.img:1", "1G", "--chunk"], "--chunk"),
        (&["mkfs", "disk.img:1", "ext4", "--label"], "--label"),
        (&["records", "list", "--root"], "--root"),
    ];
    for (argv, flag) in cases {
        let (code, _stdout, stderr) = run(argv);
        assert_eq!(code, 2, "{argv:?} 缺值应退 2：{stderr}");
        assert!(
            stderr.starts_with(&format!("diskedit: {flag} needs a value")),
            "{argv:?} 的拒绝没有点名 {flag}：{stderr}"
        );
    }
}

#[test]
fn missing_required_arguments_are_named() {
    let cases: &[(&[&str], &str)] = &[
        (
            &["delete", "disk.img", "--yes"],
            "`delete` needs a partition",
        ),
        (&["new", "--yes"], "new needs exactly one target"),
        (&["add", "disk.img", "--yes"], "add needs <TARGET> <SIZE>"),
        (&["move", "disk.img:1", "--yes"], "`move` needs --start"),
        (&["check", "disk.img"], "check needs <TARGET>:N"),
        (&["set", "disk.img:1", "--yes"], "set needs"),
        (&["records", "verify", "disk.img"], "records verify needs"),
    ];
    for (argv, expected) in cases {
        let (code, _stdout, stderr) = run(argv);
        assert_eq!(code, 2, "{argv:?} 缺参应退 2：{stderr}");
        assert!(stderr.contains(expected), "{argv:?} 未点名缺参：{stderr}");
    }
}

#[test]
fn partition_zero_is_refused_with_a_one_based_message() {
    let (code, _stdout, stderr) = run(&["layout", "disk.img:0"]);
    assert_eq!(code, 2, "{stderr}");
    assert!(stderr.contains("partition numbers start at 1"), "{stderr}");

    let (code, _stdout, _stderr) = run(&[
        "add",
        "disk.img",
        "1M",
        "--part-number",
        "0",
        "--yes",
        "--type-guid",
        "0FC63DAF-8483-4772-8E79-3D69D8477DE4",
    ]);
    assert_eq!(code, 2);
}

#[test]
fn help_topic_accepts_exactly_a_declared_name() {
    let (code, stdout, _stderr) = run(&["help", "records", "list"]);
    assert_eq!(code, 0);
    assert!(stdout.starts_with("diskedit records list "), "{stdout}");

    // 额外位置参数不是主题的一部分：不能把任意 argv 前缀当成命令。
    let (code, _stdout, stderr) = run(&["resize", "disk.img:1", "--help"]);
    assert_eq!(code, 2, "多余位置参数应退 2：{stderr}");
    let (code, _stdout, _stderr) = run(&["--help", "layout", "--yes"]);
    assert_eq!(code, 2);
}

#[test]
fn layout_reports_the_declared_sector_size_and_total_size() {
    let image = blank("report");
    let (code, _stdout, stderr) = run(&["new", &image, "--yes"]);
    assert_eq!(code, 0, "{stderr}");
    let (code, stdout, stderr) = run(&["layout", &image, "--json"]);
    assert_eq!(code, 0, "{stderr}");
    assert!(stdout.contains("\"sector_size\":512"), "{stdout}");
    assert!(stdout.contains("\"size_bytes\":4194304"), "{stdout}");
}

#[test]
fn a_declared_sector_size_is_reported_back() {
    let image = blank("sector");
    let (code, _stdout, stderr) = run(&["new", &image, "--sector-size", "4096", "--yes"]);
    assert_eq!(code, 0, "{stderr}");
    let (code, stdout, stderr) = run(&["layout", &image, "--json"]);
    assert_eq!(code, 0, "{stderr}");
    assert!(stdout.contains("\"sector_size\":4096"), "{stdout}");
    assert!(stdout.contains("\"size_bytes\":4194304"), "{stdout}");
}

#[test]
fn new_does_not_accept_align() {
    let image = blank("new-align");
    let before = bytes(&image);
    let (code, _stdout, stderr) = run(&["new", &image, "--align", "none", "--yes"]);
    assert_eq!(code, 2, "new 不应接受 --align：{stderr}");
    assert_eq!(bytes(&image), before);
}

#[test]
fn add_alignment_defaults_to_the_first_mib_boundary() {
    let image = blank("align-default");
    run(&["new", &image, "--yes"]);
    let (code, _stdout, stderr) = run(&[
        "add",
        &image,
        "1M",
        "--yes",
        "--type-guid",
        "0FC63DAF-8483-4772-8E79-3D69D8477DE4",
    ]);
    assert_eq!(code, 0, "{stderr}");
    let (code, stdout, _) = run(&["layout", &image, "--json"]);
    assert_eq!(code, 0);
    assert!(stdout.contains("\"first_lba\":2048"), "{stdout}");
}

#[test]
fn add_align_none_places_at_the_first_usable_lba() {
    let image = blank("align-none");
    run(&["new", &image, "--yes"]);
    let (code, _stdout, stderr) = run(&[
        "add",
        &image,
        "1M",
        "--align",
        "none",
        "--yes",
        "--type-guid",
        "0FC63DAF-8483-4772-8E79-3D69D8477DE4",
    ]);
    assert_eq!(code, 0, "{stderr}");
    let (code, stdout, _) = run(&["layout", &image, "--json"]);
    assert_eq!(code, 0);
    assert!(stdout.contains("\"first_lba\":34"), "{stdout}");
}
