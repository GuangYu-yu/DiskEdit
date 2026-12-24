//! 表几何与写入准入的同一份契约在 CLI 字节层面的回归覆盖。

mod support;

use std::path::PathBuf;

use diskedit_core::table::Guid;
use diskedit_core::table::create::{gpt_content, signature_sites};

const SECTOR: u64 = 512;
const TOTAL: u64 = 16 << 20;

fn run(argv: &[&str]) -> (i32, String, String) {
    let output = support::process::diskedit("b3-regressions")
        .args(argv)
        .output()
        .unwrap_or_else(|error| panic!("运行 {argv:?} 失败: {error}"));
    (
        output.status.code().expect("子进程应正常退出"),
        String::from_utf8_lossy(&output.stdout).into_owned(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )
}

fn image_path(name: &str) -> String {
    let base = PathBuf::from("target/fixtures/b3").join(name);
    drop(std::fs::remove_dir_all(&base));
    std::fs::create_dir_all(&base).expect("用例目录可建");
    let image = base.join("disk.img");
    image.to_string_lossy().into_owned()
}

fn read(image: &str) -> Vec<u8> {
    std::fs::read(image).expect("镜像可读")
}

fn gpt_image(total: u64, sector: u64, image: &str) {
    let content = gpt_content(total, sector, Guid([0x42; 16])).expect("测试 GPT 可生成");
    let mut bytes = vec![0u8; total as usize];
    for segment in content.segments {
        let start = segment.region.start() as usize;
        let end = segment.region.end() as usize;
        bytes[start..end].copy_from_slice(&segment.bytes);
    }
    // 纯保护 MBR，规范大小。
    bytes[446 + 4] = 0xEE;
    bytes[446 + 8..446 + 12].copy_from_slice(&1u32.to_le_bytes());
    let total_lba = (total / sector) as u32;
    bytes[446 + 12..446 + 16].copy_from_slice(&total_lba.saturating_sub(1).to_le_bytes());
    bytes[510..512].copy_from_slice(&[0x55, 0xAA]);
    std::fs::write(image, bytes).expect("GPT 镜像可写");
}

fn gpt_partition_image(image: &str) {
    gpt_image(TOTAL, SECTOR, image);
    let (code, _stdout, stderr) = run(&[
        "add",
        image,
        "1M",
        "--start",
        "2048",
        "--align",
        "none",
        "--part-number",
        "1",
        "--type-guid",
        "0FC63DAF-8483-4772-8E79-3D69D8477DE4",
        "--yes",
    ]);
    assert_eq!(code, 0, "准备 GPT 分区夹具失败：{stderr}");
}

#[test]
fn a_start_zero_mbr_partition_is_damage_and_never_content_addressable() {
    let image = image_path("start-zero-mbr");
    let mut bytes = vec![0u8; 4 << 20];
    // 槽 1：非零类型但起点为 0。
    bytes[446 + 4] = 0x83;
    bytes[446 + 8..446 + 12].copy_from_slice(&0u32.to_le_bytes());
    bytes[446 + 12..446 + 16].copy_from_slice(&100u32.to_le_bytes());
    bytes[510..512].copy_from_slice(&[0x55, 0xAA]);
    std::fs::write(&image, &bytes).expect("坏 MBR 镜像可写");
    let before = bytes.clone();

    let (code, stdout, stderr) = run(&["layout", &image, "--json", "--sector-size", "512"]);
    assert_eq!(
        code, 0,
        "layout 应报告损伤而不是把起点 0 当正常分区：{stderr}"
    );
    let report: serde_json::Value = serde_json::from_str(&stdout).expect("layout 输出 JSON");
    assert_eq!(
        report["damaged"], true,
        "起点 0 的 MBR 分区必须是损伤：{stdout}"
    );
    assert_eq!(
        report["partitions"].as_array().map(Vec::len),
        Some(0),
        "起点 0 的记录不得作为正常分区出现：{stdout}"
    );

    let (code, _stdout, _stderr) = run(&["mkfs", &format!("{image}:1"), "ext4", "--yes"]);
    assert_eq!(code, 3, "起点 0 的分区内容写入必须拒绝");
    assert_eq!(read(&image), before, "拒绝时不得改写镜像");

    let (code, _stdout, _stderr) = run(&["resize", &format!("{image}:1"), "--fs-only", "--yes"]);
    assert_eq!(code, 3, "起点 0 的分区 fs-only 写入必须拒绝");
    assert_eq!(read(&image), before, "拒绝时不得改写镜像");
}

#[test]
fn new_gpt_clears_old_gpt_headers_at_every_allowed_sector_layout() {
    for (old_sector, new_sector) in [
        (512u64, 1024u64),
        (512, 4096),
        (1024, 2048),
        (2048, 8192),
        (4096, 8192),
    ] {
        let image = image_path(&format!("gpt-{old_sector}-to-{new_sector}"));
        // 新布局是可用的 GPT；另外在另一套允许扇区布局的主/备份头站点留下旧
        // 签名（头部其余字节损坏，不构成可用表），新建表必须把它们清掉。
        gpt_image(TOTAL, new_sector, &image);
        let mut old = read(&image);
        old[old_sector as usize..old_sector as usize + 8].copy_from_slice(b"EFI PART");
        old[(TOTAL - old_sector) as usize..(TOTAL - old_sector) as usize + 8]
            .copy_from_slice(b"EFI PART");
        std::fs::write(&image, &old).expect("旧 GPT 签名可写");
        let (code, _stdout, stderr) = run(&[
            "new",
            &image,
            "--table",
            "gpt",
            "--sector-size",
            &new_sector.to_string(),
            "--overwrite-data",
            "--yes",
        ]);
        assert_eq!(
            code, 0,
            "新 GPT {new_sector} 覆盖旧 {old_sector} 应成功：{stderr}"
        );
        let bytes = read(&image);
        let primary = new_sector as usize;
        let backup = ((TOTAL / new_sector - 1) * new_sector) as usize;
        for offset in signature_sites(TOTAL, new_sector) {
            let at = offset as usize;
            let signature = &bytes[at..at + 8];
            if at == primary || at == backup {
                assert_eq!(signature, b"EFI PART", "新表头应留在 {at}");
            } else {
                assert_ne!(
                    signature, b"EFI PART",
                    "旧 GPT 头签名仍残留在偏移 {at}（旧 {old_sector} → 新 {new_sector}）"
                );
            }
        }
    }
}

#[test]
fn new_msdos_preserves_partition_data_without_overwrite_data() {
    let image = image_path("new-mbr-data");
    let mut bytes = vec![0u8; 4 << 20];
    let marker = b"partition-data-marker";
    bytes[1 << 20..(1 << 20) + marker.len()].copy_from_slice(marker);
    std::fs::write(&image, &bytes).expect("镜像可写");
    let (code, _stdout, stderr) = run(&[
        "new",
        &image,
        "--table",
        "mbr",
        "--sector-size",
        "512",
        "--yes",
    ]);
    assert_eq!(code, 0, "空白表区上的 MBR 建表应成功：{stderr}");
    let after = read(&image);
    assert_eq!(
        &after[1 << 20..(1 << 20) + marker.len()],
        marker,
        "建表只写表元数据，不得清除分区数据"
    );

    let occupied = image_path("new-mbr-site-data");
    let mut bytes = vec![0u8; 4 << 20];
    bytes[4096..4096 + 8].copy_from_slice(b"DATA-DAT");
    bytes[1 << 20..(1 << 20) + marker.len()].copy_from_slice(marker);
    std::fs::write(&occupied, &bytes).expect("镜像可写");
    let before = bytes.clone();
    let (code, _stdout, _stderr) = run(&[
        "new",
        &occupied,
        "--table",
        "mbr",
        "--sector-size",
        "512",
        "--yes",
    ]);
    assert_eq!(
        code, 3,
        "未给 --overwrite-data 时不得清掉签名站点上的既有数据"
    );
    assert_eq!(read(&occupied), before, "拒绝时不得改写镜像");

    let (code, _stdout, stderr) = run(&[
        "new",
        &occupied,
        "--table",
        "mbr",
        "--sector-size",
        "512",
        "--overwrite-data",
        "--yes",
    ]);
    assert_eq!(code, 0, "显式 --overwrite-data 应允许建表：{stderr}");
    let after = read(&occupied);
    assert_eq!(
        &after[1 << 20..(1 << 20) + marker.len()],
        marker,
        "显式覆盖也只动表区，不清除分区数据"
    );
}

#[test]
fn protective_mbr_repair_refuses_to_wipe_hybrid_mbr_slots() {
    let image = image_path("hybrid-mbr-repair");
    gpt_image(TOTAL, SECTOR, &image);
    let mut bytes = read(&image);
    let total_lba = (TOTAL / SECTOR) as u32;
    // 旧 SizeInLBA 触发保护 MBR 规范化；槽 2 是混合 MBR 的额外分区。
    bytes[446 + 12..446 + 16].copy_from_slice(&(total_lba - 2).to_le_bytes());
    let hybrid_slot = 446 + 16;
    bytes[hybrid_slot..hybrid_slot + 16].fill(0);
    bytes[hybrid_slot + 4] = 0x83;
    bytes[hybrid_slot + 8..hybrid_slot + 12].copy_from_slice(&2048u32.to_le_bytes());
    bytes[hybrid_slot + 12..hybrid_slot + 16].copy_from_slice(&128u32.to_le_bytes());
    std::fs::write(&image, &bytes).expect("混合 MBR 镜像可写");
    let before = bytes.clone();

    let (code, _stdout, stderr) = run(&[
        "add",
        &image,
        "1M",
        "--start",
        "2048",
        "--align",
        "none",
        "--type-guid",
        "0FC63DAF-8483-4772-8E79-3D69D8477DE4",
        "--yes",
    ]);
    assert_eq!(
        code, 3,
        "混合 MBR 上的保护 MBR 修复必须拒绝而不是清槽：{stderr}"
    );
    assert_eq!(read(&image), before, "拒绝时混合 MBR 槽位必须原样保留");
}

#[test]
fn allow_move_grow_ceiling_refuses_redundant_and_uses_exact_blocked_end() {
    let free_image = image_path("allow-move-free");
    std::fs::write(&free_image, vec![0u8; TOTAL as usize]).expect("空白镜像可写");
    let (code, _stdout, stderr) = run(&["new", &free_image, "--yes"]);
    assert_eq!(code, 0, "{stderr}");
    let (code, _stdout, stderr) = run(&[
        "add",
        &free_image,
        "1M",
        "--start",
        "2048",
        "--align",
        "none",
        "--part-number",
        "1",
        "--type-guid",
        "0FC63DAF-8483-4772-8E79-3D69D8477DE4",
        "--yes",
    ]);
    assert_eq!(code, 0, "{stderr}");
    let (code, _stdout, stderr) = run(&[
        "resize",
        &format!("{free_image}:1"),
        "grow",
        "--allow-move",
        "--no-fs",
        "--dry-run",
    ]);
    assert_eq!(code, 3, "右侧空闲时 --allow-move 必须拒绝：{stderr}");
    assert!(
        stderr.contains("no partition to relocate"),
        "冗余 --allow-move 应报告没有可搬对象而不是把天花板算过盘尾：{stderr}"
    );

    let blocked_image = image_path("allow-move-blocked");
    std::fs::write(&blocked_image, vec![0u8; TOTAL as usize]).expect("空白镜像可写");
    let (code, _stdout, stderr) = run(&["new", &blocked_image, "--yes"]);
    assert_eq!(code, 0, "{stderr}");
    for (size, start, number) in [("1M", "2048", "1"), ("512K", "6000", "2")] {
        let (code, _stdout, stderr) = run(&[
            "add",
            &blocked_image,
            size,
            "--start",
            start,
            "--align",
            "none",
            "--part-number",
            number,
            "--type-guid",
            "0FC63DAF-8483-4772-8E79-3D69D8477DE4",
            "--yes",
        ]);
        assert_eq!(code, 0, "{stderr}");
    }
    let (code, stdout, stderr) = run(&[
        "resize",
        &format!("{blocked_image}:1"),
        "grow",
        "--allow-move",
        "--no-fs",
        "--dry-run",
    ]);
    assert_eq!(code, 0, "带一个挡路分区的 grow 应可计划：{stderr}");
    assert!(
        stdout.contains("LBA 2048..4095 -> 2048..31710"),
        "天花板应为右侧空隙加盘尾余量且不超过 last usable：{stdout}"
    );
}

#[cfg(target_os = "linux")]
fn set_header_extension(bytes: &mut [u8], header_offset: usize, header_size: u32, fill: u8) {
    bytes[header_offset + 12..header_offset + 16].copy_from_slice(&header_size.to_le_bytes());
    for byte in &mut bytes[header_offset + 92..header_offset + header_size as usize] {
        *byte = fill;
    }
    bytes[header_offset + 16..header_offset + 20].fill(0);
    let crc =
        diskedit_core::table::crc32(&bytes[header_offset..header_offset + header_size as usize]);
    bytes[header_offset + 16..header_offset + 20].copy_from_slice(&crc.to_le_bytes());
}

// 真实 CLI 写目标与 target identity 后端只在 Linux 提供（macOS 上以 exit 6 报 unsupported）；
// 跨平台的 capture/decide 准入与布局行为由 src/app/decide/command/edit.rs 的单测覆盖。
#[cfg(target_os = "linux")]
#[test]
fn nonzero_header_extension_refuses_table_writes_and_layout_reports_damage() {
    let image = image_path("header-extension");
    gpt_partition_image(&image);
    let base = read(&image);
    let primary = SECTOR as usize;
    let backup = ((TOTAL / SECTOR - 1) * SECTOR) as usize;

    // 正例：扩展全零时 128 字节头原样保留，普通表写可正常执行。
    let mut zero_ext = base.clone();
    set_header_extension(&mut zero_ext, primary, 128, 0);
    set_header_extension(&mut zero_ext, backup, 128, 0);
    std::fs::write(&image, &zero_ext).expect("全零扩展镜像可写");
    let (code, stdout, stderr) = run(&["layout", &image, "--json", "--sector-size", "512"]);
    assert_eq!(code, 0, "全零扩展 layout 应可读：{stderr}");
    let report: serde_json::Value = serde_json::from_str(&stdout).expect("layout JSON");
    assert_eq!(report["damaged"], false, "全零扩展不判 damaged：{stdout}");
    assert_eq!(report["partitions"].as_array().map(Vec::len), Some(1));

    let (code, _stdout, stderr) = run(&[
        "set",
        &format!("{image}:1"),
        "name",
        "extended",
        "--sector-size",
        "512",
        "--yes",
    ]);
    assert_eq!(code, 0, "全零扩展表应允许普通表写：{stderr}");
    let after_zero = read(&image);
    for at in [primary, backup] {
        assert_eq!(
            u32_at(&after_zero, at + 12),
            128,
            "表写不得把头长缩回 92 字节"
        );
        assert!(
            after_zero[at + 92..at + 128].iter().all(|&byte| byte == 0),
            "全零扩展写回后仍全零"
        );
    }

    for (name, primary_fill, backup_fill) in [
        ("主备扩展分歧非零", 0xAA, 0xBB),
        ("仅主扩展非零", 0xAA, 0x00),
        ("仅备扩展非零", 0x00, 0xBB),
    ] {
        let mut bytes = base.clone();
        set_header_extension(&mut bytes, primary, 128, primary_fill);
        set_header_extension(&mut bytes, backup, 128, backup_fill);
        std::fs::write(&image, &bytes).expect("非零扩展镜像可写");

        let (code, stdout, stderr) = run(&["layout", &image, "--json", "--sector-size", "512"]);
        assert_eq!(code, 0, "{name}: layout 只读报告可读副本：{stderr}");
        let report: serde_json::Value = serde_json::from_str(&stdout).expect("layout JSON");
        assert_eq!(
            report["damaged"], true,
            "{name}: 非零扩展必须判 damaged：{stdout}"
        );
        assert_eq!(
            report["partitions"].as_array().map(Vec::len),
            Some(1),
            "{name}: 可读副本的分区列表必须保留：{stdout}"
        );

        for argv in [
            vec![
                "add",
                &image,
                "1M",
                "--start",
                "4096",
                "--align",
                "none",
                "--part-number",
                "2",
                "--type-guid",
                "0FC63DAF-8483-4772-8E79-3D69D8477DE4",
                "--sector-size",
                "512",
                "--yes",
            ],
            vec![
                "set",
                &format!("{image}:1"),
                "name",
                "other",
                "--sector-size",
                "512",
                "--yes",
            ],
            vec![
                "delete",
                &format!("{image}:1"),
                "--sector-size",
                "512",
                "--yes",
            ],
        ] {
            std::fs::write(&image, &bytes).expect("重置非零扩展镜像");
            let (code, _stdout, stderr) = run(&argv);
            assert_eq!(
                code, 3,
                "{name} {argv:?} 必须以 TableDamaged(exit 3) 拒绝：{stderr}"
            );
            assert_eq!(
                read(&image),
                bytes,
                "{name} {argv:?} 拒绝时不得改动任何镜像字节"
            );
        }
    }

    // 内容-only 与 mkfs 的行为与 CopiesDiverge 完全一致：同源 table_write_blocker 拒绝。
    let mut diverge = base.clone();
    diverge[1024 + 56] = b'Z';
    let array_crc = diskedit_core::table::crc32(&diverge[1024..1024 + 16_384]);
    diverge[primary + 88..primary + 92].copy_from_slice(&array_crc.to_le_bytes());
    diverge[primary + 16..primary + 20].fill(0);
    let header_crc = diskedit_core::table::crc32(&diverge[primary..primary + 92]);
    diverge[primary + 16..primary + 20].copy_from_slice(&header_crc.to_le_bytes());
    std::fs::write(&image, &diverge).expect("分歧对照镜像可写");
    let (code, stdout, stderr) = run(&["layout", &image, "--json", "--sector-size", "512"]);
    assert_eq!(code, 0, "{stderr}");
    let report: serde_json::Value = serde_json::from_str(&stdout).expect("layout JSON");
    assert_eq!(
        report["damaged"], true,
        "CopiesDiverge 对照应判 damaged：{stdout}"
    );

    let selector = format!("{image}:1");
    for content_argv in [
        vec!["label", "DATA"],
        vec!["uuid", "4d4f4e4b-0000-4000-8000-000000000000"],
    ] {
        let mut ext = base.clone();
        set_header_extension(&mut ext, primary, 128, 0xAA);
        set_header_extension(&mut ext, backup, 128, 0xBB);

        let mut args = vec!["set", &selector];
        args.extend(content_argv.iter().copied());
        args.extend(["--sector-size", "512", "--yes"]);
        std::fs::write(&image, &diverge).expect("重置分歧对照镜像");
        let (div_code, _, div_stderr) = run(&args);

        std::fs::write(&image, &ext).expect("重置非零扩展镜像");
        let (ext_code, _, ext_stderr) = run(&args);

        assert_eq!(
            (ext_code, &ext_stderr),
            (div_code, &div_stderr),
            "set {} 在非零扩展与 CopiesDiverge 上必须给出同一拒绝",
            content_argv[0]
        );
        assert_eq!(ext_code, 3, "set {} 必须拒绝非零扩展表", content_argv[0]);
        assert_eq!(
            read(&image),
            ext,
            "set {} 拒绝时镜像字节不变",
            content_argv[0]
        );
    }

    let mut ext = base.clone();
    set_header_extension(&mut ext, primary, 128, 0xAA);
    set_header_extension(&mut ext, backup, 128, 0xBB);
    std::fs::write(&image, &diverge).expect("重置 mkfs 分歧对照");
    let (div_code, _, div_stderr) = run(&["mkfs", &format!("{image}:1"), "ext4", "--yes"]);
    std::fs::write(&image, &ext).expect("重置 mkfs 非零扩展镜像");
    let (ext_code, _, ext_stderr) = run(&["mkfs", &format!("{image}:1"), "ext4", "--yes"]);
    assert_eq!(
        (ext_code, &ext_stderr),
        (div_code, &div_stderr),
        "mkfs 在非零扩展与 CopiesDiverge 上必须给出同一判定"
    );
    assert_eq!(read(&image), ext, "mkfs 判定不得改写非零扩展镜像");
}

#[cfg(target_os = "linux")]
fn u32_at(bytes: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes(bytes[offset..offset + 4].try_into().expect("偏移在界内"))
}

#[test]
fn noop_move_does_not_swallow_a_pending_protective_mbr_repair() {
    let image = image_path("noop-move-repair");
    gpt_partition_image(&image);
    let mut bytes = read(&image);
    let total_lba = (TOTAL / SECTOR) as u32;
    let stale = total_lba - 2;
    bytes[446 + 12..446 + 16].copy_from_slice(&stale.to_le_bytes());
    std::fs::write(&image, &bytes).expect("旧保护 MBR 镜像可写");
    let before = bytes.clone();

    let (code, _stdout, stderr) = run(&[
        "move",
        &format!("{image}:1"),
        "--start",
        "2048",
        "--align",
        "none",
        "--yes",
    ]);
    if code == 0 {
        let after = read(&image);
        let size = u32::from_le_bytes(after[446 + 12..446 + 16].try_into().expect("SizeInLBA"));
        assert_eq!(
            size,
            total_lba - 1,
            "no-op move 成功时必须已经合入待修复的保护 MBR：{stderr}"
        );
    } else {
        assert_eq!(code, 3, "no-op move 要么执行修复要么明确拒绝：{stderr}");
        assert_eq!(read(&image), before, "拒绝时不得改写镜像");
    }
}
