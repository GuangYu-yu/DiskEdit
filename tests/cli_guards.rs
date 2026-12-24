//! 拒绝路径的进程契约：每条负路径有自己的退出码、点名文案，且不写目标。

mod fixtures;
mod support;

use std::path::Path;

fn run(argv: &[&str], state: &str) -> (i32, String, String) {
    let output = support::process::diskedit("cli-guards")
        .args(argv)
        .env("XDG_STATE_HOME", state)
        .output()
        .unwrap_or_else(|error| panic!("运行 {argv:?} 失败: {error}"));
    (
        output.status.code().expect("子进程应正常退出"),
        String::from_utf8_lossy(&output.stdout).into_owned(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )
}

struct Scene {
    image: String,
    state: String,
}

fn scene(name: &str, fixture: &str, directory: &str) -> Scene {
    fixtures::prepare();
    let base = Path::new("target/fixtures/guards").join(name);
    drop(std::fs::remove_dir_all(&base));
    std::fs::create_dir_all(&base).expect("用例目录可建");
    let image = base.join("disk.img");
    std::fs::copy(Path::new(directory).join(fixture), &image).expect("夹具可复制");
    Scene {
        image: image.to_string_lossy().into_owned(),
        state: std::path::absolute(base.join("state"))
            .expect("状态根绝对路径")
            .to_string_lossy()
            .into_owned(),
    }
}

fn bytes(path: &str) -> Vec<u8> {
    std::fs::read(path).expect("镜像可读")
}

#[test]
fn negative_paths_keep_their_distinct_codes_and_never_write() {
    let scene = scene("negative", "blank.img", fixtures::S2_BASE);
    let (code, _stdout, _stderr) = run(&["new", &scene.image, "--yes"], &scene.state);
    assert_eq!(code, 0);
    let (code, _stdout, _stderr) = run(
        &[
            "add",
            &scene.image,
            "1M",
            "--yes",
            "--type-guid",
            "0FC63DAF-8483-4772-8E79-3D69D8477DE4",
        ],
        &scene.state,
    );
    assert_eq!(code, 0);
    let before = bytes(&scene.image);

    // 缺目标 / 坏尺寸 / 超出容量 / 空表移动：三种代码各自成立，且都不写。
    let cases: &[(&[&str], i32, &str)] = &[
        (&["layout", "does-not-exist.img"], 3, "refused"),
        (
            &[
                "add",
                &scene.image,
                "1X",
                "--yes",
                "--type-guid",
                "0FC63DAF-8483-4772-8E79-3D69D8477DE4",
            ],
            2,
            "is not a size",
        ),
        (
            &[
                "add",
                &scene.image,
                "1T",
                "--yes",
                "--type-guid",
                "0FC63DAF-8483-4772-8E79-3D69D8477DE4",
            ],
            3,
            "no room",
        ),
        (
            &["move", "does-not-exist.img:1", "--start", "2048", "--yes"],
            3,
            "refused",
        ),
        (
            &["layout", &scene.image, "--sector-size", "1048576"],
            2,
            "not a sector size",
        ),
    ];
    for (argv, expected, needle) in cases {
        let (code, stdout, stderr) = run(argv, &scene.state);
        assert_eq!(code, *expected, "{argv:?} 的退出码不对：{stderr}");
        assert!(stderr.contains(needle), "{argv:?} 没有点名原因：{stderr}");
        if *expected == 3 {
            assert!(stdout.is_empty(), "{argv:?} 拒绝时不得输出半截结果");
        }
    }
    assert_eq!(bytes(&scene.image), before, "拒绝路径不得改动目标");
}

#[test]
fn a_damaged_primary_header_uses_the_backup_and_both_bad_headers_are_refused() {
    let scene = scene("damaged", "gpt.img", fixtures::BASE);
    let mut bytes = bytes(&scene.image);
    // 主 GPT 头的 CRC 字段（头部偏移 16）翻一位；完整备份仍可供只读布局报告读取。
    bytes[512 + 16] ^= 0xFF;
    std::fs::write(&scene.image, &bytes).expect("镜像可写");

    let (code, stdout, stderr) = run(&["layout", &scene.image, "--json"], &scene.state);
    assert_eq!(code, 0, "备份完整时只读布局必须可用：{stderr}");
    let report: serde_json::Value = serde_json::from_str(&stdout).expect("完整 JSON");
    assert_eq!(report["label"], "gpt");
    assert_eq!(
        report["damaged"], true,
        "主副本 damaged 标志必须可见：{stdout}"
    );
    assert!(
        report["partitions"]
            .as_array()
            .is_some_and(|p| p.len() == 2)
    );

    // 两份头都坏：没有可信副本，拒绝而不是猜第三个来源。备份头的 MyLBA
    // 在偏移 24，AlternateLBA 在 32；主头的 AlternateLBA 在 32。
    let last = u64::from_le_bytes(bytes[512 + 32..512 + 40].try_into().expect("头字段完整"));
    bytes[last as usize * 512 + 16] ^= 0xFF;
    std::fs::write(&scene.image, &bytes).expect("镜像可写");
    let (code, stdout, stderr) = run(&["layout", &scene.image, "--json"], &scene.state);
    assert_eq!(code, 3, "{stderr}");
    assert!(stdout.is_empty(), "双副本损坏时不得输出伪造的完整 JSON");
    assert!(stderr.contains("neither GPT copy"), "{stderr}");
}

#[test]
fn check_refusals_name_the_partition_and_write_nothing() {
    let scene = scene("check", "blank.img", fixtures::S2_BASE);
    run(&["new", &scene.image, "--yes"], &scene.state);
    run(
        &[
            "add",
            &scene.image,
            "1M",
            "--yes",
            "--type-guid",
            "0FC63DAF-8483-4772-8E79-3D69D8477DE4",
        ],
        &scene.state,
    );
    let before = bytes(&scene.image);

    let (code, _stdout, stderr) = run(&["check", &format!("{}:99", scene.image)], &scene.state);
    assert_eq!(code, 3, "{stderr}");
    assert!(stderr.contains("does not exist"), "{stderr}");

    // 槽位存在但没有已知文件系统：能力层判为不支持（6），且不写。
    let (code, _stdout, stderr) = run(&["check", &format!("{}:1", scene.image)], &scene.state);
    assert_eq!(code, 6, "{stderr}");
    assert!(stderr.contains("not supported"), "{stderr}");

    let (code, _stdout, stderr) = run(&["check", "missing.img:1"], &scene.state);
    assert_eq!(code, 3, "{stderr}");
    assert_eq!(bytes(&scene.image), before, "check 的拒绝不得改动目标");
}

#[test]
fn resize_guards_are_named_and_do_not_write() {
    let scene = scene("resize", "ext.img", fixtures::BASE);
    let before = bytes(&scene.image);

    let (code, _stdout, stderr) = run(
        &["resize", &format!("{}:1", scene.image), "--fs-only"],
        &scene.state,
    );
    assert_eq!(code, 2, "离线缩容缺 --yes 应退 2：{stderr}");
    assert!(stderr.contains("needs --yes"), "{stderr}");

    let (code, _stdout, stderr) = run(
        &[
            "resize",
            &format!("{}:1", scene.image),
            "1G",
            "--start",
            "4096",
            "--yes",
        ],
        &scene.state,
    );
    assert_eq!(code, 2, "resize 不接受 --start：{stderr}");
    assert!(stderr.contains("unknown option `--start`"), "{stderr}");

    let (code, _stdout, stderr) = run(
        &[
            "resize",
            &format!("{}:1", scene.image),
            "--end",
            "4000",
            "--grow-to-end",
            "--yes",
        ],
        &scene.state,
    );
    assert_eq!(code, 2, "两个终点开关互斥：{stderr}");
    assert!(stderr.contains("mutually exclusive"), "{stderr}");

    let (code, _stdout, stderr) = run(
        &[
            "resize",
            &format!("{}:1", scene.image),
            "1G",
            "--chunk",
            "0",
            "--yes",
        ],
        &scene.state,
    );
    assert_eq!(code, 2, "chunk 下限必须拒绝：{stderr}");
    assert!(stderr.contains("--chunk must be in 1..=64 MiB"), "{stderr}");

    assert_eq!(bytes(&scene.image), before, "解析拒绝不得改动目标");
}

#[test]
fn the_hidden_worker_requires_a_token_and_is_not_in_help() {
    let (code, stdout, stderr) = run(&["__worker"], "target/fixtures/guards/worker-state");
    assert_eq!(code, 3, "隐藏 worker 缺 token 应拒绝：{stderr}");
    assert!(stderr.contains("DISKEDIT_WORKER_TOKEN"), "{stderr}");
    assert!(stdout.is_empty(), "缺 token 时不得输出结果");

    let (code, stdout, _stderr) = run(&["--help"], "target/fixtures/guards/worker-state");
    assert_eq!(code, 0);
    assert!(!stdout.contains("__worker"), "隐藏 worker 不得出现在帮助里");
}

#[test]
fn move_chunk_bounds_and_exact_start_are_honoured() {
    for (chunk, expected) in [("1", 0), ("64", 0), ("0", 2), ("65", 2)] {
        let scene = scene(&format!("chunk-{chunk}"), "gpt.img", fixtures::BASE);
        let (code, _stdout, stderr) = run(
            &[
                "move",
                &format!("{}:1", scene.image),
                "--start",
                "6144",
                "--chunk",
                chunk,
                "--yes",
            ],
            &scene.state,
        );
        assert_eq!(code, expected, "--chunk {chunk} 的退出码不对：{stderr}");
        if expected == 0 {
            let (code, stdout, _stderr) = run(&["layout", &scene.image, "--json"], &scene.state);
            assert_eq!(code, 0);
            assert!(stdout.contains("\"first_lba\":6144"), "{stdout}");
        }
    }

    // 未对齐的起点按原样使用，不做隐式 1MiB 取整。
    let scene = scene("exact-start", "gpt.img", fixtures::BASE);
    let (code, _stdout, stderr) = run(
        &[
            "move",
            &format!("{}:1", scene.image),
            "--start",
            "5000",
            "--yes",
        ],
        &scene.state,
    );
    assert_eq!(code, 0, "{stderr}");
    let (code, stdout, _stderr) = run(&["layout", &scene.image, "--json"], &scene.state);
    assert_eq!(code, 0);
    assert!(stdout.contains("\"first_lba\":5000"), "{stdout}");

    for unknown in ["--chunk-size", "--size"] {
        let (code, _stdout, stderr) = run(
            &[
                "move",
                &format!("{}:1", scene.image),
                "--start",
                "6144",
                unknown,
                "2",
                "--yes",
            ],
            &scene.state,
        );
        assert_eq!(code, 2, "{unknown} 不是本命令的选项：{stderr}");
        assert!(stderr.contains("unknown option"), "{stderr}");
    }
}
