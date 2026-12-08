//! 布局报告的分支契约：扩展容器枚举、各标签的键集合、表扇区与容器分离、
//! MBR 类型往返，以及 `new` 只探测它真正会覆盖的扇区。

mod fixtures;

use std::path::Path;
use std::process::Command;

fn run(argv: &[&str]) -> (i32, String, String) {
    let output = Command::new(env!("CARGO_BIN_EXE_DiskEdit"))
        .args(argv)
        .env("XDG_STATE_HOME", "target/fixtures/branches/state")
        .output()
        .unwrap_or_else(|error| panic!("运行 {argv:?} 失败: {error}"));
    (
        output.status.code().expect("子进程应正常退出"),
        String::from_utf8_lossy(&output.stdout).into_owned(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )
}

fn copy(name: &str, fixture: &str) -> String {
    copy_from(name, fixtures::S2_BASE, fixture)
}

fn copy_from(name: &str, directory: &str, fixture: &str) -> String {
    fixtures::prepare();
    let base = Path::new("target/fixtures/branches").join(name);
    drop(std::fs::remove_dir_all(&base));
    std::fs::create_dir_all(&base).expect("用例目录可建");
    let image = base.join("disk.img");
    std::fs::copy(Path::new(directory).join(fixture), &image).expect("夹具可复制");
    image.to_string_lossy().into_owned()
}

#[test]
fn an_extended_container_is_enumerated_into_logical_partitions() {
    let image = copy("extended", "blank.img");
    let mut bytes = std::fs::read(&image).expect("镜像可读");
    let entry = |bytes: &mut [u8], offset: usize, kind: u8, start: u32, sectors: u32| {
        bytes[offset + 4] = kind;
        bytes[offset + 8..offset + 12].copy_from_slice(&start.to_le_bytes());
        bytes[offset + 12..offset + 16].copy_from_slice(&sectors.to_le_bytes());
    };
    // 主分区表第 1 槽是扩展容器，覆盖 LBA 2048..4095。
    entry(&mut bytes, 446, 0x05, 2048, 2048);
    bytes[510..512].copy_from_slice(&[0x55, 0xAA]);
    // EBR：第 0 槽是链，第 1 槽是逻辑分区。
    let ebr = 2048 * 512;
    entry(&mut bytes, ebr + 446 + 16, 0x83, 1, 100);
    bytes[ebr + 510..ebr + 512].copy_from_slice(&[0x55, 0xAA]);
    std::fs::write(&image, bytes).expect("镜像可写");

    let (code, stdout, stderr) = run(&["layout", &image, "--json"]);
    assert_eq!(code, 0, "{stderr}");
    assert!(stdout.contains("\"label\":\"mbr\""), "{stdout}");
    assert!(
        stdout.contains("\"num\":5"),
        "逻辑分区应以 5 起编号：{stdout}"
    );
    assert!(stdout.contains("\"first_lba\":2049"), "{stdout}");
    assert!(stdout.contains("\"type\":\"0x83\""), "{stdout}");
    assert!(
        !stdout.contains("\"num\":1"),
        "扩展容器本身不是可寻址数据分区：{stdout}"
    );
}

#[test]
fn json_keys_follow_the_label_branch() {
    let gpt = copy("keys-gpt", "blank.img");
    let (code, _stdout, stderr) = run(&["new", &gpt, "--yes"]);
    assert_eq!(code, 0, "{stderr}");
    let (code, _stdout, stderr) = run(&["add", &gpt, "1M", "--yes"]);
    assert_eq!(code, 0, "{stderr}");
    let (code, gpt_json, stderr) = run(&["layout", &gpt, "--json"]);
    assert_eq!(code, 0, "{stderr}");
    assert!(gpt_json.contains("\"last_part\""), "{gpt_json}");
    assert!(gpt_json.contains("\"disk_guid\":\""), "{gpt_json}");

    let mbr = copy("keys-mbr", "blank.img");
    let (code, _stdout, stderr) = run(&["new", &mbr, "--table", "mbr", "--yes"]);
    assert_eq!(code, 0, "{stderr}");
    let (code, _stdout, stderr) = run(&["add", &mbr, "1M", "--yes"]);
    assert_eq!(code, 0, "{stderr}");
    let (code, mbr_json, stderr) = run(&["layout", &mbr, "--json"]);
    assert_eq!(code, 0, "{stderr}");
    assert!(mbr_json.contains("\"last_part\""), "{mbr_json}");
    assert!(mbr_json.contains("\"disk_guid\":null"), "{mbr_json}");

    let none = copy("keys-none", "blank.img");
    let (code, none_json, stderr) = run(&["layout", &none, "--json"]);
    assert_eq!(code, 0, "{stderr}");
    assert!(none_json.contains("\"label\":\"none\""), "{none_json}");
    assert!(
        !none_json.contains("\"last_part\""),
        "无表分支不声明最后分区：{none_json}"
    );
    assert!(none_json.contains("\"partitions\":[]"), "{none_json}");
}

#[test]
fn new_msdos_over_gpt_is_recognized_as_msdos() {
    let image = copy_from("mbr-over-gpt", fixtures::BASE, "gpt.img");
    let (code, _stdout, stderr) =
        run(&["new", &image, "--table", "mbr", "--overwrite-data", "--yes"]);
    assert_eq!(code, 0, "{stderr}");
    let (code, stdout, stderr) = run(&["layout", &image, "--json"]);
    assert_eq!(code, 0, "{stderr}");
    assert!(stdout.contains("\"label\":\"mbr\""), "{stdout}");
    let (code, _stdout, stderr) = run(&["add", &image, "1M", "--yes"]);
    assert_eq!(code, 0, "新 MBR 上应能立即 add：{stderr}");
}

#[test]
fn layout_uses_the_table_sector_size_not_the_container() {
    let image = copy("sector-table", "blank.img");
    let (code, _stdout, stderr) = run(&["new", &image, "--sector-size", "4096", "--yes"]);
    assert_eq!(code, 0, "{stderr}");
    let (code, stdout, stderr) = run(&["layout", &image, "--json", "--sector-size", "512"]);
    assert_eq!(code, 0, "{stderr}");
    assert!(
        stdout.contains("\"sector_size\":4096"),
        "报告必须用表自身的扇区尺寸：{stdout}"
    );
}

#[test]
fn new_probes_only_the_sectors_it_will_stamp() {
    let image = copy("probe", "blank.img");
    let mut bytes = std::fs::read(&image).expect("镜像可读");
    // LBA2 放一个 ext 超级块魔数：MBR 只写 LBA0，放行；GPT 的项数组会覆盖它，拒绝。
    bytes[1024 + 56..1024 + 58].copy_from_slice(&[0x53, 0xEF]);
    std::fs::write(&image, &bytes).expect("镜像可写");

    let (code, _stdout, stderr) = run(&["new", &image, "--table", "mbr", "--yes"]);
    assert_eq!(code, 0, "MBR 只写首扇区，LBA2 的内容不应阻止建表：{stderr}");

    let gpt = copy("probe-gpt", "blank.img");
    let mut bytes = std::fs::read(&gpt).expect("镜像可读");
    bytes[1024 + 56..1024 + 58].copy_from_slice(&[0x53, 0xEF]);
    std::fs::write(&gpt, &bytes).expect("镜像可写");
    let (code, _stdout, stderr) = run(&["new", &gpt, "--table", "gpt", "--yes"]);
    assert_eq!(code, 3, "GPT 项数组覆盖 LBA2，必须拒绝：{stderr}");
    assert!(stderr.contains("would be overwritten"), "{stderr}");
}

#[test]
fn mbr_type_and_flag_round_trip_through_the_cli() {
    let image = copy("mbr-types", "blank.img");
    run(&["new", &image, "--table", "mbr", "--yes"]);
    run(&["add", &image, "1M", "--yes"]);

    let (code, _stdout, stderr) = run(&["set", &format!("{image}:1"), "type", "0X07", "--yes"]);
    assert_eq!(code, 0, "大写前缀与前导零必须可解析：{stderr}");
    let (code, stdout, _stderr) = run(&["layout", &image, "--json"]);
    assert_eq!(code, 0);
    assert!(stdout.contains("\"type\":\"0x07\""), "{stdout}");

    let (code, _stdout, stderr) = run(&["set", &format!("{image}:1"), "type", "0x1C", "--yes"]);
    assert_eq!(code, 0, "{stderr}");
    let (code, stdout, _stderr) = run(&["layout", &image, "--json"]);
    assert_eq!(code, 0);
    assert!(stdout.contains("\"type\":\"0x1C\""), "{stdout}");

    let (code, _stdout, stderr) =
        run(&["set", &format!("{image}:1"), "flag", "boot", "on", "--yes"]);
    assert_eq!(code, 0, "{stderr}");
    assert!(
        std::fs::read(&image).expect("镜像可读")[446] & 0x80 != 0,
        "可引导标志应写入条目首字节"
    );
}

#[test]
fn an_mbr_partition_grows_in_place_and_refuses_to_shrink_without_the_filesystem() {
    let image = copy_from("mbr-resize", fixtures::BASE, "mbr.img");
    let (code, _stdout, stderr) = run(&["resize", &format!("{image}:1"), "1M", "--no-fs", "--yes"]);
    assert_eq!(code, 0, "{stderr}");
    let (code, stdout, _stderr) = run(&["layout", &image, "--json"]);
    assert_eq!(code, 0);
    assert!(stdout.contains("\"last_lba\":4095"), "{stdout}");
    assert!(stdout.contains("\"size_bytes\":1048576"), "{stdout}");

    let (code, _stdout, stderr) =
        run(&["resize", &format!("{image}:1"), "512K", "--no-fs", "--yes"]);
    assert_eq!(code, 3, "没有文件系统信息时不得收缩：{stderr}");
    assert!(stderr.contains("--no-fs cannot shrink"), "{stderr}");

    let (code, _stdout, stderr) = run(&["resize", &format!("{image}:1"), "--grow-to-end", "--yes"]);
    assert_eq!(code, 3, "内容未识别时不得 grow-to-end：{stderr}");
    assert!(stderr.contains("not identified"), "{stderr}");
}
