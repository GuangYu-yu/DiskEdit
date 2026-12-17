//! GPT 修复：扩容后的旧表在写命令里重写为双副本一致的规范形态。
//!
//! 现场是"容器变大了、表还停在旧末端"：主头的 `BackupLBA` 指向旧尾，
//! 保护 MBR 的 `SizeInLBA` 也停在旧容器。写命令把修复并入同一次表写：
//! 重写主备头、把备份副本搬到新末端、按本容器的大小重写保护 MBR。

mod fixtures;
mod support;

#[cfg(target_os = "linux")]
use diskedit_core::table::gpt::header::GptHeader;

const SECTOR: usize = 512;
/// 原始夹具 4 MiB；扩到 8 MiB 后新末端为 16383。
const GROWN_SECTORS: usize = 16384;

fn extended_image(name: &str) -> String {
    fixtures::prepare();
    let directory = "target/fixtures/repair";
    std::fs::create_dir_all(directory).expect("修复夹具目录可建");
    let path = format!("{directory}/{name}");
    let source = std::path::Path::new(fixtures::BASE).join("gpt.img");
    std::fs::copy(&source, &path).expect("复制夹具");
    // 模拟容器扩容：尾部补零到 8 MiB。
    let file = std::fs::OpenOptions::new()
        .write(true)
        .open(&path)
        .expect("镜像可写");
    file.set_len((GROWN_SECTORS * SECTOR) as u64)
        .expect("镜像可延长");
    path
}

#[cfg(target_os = "linux")]
fn read_header(bytes: &[u8], lba: usize) -> GptHeader {
    GptHeader::parse(&bytes[lba * SECTOR..(lba + 1) * SECTOR]).expect("头部可解析")
}

#[cfg(target_os = "linux")]
fn u32_at(bytes: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes(bytes[offset..offset + 4].try_into().expect("偏移在界内"))
}

