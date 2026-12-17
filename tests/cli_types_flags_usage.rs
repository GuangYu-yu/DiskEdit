//! 分区类型、旗标保留类型，以及目标与选项歧义的命令行拒侧契约。
//!
//! 写路径用例需要 Linux 写宿主；解析层的跨平台用例位于 `app::cli::parse`。
//! covers: 80, 81, 82, 102, 104
#![cfg(target_os = "linux")]

mod support;

use std::path::PathBuf;
use std::process::Output;
use std::sync::atomic::{AtomicU64, Ordering};

const LINUX_GUID: &str = "0FC63DAF-8483-4772-8E79-3D69D8477DE4";
const CUSTOM_GUID: &str = "11111111-2222-3333-4444-555555555555";
const ESP_GUID: &str = "C12A7328-F81F-11D2-BA4B-00A0C93EC93B";
static NEXT_SCENE: AtomicU64 = AtomicU64::new(0);

struct Scene {
    root: PathBuf,
    image: String,
    state: PathBuf,
    is_mbr: bool,
}

impl Scene {
    fn new(table: &'static str) -> Self {
        let serial = NEXT_SCENE.fetch_add(1, Ordering::Relaxed);
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("时钟晚于纪元")
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "diskedit-types-flags-usage-{}-{unique}-{serial}",
            std::process::id()
        ));
        let state = root.join("state");
        std::fs::create_dir_all(&state).expect("状态目录可建");
        let image_path = root.join("disk.img");
        std::fs::write(&image_path, vec![0; 8 << 20]).expect("镜像可写");
        let image = image_path.to_string_lossy().into_owned();
        let scene = Scene {
            root,
            image,
            state,
            is_mbr: table == "mbr",
        };
        let mut argv = vec!["new", &scene.image, "--table", table, "--yes"];
        if scene.is_mbr {
            argv.extend(["--sector-size", "512"]);
        }
        let output = scene.run(&argv);
        assert_success(&output, "建立测试分区表");
        scene
    }

    fn run(&self, args: &[&str]) -> Output {
        let mut argv = args.to_vec();
        if self.is_mbr && !args.contains(&"--sector-size") {
            argv.extend(["--sector-size", "512"]);
        }
        support::process::diskedit("cli-types-flags")
            .args(&argv)
            .env("XDG_STATE_HOME", &self.state)
            .output()
            .unwrap_or_else(|error| panic!("运行 {argv:?} 失败: {error}"))
    }

    fn image_bytes(&self) -> Vec<u8> {
        std::fs::read(&self.image).expect("读取镜像")
    }

    fn layout_type(&self) -> String {
        let output = self.run(&["layout", &self.image, "--json"]);
        assert_success(&output, "读取分区类型");
        String::from_utf8_lossy(&output.stdout).into_owned()
    }
}

impl Scene {
    fn gpt_attributes(&self) -> u64 {
        let bytes = self.image_bytes();
        let offset = 2 * 512 + 48;
        u64::from_le_bytes(
            bytes[offset..offset + 8]
                .try_into()
                .expect("GPT 属性字节可读"),
        )
    }

    fn assert_no_record(&self) {
        let images = self.state.join("diskedit").join("images");
        let Ok(directories) = std::fs::read_dir(&images) else {
            return;
        };
        for directory in directories.flatten() {
            let record = directory.path().join("record");
            assert!(!record.exists(), "no-op 不得留下恢复记录：{record:?}");
        }
    }
}

impl Drop for Scene {
    fn drop(&mut self) {
        drop(std::fs::remove_dir_all(&self.root));
    }
}

