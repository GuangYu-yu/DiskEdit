//! 布局报告的分支契约：扩展容器枚举、各标签的键集合、表扇区与容器分离、
//! MBR 类型往返，以及 `new` 只探测它真正会覆盖的扇区。

mod fixtures;
mod support;

use std::path::Path;

fn run(argv: &[&str]) -> (i32, String, String) {
    let output = support::process::diskedit("layout-branches")
        .args(argv)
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

fn mbr_image(name: &str, total_lba: usize, entries: &[(u8, u32, u32)]) -> String {
    let image = copy(name, "blank.img");
    let mut bytes = vec![0u8; total_lba * 512];
    for (index, &(kind, start, sectors)) in entries.iter().enumerate() {
        let offset = 446 + index * 16;
        bytes[offset + 4] = kind;
        bytes[offset + 8..offset + 12].copy_from_slice(&start.to_le_bytes());
        bytes[offset + 12..offset + 16].copy_from_slice(&sectors.to_le_bytes());
    }
    bytes[510..512].copy_from_slice(&[0x55, 0xAA]);
    std::fs::write(&image, bytes).expect("写入精确容量的 MBR 镜像");
    image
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
    let (code, _stdout, stderr) = run(&[
        "add",
        &gpt,
        "1M",
        "--yes",
        "--type-guid",
        "0FC63DAF-8483-4772-8E79-3D69D8477DE4",
    ]);
    assert_eq!(code, 0, "{stderr}");
    let (code, gpt_json, stderr) = run(&["layout", &gpt, "--json"]);
    assert_eq!(code, 0, "{stderr}");
    assert!(gpt_json.contains("\"last_part\""), "{gpt_json}");
    assert!(gpt_json.contains("\"disk_guid\":\""), "{gpt_json}");

    let mbr = copy("keys-mbr", "blank.img");
    let (code, _stdout, stderr) = run(&["new", &mbr, "--table", "mbr", "--yes"]);
    assert_eq!(code, 0, "{stderr}");
    let (code, _stdout, stderr) = run(&[
        "add",
        &mbr,
        "1M",
        "--type-guid",
        "0x83",
        "--sector-size",
        "512",
        "--yes",
    ]);
    assert_eq!(code, 0, "{stderr}");
    let (code, mbr_json, stderr) = run(&["layout", &mbr, "--json", "--sector-size", "512"]);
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
    let (code, _stdout, stderr) = run(&["add", &image, "1M", "--type-guid", "0x83", "--yes"]);
    assert_eq!(code, 0, "新 MBR 上应能立即 add：{stderr}");
}

#[test]
fn layout_uses_the_table_sector_size_for_a_default_probe_and_refuses_a_wrong_explicit_sector() {
    let image = copy("sector-table", "blank.img");
    let (code, _stdout, stderr) = run(&["new", &image, "--sector-size", "4096", "--yes"]);
    assert_eq!(code, 0, "{stderr}");
    let (code, stdout, stderr) = run(&["layout", &image, "--json"]);
    assert_eq!(code, 0, "{stderr}");
    assert!(
        stdout.contains("\"sector_size\":4096"),
        "默认探测必须报告表自身的扇区尺寸：{stdout}"
    );
    let (code, stdout, stderr) = run(&["layout", &image, "--json", "--sector-size", "512"]);
    assert_eq!(
        code, 3,
        "显式错误的 --sector-size 不得回退成表自身的 4096：{stdout} {stderr}"
    );
    assert!(stdout.is_empty(), "拒绝时不得输出部分 JSON：{stdout}");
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
    run(&[
        "add",
        &image,
        "1M",
        "--type-guid",
        "0x83",
        "--sector-size",
        "512",
        "--yes",
    ]);

    let (code, _stdout, stderr) = run(&[
        "set",
        &format!("{image}:1"),
        "type",
        "0X07",
        "--sector-size",
        "512",
        "--yes",
    ]);
    assert_eq!(code, 0, "大写前缀与前导零必须可解析：{stderr}");
    let (code, stdout, _stderr) = run(&["layout", &image, "--json", "--sector-size", "512"]);
    assert_eq!(code, 0);
    assert!(stdout.contains("\"type\":\"0x07\""), "{stdout}");

    let (code, _stdout, stderr) = run(&[
        "set",
        &format!("{image}:1"),
        "type",
        "0x1C",
        "--sector-size",
        "512",
        "--yes",
    ]);
    assert_eq!(code, 0, "{stderr}");
    let (code, stdout, _stderr) = run(&["layout", &image, "--json", "--sector-size", "512"]);
    assert_eq!(code, 0);
    assert!(stdout.contains("\"type\":\"0x1C\""), "{stdout}");

    let (code, _stdout, stderr) = run(&[
        "set",
        &format!("{image}:1"),
        "flag",
        "boot",
        "on",
        "--sector-size",
        "512",
        "--yes",
    ]);
    assert_eq!(code, 0, "{stderr}");
    assert!(
        std::fs::read(&image).expect("镜像可读")[446] & 0x80 != 0,
        "可引导标志应写入条目首字节"
    );
}

#[test]
fn mbr_add_can_use_space_after_the_declared_extended_container() {
    let image = copy("mbr-after-container", "blank.img");
    let mut bytes = vec![0u8; 1024 * 512];
    bytes[446 + 4] = 0x0F;
    bytes[446 + 8..446 + 12].copy_from_slice(&100u32.to_le_bytes());
    bytes[446 + 12..446 + 16].copy_from_slice(&100u32.to_le_bytes());
    bytes[510..512].copy_from_slice(&[0x55, 0xAA]);
    // 容器内放一个合法逻辑项，确保观察到的链完整，而不是借损坏链绕过占用闸。
    let ebr = 100 * 512;
    bytes[ebr + 446 + 4] = 0x83;
    bytes[ebr + 446 + 8..ebr + 446 + 12].copy_from_slice(&20u32.to_le_bytes());
    bytes[ebr + 446 + 12..ebr + 446 + 16].copy_from_slice(&5u32.to_le_bytes());
    bytes[ebr + 510..ebr + 512].copy_from_slice(&[0x55, 0xAA]);
    std::fs::write(&image, bytes).expect("写入 MBR 测试镜像");

    let args = [
        "add",
        &image,
        "512",
        "--type-guid",
        "0x83",
        "--start",
        "300",
        "--align",
        "none",
        "--part-number",
        "2",
        "--dry-run",
    ];
    let (code, stdout, stderr) = run(&args);
    assert_eq!(code, 0, "容器声明结束后的 LBA300 应可落位：{stderr}");
    assert!(stdout.contains("LBA 300..300"), "{stdout}");

    let before = std::fs::read(&image).expect("镜像可读");
    let mut overlapping = args;
    overlapping[6] = "150";
    let (code, _stdout, stderr) = run(&overlapping);
    assert_eq!(code, 3, "容器内部重叠仍必须拒绝：{stderr}");
    assert!(stderr.contains("overlaps the partition"), "{stderr}");
    assert_eq!(std::fs::read(&image).expect("镜像可读"), before);
}

#[test]
fn mbr_crossing_empty_residue_blocks_add_and_resize_without_writing() {
    let add_image = mbr_image("mbr-crossing-add", 1024, &[(0, 1000, 100)]);
    let before = std::fs::read(&add_image).expect("镜像可读");
    let (code, _stdout, stderr) = run(&[
        "add",
        &add_image,
        "5120",
        "--type-guid",
        "0x83",
        "--start",
        "1000",
        "--align",
        "none",
        "--part-number",
        "2",
        "--yes",
    ]);
    assert_eq!(code, 3, "与残留盘内部分重叠必须拒绝：{stderr}");
    assert!(stderr.contains("overlaps the partition"), "{stderr}");
    assert_eq!(std::fs::read(&add_image).expect("镜像可读"), before);

    let (code, stdout, stderr) = run(&[
        "add",
        &add_image,
        "5120",
        "--type-guid",
        "0x83",
        "--start",
        "990",
        "--align",
        "none",
        "--part-number",
        "2",
        "--dry-run",
    ]);
    assert_eq!(code, 0, "残留之前的完整空洞应可计划：{stderr}");
    assert!(stdout.contains("LBA 990..999"), "{stdout}");

    let resize_image = mbr_image(
        "mbr-crossing-resize",
        1024,
        &[(0x83, 990, 5), (0, 1000, 100)],
    );
    let before = std::fs::read(&resize_image).expect("镜像可读");
    let selector = format!("{resize_image}:1");
    let (code, _stdout, stderr) = run(&[
        "resize", &selector, "--end", "1009", "--align", "none", "--no-fs", "--yes",
    ]);
    assert_eq!(code, 3, "扩容穿过残留盘内部分必须拒绝：{stderr}");
    assert!(stderr.contains("right side is occupied"), "{stderr}");
    assert_eq!(std::fs::read(&resize_image).expect("镜像可读"), before);

    let (code, stdout, stderr) = run(&[
        "resize",
        &selector,
        "--end",
        "999",
        "--align",
        "none",
        "--no-fs",
        "--dry-run",
    ]);
    assert_eq!(code, 0, "扩到残留前一扇区应可计划：{stderr}");
    assert!(stdout.contains("990..994 -> 990..999"), "{stdout}");
}

#[test]
fn mbr_crossing_residue_overlapping_a_live_entry_refuses_without_writing() {
    let image = mbr_image(
        "mbr-crossing-overlap",
        1024,
        &[(0x83, 990, 5), (0, 992, 100)],
    );
    let before = std::fs::read(&image).expect("镜像可读");
    let selector = format!("{image}:1");
    let args = [
        "resize", &selector, "--end", "1009", "--align", "none", "--no-fs",
    ];
    let mut dry_run = args.to_vec();
    dry_run.push("--dry-run");
    let (code, _stdout, stderr) = run(&dry_run);
    assert_eq!(code, 3, "重叠残留应阻止 dry-run 计划：{stderr}");
    assert!(stderr.contains("overlap"), "{stderr}");

    let mut execute = args.to_vec();
    execute.push("--yes");
    let (code, _stdout, stderr) = run(&execute);
    assert_eq!(code, 3, "重叠残留应阻止实际写入：{stderr}");
    assert!(stderr.contains("overlap"), "{stderr}");
    assert_eq!(std::fs::read(&image).expect("镜像可读"), before);
}

#[test]
fn mbr_in_container_empty_residue_still_blocks_cli_add() {
    let image = mbr_image(
        "mbr-in-container-residue",
        1024,
        &[(0x83, 100, 20), (0, 130, 10)],
    );
    let before = std::fs::read(&image).expect("镜像可读");
    let (code, _stdout, stderr) = run(&[
        "add",
        &image,
        "5632",
        "--type-guid",
        "0x83",
        "--start",
        "135",
        "--align",
        "none",
        "--part-number",
        "3",
        "--sector-size",
        "512",
        "--yes",
    ]);
    assert_eq!(code, 3, "容器内残留仍必须避让：{stderr}");
    assert!(stderr.contains("overlaps the partition"), "{stderr}");
    assert_eq!(std::fs::read(&image).expect("镜像可读"), before);
}

#[test]
fn mbr_completely_outside_empty_residue_keeps_last_usable_and_add_available() {
    let image = mbr_image(
        "mbr-outside-residue",
        1024,
        &[(0x83, 100, 20), (0, 5000, 100)],
    );
    let selector = format!("{image}:1");
    let (code, stdout, stderr) = run(&[
        "resize",
        &selector,
        "--grow-to-end",
        "--no-fs",
        "--sector-size",
        "512",
        "--dry-run",
    ]);
    assert_eq!(code, 0, "完全盘外空槽不得造成表损伤：{stderr}");
    assert!(stdout.contains("100..119 -> 100..1023"), "{stdout}");

    let (code, stdout, stderr) = run(&[
        "add",
        &image,
        "512",
        "--type-guid",
        "0x83",
        "--start",
        "300",
        "--align",
        "none",
        "--part-number",
        "3",
        "--sector-size",
        "512",
        "--dry-run",
    ]);
    assert_eq!(code, 0, "完全盘外空槽不应阻挡其他槽位：{stderr}");
    assert!(stdout.contains("LBA 300..300"), "{stdout}");
}

#[test]
fn an_mbr_partition_grows_in_place_and_refuses_to_shrink_without_the_filesystem() {
    let image = copy_from("mbr-resize", fixtures::BASE, "mbr.img");
    let (code, _stdout, stderr) = run(&[
        "resize",
        &format!("{image}:1"),
        "1M",
        "--no-fs",
        "--sector-size",
        "512",
        "--yes",
    ]);
    assert_eq!(code, 0, "{stderr}");
    let (code, stdout, _stderr) = run(&["layout", &image, "--json", "--sector-size", "512"]);
    assert_eq!(code, 0);
    assert!(stdout.contains("\"last_lba\":4095"), "{stdout}");
    assert!(stdout.contains("\"size_bytes\":1048576"), "{stdout}");

    let (code, _stdout, stderr) = run(&[
        "resize",
        &format!("{image}:1"),
        "512K",
        "--no-fs",
        "--sector-size",
        "512",
        "--yes",
    ]);
    assert_eq!(code, 3, "没有文件系统信息时不得收缩：{stderr}");
    assert!(stderr.contains("--no-fs cannot shrink"), "{stderr}");

    let (code, _stdout, stderr) = run(&[
        "resize",
        &format!("{image}:1"),
        "--grow-to-end",
        "--sector-size",
        "512",
        "--yes",
    ]);
    assert_eq!(code, 3, "内容未识别时不得 grow-to-end：{stderr}");
    assert!(stderr.contains("not identified"), "{stderr}");
}