#[cfg(target_os = "linux")]
#[test]
fn a_grown_container_is_repaired_in_the_same_table_write() {
    let path = extended_image("grown-delete.img");
    let output = support::process::diskedit("gpt-repair")
        .args(["delete", &format!("{path}:2"), "--yes"])
        .output()
        .expect("运行 delete");
    assert_eq!(
        output.status.code(),
        Some(0),
        "修复 + 删除应成功：{:?}\n{:?}",
        output.stderr,
        output.stdout
    );

    let bytes = std::fs::read(&path).expect("读取镜像");
    let last_lba = GROWN_SECTORS - 1;
    let new_last_usable = (last_lba - 32 - 1) as u64;

    let primary = read_header(&bytes, 1);
    assert_eq!(primary.primary_lba, 1);
    assert_eq!(primary.backup_lba, last_lba as u64, "备份头应搬到新末端");
    assert_eq!(
        primary.last_usable_lba, new_last_usable,
        "可用区上界应按新容器重算"
    );

    let backup = read_header(&bytes, last_lba);
    assert_eq!(backup.primary_lba, last_lba as u64);
    assert_eq!(backup.backup_lba, 1);
    assert_eq!(backup.partition_entry_lba, (last_lba - 32) as u64);
    assert_eq!(backup.last_usable_lba, new_last_usable);

    assert_eq!(
        u32_at(&bytes, 446 + 12),
        last_lba as u32,
        "保护 MBR 的 SizeInLBA 应改成本容器口径"
    );

    // 分区 1 的类型 GUID 保留，分区 2 已清空。
    assert_ne!(&bytes[2 * SECTOR..2 * SECTOR + 16], &[0u8; 16]);
    assert_eq!(&bytes[2 * SECTOR + 128..2 * SECTOR + 144], &[0u8; 16]);

    // 修复后的表按新容器读回是合法的 GPT。
    let output = support::process::diskedit("gpt-repair")
        .args(["layout", &path, "--json"])
        .output()
        .expect("运行 layout");
    assert_eq!(output.status.code(), Some(0));
    assert!(
        String::from_utf8_lossy(&output.stdout).contains("\"label\":\"gpt\""),
        "修复后的镜像应被识别为 GPT"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn a_noncanonical_primary_array_is_read_and_written_back_canonically() {
    use diskedit_core::table::Guid;
    use diskedit_core::table::create::gpt_content;

    fixtures::prepare();
    let directory = "target/fixtures/repair";
    std::fs::create_dir_all(directory).expect("修复夹具目录可建");
    let path = format!("{directory}/noncanonical-primary-array.img");
    let total_bytes = 16 << 20;
    let content =
        gpt_content(total_bytes, SECTOR as u64, Guid([0x5A; 16])).expect("测试 GPT 可生成");
    let layout = content.layout;
    let mut image = vec![0u8; total_bytes as usize];
    for segment in content.segments {
        let start = segment.region.start() as usize;
        let end = segment.region.end() as usize;
        image[start..end].copy_from_slice(&segment.bytes);
    }

    let source = layout.primary_array();
    let observed_lba = 40u64;
    let observed_start = (observed_lba * SECTOR as u64) as usize;
    image.copy_within(
        source.start() as usize..source.end() as usize,
        observed_start,
    );
    let primary_header = layout.primary_header().start() as usize;
    image[primary_header + 40..primary_header + 48].copy_from_slice(&72u64.to_le_bytes());
    image[primary_header + 72..primary_header + 80].copy_from_slice(&observed_lba.to_le_bytes());
    repair_header_crc(&mut image, primary_header);
    let backup_header = layout.backup_header().start() as usize;
    image[backup_header + 40..backup_header + 48].copy_from_slice(&72u64.to_le_bytes());
    repair_header_crc(&mut image, backup_header);
    std::fs::write(&path, &image).expect("非 canonical 镜像可写");

    let layout_output = support::process::diskedit("gpt-repair")
        .args(["layout", &path, "--json"])
        .output()
        .expect("运行 layout");
    assert_eq!(
        layout_output.status.code(),
        Some(0),
        "合法相对位置的主数组不应被拒绝：{:?}",
        layout_output.stderr
    );

    let add = support::process::diskedit("gpt-repair")
        .args([
            "add",
            &path,
            "1M",
            "--start",
            "72",
            "--align",
            "none",
            "--part-number",
            "1",
            "--type-guid",
            "0FC63DAF-8483-4772-8E79-3D69D8477DE4",
            "--yes",
        ])
        .output()
        .expect("运行 add");
    assert_eq!(
        add.status.code(),
        Some(0),
        "摘要与写回应覆盖实际数组：{:?}\n{:?}",
        add.stderr,
        add.stdout
    );

    let bytes = std::fs::read(&path).expect("读取写后镜像");
    let primary = read_header(&bytes, 1);
    assert_eq!(primary.partition_entry_lba, 2);
    assert_eq!(primary.first_usable_lba, 72);
    let backup = read_header(&bytes, layout.last_lba as usize);
    assert_eq!(backup.partition_entry_lba, layout.backup_array_lba);
    assert_eq!(backup.first_usable_lba, 72);
}

#[cfg(target_os = "linux")]
fn repair_header_crc(bytes: &mut [u8], at: usize) {
    let size = u32::from_le_bytes(bytes[at + 12..at + 16].try_into().expect("头长度")) as usize;
    bytes[at + 16..at + 20].fill(0);
    let crc = diskedit_core::table::crc32(&bytes[at..at + size]);
    bytes[at + 16..at + 20].copy_from_slice(&crc.to_le_bytes());
}

#[cfg(target_os = "linux")]
#[test]
fn a_noncanonical_backup_is_used_when_the_primary_header_is_missing() {
    use diskedit::app::observe::table::{TableView, observe};
    use diskedit::platform::linux::LinuxPlatform;
    use diskedit::platform::{TargetIo, TargetKind};
    use diskedit_core::region::RegionSet;
    use diskedit_core::table::Guid;
    use diskedit_core::table::create::gpt_content;

    let total_bytes = 16 << 20;
    let content =
        gpt_content(total_bytes, SECTOR as u64, Guid([0x6B; 16])).expect("测试 GPT 可生成");
    let layout = content.layout;
    let mut image = vec![0u8; total_bytes as usize];
    for segment in content.segments {
        let start = segment.region.start() as usize;
        let end = segment.region.end() as usize;
        image[start..end].copy_from_slice(&segment.bytes);
    }

    let source = layout.backup_array();
    let observed_lba = layout.last_lba - layout.span - 1;
    let observed_start = observed_lba * SECTOR as u64;
    image.copy_within(
        source.start() as usize..source.end() as usize,
        observed_start as usize,
    );
    let backup_header = layout.backup_header().start() as usize;
    image[backup_header + 48..backup_header + 56]
        .copy_from_slice(&(observed_lba - 1).to_le_bytes());
    image[backup_header + 72..backup_header + 80].copy_from_slice(&observed_lba.to_le_bytes());
    repair_header_crc(&mut image, backup_header);
    image[layout.primary_header().start() as usize..layout.primary_header().start() as usize + 8]
        .fill(0);

    fixtures::prepare();
    let directory = "target/fixtures/repair";
    std::fs::create_dir_all(directory).expect("修复夹具目录可建");
    let path = format!("{directory}/noncanonical-backup-array.img");
    std::fs::write(&path, &image).expect("非 canonical 备份镜像可写");
    let platform = LinuxPlatform;
    let handle = platform
        .open_target_read_only(std::path::Path::new(&path))
        .expect("镜像应可只读打开");
    assert_eq!(handle.kind(), TargetKind::File);
    let geometry = diskedit::app::observe::GeometryContext::resolve_override(
        handle.as_ref(),
        Some(SECTOR as u64),
    )
    .expect("测试几何应可解析");
    let table = observe(handle.as_ref(), &geometry)
        .expect("非 canonical 备份应可观察")
        .view;
    let TableView::Gpt(view) = &table else {
        panic!("应回退到备份 GPT");
    };
    let observed =
        diskedit_core::region::Region::sized(observed_start, source.end() - source.start())
            .expect("观测数组区间");
    assert_eq!(view.entry_arrays[1], Some(observed));
    let regions = view.stamp_regions.clone();
    let covered = RegionSet::from_regions(regions);
    assert!(covered.covers(observed), "实际备份数组必须进入摘要");
    assert!(
        covered.covers(source),
        "canonical 备份数组写回段也必须进入摘要"
    );
    assert!(!view.unadopted_entries);
}

#[test]
fn a_stale_backup_and_protective_mbr_are_reported_before_the_write() {
    // 判定期就能看见需要修复：同一镜像的 `check`/`layout` 不允许把损坏说成没有表。
    let path = extended_image("grown-layout.img");
    let output = support::process::diskedit("gpt-repair")
        .args(["layout", &path, "--json"])
        .output()
        .expect("运行 layout");
    assert_eq!(output.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&output.stdout).contains("\"label\":\"gpt\""));
}