fn text(output: &Output) -> String {
    format!(
        "stdout={}\nstderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

fn assert_success(output: &Output, action: &str) {
    assert!(output.status.success(), "{action}失败：{}", text(output));
}

#[test]
fn add_without_type_is_refused_for_each_table_format() {
    for (table, type_value) in [("gpt", LINUX_GUID), ("mbr", "0x83")] {
        let scene = Scene::new(table);
        for preview in [true, false] {
            let before = scene.image_bytes();
            let mut args = vec!["add", &scene.image, "1M"];
            if preview {
                args.push("--dry-run");
            } else {
                args.push("--yes");
            }
            let output = scene.run(&args);
            assert_eq!(
                output.status.code(),
                Some(3),
                "{table} preview={preview} 缺类型必须按请求拒绝：{}",
                text(&output)
            );
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(
                stderr.contains("requires an explicit partition type"),
                "{stderr}"
            );
            assert!(stderr.contains("--type-guid"), "{stderr}");
            assert!(stderr.contains("GUID"), "{stderr}");
            assert!(stderr.contains("0xNN"), "{stderr}");
            assert_eq!(scene.image_bytes(), before, "拒绝不得改动镜像");
        }

        let output = scene.run(&[
            "add",
            &scene.image,
            "1M",
            "--type-guid",
            type_value,
            "--dry-run",
        ]);
        assert_success(&output, "显式类型的只读预览");

        let output = scene.run(&[
            "add",
            &scene.image,
            "1M",
            "--type-guid",
            type_value,
            "--yes",
        ]);
        assert_success(&output, "显式类型的实际新增");
        let layout = scene.layout_type();
        let observed = if table == "gpt" {
            layout.to_ascii_uppercase()
        } else {
            layout.clone()
        };
        assert!(observed.contains(type_value), "{table}: {layout}");
    }
}

#[test]
fn gpt_esp_without_type_is_an_honest_noop_and_explicit_type_still_writes() {
    let scene = Scene::new("gpt");
    let output = scene.run(&[
        "add",
        &scene.image,
        "1M",
        "--type-guid",
        CUSTOM_GUID,
        "--yes",
    ]);
    assert_success(&output, "以自定义类型建立分区");

    for (name, state) in [
        ("boot", "on"),
        ("boot", "off"),
        ("esp", "on"),
        ("esp", "off"),
    ] {
        let before = scene.image_bytes();
        let attributes = scene.gpt_attributes();
        let output = scene.run(&[
            "set",
            &format!("{}:1", scene.image),
            "flag",
            name,
            state,
            "--yes",
        ]);
        assert_eq!(
            output.status.code(),
            Some(0),
            "{name} {state}: {}",
            text(&output)
        );
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(stdout.contains("unchanged"), "{stdout}");
        assert!(stdout.contains("no separate attribute bit"), "{stdout}");
        assert!(!stdout.contains("flag boot="), "{stdout}");
        assert_eq!(scene.image_bytes(), before, "{name} {state} 不得写镜像");
        assert_eq!(scene.gpt_attributes(), attributes);
        assert!(scene.layout_type().contains(CUSTOM_GUID));
        scene.assert_no_record();
    }

    let output = scene.run(&[
        "set",
        &format!("{}:1", scene.image),
        "flag",
        "boot",
        "on",
        "--type-guid",
        ESP_GUID,
        "--yes",
    ]);
    assert_success(&output, "旗标与显式 ESP 类型同时给出");
    assert!(scene.layout_type().contains(ESP_GUID), "显式类型必须生效");

    let output = scene.run(&[
        "set",
        &format!("{}:1", scene.image),
        "flag",
        "boot",
        "off",
        "--type-guid",
        CUSTOM_GUID,
        "--yes",
    ]);
    assert_success(&output, "显式自定义类型仍随请求写入");
    assert!(scene.layout_type().contains(CUSTOM_GUID));
}

#[test]
fn gpt_other_flags_still_change_their_attribute_bits() {
    let scene = Scene::new("gpt");
    let output = scene.run(&[
        "add",
        &scene.image,
        "1M",
        "--type-guid",
        CUSTOM_GUID,
        "--yes",
    ]);
    assert_success(&output, "建立分区");

    for (name, bit) in [("legacy", 1 << 2), ("hidden", 1 << 1), ("required", 1 << 0)] {
        let target = format!("{}:1", scene.image);
        let output = scene.run(&["set", &target, "flag", name, "on", "--yes"]);
        assert_success(&output, "设置 GPT 属性位");
        assert_eq!(scene.gpt_attributes() & bit, bit, "{name}");
        assert!(scene.layout_type().contains(CUSTOM_GUID));

        let output = scene.run(&["set", &target, "flag", name, "off", "--yes"]);
        assert_success(&output, "清除 GPT 属性位");
        assert_eq!(scene.gpt_attributes() & bit, 0, "{name}");
        assert!(scene.layout_type().contains(CUSTOM_GUID));
    }
}

#[test]
fn mbr_flag_preserves_type_without_an_explicit_selector() {
    let scene = Scene::new("mbr");
    let output = scene.run(&["add", &scene.image, "1M", "--type-guid", "0x0C", "--yes"]);
    assert_success(&output, "以自定义 MBR 类型建立分区");

    let output = scene.run(&[
        "set",
        &format!("{}:1", scene.image),
        "flag",
        "boot",
        "on",
        "--yes",
    ]);
    assert_success(&output, "不带类型的 MBR boot 旗标");
    assert!(
        scene.layout_type().contains("0x0C"),
        "{}",
        scene.layout_type()
    );

    let output = scene.run(&[
        "set",
        &format!("{}:1", scene.image),
        "flag",
        "boot",
        "off",
        "--type-guid",
        "0x83",
        "--yes",
    ]);
    assert_success(&output, "MBR 旗标与显式类型同时给出");
    assert!(
        scene.layout_type().contains("0x83"),
        "{}",
        scene.layout_type()
    );
}

#[test]
fn unknown_suffix_is_a_literal_target_and_empty_option_is_a_usage_error() {
    let unique = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("时钟晚于纪元")
        .as_nanos();
    let root = std::env::temp_dir().join(format!(
        "diskedit-literal-suffix-{}-{unique}",
        std::process::id()
    ));
    std::fs::create_dir_all(&root).expect("临时目录可建");
    struct RemoveRoot(PathBuf);
    impl Drop for RemoveRoot {
        fn drop(&mut self) {
            drop(std::fs::remove_dir_all(&self.0));
        }
    }
    let _cleanup = RemoveRoot(root.clone());
    let base = root.join("disk.img");
    let literal = root.join("disk.img:xyz");
    std::fs::write(&base, b"base").expect("基础路径可写");
    std::fs::write(&literal, b"literal").expect("完整冒号路径可写");
    let target = literal.to_str().expect("UTF-8 路径");

    let output = support::process::diskedit("cli-types-flags")
        .args(["layout", target])
        .env("DISKEDIT_EVIDENCE", "0")
        .output()
        .expect("运行字面未知后缀目标");
    assert_eq!(
        output.status.code(),
        Some(3),
        "字面镜像内容无效时进入目标拒绝而非用法歧义：{}",
        text(&output)
    );
    assert!(!String::from_utf8_lossy(&output.stderr).contains("ambiguous target"));

    let missing = root.join("missing.img:xyz");
    let missing_target = missing.to_str().expect("UTF-8 路径");
    let output = support::process::diskedit("cli-types-flags")
        .args(["layout", missing_target])
        .output()
        .expect("运行不存在的字面目标");
    assert_eq!(
        output.status.code(),
        Some(3),
        "不存在的字面目标由观察层拒绝：{}",
        text(&output)
    );
    assert!(!String::from_utf8_lossy(&output.stderr).contains("number or `last`"));

    let output = support::process::diskedit("cli-types-flags")
        .args(["layout", "disk.img", "--sector-size="])
        .output()
        .expect("运行空选项");
    assert_eq!(output.status.code(), Some(2), "{}", text(&output));
    assert!(
        String::from_utf8_lossy(&output.stderr)
            .contains("--sector-size requires a non-empty value")
    );
}

#[test]
fn unsupported_start_values_are_rejected_at_parse_time() {
    for (table, type_value) in [("gpt", LINUX_GUID), ("mbr", "0x83")] {
        let scene = Scene::new(table);
        let before = scene.image_bytes();
        let target = format!("{}:1", scene.image);
        let copy_align = scene.run(&["copy", &target, "--start", "align", "--yes"]);
        assert_eq!(
            copy_align.status.code(),
            Some(2),
            "copy --start align 必须在解析期以用法错误拒绝：{}",
            text(&copy_align)
        );
        let copy_stderr = String::from_utf8_lossy(&copy_align.stderr);
        assert!(
            copy_stderr.contains("align") && copy_stderr.contains("LBA"),
            "拒绝文案应说明 --start align 不可用并提示 LBA：{copy_stderr}"
        );
        for value in ["end", "align"] {
            let output = scene.run(&[
                "add",
                &scene.image,
                "1M",
                "--type-guid",
                type_value,
                "--start",
                value,
                "--yes",
            ]);
            assert_eq!(
                output.status.code(),
                Some(2),
                "add --start {value} 必须在解析期以用法错误拒绝：{}",
                text(&output)
            );
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(
                stderr.contains("--start"),
                "拒绝文案应点名 --start：{stderr}"
            );
        }
        assert_eq!(scene.image_bytes(), before, "解析拒绝不得改动镜像");

        let legal = scene.run(&[
            "add",
            &scene.image,
            "1M",
            "--type-guid",
            type_value,
            "--start",
            "4096",
            "--dry-run",
        ]);
        assert_success(&legal, "add --start 的合法 LBA 形式保持可用");
    }
}

#[test]
fn existing_colon_file_does_not_hide_a_selector_from_whole_target_commands() {
    let unique = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("时钟晚于纪元")
        .as_nanos();
    let root = std::env::temp_dir().join(format!(
        "diskedit-selector-cli-{}-{unique}",
        std::process::id()
    ));
    let state = root.join("state");
    std::fs::create_dir_all(&state).expect("状态目录可建");
    struct RemoveRoot(PathBuf);
    impl Drop for RemoveRoot {
        fn drop(&mut self) {
            drop(std::fs::remove_dir_all(&self.0));
        }
    }
    let _cleanup = RemoveRoot(root.clone());

    let base = root.join("base.img");
    let colon = root.join("base.img:1");
    std::fs::write(&base, b"base bytes").expect("创建基础路径");
    std::fs::write(&colon, b"colon bytes").expect("创建同名冒号文件");
    let target = colon.to_str().expect("临时路径为 UTF-8");
    let before_base = std::fs::read(&base).expect("读取基础路径");
    let before_colon = std::fs::read(&colon).expect("读取冒号文件");

    for args in [
        vec!["new", target, "--yes"],
        vec!["add", target, "1M", "--yes"],
    ] {
        let output = support::process::diskedit("cli-types-flags")
            .args(&args)
            .env("XDG_STATE_HOME", &state)
            .env("DISKEDIT_EVIDENCE", "0")
            .output()
            .unwrap_or_else(|error| panic!("运行 {args:?} 失败：{error}"));
        assert_eq!(
            output.status.code(),
            Some(2),
            "合法 :1 必须先按选择器解析，再由整盘命令拒绝：{}",
            text(&output)
        );
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains("drop the :N suffix"), "{stderr}");
    }
    assert_eq!(std::fs::read(&base).expect("基础路径未变"), before_base);
    assert_eq!(
        std::fs::read(&colon).expect("冒号文件未被写入"),
        before_colon
    );
}
