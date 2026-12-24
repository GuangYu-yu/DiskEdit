//! GPT 表写位置维护与损坏/分歧拒绝。
//!
//! 主副本自洽而仅备份指针停在旧容器末端（`BackupLbaStale`）或保护 MBR 需要规范化时，
//! 正常表写把备份位置与保护 MBR 维护并入同一次表写。主头/规范位置备头不可读或主备副本
//! 分歧时，普通表写拒绝并原样保留字节；只读 `layout` 仍可报告可读副本。本工具自身写表
//! 中断的现场只由认证 `DREC` 记录驱动的 `undo`/`replay` 恢复。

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
    let backup = read_header(&bytes, layout.last_lba() as usize);
    assert_eq!(backup.partition_entry_lba, layout.backup_array_lba());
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
    let observed_lba = layout.last_lba() - layout.span() - 1;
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
    // 判定期就能看见需要维护：同一镜像的 `layout` 不允许把旧备份位置说成没有表。
    let path = extended_image("grown-layout.img");
    let output = support::process::diskedit("gpt-repair")
        .args(["layout", &path, "--json"])
        .output()
        .expect("运行 layout");
    assert_eq!(output.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&output.stdout).contains("\"label\":\"gpt\""));
}

#[cfg(target_os = "linux")]
fn gpt_image_bytes() -> Vec<u8> {
    use diskedit_core::table::Guid;
    use diskedit_core::table::create::{gpt_content, protective_mbr_image};
    use diskedit_core::table::edit::{GptTable, new_entry};

    let total_bytes: u64 = 16 << 20;
    let sector: u64 = 512;
    let content = gpt_content(total_bytes, sector, Guid([0x31; 16])).expect("GPT content");
    let layout = content.layout;
    let mut bytes = vec![0u8; total_bytes as usize];
    for segment in content.segments {
        let start = segment.region.start() as usize;
        let end = segment.region.end() as usize;
        bytes[start..end].copy_from_slice(&segment.bytes);
    }
    let header = diskedit_core::table::GptHeader::parse(&bytes[512..1024]).expect("header");
    let mut entries = vec![diskedit_core::table::PartitionEntry::EMPTY; 128];
    entries[0] = new_entry(2048, 4095, Guid([0x83; 16]), Guid([0x11; 16]), "one");
    let table = GptTable {
        header,
        entries: entries.clone(),
        sector_size: sector,
        total_bytes,
    };
    for segment in table.segments(&entries).expect("segments") {
        let start = segment.region.start() as usize;
        let end = segment.region.end() as usize;
        bytes[start..end].copy_from_slice(&segment.bytes);
    }
    let pmbr = protective_mbr_image(&[0u8; 512], layout.last_lba() + 1);
    bytes[..512].copy_from_slice(&pmbr);
    bytes
}

#[cfg(target_os = "linux")]
fn fix_header_crc(bytes: &mut [u8], header_at: usize) {
    let size =
        u32::from_le_bytes(bytes[header_at + 12..header_at + 16].try_into().unwrap()) as usize;
    bytes[header_at + 16..header_at + 20].fill(0);
    let crc = diskedit_core::table::crc32(&bytes[header_at..header_at + size]);
    bytes[header_at + 16..header_at + 20].copy_from_slice(&crc.to_le_bytes());
}

#[cfg(target_os = "linux")]
#[test]
fn cli_table_writes_refuse_damaged_or_diverging_gpt_and_keep_bytes_unchanged() {
    let directory = "target/fixtures/repair-refuse";
    std::fs::create_dir_all(directory).expect("目录可建");
    let path = format!("{directory}/damaged.img");
    let base = gpt_image_bytes();
    let last_lba = base.len() / 512 - 1;
    let backup_header = last_lba * 512;

    let mut primary_crc = base.clone();
    primary_crc[512 + 16] ^= 0xFF;
    let mut backup_crc = base.clone();
    backup_crc[backup_header + 16] ^= 0xFF;
    let mut diverge = base.clone();
    diverge[1024 + 56] = b'Z';
    let array_crc = diskedit_core::table::crc32(&diverge[1024..1024 + 16_384]);
    diverge[512 + 88..512 + 92].copy_from_slice(&array_crc.to_le_bytes());
    fix_header_crc(&mut diverge, 512);

    let part = format!("{path}:1");
    for (name, bytes) in [
        ("primary header CRC", primary_crc),
        ("backup header CRC", backup_crc),
        ("metadata divergence", diverge),
    ] {
        for argv in [
            vec![
                "add",
                path.as_str(),
                "1M",
                "--yes",
                "--type-guid",
                "0FC63DAF-8483-4772-8E79-3D69D8477DE4",
            ],
            vec![
                "add",
                path.as_str(),
                "1M",
                "--dry-run",
                "--type-guid",
                "0FC63DAF-8483-4772-8E79-3D69D8477DE4",
            ],
            vec!["set", part.as_str(), "name", "renamed", "--yes"],
            vec!["set", part.as_str(), "flag", "boot", "on", "--yes"],
            vec!["delete", part.as_str(), "--yes"],
        ] {
            std::fs::write(&path, &bytes).expect("写测试镜像");
            let output = support::process::diskedit("gpt-repair-refuse")
                .args(&argv)
                .output()
                .expect("运行 diskedit");
            assert_eq!(
                output.status.code(),
                Some(3),
                "{name} {argv:?} 必须以 REFUSED(3) 拒绝：{:?}",
                String::from_utf8_lossy(&output.stderr)
            );
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(
                stderr.contains("does not automatically repair or adopt"),
                "{name} {argv:?} 拒绝理由应说明不自动修复/采纳：{stderr}"
            );
            assert!(
                stderr.contains("records show"),
                "{name} {argv:?} 拒绝指引应指向 records show 与记录恢复：{stderr}"
            );
            assert_eq!(
                std::fs::read(&path).expect("读取镜像"),
                bytes,
                "{name} {argv:?} 拒绝后镜像必须逐字节不变"
            );
        }
    }
}
