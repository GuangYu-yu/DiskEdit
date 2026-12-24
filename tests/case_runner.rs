//! 用例表执行器：逐条运行二进制并核对退出码与输出片段。

mod cases;
mod fixtures;
mod support;

#[cfg(target_os = "linux")]
use std::os::unix::fs::MetadataExt;
#[cfg(target_os = "linux")]
use std::path::{Path, PathBuf};

use cases::{CASES, Case};
#[cfg(target_os = "linux")]
use sha2::{Digest, Sha256};

fn run(case: &Case) -> (i32, String, String) {
    let mut command = support::process::diskedit(case.name);
    if case.name == "records list without a target" {
        std::fs::create_dir_all(command.root().join("xdg/diskedit/images"))
            .expect("空记录扫描根可建");
    }
    let output = command
        .args(case.argv)
        .output()
        .unwrap_or_else(|error| panic!("运行 {} 失败: {error}", case.name));
    (
        output
            .status
            .code()
            .expect("子进程应正常退出而不是被信号终止"),
        String::from_utf8_lossy(&output.stdout).into_owned(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )
}

fn run_argv(argv: &[&str]) -> (i32, String, String) {
    let output = support::process::diskedit("case-runner")
        .args(argv)
        .output()
        .unwrap_or_else(|error| panic!("运行 {argv:?} 失败: {error}"));
    (
        output.status.code().expect("子进程应正常退出"),
        String::from_utf8_lossy(&output.stdout).into_owned(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )
}

/// 把空白或占用镜像复制成一次用例的私有目标。
#[cfg(target_os = "linux")]
fn copy_fixture(name: &str, destination: &str) {
    std::fs::copy(
        std::path::Path::new(fixtures::S2_BASE).join(name),
        destination,
    )
    .unwrap_or_else(|error| panic!("复制夹具 {name} 失败: {error}"));
}

#[cfg(target_os = "linux")]
#[test]
fn new_writes_a_readable_table_and_refuses_to_clobber() {
    fixtures::prepare();
    let gpt = "target/fixtures/s2/flow-gpt.img";
    copy_fixture("blank.img", gpt);
    let (code, stdout, stderr) = run_argv(&["new", gpt, "--yes"]);
    assert_eq!(code, 0, "空白镜像建 GPT 应成功：{stderr}");
    assert!(stdout.contains("created gpt table"), "{stdout}");
    let (code, stdout, _) = run_argv(&["layout", gpt, "--json"]);
    assert_eq!(code, 0);
    assert!(stdout.contains("\"label\":\"gpt\""), "{stdout}");

    let mbr = "target/fixtures/s2/flow-mbr.img";
    copy_fixture("blank.img", mbr);
    let (code, _, stderr) = run_argv(&["new", mbr, "--yes", "--table", "mbr"]);
    assert_eq!(code, 0, "空白镜像建 MBR 应成功：{stderr}");
    let (code, stdout, _) = run_argv(&["layout", mbr, "--json"]);
    assert_eq!(code, 0);
    assert!(stdout.contains("\"label\":\"mbr\""), "{stdout}");

    let occupied = "target/fixtures/s2/flow-data.img";
    copy_fixture("data.img", occupied);
    let before = std::fs::read(occupied).expect("读取夹具");
    let (code, _, _) = run_argv(&["new", occupied, "--yes"]);
    assert_eq!(code, 3, "未给 --overwrite-data 应拒绝");
    assert_eq!(
        std::fs::read(occupied).expect("读取夹具"),
        before,
        "拒绝时目标字节不得改变"
    );
    let (code, _, stderr) = run_argv(&["new", occupied, "--yes", "--overwrite-data"]);
    assert_eq!(code, 0, "显式覆盖应成功：{stderr}");
    let (code, stdout, _) = run_argv(&["layout", occupied, "--json"]);
    assert_eq!(code, 0);
    assert!(stdout.contains("\"label\":\"gpt\""), "{stdout}");

    let guarded = "target/fixtures/s2/flow-guard.img";
    copy_fixture("blank.img", guarded);
    let (code, _, _) = run_argv(&["new", guarded]);
    assert_eq!(code, 2, "缺 --yes 应是用法错误");
    assert_eq!(
        std::fs::read(guarded).expect("读取夹具"),
        std::fs::read(std::path::Path::new(fixtures::S2_BASE).join("blank.img"))
            .expect("读取空白夹具"),
        "缺 --yes 时目标字节不得改变"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn new_refuses_a_target_below_the_gpt_minimum() {
    fixtures::prepare();
    let directory = "target/fixtures/s2";
    std::fs::create_dir_all(directory).expect("写夹具目录可建");
    let small = format!("{directory}/below-min.img");
    std::fs::write(&small, vec![0u8; 67 * 512]).expect("过小镜像可写");
    let before = std::fs::read(&small).expect("读取镜像");
    let (code, _, stderr) = run_argv(&["new", &small, "--yes"]);
    assert_eq!(code, 3, "低于 GPT 最小容量必须拒绝：{stderr}");
    assert_eq!(
        std::fs::read(&small).expect("读取镜像"),
        before,
        "拒绝时盘面不变"
    );

    let exact = format!("{directory}/exact-min.img");
    std::fs::write(&exact, vec![0u8; 68 * 512]).expect("最小镜像可写");
    let (code, _, stderr) = run_argv(&["new", &exact, "--yes"]);
    assert_eq!(code, 0, "恰好最小容量应可建表：{stderr}");
}

#[cfg(target_os = "linux")]
#[test]
fn new_refuses_an_inconsistent_protective_mbr_and_keeps_a_canonical_one() {
    fixtures::prepare();
    let directory = "target/fixtures/s2";
    std::fs::create_dir_all(directory).expect("写夹具目录可建");

    let inconsistent = format!("{directory}/pmbr-inconsistent.img");
    let mut bytes = vec![0u8; 4 * 1024 * 1024];
    bytes[446 + 4] = 0xEE;
    bytes[446 + 12..446 + 16].copy_from_slice(&u32::MAX.to_le_bytes());
    bytes[510] = 0x55;
    bytes[511] = 0xAA;
    std::fs::write(&inconsistent, &bytes).expect("镜像可写");
    let (code, _, stderr) = run_argv(&["new", &inconsistent, "--yes"]);
    assert_eq!(code, 3, "SizeInLBA 超出两种解释必须拒绝：{stderr}");
    assert_eq!(
        std::fs::read(&inconsistent).expect("读取镜像"),
        bytes,
        "拒绝时盘面不变"
    );

    let canonical = format!("{directory}/pmbr-canonical.img");
    std::fs::write(&canonical, vec![0u8; 4 * 1024 * 1024]).expect("镜像可写");
    let (code, _, stderr) = run_argv(&["new", &canonical, "--yes"]);
    assert_eq!(code, 0, "空白镜像建 GPT 应成功：{stderr}");
    let before = std::fs::read(&canonical).expect("读取镜像");
    let (code, _, stderr) = run_argv(&[
        "add",
        &canonical,
        "1M",
        "--yes",
        "--type-guid",
        "0FC63DAF-8483-4772-8E79-3D69D8477DE4",
    ]);
    assert_eq!(code, 0, "新增分区应成功：{stderr}");
    let after = std::fs::read(&canonical).expect("读取镜像");
    assert_eq!(&after[..512], &before[..512], "已合规的保护 MBR 不得重写");
}

#[cfg(target_os = "linux")]
#[test]
fn add_delete_and_set_rewrite_both_copies() {
    fixtures::prepare();
    let directory = "target/fixtures/s3";
    std::fs::create_dir_all(directory).expect("编辑夹具目录可建");
    let gpt = format!("{directory}/gpt.img");
    let mbr = format!("{directory}/mbr.img");
    std::fs::copy(std::path::Path::new(fixtures::BASE).join("gpt.img"), &gpt)
        .expect("复制 GPT 夹具");
    std::fs::copy(std::path::Path::new(fixtures::BASE).join("mbr.img"), &mbr)
        .expect("复制 MBR 夹具");

    let (code, stdout, stderr) = run_argv(&[
        "add",
        &gpt,
        "1M",
        "--yes",
        "--type-guid",
        "0FC63DAF-8483-4772-8E79-3D69D8477DE4",
    ]);
    assert_eq!(code, 0, "GPT 新增应成功：{stderr}");
    assert!(stdout.contains("added partition #3"), "{stdout}");
    let (code, stdout, stderr) = run_argv(&["layout", &gpt, "--json"]);
    assert_eq!(code, 0, "{stderr}");
    assert!(stdout.contains("\"num\":3"), "{stdout}");
    assert!(stdout.contains("\"first_lba\":4096"), "{stdout}");
    let bytes = std::fs::read(&gpt).expect("读取镜像");
    assert_eq!(
        &bytes[bytes.len() - 512..bytes.len() - 504],
        b"EFI PART",
        "备份 GPT 头必须同步重写"
    );

    let (code, stdout, stderr) = run_argv(&["set", &format!("{gpt}:1"), "name", "rootfs", "--yes"]);
    assert_eq!(code, 0, "改 GPT 名字应成功：{stderr}");
    assert!(stdout.contains("renamed partition #1"), "{stdout}");
    let (code, stdout, _) = run_argv(&["layout", &gpt, "--json"]);
    assert_eq!(code, 0);
    assert!(stdout.contains("\"name\":\"rootfs\""), "{stdout}");

    let (code, _, stderr) = run_argv(&[
        "set",
        &format!("{gpt}:2"),
        "type",
        "C12A7328-F81F-11D2-BA4B-00A0C93EC93B",
        "--yes",
    ]);
    assert_eq!(code, 0, "改 GPT 类型应成功：{stderr}");
    let (code, stdout, _) = run_argv(&["layout", &gpt, "--json"]);
    assert_eq!(code, 0);
    assert!(
        stdout.contains("\"type\":\"C12A7328-F81F-11D2-BA4B-00A0C93EC93B\""),
        "{stdout}"
    );

    let (code, stdout, stderr) =
        run_argv(&["set", &format!("{gpt}:1"), "flag", "hidden", "on", "--yes"]);
    assert_eq!(code, 0, "改 GPT 旗标应成功：{stderr}");
    assert!(stdout.contains("flag hidden=on"), "{stdout}");

    let (code, stdout, stderr) = run_argv(&["delete", &format!("{gpt}:3"), "--yes"]);
    assert_eq!(code, 0, "GPT 删除应成功：{stderr}");
    assert!(stdout.contains("deleted partition #3"), "{stdout}");
    let (code, stdout, _) = run_argv(&["layout", &gpt, "--json"]);
    assert_eq!(code, 0);
    assert!(!stdout.contains("\"num\":3"), "{stdout}");

    let (code, stdout, stderr) = run_argv(&[
        "add",
        &mbr,
        "512K",
        "--type-guid",
        "0x83",
        "--sector-size",
        "512",
        "--yes",
    ]);
    assert_eq!(code, 0, "MBR 新增应成功：{stderr}");
    assert!(stdout.contains("added partition #2"), "{stdout}");
    let (code, stdout, _) = run_argv(&["layout", &mbr, "--json", "--sector-size", "512"]);
    assert_eq!(code, 0);
    assert!(stdout.contains("\"num\":2"), "{stdout}");

    let (code, stdout, stderr) = run_argv(&[
        "set",
        &format!("{mbr}:1"),
        "flag",
        "boot",
        "on",
        "--sector-size",
        "512",
        "--yes",
    ]);
    assert_eq!(code, 0, "MBR 启动标志应成功：{stderr}");
    assert!(stdout.contains("flag boot=on"), "{stdout}");

    let (code, stdout, stderr) = run_argv(&[
        "delete",
        &format!("{mbr}:2"),
        "--sector-size",
        "512",
        "--yes",
    ]);
    assert_eq!(code, 0, "MBR 删除应成功：{stderr}");
    assert!(stdout.contains("deleted partition #2"), "{stdout}");

    let before = std::fs::read(&gpt).expect("读取镜像");
    let (code, _, _) = run_argv(&[
        "add",
        &gpt,
        "4M",
        "--yes",
        "--type-guid",
        "0FC63DAF-8483-4772-8E79-3D69D8477DE4",
    ]);
    assert_eq!(code, 3, "放不下的新增应拒绝");
    assert_eq!(
        std::fs::read(&gpt).expect("读取镜像"),
        before,
        "拒绝时不得改字节"
    );

    let explicit = format!("{directory}/explicit.img");
    std::fs::copy(
        std::path::Path::new(fixtures::BASE).join("gpt.img"),
        &explicit,
    )
    .expect("复制 GPT 夹具");
    let (code, _, stderr) = run_argv(&[
        "add",
        &explicit,
        "1M",
        "--start",
        "5000",
        "--yes",
        "--type-guid",
        "0FC63DAF-8483-4772-8E79-3D69D8477DE4",
    ]);
    assert_eq!(code, 0, "显式起点应成功：{stderr}");
    let (code, stdout, _) = run_argv(&["layout", &explicit, "--json"]);
    assert_eq!(code, 0);
    assert!(stdout.contains("\"first_lba\":5000"), "{stdout}");

    let aligned = format!("{directory}/aligned.img");
    std::fs::copy(
        std::path::Path::new(fixtures::BASE).join("gpt.img"),
        &aligned,
    )
    .expect("复制 GPT 夹具");
    let (code, _, stderr) = run_argv(&[
        "add",
        &aligned,
        "300K",
        "--start",
        "5000",
        "--align",
        "mib",
        "--yes",
        "--type-guid",
        "0FC63DAF-8483-4772-8E79-3D69D8477DE4",
    ]);
    assert_eq!(code, 0, "对齐起点应成功：{stderr}");
    let (code, stdout, _) = run_argv(&["layout", &aligned, "--json"]);
    assert_eq!(code, 0);
    assert!(stdout.contains("\"first_lba\":6144"), "{stdout}");
}

/// 在一张镜像的指定绝对扇区写入可辨认的标记字节。
#[cfg(target_os = "linux")]
fn stamp_at(image: &str, sector: u64, marker: &[u8]) {
    let mut bytes = std::fs::read(image).expect("读取镜像");
    let offset = sector as usize * 512;
    bytes[offset..offset + marker.len()].copy_from_slice(marker);
    std::fs::write(image, bytes).expect("写回镜像");
}

/// 读回镜像指定绝对扇区的若干字节。
#[cfg(target_os = "linux")]
fn read_at(image: &str, sector: u64, len: usize) -> Vec<u8> {
    let bytes = std::fs::read(image).expect("读取镜像");
    let offset = sector as usize * 512;
    bytes[offset..offset + len].to_vec()
}

#[cfg(target_os = "linux")]
#[test]
fn move_and_copy_relocate_data_and_keep_type_guids() {
    fixtures::prepare();
    let directory = "target/fixtures/s4";
    std::fs::create_dir_all(directory).expect("搬移夹具目录可建");

    // 搬移：#2（3072..4095）平移到 5120，分区内容随数据步一起搬到新位置。
    let moved = format!("{directory}/move.img");
    std::fs::copy(std::path::Path::new(fixtures::BASE).join("gpt.img"), &moved)
        .expect("复制 GPT 夹具");
    let marker = *b"DATA-MARK";
    // #2 起点之后第 28 个扇区，搬移后应出现在 5120 + 28 处。
    stamp_at(&moved, 3100, &marker);
    let (code, stdout, stderr) =
        run_argv(&["move", &format!("{moved}:2"), "--start", "5120", "--yes"]);
    assert_eq!(code, 0, "搬移应成功：{stderr}");
    assert!(stdout.contains("moved partition #2"), "{stdout}");
    let (code, stdout, _) = run_argv(&["layout", &moved, "--json"]);
    assert_eq!(code, 0);
    assert!(stdout.contains("\"first_lba\":5120"), "{stdout}");
    assert!(stdout.contains("\"last_lba\":6143"), "{stdout}");
    // 搬移不改写已有分区的类型 GUID。
    assert!(
        stdout.contains("\"type\":\"0FC63DAF-8483-4772-8E79-3D69D8477DE4\""),
        "搬移后 #2 的类型 GUID 应保持不变：{stdout}"
    );
    assert!(
        stdout.contains("\"type\":\"C12A7328-F81F-11D2-BA4B-00A0C93EC93B\""),
        "未参与搬移的 #1 类型 GUID 应保持不变：{stdout}"
    );
    // 内容确实搬到新起点。
    assert_eq!(
        read_at(&moved, 5148, marker.len()),
        marker,
        "搬移后的分区内容缺失"
    );

    // 复制：#1（2048..3071）内容复制到新槽位 6144，源保持不变。
    let copied = format!("{directory}/copy.img");
    std::fs::copy(
        std::path::Path::new(fixtures::BASE).join("gpt.img"),
        &copied,
    )
    .expect("复制 GPT 夹具");
    stamp_at(&copied, 2050, &marker);
    let (code, stdout, stderr) = run_argv(&[
        "copy",
        &format!("{copied}:1"),
        "--start",
        "6144",
        "--name",
        "clone",
        "--yes",
    ]);
    assert_eq!(code, 0, "复制应成功：{stderr}");
    assert!(stdout.contains("copied to partition #3"), "{stdout}");
    let (code, stdout, _) = run_argv(&["layout", &copied, "--json"]);
    assert_eq!(code, 0);
    assert!(stdout.contains("\"first_lba\":6144"), "{stdout}");
    assert!(stdout.contains("\"name\":\"clone\""), "{stdout}");
    // 副本继承源类型 GUID（“不改写用户已有类型”）。
    assert!(
        stdout.contains("\"type\":\"C12A7328-F81F-11D2-BA4B-00A0C93EC93B\""),
        "副本应继承源类型 GUID：{stdout}"
    );
    // 源与副本都保留内容。
    assert_eq!(
        read_at(&copied, 2050, marker.len()),
        marker,
        "复制不得移动源内容"
    );
    assert_eq!(read_at(&copied, 6146, marker.len()), marker, "副本内容缺失");

    // 越界的搬移应拒绝且不改字节。
    let guarded = format!("{directory}/guard.img");
    std::fs::copy(
        std::path::Path::new(fixtures::BASE).join("gpt.img"),
        &guarded,
    )
    .expect("复制 GPT 夹具");
    let before = std::fs::read(&guarded).expect("读取镜像");
    let (code, _, _) = run_argv(&["move", &format!("{guarded}:2"), "--start", "3072", "--yes"]);
    assert_eq!(code, 0, "起点相同的搬移应是 no-op 成功");
    let (code, _, _) = run_argv(&["move", &format!("{guarded}:2"), "--start", "8000", "--yes"]);
    assert_eq!(code, 3, "越过可用区的搬移应拒绝");
    assert_eq!(
        std::fs::read(&guarded).expect("读取镜像"),
        before,
        "拒绝时不得改字节"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn resize_rewrites_the_table_and_refuses_unsafe_shrinks() {
    fixtures::prepare();
    let directory = "target/fixtures/s6";
    std::fs::create_dir_all(directory).expect("扩缩夹具目录可建");
    let image = format!("{directory}/gpt.img");
    std::fs::copy(std::path::Path::new(fixtures::BASE).join("gpt.img"), &image)
        .expect("复制 GPT 夹具");
    let original = std::fs::read(&image).expect("读取夹具");

    // 用法错误：缺 SIZE/--end、同给两者、--end 缺分区选择器。
    let (code, _, stderr) = run_argv(&["resize", &format!("{image}:2"), "--yes"]);
    assert_eq!(code, 2, "缺尺寸应是用法错误：{stderr}");
    let (code, _, _) = run_argv(&[
        "resize",
        &format!("{image}:2"),
        "8M",
        "--end",
        "5000",
        "--yes",
    ]);
    assert_eq!(code, 2, "SIZE 与 --end 互斥");
    let (code, _, _) = run_argv(&["resize", &image, "--end", "5000", "--yes"]);
    assert_eq!(code, 2, "--end 需要分区选择器");
    let (code, _, _) = run_argv(&["resize", &format!("{image}:2"), "grow"]);
    assert_eq!(code, 2, "缺 --yes 应是用法错误");
    assert_eq!(
        std::fs::read(&image).expect("读取夹具"),
        original,
        "用法错误不得改字节"
    );

    // 扩到右侧空闲末端：partition #2 由 4095 延伸到 last usable 8158。
    let (code, stdout, stderr) =
        run_argv(&["resize", &format!("{image}:2"), "grow", "--no-fs", "--yes"]);
    assert_eq!(code, 0, "只改表的扩容应成功：{stderr}");
    assert!(stdout.contains("resized partition #2"), "{stdout}");
    let (code, stdout, _) = run_argv(&["layout", &image, "--json"]);
    assert_eq!(code, 0);
    assert!(stdout.contains("\"last_lba\":8158"), "{stdout}");

    // 收缩表项但没有先缩文件系统：拒绝，且不改字节。
    let grown = std::fs::read(&image).expect("读取夹具");
    let (code, _, _) = run_argv(&[
        "resize",
        &format!("{image}:2"),
        "--end",
        "5000",
        "--no-fs",
        "--yes",
    ]);
    assert_eq!(code, 3, "--no-fs 不得收缩");
    // 越过后端与越过可用区都拒绝。
    let (code, _, _) = run_argv(&[
        "resize",
        &format!("{image}:2"),
        "--end",
        "99999",
        "--no-fs",
        "--yes",
    ]);
    assert_eq!(code, 3, "终点越过可用区应拒绝");
    assert_eq!(
        std::fs::read(&image).expect("读取夹具"),
        grown,
        "拒绝时目标字节不得改变"
    );

    // 干跑：打印计划但不写字节。
    let dry = format!("{directory}/dry.img");
    std::fs::copy(std::path::Path::new(fixtures::BASE).join("gpt.img"), &dry)
        .expect("复制 GPT 夹具");
    let before = std::fs::read(&dry).expect("读取夹具");
    let (code, stdout, stderr) = run_argv(&[
        "resize",
        &format!("{dry}:2"),
        "--end",
        "6000",
        "--no-fs",
        "--dry-run",
    ]);
    assert_eq!(code, 0, "干跑应成功：{stderr}");
    assert!(stdout.contains("dry run"), "{stdout}");
    assert!(stdout.contains("6000"), "{stdout}");
    assert_eq!(
        std::fs::read(&dry).expect("读取夹具"),
        before,
        "干跑不得改字节"
    );

    // `--align mib` 把终点下取整到 1 MiB 边界（6000 -> 4096）。
    let aligned = format!("{directory}/aligned.img");
    std::fs::copy(
        std::path::Path::new(fixtures::BASE).join("gpt.img"),
        &aligned,
    )
    .expect("复制 GPT 夹具");
    let (code, stdout, stderr) = run_argv(&[
        "resize",
        &format!("{aligned}:2"),
        "--end",
        "6000",
        "--align",
        "mib",
        "--no-fs",
        "--dry-run",
    ]);
    assert_eq!(code, 0, "对齐干跑应成功：{stderr}");
    assert!(stdout.contains("4096"), "对齐后的终点应是 4096：{stdout}");

    // 内容未识别时默认要扩文件系统：拒绝。
    let unknown = format!("{directory}/unknown.img");
    std::fs::copy(
        std::path::Path::new(fixtures::BASE).join("gpt.img"),
        &unknown,
    )
    .expect("复制 GPT 夹具");
    let before = std::fs::read(&unknown).expect("读取夹具");
    let (code, _, _) = run_argv(&["resize", &format!("{unknown}:2"), "--end", "6000", "--yes"]);
    assert_eq!(code, 3, "内容未识别时不得臆测文件系统");
    assert_eq!(
        std::fs::read(&unknown).expect("读取夹具"),
        before,
        "拒绝时目标字节不得改变"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn resize_refuses_sizes_that_overflow_or_fall_below_a_sector() {
    fixtures::prepare();
    let directory = "target/fixtures/s6";
    std::fs::create_dir_all(directory).expect("扩缩夹具目录可建");
    let image = format!("{directory}/overflow.img");
    std::fs::copy(std::path::Path::new(fixtures::BASE).join("gpt.img"), &image)
        .expect("复制 GPT 夹具");
    let original = std::fs::read(&image).expect("读取夹具");
    let target = format!("{image}:2");

    // `+N`/`-N` 越过 u64 可表达的范围：SIZE 溢出，退 3。
    // 同一段还覆盖百分比形态：先乘后除的结果超出 u64，以及百分比收缩超过当前
    // 尺寸。百分比放大在 checked_add 处也会同类溢出，同文案、同退出码；当前分区
    // 不足 1 MiB 时被 1 MiB 下取整遮蔽，按同类认领。
    for size in [
        "+18446744073709551615",
        "-18446744073709551615",
        "+18446744073709551615%",
        "-100000000%",
    ] {
        let (code, _, stderr) = run_argv(&["resize", &target, size, "--no-fs", "--yes"]);
        assert_eq!(code, 3, "SIZE {size} 应拒绝：{stderr}");
    }

    // 绝对 SIZE 不足一个扇区：退 3。
    let (code, _, stderr) = run_argv(&["resize", &target, "1", "--no-fs", "--yes"]);
    assert_eq!(code, 3, "不足一个扇区应拒绝：{stderr}");

    // 绝对 SIZE 越出 LBA 区间：退 3；干跑走同一判据。
    for dry_run in [false, true] {
        let mut argv = vec![
            "resize",
            target.as_str(),
            "18446744073709551615",
            "--no-fs",
            "--yes",
        ];
        if dry_run {
            argv.push("--dry-run");
        }
        let (code, _, stderr) = run_argv(&argv);
        assert_eq!(
            code, 3,
            "SIZE 越出 LBA 区间应拒绝（dry_run={dry_run}）：{stderr}"
        );
    }

    assert_eq!(
        std::fs::read(&image).expect("读取夹具"),
        original,
        "拒绝时目标字节不得改变"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn resize_refuses_grow_without_room_and_sizes_past_the_usable_range() {
    fixtures::prepare();
    let directory = "target/fixtures/s6";
    std::fs::create_dir_all(directory).expect("扩缩夹具目录可建");
    let image = format!("{directory}/no-room.img");
    std::fs::copy(std::path::Path::new(fixtures::BASE).join("gpt.img"), &image)
        .expect("复制 GPT 夹具");
    let target = |n: u32| format!("{image}:{n}");

    // 顶到 last usable 后再 `grow`：拒绝，退 3。
    let (code, _, stderr) = run_argv(&["resize", &target(2), "grow", "--no-fs", "--yes"]);
    assert_eq!(code, 0, "首次扩容应成功：{stderr}");
    let after_grow = std::fs::read(&image).expect("读取夹具");
    let (code, _, stderr) = run_argv(&["resize", &target(2), "grow", "--no-fs", "--yes"]);
    assert_eq!(code, 3, "已顶到 last usable 的 grow 应拒绝：{stderr}");
    assert_eq!(
        std::fs::read(&image).expect("读取夹具"),
        after_grow,
        "拒绝时目标字节不得改变"
    );

    // 右侧被邻接分区挡住（#1 的右边是 #2）：`grow` 拒绝，退 3。
    let (code, _, stderr) = run_argv(&["resize", &target(1), "grow", "--no-fs", "--yes"]);
    assert_eq!(code, 3, "右侧被占的 grow 应拒绝：{stderr}");

    // 绝对 SIZE 换算后越出可用区：拒绝，退 3。
    let before = std::fs::read(&image).expect("读取夹具");
    let (code, _, stderr) = run_argv(&["resize", &target(2), "99999999", "--no-fs", "--yes"]);
    assert_eq!(code, 3, "SIZE 越出可用区应拒绝：{stderr}");

    // 绝对 SIZE 需要的增长超过右侧空闲：拒绝，退 3。
    let (code, _, stderr) = run_argv(&["resize", &target(1), "2M", "--no-fs", "--yes"]);
    assert_eq!(code, 3, "增长超过右侧空闲应拒绝：{stderr}");
    assert_eq!(
        std::fs::read(&image).expect("读取夹具"),
        before,
        "拒绝时目标字节不得改变"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn resize_refuses_mbr_relocation_flags_and_no_table_targets() {
    fixtures::prepare();
    let directory = "target/fixtures/s6";
    std::fs::create_dir_all(directory).expect("扩缩夹具目录可建");

    // MBR 主表没有搬移通道：`--allow-move` 与 `--chunk` 均按拒绝处理，退 3。
    let mbr = format!("{directory}/mbr-flags.img");
    std::fs::copy(std::path::Path::new(fixtures::BASE).join("mbr.img"), &mbr)
        .expect("复制 MBR 夹具");
    let before = std::fs::read(&mbr).expect("读取夹具");
    let (code, _, stderr) = run_argv(&[
        "resize",
        &format!("{mbr}:1"),
        "grow",
        "--allow-move",
        "--no-fs",
        "--yes",
    ]);
    assert_eq!(code, 3, "MBR 不接受 --allow-move：{stderr}");
    let (code, _, stderr) = run_argv(&[
        "resize",
        &format!("{mbr}:1"),
        "+1M",
        "--chunk",
        "1",
        "--no-fs",
        "--yes",
    ]);
    assert_eq!(code, 3, "MBR 不接受 --chunk：{stderr}");
    assert_eq!(
        std::fs::read(&mbr).expect("读取夹具"),
        before,
        "拒绝时目标字节不得改变"
    );

    // 无分区表的目标：没有可扩缩的表，拒绝（退 3）；分区与整盘两种形态同判据。
    let empty = format!("{directory}/no-table.img");
    std::fs::copy(
        std::path::Path::new(fixtures::BASE).join("empty.img"),
        &empty,
    )
    .expect("复制空夹具");
    let (code, _, stderr) =
        run_argv(&["resize", &format!("{empty}:1"), "grow", "--no-fs", "--yes"]);
    assert_eq!(code, 3, "无表目标应拒绝：{stderr}");
    let (code, _, stderr) = run_argv(&["resize", &format!("{empty}:1"), "1M", "--no-fs", "--yes"]);
    assert_eq!(code, 3, "无表目标应拒绝：{stderr}");
}

#[cfg(target_os = "linux")]
#[test]
fn filesystem_commands_refuse_without_touching_the_target() {
    fixtures::prepare();
    let directory = "target/fixtures/s5";
    std::fs::create_dir_all(directory).expect("文件系统夹具目录可建");
    let image = format!("{directory}/blank-content.img");
    std::fs::copy(std::path::Path::new(fixtures::BASE).join("gpt.img"), &image)
        .expect("复制带分区的 GPT 夹具");
    let original = std::fs::read(&image).expect("读取夹具");

    let (code, _, _) = run_argv(&["mkfs", &format!("{image}:1"), "ext4"]);
    assert_eq!(code, 2, "缺 --yes 应是用法错误");

    let (code, _, _) = run_argv(&["mkfs", &format!("{image}:1"), "bogus", "--yes"]);
    assert_eq!(code, 2, "未知文件系统应是用法错误");

    let (code, _, _) = run_argv(&["mkfs", &format!("{image}:5"), "ext4", "--yes"]);
    assert_eq!(code, 3, "不存在的分区应拒绝");

    let (code, _, _) = run_argv(&["resize", &format!("{image}:1"), "--fs-only", "--yes"]);
    assert_eq!(code, 3, "内容未识别时不得臆测文件系统");

    assert_eq!(
        std::fs::read(&image).expect("读取夹具"),
        original,
        "拒绝时目标字节不得改变"
    );
}

/// 用例命令行对应的入口名：`records` 的子命令用空格拼接，其余取第一个词。
fn entry_name(argv: &[&'static str]) -> &'static str {
    match argv {
        ["records", subcommand, ..] => {
            // `records list` 等入口名在声明表里是两段；这里只借用静态串，不拼接。
            match *subcommand {
                "list" => "records list",
                "verify" => "records verify",
                "show" => "records show",
                other => other,
            }
        }
        [first, ..] => first,
        [] => "",
    }
}

#[test]
fn every_case_matches_its_observable_result() {
    fixtures::prepare();
    let mut not_executed: Vec<&str> = Vec::new();
    let mut executed = 0usize;
    for case in CASES {
        // 写命令需要能写目标的宿主，判断取自命令面声明。被跳过的用例不执行、
        // 不计通过，并在下面按名字打印。
        if !diskedit::platform::host_writes()
            && diskedit::app::cli::declare::is_write_entry(entry_name(case.argv))
        {
            not_executed.push(case.name);
            continue;
        }
        executed += 1;
        let (code, stdout, stderr) = run(case);
        assert_eq!(code, i32::from(case.exit), "{} 的退出码不符", case.name);
        if !case.stdout.is_empty() {
            assert!(
                stdout.contains(case.stdout),
                "{} 的 stdout 缺少 `{}`；实际：{stdout}",
                case.name,
                case.stdout
            );
        }
        if !case.stderr.is_empty() {
            assert!(
                stderr.contains(case.stderr),
                "{} 的 stderr 缺少 `{}`；实际：{stderr}",
                case.name,
                case.stderr
            );
        }
    }
    assert_eq!(
        executed + not_executed.len(),
        CASES.len(),
        "执行数与跳过数必须覆盖全部用例"
    );
    assert!(executed > 0, "至少应有只读用例在本宿主上执行");
    if diskedit::platform::host_writes() {
        assert!(
            not_executed.is_empty(),
            "可写宿主上不得跳过任何用例：{not_executed:?}"
        );
    } else {
        assert!(
            !not_executed.is_empty(),
            "宿主持久化能力声明为不可写，却没有写用例；用例表与能力声明不一致"
        );
        eprintln!(
            "not executed on {}: {} write cases ({})",
            diskedit::platform::host_display_name(),
            not_executed.len(),
            not_executed.join(", ")
        );
    }
}

/// 以指定的环境变量运行二进制；用于把记录根目录隔离到夹具内。
#[cfg(target_os = "linux")]
fn run_argv_env(argv: &[&str], env: &[(&str, &str)]) -> (i32, String, String) {
    let mut command = support::process::diskedit("case-runner-env");
    command.args(argv);
    for (key, value) in env {
        command.env(key, value);
    }
    let output = command
        .output()
        .unwrap_or_else(|error| panic!("运行 {argv:?} 失败: {error}"));
    (
        output.status.code().expect("子进程应正常退出"),
        String::from_utf8_lossy(&output.stdout).into_owned(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )
}

#[cfg(target_os = "linux")]
#[test]
fn undo_refuses_a_target_without_a_record() {
    fixtures::prepare();
    let directory = "target/fixtures/s7";
    std::fs::create_dir_all(directory).expect("夹具目录可建");
    let image = "target/fixtures/s7/blank.img";
    copy_fixture("blank.img", image);
    let state = std::path::absolute("target/fixtures/s7/state")
        .expect("状态根绝对路径")
        .to_string_lossy()
        .into_owned();
    drop(std::fs::remove_dir_all(&state));
    let (code, _stdout, stderr) = run_argv_env(
        &["undo", image, "--yes"],
        &[("XDG_STATE_HOME", state.as_str())],
    );
    assert_eq!(code, 3, "没有记录应被拒绝：{stderr}");
    assert!(stderr.contains("no recovery record"), "{stderr}");
}

#[test]
fn undo_refuses_a_partition_selector() {
    let (code, _stdout, stderr) = run_argv(&["undo", "disk.img:1", "--yes"]);
    assert_eq!(code, 2, "undo 不接受分区选择器：{stderr}");
}

#[test]
fn read_only_layout_emits_one_structured_json_document() {
    fixtures::prepare();
    // 只读命令统一输出本实现的结构化 JSON：单个对象、字段集稳定。
    let (code, stdout, _) = run_argv(&["layout", "target/fixtures/s1/gpt.img", "--json"]);
    assert_eq!(code, 0);
    let trimmed = stdout.trim();
    assert!(
        trimmed.starts_with('{') && trimmed.ends_with('}'),
        "{stdout}"
    );
    for key in ["\"label\":\"gpt\"", "\"disk_guid\":", "\"partitions\":["] {
        assert!(stdout.contains(key), "缺少字段 {key}：{stdout}");
    }
}

// 只读命令不得改动目标任何一个字节（parted NEWS：只读操作曾改写混合 MBR）。
#[test]
fn read_only_commands_leave_the_target_bytes_unchanged() {
    fixtures::prepare();
    let path = "target/fixtures/s1/gpt.img";
    let before = std::fs::read(path).expect("读取夹具");
    let (code, _stdout, stderr) = run_argv(&["layout", path, "--json"]);
    assert_eq!(code, 0, "只读 layout 应成功：{stderr}");
    assert_eq!(
        std::fs::read(path).expect("读取夹具"),
        before,
        "只读命令改动了目标字节"
    );
}

// 无盘标的目标只报告空表，不崩溃、不写盘（parted disk_set 曾在无盘标时崩溃）。
#[test]
fn layout_reports_an_empty_table_without_crashing() {
    fixtures::prepare();
    let path = "target/fixtures/s1/empty.img";
    let before = std::fs::read(path).expect("读取夹具");
    let (code, stdout, stderr) = run_argv(&["layout", path, "--json"]);
    assert_eq!(code, 0, "无表目标应正常报告：{stderr}");
    assert!(stdout.contains("\"label\":\"none\""), "{stdout}");
    assert!(stdout.contains("\"partitions\":[]"), "{stdout}");
    assert_eq!(
        std::fs::read(path).expect("读取夹具"),
        before,
        "layout 改动了目标"
    );
}

/// 读 GPT 主分区项数组里第 `index` 个条目的 PARTUUID（从 1 计）。
#[cfg(target_os = "linux")]
fn entry_partuuid(bytes: &[u8], index: usize) -> [u8; 16] {
    let table =
        u64::from_le_bytes(bytes[512 + 72..512 + 80].try_into().expect("表头完整")) as usize * 512;
    let offset = table + (index - 1) * 128 + 16;
    bytes[offset..offset + 16]
        .try_into()
        .expect("分区项在镜像内")
}

// 复制出的分区必须有自己的 PARTUUID（sfdisk 还原式复制会撞 UUID）；同一目标重复复制
// 到同一槽位必须得到同一个值（派生不含随机源）。
#[cfg(target_os = "linux")]
#[test]
fn a_copied_partition_gets_its_own_deterministic_partuuid() {
    fixtures::prepare();
    let directory = "target/fixtures/s4";
    std::fs::create_dir_all(directory).expect("复制夹具目录可建");
    let path = format!("{directory}/uuid.img");
    std::fs::copy(std::path::Path::new(fixtures::BASE).join("gpt.img"), &path)
        .expect("复制 GPT 夹具");
    let source = entry_partuuid(&std::fs::read(&path).expect("读取镜像"), 1);
    let copy = |start: &str| {
        let (code, _stdout, stderr) =
            run_argv(&["copy", &format!("{path}:1"), "--start", start, "--yes"]);
        assert_eq!(code, 0, "复制应成功：{stderr}");
        entry_partuuid(&std::fs::read(&path).expect("读取镜像"), 3)
    };
    let first = copy("6144");
    assert_ne!(first, source, "副本不得复用源的 PARTUUID");
    let (code, _stdout, stderr) = run_argv(&["delete", &format!("{path}:3"), "--yes"]);
    assert_eq!(code, 0, "删除副本应成功：{stderr}");
    assert_eq!(copy("6144"), first, "同一槽位的重复复制应得到同一 PARTUUID");
}

#[cfg(target_os = "linux")]
#[test]
fn resize_refuses_a_target_without_a_table_or_a_missing_partition() {
    fixtures::prepare();
    let (code, _stdout, stderr) =
        run_argv(&["resize", "target/fixtures/s1/empty.img", "32M", "--yes"]);
    assert_eq!(code, 3, "无表目标应拒绝：{stderr}");
    assert!(
        stderr.contains("target exceeds device/image size"),
        "{stderr}"
    );

    let (code, _stdout, stderr) = run_argv(&[
        "resize",
        "target/fixtures/s1/mbr.img:9",
        "32M",
        "--sector-size",
        "512",
        "--yes",
    ]);
    assert_eq!(code, 3, "缺失分区应拒绝：{stderr}");
    assert!(stderr.contains("does not exist"), "{stderr}");
}

#[test]
fn check_reports_the_reason_it_cannot_act() {
    fixtures::prepare();
    // 检查器的失败原因必须可见：既给结论，也给成因与下一步。
    let (code, _stdout, stderr) = run_argv(&["check", "target/fixtures/s1/gpt.img:1"]);
    assert_eq!(code, 6, "未识别内容应不支持：{stderr}");
    assert!(stderr.contains("unsupported:"), "{stderr}");
    assert!(stderr.contains("filesystem type unrecognized"), "{stderr}");
}

#[test]
fn target_selector_edge_cases_match_the_lexical_contract() {
    fixtures::prepare();
    for selector in ["01", "0001"] {
        let target = format!("target/fixtures/s1/gpt.img:{selector}");
        let (code, _stdout, stderr) = run_argv(&["check", &target]);
        assert_eq!(
            code, 6,
            "前导零应按数值 1 进入检查判定，而不是字面路径：{stderr}"
        );
        assert!(stderr.contains("unsupported"), "{stderr}");
    }

    for target in [
        "target/fixtures/s1/gpt.img:0",
        "target/fixtures/s1/gpt.img:0000",
        "target/fixtures/s1/gpt.img:4294967296",
        ":last",
    ] {
        let (code, _stdout, stderr) = run_argv(&["layout", target]);
        assert_eq!(code, 2, "{target} 必须是用法错误：{stderr}");
    }

    let (code, _stdout, stderr) = run_argv(&["layout", ""]);
    assert_eq!(code, 3, "完全为空的 TARGET 留到打开阶段：{stderr}");
    assert!(!stderr.contains("target path is empty"), "{stderr}");

    for target in [
        "target/fixtures/s1/gpt.img:",
        "target/fixtures/s1/gpt.img:+1",
    ] {
        let (code, _stdout, _stderr) = run_argv(&["layout", target]);
        assert_eq!(code, 3, "非数字/空后缀按字面路径打开并失败：{target}");
    }
}

/// 按 Linux 宿主的同一算式（`file\0` + dev + ino + len 的 SHA-256）取镜像指纹。
#[cfg(target_os = "linux")]
fn image_fingerprint(image: &str) -> diskedit_core::fingerprint::Fingerprint {
    let metadata = std::fs::metadata(image).expect("镜像可读");
    let mut hasher = Sha256::new();
    hasher.update(b"file\0");
    hasher.update(metadata.dev().to_le_bytes());
    hasher.update(metadata.ino().to_le_bytes());
    hasher.update(metadata.len().to_le_bytes());
    diskedit_core::fingerprint::Fingerprint::strong(hasher.finalize().into())
}

/// 记录目录与宿主一致：`<XDG_STATE_HOME>/diskedit/images/<指纹前 16 字节>`。
#[cfg(target_os = "linux")]
fn record_state_dir(state: &str, image: &str) -> PathBuf {
    let fingerprint = image_fingerprint(image);
    let name: String = fingerprint.bytes()[..16]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    Path::new(state).join("diskedit").join("images").join(name)
}

#[cfg(target_os = "linux")]
fn record_body(
    target: diskedit_core::fingerprint::Fingerprint,
) -> diskedit_core::record::RecordBody {
    diskedit_core::record::RecordBody {
        target,
        length_generation: 0,
        plan_digest: [0u8; 32],
    }
}

#[cfg(target_os = "linux")]
#[test]
fn records_show_refuses_a_damaged_or_foreign_record() {
    fixtures::prepare();
    let directory = "target/fixtures/s7/records-show";
    drop(std::fs::remove_dir_all(directory));
    std::fs::create_dir_all(directory).expect("夹具目录可建");
    let image = format!("{directory}/gpt.img");
    std::fs::copy(Path::new(fixtures::BASE).join("gpt.img"), &image).expect("复制夹具");
    let state = std::path::absolute(format!("{directory}/state"))
        .expect("状态根绝对路径")
        .to_string_lossy()
        .into_owned();
    drop(std::fs::remove_dir_all(&state));
    let record_dir = record_state_dir(&state, &image);
    std::fs::create_dir_all(&record_dir).expect("记录目录可建");
    let record = record_dir.join("record");

    let body = record_body(image_fingerprint(&image));
    let valid = diskedit_core::record::encode(&body, &[]).expect("记录可编码");

    // 截断：零帧记录的载荷前缀被截掉尾部。
    std::fs::write(&record, &valid[..valid.len() - 4]).expect("记录可写");
    let (code, _stdout, stderr) =
        run_argv_env(&["records", "show", &image], &[("XDG_STATE_HOME", &state)]);
    assert_eq!(code, 3, "截断记录必须拒绝：{stderr}");
    assert!(
        stderr.contains("byte length does not match its declared payload length"),
        "{stderr}"
    );

    // 校验不符：翻转载荷中间的一个字节。
    let mut corrupt = valid.clone();
    let at = corrupt.len() / 2;
    corrupt[at] ^= 0xFF;
    std::fs::write(&record, &corrupt).expect("记录可写");
    let (code, _stdout, stderr) =
        run_argv_env(&["records", "show", &image], &[("XDG_STATE_HOME", &state)]);
    assert_eq!(code, 3, "校验不符必须拒绝：{stderr}");
    assert!(stderr.contains("CRC does not match"), "{stderr}");

    // 外来格式标识：长度足够但 magic 不是当前格式标识。
    std::fs::write(&record, vec![0u8; 200]).expect("记录可写");
    let (code, _stdout, stderr) =
        run_argv_env(&["records", "show", &image], &[("XDG_STATE_HOME", &state)]);
    assert_eq!(code, 3, "非当前格式标识必须按外来记录拒绝：{stderr}");
    assert!(
        stderr.contains("magic is not the current record format"),
        "{stderr}"
    );

    // 外来：合法记录，但属于另一个目标。
    let foreign = diskedit_core::record::encode(
        &record_body(diskedit_core::fingerprint::Fingerprint::strong([0x42; 32])),
        &[],
    )
    .expect("记录可编码");
    std::fs::write(&record, &foreign).expect("记录可写");
    let (code, _stdout, stderr) =
        run_argv_env(&["records", "show", &image], &[("XDG_STATE_HOME", &state)]);
    assert_eq!(code, 3, "外来记录必须拒绝：{stderr}");
    assert!(stderr.contains("belongs to a different target"), "{stderr}");

    // 非普通文件：记录位置被目录占住，读不出字节。
    std::fs::remove_file(&record).expect("记录可删");
    std::fs::create_dir(&record).expect("目录可建");
    let (code, _stdout, stderr) =
        run_argv_env(&["records", "show", &image], &[("XDG_STATE_HOME", &state)]);
    assert_eq!(code, 3, "非普通记录条目必须拒绝：{stderr}");
    assert!(stderr.contains("cannot be decoded"), "{stderr}");
    assert!(stderr.contains("not a regular file"), "{stderr}");
}

#[cfg(target_os = "linux")]
#[test]
fn a_write_refuses_when_the_record_cannot_be_decoded() {
    // 记录文件存在但解码不了：写入必须停下来。删掉这条拒绝就会把"读不出来"
    // 当成"没有记录"继续，用例会以 0 或别的退出码结束。
    fixtures::prepare();
    let directory = "target/fixtures/s7/write-unreadable-record";
    drop(std::fs::remove_dir_all(directory));
    std::fs::create_dir_all(directory).expect("夹具目录可建");
    let image = format!("{directory}/gpt.img");
    std::fs::copy(Path::new(fixtures::BASE).join("gpt.img"), &image).expect("复制夹具");
    let state = std::path::absolute(format!("{directory}/state"))
        .expect("状态根绝对路径")
        .to_string_lossy()
        .into_owned();
    drop(std::fs::remove_dir_all(&state));
    let record_dir = record_state_dir(&state, &image);
    std::fs::create_dir_all(&record_dir).expect("记录目录可建");
    let record = record_dir.join("record");
    for (bytes, foreign) in [
        (vec![0u8; 200], true),
        (
            {
                let mut damaged = vec![0u8; 200];
                damaged[..4].copy_from_slice(&diskedit_core::record::MAGIC);
                damaged
            },
            false,
        ),
    ] {
        std::fs::write(&record, bytes).expect("记录可写");
        let (code, _stdout, stderr) = run_argv_env(
            &[
                "add",
                &image,
                "1M",
                "--yes",
                "--type-guid",
                "0FC63DAF-8483-4772-8E79-3D69D8477DE4",
            ],
            &[("XDG_STATE_HOME", &state)],
        );
        assert_eq!(code, 3, "记录不可采用必须拒绝写入：{stderr}");
        if foreign {
            assert!(stderr.contains("foreign"), "{stderr}");
            assert!(!stderr.contains("cannot be decoded"), "{stderr}");
        } else {
            assert!(stderr.contains("cannot be decoded"), "{stderr}");
            assert!(!stderr.contains("foreign"), "{stderr}");
        }
    }
}
#[cfg(target_os = "linux")]
#[test]
fn resize_allow_move_relocates_the_blocking_partition() {
    fixtures::prepare();
    let directory = "target/fixtures/s6";
    std::fs::create_dir_all(directory).expect("扩缩夹具目录可建");
    let image = format!("{directory}/allow-move.img");
    std::fs::copy(std::path::Path::new(fixtures::BASE).join("gpt.img"), &image)
        .expect("复制 GPT 夹具");

    // 右侧本来就空时 `--allow-move` 没有可搬对象：拒绝，退 3。
    let (code, _, stderr) = run_argv(&[
        "resize",
        &format!("{image}:2"),
        "grow",
        "--allow-move",
        "--no-fs",
        "--yes",
    ]);
    assert_eq!(code, 3, "右侧空闲时 --allow-move 应拒绝：{stderr}");

    // `grow --allow-move`：右侧的 #2 被整体右移，#1 吃到盘尾余量。
    let (code, stdout, stderr) = run_argv(&[
        "resize",
        &format!("{image}:1"),
        "grow",
        "--allow-move",
        "--no-fs",
        "--yes",
    ]);
    assert_eq!(code, 0, "带 --allow-move 的扩容应成功：{stderr}");
    assert!(
        stdout.contains("relocated 1 blocking partition"),
        "应报告搬移了挡路分区：{stdout}"
    );

    let (code, stdout, _) = run_argv(&["layout", &image, "--json"]);
    assert_eq!(code, 0);
    assert!(
        stdout.contains("\"first_lba\":2048,\"fs\":\"unknown\",\"last_lba\":7134"),
        "{stdout}"
    );
    assert!(
        stdout.contains("\"first_lba\":7135,\"fs\":\"unknown\",\"last_lba\":8158"),
        "{stdout}"
    );
}
#[cfg(target_os = "linux")]
const SWAP_IMAGE_BYTES: u64 = 8192 * 512;
#[cfg(target_os = "linux")]
const SWAP_PARTITION_START: u64 = 2048;
#[cfg(target_os = "linux")]
const SWAP_OLD_SECTORS: u64 = 2048;
#[cfg(target_os = "linux")]
const SWAP_SATISFIED_SECTORS: u64 = 6144;

/// 每个用例独占 `/tmp` 下的镜像、状态根与子进程临时目录；断言失败也会清理。
#[cfg(target_os = "linux")]
struct SwapRecordScene {
    directory: PathBuf,
    image: String,
    state: String,
    identity: diskedit_core::fingerprint::Fingerprint,
}

#[cfg(target_os = "linux")]
impl SwapRecordScene {
    fn new(label: &str, old_sectors: u32) -> Self {
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("时钟")
            .as_nanos();
        let directory =
            PathBuf::from("/tmp").join(format!("diskedit-{label}-{}-{unique}", std::process::id()));
        std::fs::create_dir(&directory).expect("独占临时目录可建");
        let image_path = directory.join("swap.img");
        let state_path = directory.join("state");

        let start = SWAP_PARTITION_START as u32;
        let sectors = old_sectors;
        let mut bytes = vec![0u8; SWAP_IMAGE_BYTES as usize];
        let entry = 446;
        bytes[entry + 4] = 0x82;
        bytes[entry + 8..entry + 12].copy_from_slice(&start.to_le_bytes());
        bytes[entry + 12..entry + 16].copy_from_slice(&sectors.to_le_bytes());
        bytes[510] = 0x55;
        bytes[511] = 0xAA;
        let partition = SWAP_PARTITION_START as usize * 512;
        bytes[partition + 1024..partition + 1028].copy_from_slice(&1u32.to_le_bytes());
        bytes[partition + 4086..partition + 4096].copy_from_slice(b"SWAPSPACE2");
        std::fs::write(&image_path, bytes).expect("swap 镜像可写");

        let image = image_path.to_string_lossy().into_owned();
        let state = state_path.to_string_lossy().into_owned();
        let identity = image_fingerprint(&image);
        Self {
            directory,
            image,
            state,
            identity,
        }
    }

    fn selector(&self) -> String {
        format!("{}:1", self.image)
    }

    fn run(&self, argv: &[&str]) -> (i32, String, String) {
        let temporary = self.directory.to_string_lossy().into_owned();
        run_argv_env(
            argv,
            &[
                ("XDG_STATE_HOME", self.state.as_str()),
                ("TMPDIR", temporary.as_str()),
            ],
        )
    }

    fn record_path(&self) -> PathBuf {
        record_state_dir(&self.state, &self.image).join("record")
    }

    fn write_record_bytes(&self, bytes: &[u8]) {
        let path = self.record_path();
        std::fs::create_dir_all(path.parent().expect("记录父目录")).expect("记录目录可建");
        std::fs::write(path, bytes).expect("记录可写");
    }

    fn encode_pending_record(&self, original_digest: [u8; 32], intent: &[u8]) -> Vec<u8> {
        use diskedit_core::record::{Frame, FrameKind, RecordBody, encode, length_generation};

        let record = encode(
            &RecordBody {
                target: self.identity,
                length_generation: length_generation(SWAP_IMAGE_BYTES),
                plan_digest: original_digest,
            },
            &[Frame {
                seq: 0,
                kind: FrameKind::Intent,
                completed: false,
                irreversible: true,
                intent: intent.to_vec(),
                regions: Vec::new(),
            }],
        )
        .expect("pending 记录可编码");
        self.write_record_bytes(&record);
        record
    }

    /// 用旧表几何生成真实的“写表 + 重建 swap”计划，再把 MBR 推进到请求终点。
    /// 返回值正是表后不可逆内容步骤首次落盘时的原计划摘要与阶段意图。
    fn satisfy_table_after_a_real_grow_plan(&self) -> ([u8; 32], [u8; 32], Vec<u8>) {
        use diskedit::app::decide::plan::digest::stage_request_digest;
        use diskedit::app::decide::{Decision, StepKind};
        use diskedit::app::observe::{
            Command, PartitionSelector, Request, ResizeRequest, SizeSpec, TargetSpec,
            capture_resize,
        };
        use diskedit_core::fs::ContentKind;

        let image_bytes = std::fs::read(&self.image).expect("读取 swap 镜像");
        let resize = ResizeRequest {
            partition: Some(PartitionSelector::Number(1)),
            size: Some(SizeSpec::Grow),
            end: None,
            grow_to_end: false,
            align: None,
            allow_move: false,
            chunk: None,
            grow_lv: false,
            lv: None,
            no_fs: false,
            fs_only: false,
            dry_run: false,
        };
        let request = Request::new(
            TargetSpec::new(self.image.clone(), Some(PartitionSelector::Number(1))),
            Command::Resize(resize),
        )
        .with_sector_size(Some(512))
        .with_confirmation(true);
        let platform = diskedit::platform::host();
        let snapshot = capture_resize(&platform, &request).expect("真实只读采集旧表现场");
        assert_eq!(
            snapshot.selected.as_ref().map(|p| p.content),
            Some(ContentKind::Swap),
            "旧表现场必须识别为 swap"
        );
        assert!(matches!(
            snapshot.prior,
            diskedit::app::observe::PriorState::Absent
        ));
        let decision = diskedit::app::decide::command::resize::decide(&snapshot, &request);
        let Decision::Execute { plan, .. } = decision else {
            panic!("真实旧表几何应生成扩容计划：{decision:?}");
        };
        assert_eq!(plan.steps().len(), 2, "计划应只有写表与 swap 重建");
        assert!(
            matches!(plan.steps()[0].kind, StepKind::WriteTable { .. }),
            "第一步必须是表提交：{:?}",
            plan.steps()
        );
        let swap_step = plan
            .steps()
            .iter()
            .find(|step| matches!(step.kind, StepKind::RebuildSwap { .. }))
            .expect("计划含 swap 重建步骤")
            .clone();
        let original_digest = plan.request_digest();
        let stage_digest = stage_request_digest(self.identity, std::slice::from_ref(&swap_step));
        let intent = diskedit::app::recovery::bind_stage_intent_parts(
            b"filesystem",
            stage_digest,
            original_digest,
            0,
        );

        // 只推进 MBR 表项，模拟表阶段已经提交；镜像总长度与身份不变。
        let mut committed = image_bytes;
        committed[446 + 12..446 + 16]
            .copy_from_slice(&(SWAP_SATISFIED_SECTORS as u32).to_le_bytes());
        std::fs::write(&self.image, committed).expect("已提交表几何可写");
        (original_digest, stage_digest, intent)
    }
}

#[cfg(target_os = "linux")]
impl Drop for SwapRecordScene {
    fn drop(&mut self) {
        let _cleanup_result = std::fs::remove_dir_all(&self.directory);
    }
}

#[cfg(target_os = "linux")]
#[test]
fn swap_without_a_record_does_not_instruct_replay_of_an_absent_record() {
    let scene = SwapRecordScene::new("swap-absent-record", SWAP_SATISFIED_SECTORS as u32);
    let (code, _, stderr) = scene.run(&["resize", &scene.selector(), "--grow-to-end", "--yes"]);
    assert_eq!(code, 3, "无 prior 的不可验证 swap 应普通拒绝：{stderr}");
    assert!(
        stderr.contains("no reliable read-only size") && stderr.contains("swap"),
        "用例必须确实走到 swap/Unverifiable 无 prior 分支：{stderr}"
    );
    assert!(
        stderr.contains("follow the specific recovery guidance in the error before writing")
            && !stderr.contains("use `diskedit records show` first when a record is present"),
        "实际 stderr 的次行须指向具体成因指引，不另给 records show 优先指令：{stderr}"
    );
    assert!(
        stderr.contains("no recovery record is present")
            && stderr.contains("do not replay or release an absent record"),
        "缺席记录的具体成因不得被成套恢复指引替代：{stderr}"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn swap_present_record_guides_record_recovery_for_both_bare_grow_forms() {
    let scene = SwapRecordScene::new("swap-present-record", SWAP_OLD_SECTORS as u32);
    let (original, stage, intent) = scene.satisfy_table_after_a_real_grow_plan();
    let record = scene.encode_pending_record(original, &intent);
    let decoded = diskedit_core::record::decode(&record).expect("记录必须真实可解码");
    assert_eq!(decoded.frames.len(), 1);
    assert!(!decoded.frames[0].completed);
    assert!(decoded.frames[0].irreversible);
    let prior = diskedit::app::observe::PriorState::Present(diskedit::app::observe::PriorRecord {
        target: scene.identity,
        plan_digest: original,
        pending: true,
        intent: Some(intent.clone()),
        table_preimage: false,
        create_intent: false,
        relocation_chunk: None,
    });
    diskedit::app::decide::admit_prior_plan_with_stage(
        &prior,
        stage,
        Some(scene.identity),
        Some(original),
        Some(stage),
        || scene.record_path().display().to_string(),
    )
    .expect("真实记录必须通过阶段准入，而不是被提前判成冲突");
    let image_before = std::fs::read(&scene.image).expect("读取拒绝前镜像");

    // 夹具意图帧不带配对基线证据：执行器在任何内容写工具之前按待恢复停止。
    for grow_to_end in [false, true] {
        let selector = scene.selector();
        let argv: &[&str] = if grow_to_end {
            &["resize", &selector, "--grow-to-end", "--yes"]
        } else {
            &["resize", &selector, "grow", "--yes"]
        };
        let (code, _, stderr) = scene.run(argv);
        assert_eq!(
            code, 5,
            "grow_to_end={grow_to_end} 的无配对基线不可逆 swap 意图应报待恢复并停止：{stderr}"
        );
        assert!(
            stderr.contains("without its paired baseline evidence"),
            "必须命中写前基线证据缺失闸，而不是运行外部工具：{stderr}"
        );
        assert!(
            stderr.contains("diskedit records show")
                && stderr.contains("diskedit undo")
                && stderr.contains("diskedit release"),
            "待恢复输出必须给出查看记录与恢复/释放指引：{stderr}"
        );
        assert!(
            !stderr.contains("different plan") && !stderr.contains("no recovery record"),
            "不得把该记录误报成计划冲突或缺席记录：{stderr}"
        );
        assert_eq!(
            std::fs::read(&scene.image).expect("读取拒绝后镜像"),
            image_before,
            "拒绝时不得写目标"
        );
        assert_eq!(
            std::fs::read(scene.record_path()).expect("读取仍保留的记录"),
            record,
            "拒绝时不得改动或删除原记录"
        );
    }
}

#[cfg(target_os = "linux")]
#[test]
fn swap_unreadable_record_keeps_the_record_site_guidance() {
    let scene = SwapRecordScene::new("swap-unreadable-record", SWAP_OLD_SECTORS as u32);
    let (original, _, intent) = scene.satisfy_table_after_a_real_grow_plan();
    let valid = scene.encode_pending_record(original, &intent);
    let image_before = std::fs::read(&scene.image).expect("读取拒绝前镜像");

    let mut bad_header = valid.clone();
    bad_header[12] ^= 0xFF;
    let truncated = valid[..valid.len() - 4].to_vec();
    for (kind, bytes, detail) in [
        ("header-crc", bad_header, "record header CRC does not match"),
        ("truncated", truncated, "record payload length mismatch"),
    ] {
        scene.write_record_bytes(&bytes);
        let (code, _, stderr) = scene.run(&["resize", &scene.selector(), "--grow-to-end", "--yes"]);
        assert_eq!(code, 3, "{kind} 必须真实拒绝写入：{stderr}");
        assert!(
            stderr.contains("the record file") && stderr.contains("cannot be decoded"),
            "{kind} 必须按记录不可读而不是缺席处理：{stderr}"
        );
        assert!(
            stderr.contains(detail),
            "{kind} 应保留具体解码成因：{stderr}"
        );
        assert!(
            stderr.contains("inspect the record site")
                && stderr.contains("recover or remove it before writing again"),
            "{kind} 必须给出保留现场并人工恢复或移除的指引：{stderr}"
        );
        assert!(
            !stderr.contains("no reliable read-only size")
                && !stderr.contains("swap was not rebuilt blindly")
                && !stderr.contains("no recovery record"),
            "{kind} 应先被不可读记录准入拦下，不冒充内容未知专属文案：{stderr}"
        );
        assert_eq!(
            std::fs::read(&scene.image).expect("读取拒绝后镜像"),
            image_before,
            "{kind} 拒绝时不得写目标"
        );
        assert_eq!(
            std::fs::read(scene.record_path()).expect("读取损坏记录"),
            bytes,
            "{kind} 的原记录必须保留"
        );
    }
}

#[cfg(target_os = "linux")]
#[test]
fn superfloppy_resize_grows_the_filesystem_and_refuses_unextendable_requests() {
    // 造一个"文件系统即整盘"的现场需要 mke2fs；没有它的宿主跳过（由发版环境验证）。
    if support::process::external("mke2fs", "case-runner-mke2fs-probe")
        .arg("-V")
        .output()
        .is_err()
    {
        return;
    }
    let directory = "target/fixtures/s6";
    std::fs::create_dir_all(directory).expect("扩缩夹具目录可建");
    let image = format!("{directory}/superfloppy.img");
    std::fs::File::create(&image)
        .and_then(|file| file.set_len(8 << 20))
        .expect("创建 8 MiB 镜像");
    let status = support::process::external("mke2fs", "case-runner-mke2fs")
        .args(["-F", "-q", "-t", "ext4", "-b", "1024", &image, "4096"])
        .status()
        .expect("运行 mke2fs");
    assert!(status.success(), "mke2fs 应成功");

    // 文件系统只占 4 MiB：grow 把它撑到整盘 8 MiB。
    let (code, stdout, stderr) = run_argv(&["resize", &image, "grow", "--yes"]);
    assert_eq!(code, 0, "superfloppy 扩容应成功：{stderr}");
    assert!(stdout.contains("superfloppy: ext grown"), "{stdout}");
    let (code, stdout, _) = run_argv(&["layout", &image, "--json"]);
    assert_eq!(code, 0);
    assert!(stdout.contains("\"size_bytes\":8388608"), "{stdout}");

    // 无分区边界可缩、超过容器、以及各旗标的"无事可做"都按拒绝处理，退 3。
    for argv in [
        vec!["resize", image.as_str(), "4M", "--yes"],
        vec!["resize", image.as_str(), "16M", "--yes"],
        vec!["resize", image.as_str(), "grow", "--no-fs", "--yes"],
        vec!["resize", image.as_str(), "grow", "--allow-move", "--yes"],
        vec!["resize", image.as_str(), "grow", "--chunk", "2", "--yes"],
        vec!["resize", image.as_str(), "grow", "--align", "mib", "--yes"],
        vec!["resize", image.as_str(), "grow", "--grow-lv", "--yes"],
    ] {
        let (code, _, stderr) = run_argv(&argv);
        assert_eq!(code, 3, "{argv:?} 应拒绝：{stderr}");
    }
}

/// GPT 的 `boot`/ESP 选择没有独立属性位，也不猜测类型；无需修复时是纯 no-op，
/// 保护 MBR 与整盘字节都不改变。已有 pending 记录仍由 no-op 记录守卫处理。
#[cfg(target_os = "linux")]
#[test]
fn a_gpt_boot_flag_preserves_type_and_leaves_the_protective_mbr_alone() {
    fixtures::prepare();
    let directory = "target/fixtures/sa1-015";
    std::fs::create_dir_all(directory).expect("夹具目录可建");
    let image = format!("{directory}/gpt.img");
    let state = std::path::absolute(format!("{directory}/boot-noop-state"))
        .expect("状态根绝对路径")
        .to_string_lossy()
        .into_owned();
    drop(std::fs::remove_dir_all(&state));
    std::fs::create_dir_all(&state).expect("隔离状态目录可建");
    let env = [("XDG_STATE_HOME", state.as_str())];
    std::fs::write(&image, vec![0u8; 8 * 1024 * 1024]).expect("镜像可写");
    let (code, _, stderr) = run_argv_env(&["new", &image, "--yes"], &env);
    assert_eq!(code, 0, "建 GPT 应成功：{stderr}");
    let (code, _, stderr) = run_argv_env(
        &[
            "add",
            &image,
            "1M",
            "--type-guid",
            "0FC63DAF-8483-4772-8E79-3D69D8477DE4",
            "--yes",
        ],
        &env,
    );
    assert_eq!(code, 0, "加分区应成功：{stderr}");

    let record_dir = record_state_dir(&state, &image);
    let record_file = record_dir.join("record");
    let target = format!("{image}:1");
    for state_arg in ["on", "off"] {
        let before = std::fs::read(&image).expect("读取镜像");
        let before_sha = format!("{:x}", Sha256::digest(&before));
        let (code, stdout, stderr) =
            run_argv_env(&["set", &target, "flag", "boot", state_arg, "--yes"], &env);
        assert_eq!(code, 0, "GPT boot {state_arg} 应成功：{stderr}");
        assert!(stdout.contains("unchanged"), "{stdout}");
        assert!(stdout.contains("type was left unchanged"), "{stdout}");
        assert!(stdout.contains("no separate attribute bit"), "{stdout}");

        let after = std::fs::read(&image).expect("读取镜像");
        let after_sha = format!("{:x}", Sha256::digest(&after));
        assert_eq!(after_sha, before_sha, "boot {state_arg} 不得改写镜像");
        assert_eq!(&after[..512], &before[..512], "不得写保护 MBR");
        assert_eq!(after[446], 0x00, "保护 MBR 的启动位必须保持 0");
        assert_eq!(after[450], 0xEE, "保护 MBR 的类型必须仍是 0xEE");
        assert!(!record_file.exists(), "no-op 不得创建恢复记录");

        let (code, stdout, _) = run_argv_env(&["layout", &image, "--json"], &env);
        assert_eq!(code, 0);
        assert!(
            stdout.contains("0FC63DAF-8483-4772-8E79-3D69D8477DE4"),
            "boot 必须保留显式建立的 Linux 类型 GUID：{stdout}"
        );
        assert!(
            !stdout.contains("C12A7328-F81F-11D2-BA4B-00A0C93EC93B"),
            "未显式给类型时不得改成 ESP：{stdout}"
        );
    }

    std::fs::create_dir_all(&record_dir).expect("pending 记录目录可建");
    let pending = diskedit_core::record::encode(
        &record_body(image_fingerprint(&image)),
        &[diskedit_core::record::Frame {
            seq: 0,
            kind: diskedit_core::record::FrameKind::Intent,
            completed: false,
            irreversible: false,
            intent: b"write-table".to_vec(),
            regions: Vec::new(),
        }],
    )
    .expect("pending 记录可编码");
    std::fs::write(&record_file, pending).expect("pending 记录可写");
    let before = std::fs::read(&image).expect("读取镜像");
    let (code, _stdout, stderr) =
        run_argv_env(&["set", &target, "flag", "boot", "on", "--yes"], &env);
    assert_eq!(code, 3, "pending 记录下 no-op 必须被拦截：{stderr}");
    assert!(stderr.contains("unfinished record"), "{stderr}");
    assert_eq!(std::fs::read(&image).expect("读取镜像"), before);
}

/// 一份带两个分区的 GPT，返回镜像路径与已写入的字节。
#[cfg(target_os = "linux")]
fn two_partition_gpt(image: &str) {
    std::fs::write(image, vec![0u8; 32 * 1024 * 1024]).expect("镜像可写");
    let (code, _, stderr) = run_argv(&["new", image, "--yes"]);
    assert_eq!(code, 0, "建 GPT 应成功：{stderr}");
    for _ in 0..2 {
        let (code, _, stderr) = run_argv(&[
            "add",
            image,
            "4M",
            "--yes",
            "--type-guid",
            "0FC63DAF-8483-4772-8E79-3D69D8477DE4",
        ]);
        assert_eq!(code, 0, "加分区应成功：{stderr}");
    }
}

/// 混合 MBR（GPT 的 PMBR 里带一条非保护分区条目）在 gdisk 里被识别并保留；本实现只读
/// 时接受原样，任何表写都把 PMBR 重写为规范的单一 0xEE 全覆盖记录。
#[cfg(target_os = "linux")]
#[test]
fn a_hybrid_mbr_is_read_as_is_and_preserved_on_table_write() {
    fixtures::prepare();
    let directory = "target/fixtures/sa3-hybrid";
    std::fs::create_dir_all(directory).expect("夹具目录可建");
    let image = format!("{directory}/hybrid.img");
    two_partition_gpt(&image);

    let mut bytes = std::fs::read(&image).expect("读取镜像");
    let sector = 512usize;
    let first = u64::from_le_bytes(bytes[1024 + 32..1024 + 40].try_into().unwrap());
    let last = u64::from_le_bytes(bytes[1024 + 40..1024 + 48].try_into().unwrap());
    let total = (bytes.len() / sector) as u64;
    // 第 0 条：一条非保护 MBR 分区条目（0x0C）覆盖分区 1，并置启动位。
    bytes[446] = 0x80;
    bytes[450] = 0x0C;
    bytes[454..458].copy_from_slice(&u32::try_from(first).unwrap().to_le_bytes());
    bytes[458..462].copy_from_slice(&u32::try_from(last - first + 1).unwrap().to_le_bytes());
    // 第 1 条：0xEE 保护记录覆盖整盘。
    bytes[462] = 0x00;
    bytes[466] = 0xEE;
    bytes[470..474].copy_from_slice(&1u32.to_le_bytes());
    bytes[474..478].copy_from_slice(&u32::try_from(total - 1).unwrap().to_le_bytes());
    bytes[478..510].fill(0);
    bytes[510] = 0x55;
    bytes[511] = 0xAA;
    std::fs::write(&image, &bytes).expect("写回混合 MBR");
    let before = std::fs::read(&image).expect("读取混合 MBR");

    let (code, _, stderr) = run_argv(&["layout", &image, "--json"]);
    assert_eq!(code, 0, "混合 MBR 应可读：{stderr}");
    assert_eq!(
        std::fs::read(&image).expect("读取镜像"),
        before,
        "只读 info 不得重写混合 MBR"
    );

    let (code, _, stderr) = run_argv(&["set", &format!("{image}:1"), "name", "hybrid", "--yes"]);
    assert_eq!(code, 3, "混合 MBR 不能被自动规范化清槽：{stderr}");
    assert!(
        stderr.contains("hybrid MBR") || stderr.contains("extra partition slots"),
        "拒绝应说明混合 MBR 槽位会被保留：{stderr}"
    );
    assert_eq!(
        std::fs::read(&image).expect("读取镜像"),
        before,
        "拒绝时混合 MBR 与 GPT 字节都必须保持原样"
    );
}

/// 盘上已有的重复 PARTUUID：gdisk 用专家命令 `f` 显式重随机化；本实现读取时保留，
/// 任何表写只改用户点名的条目，不静默改写身份数据。
#[cfg(target_os = "linux")]
#[test]
fn duplicate_partuuids_are_read_and_preserved_not_rewritten() {
    fixtures::prepare();
    let directory = "target/fixtures/sa3-dup";
    std::fs::create_dir_all(directory).expect("夹具目录可建");
    let image = format!("{directory}/dup.img");
    two_partition_gpt(&image);

    let mut bytes = std::fs::read(&image).expect("读取镜像");
    let sector = 512usize;
    let count = u32::from_le_bytes(bytes[512 + 80..512 + 84].try_into().unwrap()) as usize;
    let entry_size = u32::from_le_bytes(bytes[512 + 84..512 + 88].try_into().unwrap()) as usize;
    let backup_lba = u64::from_le_bytes(bytes[512 + 32..512 + 40].try_into().unwrap()) as usize;
    let primary_array =
        u64::from_le_bytes(bytes[512 + 72..512 + 80].try_into().unwrap()) as usize * sector;
    let backup_header = backup_lba * sector;
    let backup_array = u64::from_le_bytes(
        bytes[backup_header + 72..backup_header + 80]
            .try_into()
            .unwrap(),
    ) as usize
        * sector;
    // 让第 2 条复用第 1 条的 PARTUUID，并同时修正两处数组与两个表头的 CRC。
    let shared: [u8; 16] = bytes[primary_array + 16..primary_array + 32]
        .try_into()
        .unwrap();
    bytes[primary_array + entry_size + 16..primary_array + entry_size + 32]
        .copy_from_slice(&shared);
    bytes[backup_array + entry_size + 16..backup_array + entry_size + 32].copy_from_slice(&shared);
    let logical = count * entry_size;
    let crc = diskedit_core::table::crc32(&bytes[primary_array..primary_array + logical]);
    bytes[512 + 88..512 + 92].copy_from_slice(&crc.to_le_bytes());
    bytes[backup_header + 88..backup_header + 92].copy_from_slice(&crc.to_le_bytes());
    for header in [512usize, backup_header] {
        let size = u32::from_le_bytes(bytes[header + 12..header + 16].try_into().unwrap()) as usize;
        bytes[header + 16..header + 20].copy_from_slice(&[0, 0, 0, 0]);
        let header_crc = diskedit_core::table::crc32(&bytes[header..header + size]);
        bytes[header + 16..header + 20].copy_from_slice(&header_crc.to_le_bytes());
    }
    std::fs::write(&image, &bytes).expect("写回重复身份");
    let duplicated = std::fs::read(&image).expect("读取镜像");

    let (code, stdout, stderr) = run_argv(&["layout", &image, "--json"]);
    assert_eq!(code, 0, "重复 PARTUUID 应可读：{stderr}");
    assert!(stdout.contains("\"num\":2"), "{stdout}");
    assert_eq!(
        std::fs::read(&image).expect("读取镜像"),
        duplicated,
        "只读 layout 不得改写盘面"
    );

    let (code, _, stderr) = run_argv(&["set", &format!("{image}:2"), "name", "two", "--yes"]);
    assert_eq!(code, 0, "编辑应成功：{stderr}");
    let after = std::fs::read(&image).expect("读取镜像");
    assert_eq!(
        &after[primary_array + 16..primary_array + 32],
        &shared[..],
        "重复身份不得被静默改写"
    );
    assert_eq!(
        &after[primary_array + entry_size + 16..primary_array + entry_size + 32],
        &shared[..],
        "重复身份不得被静默改写"
    );
}
