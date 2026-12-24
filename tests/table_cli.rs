//! 表编辑与记录目录的进程级契约：选择器等价、外部改动可见、只读零写与记录归属。

// 用例核对目录权限位与 inode 变化，只有 unix 提供；本档在其它平台为空。
#![cfg(unix)]

mod fixtures;
mod support;

use std::os::unix::fs::MetadataExt;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

fn run(argv: &[&str], state: &str) -> (i32, String, String) {
    let output = support::process::diskedit("table-cli")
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
    record_dir: PathBuf,
}

fn scene(name: &str, fixture_directory: &str, fixture: &str) -> Scene {
    fixtures::prepare();
    let base = Path::new("target/fixtures/table").join(name);
    drop(std::fs::remove_dir_all(&base));
    std::fs::create_dir_all(&base).expect("用例目录可建");
    let image = base.join("disk.img");
    std::fs::copy(Path::new(fixture_directory).join(fixture), &image).expect("夹具可复制");
    let state = std::path::absolute(base.join("state")).expect("状态根绝对路径");
    let record_dir = state
        .join("diskedit")
        .join("images")
        .join(fingerprint_key(&image));
    Scene {
        image: image.to_string_lossy().into_owned(),
        state: state.to_string_lossy().into_owned(),
        record_dir,
    }
}

fn custom_scene(name: &str, build: impl FnOnce(&Path)) -> Scene {
    fixtures::prepare();
    let base = Path::new("target/fixtures/table").join(name);
    drop(std::fs::remove_dir_all(&base));
    std::fs::create_dir_all(&base).expect("用例目录可建");
    let image = base.join("disk.img");
    build(&image);
    let state = std::path::absolute(base.join("state")).expect("状态根绝对路径");
    let record_dir = state
        .join("diskedit")
        .join("images")
        .join(fingerprint_key(&image));
    Scene {
        image: image.to_string_lossy().into_owned(),
        state: state.to_string_lossy().into_owned(),
        record_dir,
    }
}

fn build_gpt_image(total_bytes: u64, entries: &[(u64, u64)]) -> Vec<u8> {
    use diskedit_core::table::Guid;
    use diskedit_core::table::create::gpt_content;
    use diskedit_core::table::edit::{GptTable, new_entry};
    use diskedit_core::table::gpt::entries::PartitionEntry;
    use diskedit_core::table::gpt::header::GptHeader;

    let sector = 512u64;
    let content = gpt_content(total_bytes, sector, Guid([9; 16])).expect("测试 GPT 可生成");
    let mut bytes = vec![0u8; total_bytes as usize];
    for segment in &content.segments {
        let start = segment.region.start() as usize;
        let end = segment.region.end() as usize;
        bytes[start..end].copy_from_slice(&segment.bytes);
    }
    let header =
        GptHeader::parse(&bytes[sector as usize..(sector as usize) * 2]).expect("主头可解析");
    let mut all = vec![PartitionEntry::EMPTY; header.number_of_partition_entries as usize];
    for (index, &(start, end)) in entries.iter().enumerate() {
        all[index] = new_entry(
            start,
            end,
            Guid([0x83; 16]),
            Guid([index as u8 + 1; 16]),
            "",
        );
    }
    let table = GptTable {
        header,
        entries: all.clone(),
        sector_size: sector,
        total_bytes,
    };
    for segment in table.segments(&all).expect("GPT 表段可生成") {
        let start = segment.region.start() as usize;
        let end = segment.region.end() as usize;
        bytes[start..end].copy_from_slice(&segment.bytes);
    }
    bytes
}

fn build_mbr_with_logical() -> Vec<u8> {
    let total_lba = 8192usize;
    let mut bytes = vec![0u8; total_lba * 512];
    let put = |bytes: &mut [u8], offset: usize, kind: u8, start: u32, sectors: u32| {
        bytes[offset + 4] = kind;
        bytes[offset + 8..offset + 12].copy_from_slice(&start.to_le_bytes());
        bytes[offset + 12..offset + 16].copy_from_slice(&sectors.to_le_bytes());
    };
    put(&mut bytes, 446, 0x83, 2048, 1024);
    put(&mut bytes, 446 + 16, 0x05, 4096, 2048);
    let ebr = 4096 * 512;
    put(&mut bytes, ebr + 446 + 16, 0x83, 1, 512);
    bytes[510..512].copy_from_slice(&[0x55, 0xAA]);
    bytes[ebr + 510..ebr + 512].copy_from_slice(&[0x55, 0xAA]);
    bytes
}

#[cfg(target_os = "linux")]
fn repair_header_crc(bytes: &mut [u8], at: usize) {
    let size = u32::from_le_bytes(bytes[at + 12..at + 16].try_into().expect("头长度")) as usize;
    bytes[at + 16..at + 20].fill(0);
    let crc = diskedit_core::table::crc32(&bytes[at..at + size]);
    bytes[at + 16..at + 20].copy_from_slice(&crc.to_le_bytes());
}

fn fingerprint_key(image: &Path) -> String {
    let metadata = std::fs::metadata(image).expect("镜像可读");
    let mut hasher = Sha256::new();
    hasher.update(b"file\0");
    hasher.update(metadata.dev().to_le_bytes());
    hasher.update(metadata.ino().to_le_bytes());
    hasher.update(metadata.len().to_le_bytes());
    hasher
        .finalize()
        .iter()
        .take(16)
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// 递归列出一棵树的路径、文件字节与权限；目录缺席也是可比较的结果。
fn snapshot(root: &Path) -> Vec<(String, Vec<u8>, u32)> {
    let mut out = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(directory) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&directory) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let metadata = entry.metadata().expect("条目可读");
            let relative = path
                .strip_prefix(root)
                .expect("条目在根内")
                .to_string_lossy()
                .into_owned();
            if metadata.is_dir() {
                out.push((relative, Vec::new(), metadata.permissions().mode()));
                stack.push(path);
            } else {
                out.push((
                    relative,
                    std::fs::read(&path).unwrap_or_default(),
                    metadata.permissions().mode(),
                ));
            }
        }
    }
    out.sort_by(|left, right| left.0.cmp(&right.0));
    out
}

#[test]
fn last_and_explicit_number_address_the_same_partition() {
    let first = scene("last-a", fixtures::BASE, "gpt.img");
    let second = scene("last-b", fixtures::BASE, "gpt.img");
    let (code, _stdout, stderr) = run(
        &[
            "set",
            &format!("{}:last", first.image),
            "name",
            "swap",
            "--yes",
        ],
        &first.state,
    );
    assert_eq!(code, 0, "{stderr}");
    let (code, _stdout, stderr) = run(
        &[
            "set",
            &format!("{}:2", second.image),
            "name",
            "swap",
            "--yes",
        ],
        &second.state,
    );
    assert_eq!(code, 0, "{stderr}");
    assert_eq!(
        std::fs::read(&first.image).expect("镜像可读"),
        std::fs::read(&second.image).expect("镜像可读"),
        ":last 与显式号必须落到同一份字节"
    );
}

#[test]
fn keep_partuuid_copies_the_source_identifier() {
    let scene = scene("keep-partuuid", fixtures::BASE, "gpt.img");
    let (code, _stdout, stderr) = run(
        &[
            "copy",
            &format!("{}:1", scene.image),
            "--start",
            "6144",
            "--keep-partuuid",
            "--yes",
        ],
        &scene.state,
    );
    assert_eq!(code, 0, "{stderr}");
    let bytes = std::fs::read(&scene.image).expect("镜像可读");
    let table =
        u64::from_le_bytes(bytes[512 + 72..512 + 80].try_into().expect("表头完整")) as usize * 512;
    let partuuid =
        |index: usize| bytes[table + index * 128 + 16..table + index * 128 + 32].to_vec();
    assert_eq!(partuuid(0), partuuid(2), "副本应保留源 PARTUUID");
}

#[test]
fn an_external_rewrite_is_visible_to_the_next_read() {
    let scene = scene("rewrite", fixtures::S2_BASE, "blank.img");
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
    // 外部进程覆盖前 1 MiB：下一次读取不得复用任何缓存状态。
    use std::io::{Seek, SeekFrom, Write};
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .open(&scene.image)
        .expect("镜像可写");
    file.seek(SeekFrom::Start(0)).expect("定位可写");
    file.write_all(&[0xAA; 1024 * 1024]).expect("区间可写");
    drop(file);

    let (code, stdout, stderr) = run(&["layout", &scene.image, "--json"], &scene.state);
    assert_eq!(code, 0, "完整备份仍可读取：{stderr}");
    let report: serde_json::Value = serde_json::from_str(&stdout).expect("完整 JSON");
    assert_eq!(report["label"], "gpt", "备份副本仍可识别：{stdout}");
    assert_eq!(
        report["damaged"], true,
        "主副本被覆盖必须显示 damaged 标志：{stdout}"
    );
    assert_eq!(
        report["partitions"][0]["num"], 1,
        "备份中的分区仍可见：{stdout}"
    );
}

#[test]
fn an_external_truncation_is_visible_to_the_next_read() {
    let scene = scene("truncate", fixtures::S2_BASE, "blank.img");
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
    let file = std::fs::OpenOptions::new()
        .write(true)
        .open(&scene.image)
        .expect("镜像可写");
    file.set_len(1024 * 1024).expect("镜像可截断");
    drop(file);

    let (code, stdout, stderr) = run(&["layout", &scene.image, "--json"], &scene.state);
    assert_eq!(code, 3, "截断后的表越界必须拒绝：{stderr}");
    assert!(stdout.is_empty(), "拒绝时不得输出部分 JSON：{stdout}");
    assert!(stderr.contains("damaged"), "{stderr}");
}

#[test]
fn read_only_commands_do_not_create_or_change_the_record_area() {
    let fresh = scene("readonly-fresh", fixtures::BASE, "gpt.img");
    let (code, _stdout, stderr) = run(&["layout", &fresh.image, "--json"], &fresh.state);
    assert_eq!(code, 0, "{stderr}");
    assert!(
        !fresh.record_dir.exists(),
        "只读命令不得创建记录目录：{}",
        fresh.record_dir.display()
    );

    let scene = scene("readonly-existing", fixtures::BASE, "gpt.img");
    run(
        &["new", &scene.image, "--yes", "--overwrite-data"],
        &scene.state,
    );
    let before = snapshot(Path::new(&scene.state));
    for argv in [
        &["layout", &scene.image, "--json"][..],
        &["records", "show", &scene.image][..],
        &["records", "list"][..],
    ] {
        let (code, _stdout, stderr) = run(argv, &scene.state);
        assert_eq!(code, 0, "{argv:?} 应成功：{stderr}");
    }
    assert_eq!(
        snapshot(Path::new(&scene.state)),
        before,
        "只读命令改动了记录目录"
    );
}

#[test]
fn a_record_directory_is_tightened_to_owner_only() {
    let scene = scene("permissions", fixtures::S2_BASE, "blank.img");
    std::fs::create_dir_all(&scene.record_dir).expect("记录目录可建");
    std::fs::set_permissions(&scene.record_dir, std::fs::Permissions::from_mode(0o755))
        .expect("权限可设");
    let (code, _stdout, stderr) = run(&["new", &scene.image, "--yes"], &scene.state);
    assert_eq!(code, 0, "{stderr}");
    let mode = std::fs::metadata(&scene.record_dir)
        .expect("记录目录可读")
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(mode, 0o700, "记录目录必须只归所有者");
}

#[test]
fn a_committed_run_keeps_one_private_record_directory_and_no_sidecar() {
    let scene = scene("committed", fixtures::S2_BASE, "blank.img");
    let (code, _stdout, stderr) = run(&["new", &scene.image, "--yes"], &scene.state);
    assert_eq!(code, 0, "{stderr}");
    let (code, stdout, stderr) = run(&["records", "list", &scene.image], &scene.state);
    assert_eq!(code, 0, "{stderr}");
    assert!(stdout.contains("\"records\":[]"), "{stdout}");
    assert!(
        !Path::new(&scene.image).with_extension("diskedit").exists(),
        "不得在镜像旁留下 sidecar"
    );
    assert!(
        !scene.record_dir.join("record").exists(),
        "提交后不得残留记录"
    );
}

#[test]
fn a_refused_repeat_leaves_the_image_and_the_record_area_untouched() {
    let scene = scene("repeat", fixtures::S2_BASE, "blank.img");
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
    let image = std::fs::read(&scene.image).expect("镜像可读");
    let records = snapshot(&scene.record_dir);
    let (code, _stdout, stderr) = run(
        &[
            "add",
            &scene.image,
            "1M",
            "--part-number",
            "1",
            "--yes",
            "--type-guid",
            "0FC63DAF-8483-4772-8E79-3D69D8477DE4",
        ],
        &scene.state,
    );
    assert_eq!(code, 3, "重复占用同一槽位必须拒绝：{stderr}");
    assert_eq!(std::fs::read(&scene.image).expect("镜像可读"), image);
    assert_eq!(snapshot(&scene.record_dir), records);
}

#[test]
fn bytes_outside_the_table_survive_a_table_change() {
    let scene = scene("marker", fixtures::S2_BASE, "blank.img");
    run(&["new", &scene.image, "--yes"], &scene.state);
    let marker = [0x5Au8; 32];
    use std::io::{Read, Seek, SeekFrom, Write};
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .open(&scene.image)
        .expect("镜像可写");
    file.seek(SeekFrom::Start(2 * 1024 * 1024))
        .expect("定位可写");
    file.write_all(&marker).expect("标记可写");
    drop(file);

    let (code, _stdout, stderr) = run(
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
    assert_eq!(code, 0, "{stderr}");
    let mut file = std::fs::File::open(&scene.image).expect("镜像可读");
    file.seek(SeekFrom::Start(2 * 1024 * 1024))
        .expect("定位可读");
    let mut now = [0u8; 32];
    file.read_exact(&mut now).expect("区间可读");
    assert_eq!(now, marker, "表编辑不得改动表区外的字节");
}

#[test]
fn an_external_lock_serializes_writers_but_not_readers() {
    use std::time::Duration;

    let scene = scene("lock", fixtures::S2_BASE, "blank.img");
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
    let lock = scene.record_dir.join("record.lock");
    assert!(lock.exists(), "写路径应留下锁文件");

    let mut locker = support::process::external("flock", "table-cli-lock")
        .args(["-x", lock.to_str().expect("路径为 UTF-8"), "sleep", "2"])
        .spawn()
        .expect("flock 可启动");
    std::thread::sleep(Duration::from_millis(300));

    let mut writer = support::process::diskedit("table-cli")
        .args([
            "add",
            &scene.image,
            "1M",
            "--yes",
            "--type-guid",
            "0FC63DAF-8483-4772-8E79-3D69D8477DE4",
        ])
        .env("XDG_STATE_HOME", &scene.state)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .expect("写命令可启动");
    std::thread::sleep(Duration::from_millis(300));
    assert!(
        writer.try_wait().expect("状态可查").is_none(),
        "外部持锁时第二个写者必须等待"
    );

    let (code, _stdout, stderr) = run(&["layout", &scene.image, "--json"], &scene.state);
    assert_eq!(code, 0, "只读命令不受锁影响：{stderr}");

    locker.wait().expect("flock 可结束");
    let status = writer.wait().expect("写者可结束");
    assert!(status.success(), "锁释放后写者应完成");
}

#[cfg(target_os = "linux")]
#[test]
fn superfloppy_dry_run_previews_and_leaves_the_image_unchanged() {
    if support::process::external("mke2fs", "table-cli-mke2fs-probe")
        .arg("-V")
        .output()
        .is_err()
    {
        // 无 e2fsprogs 的环境无法构造 superfloppy 镜像；发版测试环境必须带 mke2fs。
        eprintln!("skipping superfloppy dry-run: mke2fs is not installed");
        return;
    }
    let scene = custom_scene("superfloppy-dry-run", |image| {
        std::fs::File::create(image)
            .and_then(|file| file.set_len(8 << 20))
            .expect("创建 8 MiB 镜像");
        let status = support::process::external("mke2fs", "table-cli-mke2fs")
            .args(["-F", "-q", "-t", "ext4", "-b", "1024"])
            .arg(image)
            .arg("4096")
            .status()
            .expect("运行 mke2fs");
        assert!(status.success(), "mke2fs 应成功");
    });
    let before = std::fs::read(&scene.image).expect("镜像可读");
    let before_sha = format!("{:x}", Sha256::digest(&before));
    let (code, stdout, stderr) = run(
        &["resize", &scene.image, "grow", "--dry-run", "--yes"],
        &scene.state,
    );
    assert_eq!(code, 0, "superfloppy --dry-run 应只预览：{stderr}");
    assert!(
        stdout.contains("(dry run: no bytes were written)"),
        "必须输出 dry-run 预览：{stdout}"
    );
    assert!(stdout.contains("grow filesystem"), "{stdout}");
    let after = std::fs::read(&scene.image).expect("镜像可读");
    assert_eq!(
        format!("{:x}", Sha256::digest(&after)),
        before_sha,
        "dry-run 不得改变镜像字节"
    );
    assert_eq!(after, before);
    assert!(!scene.record_dir.exists(), "dry-run 不得创建记录目录");
}

#[test]
fn last_selector_addresses_the_same_partition_as_an_explicit_number() {
    let reversed = build_gpt_image(16 << 20, &[(12288, 20479), (4096, 6143)]);
    let gpt_last = custom_scene("last-gpt-last", |image| {
        std::fs::write(image, &reversed).expect("GPT 镜像可写");
    });
    let gpt_one = custom_scene("last-gpt-one", |image| {
        std::fs::write(image, &reversed).expect("GPT 镜像可写");
    });
    let resize_gpt = |scene: &Scene, selector: &str| {
        run(
            &[
                "resize",
                &format!("{}:{selector}", scene.image),
                "--end",
                "20600",
                "--no-fs",
                "--dry-run",
            ],
            &scene.state,
        )
    };
    let (code_last, stdout_last, stderr_last) = resize_gpt(&gpt_last, "last");
    let (code_one, stdout_one, stderr_one) = resize_gpt(&gpt_one, "1");
    assert_eq!(
        code_last, 0,
        ":last 应选中末端最靠后的条目 1：{stderr_last}"
    );
    assert_eq!(code_one, 0, "{stderr_one}");
    assert_eq!(stdout_last, stdout_one, ":last 与 :1 的预览必须逐字一致");
    assert!(stdout_last.contains("partition #1"), "{stdout_last}");
    assert!(
        stdout_last.contains("12288..20479 -> 12288..20600"),
        "{stdout_last}"
    );
    assert_eq!(
        std::fs::read(&gpt_last.image).expect("镜像可读"),
        std::fs::read(&gpt_one.image).expect("镜像可读"),
        "dry-run 不得改写镜像"
    );

    for (scene, selector) in [(&gpt_last, "last"), (&gpt_one, "1")] {
        let (code, _stdout, stderr) = run(
            &[
                "resize",
                &format!("{}:{selector}", scene.image),
                "--end",
                "20600",
                "--no-fs",
                "--yes",
            ],
            &scene.state,
        );
        assert_eq!(code, 0, "resize {selector}: {stderr}");
    }
    assert_eq!(
        std::fs::read(&gpt_last.image).expect("镜像可读"),
        std::fs::read(&gpt_one.image).expect("镜像可读"),
        "resize :last 与 :1 必须写入同一份字节"
    );

    for (scene, selector) in [(&gpt_last, "last"), (&gpt_one, "1")] {
        let (code, _stdout, stderr) = run(
            &["delete", &format!("{}:{selector}", scene.image), "--yes"],
            &scene.state,
        );
        assert_eq!(code, 0, "delete {selector}: {stderr}");
    }
    assert_eq!(
        std::fs::read(&gpt_last.image).expect("镜像可读"),
        std::fs::read(&gpt_one.image).expect("镜像可读"),
        "delete :last 与 :1 必须得到同一份字节"
    );

    let mbr = build_mbr_with_logical();
    let mbr_last = custom_scene("last-mbr-last", |image| {
        std::fs::write(image, &mbr).expect("MBR 镜像可写");
    });
    let mbr_one = custom_scene("last-mbr-one", |image| {
        std::fs::write(image, &mbr).expect("MBR 镜像可写");
    });
    let resize_mbr = |scene: &Scene, selector: &str| {
        run(
            &[
                "resize",
                &format!("{}:{selector}", scene.image),
                "--end",
                "3100",
                "--no-fs",
                "--sector-size",
                "512",
                "--dry-run",
            ],
            &scene.state,
        )
    };
    let (code_last, stdout_last, stderr_last) = resize_mbr(&mbr_last, "last");
    let (code_one, stdout_one, stderr_one) = resize_mbr(&mbr_one, "1");
    assert_eq!(code_last, 0, "MBR :last 应落在主槽 1：{stderr_last}");
    assert_eq!(code_one, 0, "{stderr_one}");
    assert_eq!(
        stdout_last, stdout_one,
        "MBR :last 与 :1 的预览必须逐字一致"
    );
    assert!(stdout_last.contains("partition #1"), "{stdout_last}");
    assert!(
        stdout_last.contains("2048..3071 -> 2048..3100"),
        "{stdout_last}"
    );

    for (scene, selector) in [(&mbr_last, "last"), (&mbr_one, "1")] {
        let (code, _stdout, stderr) = run(
            &[
                "resize",
                &format!("{}:{selector}", scene.image),
                "--end",
                "3100",
                "--no-fs",
                "--sector-size",
                "512",
                "--yes",
            ],
            &scene.state,
        );
        assert_eq!(code, 0, "MBR resize {selector}: {stderr}");
    }
    assert_eq!(
        std::fs::read(&mbr_last.image).expect("镜像可读"),
        std::fs::read(&mbr_one.image).expect("镜像可读"),
        "MBR resize :last 与 :1 必须写入同一份字节"
    );

    for (scene, selector) in [(&mbr_last, "last"), (&mbr_one, "1")] {
        let (code, _stdout, stderr) = run(
            &[
                "set",
                &format!("{}:{selector}", scene.image),
                "type",
                "0x07",
                "--sector-size",
                "512",
                "--yes",
            ],
            &scene.state,
        );
        assert_eq!(code, 0, "set type {selector}: {stderr}");
    }
    assert_eq!(
        std::fs::read(&mbr_last.image).expect("镜像可读"),
        std::fs::read(&mbr_one.image).expect("镜像可读"),
        "MBR set type :last 与 :1 必须得到同一份字节"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn a_primary_array_location_overflow_falls_back_to_the_backup_in_every_capture() {
    let scene = custom_scene("array-location", |image| {
        std::fs::write(image, vec![0u8; 8 << 20]).expect("空白镜像可写");
    });
    let (code, _stdout, stderr) = run(&["new", &scene.image, "--yes"], &scene.state);
    assert_eq!(code, 0, "建 GPT 应成功：{stderr}");
    let (code, _stdout, stderr) = run(
        &[
            "add",
            &scene.image,
            "1M",
            "--type-guid",
            "0FC63DAF-8483-4772-8E79-3D69D8477DE4",
            "--yes",
        ],
        &scene.state,
    );
    assert_eq!(code, 0, "加分区应成功：{stderr}");

    let valid = std::fs::read(&scene.image).expect("镜像可读");
    let mut broken = valid.clone();
    broken[512 + 72..512 + 80].copy_from_slice(&(u64::MAX - 1).to_le_bytes());
    repair_header_crc(&mut broken, 512);
    std::fs::write(&scene.image, &broken).expect("损坏主数组位置可写");

    let (code, stdout, stderr) = run(&["layout", &scene.image, "--json"], &scene.state);
    assert_eq!(code, 0, "layout 应回退备份：{stderr}");
    assert!(stdout.contains("\"num\":1"), "{stdout}");
    assert!(stdout.contains("\"damaged\":true"), "{stdout}");

    let (code, _stdout, stderr) = run(
        &[
            "resize",
            &format!("{}:1", scene.image),
            "--end",
            "4096",
            "--no-fs",
            "--dry-run",
        ],
        &scene.state,
    );
    assert_eq!(
        code, 3,
        "可解析主头的数组不可读时观察判 Unknown 隐藏项，写判定必须一致按占用未知拒绝：{stderr}"
    );
    assert!(
        !stderr.contains("GPT entry array offset overflows"),
        "采集不得再因数组位置溢出报 Unreadable：{stderr}"
    );
    assert!(
        stderr.contains("partition usage is incomplete"),
        "拒绝理由必须来自 observe 的 GptView（隐藏条目未知）：{stderr}"
    );
    assert_eq!(
        std::fs::read(&scene.image).expect("镜像可读"),
        broken,
        "dry-run 不得改写镜像"
    );

    let (code, _stdout, stderr) = run(
        &[
            "set",
            &format!("{}:1", scene.image),
            "name",
            "renamed",
            "--yes",
        ],
        &scene.state,
    );
    assert_eq!(code, 3, "set 必须与观察一致按占用未知拒绝：{stderr}");
    assert!(
        !stderr.contains("GPT entry array offset overflows"),
        "采集不得再因数组位置溢出报 Unreadable：{stderr}"
    );
    assert!(
        stderr.contains("partition usage is incomplete"),
        "拒绝理由必须来自 observe 的 GptView（隐藏条目未知）：{stderr}"
    );
    assert_eq!(
        std::fs::read(&scene.image).expect("镜像可读"),
        broken,
        "拒绝时不得改写镜像"
    );

    let mut double_damaged = valid;
    double_damaged[512 + 16] ^= 0xFF;
    let last = double_damaged.len() - 512;
    double_damaged[last + 16] ^= 0xFF;
    let damaged_scene = custom_scene("double-damaged", |image| {
        std::fs::write(image, &double_damaged).expect("双副本损坏镜像可写");
    });
    let before = std::fs::read(&damaged_scene.image).expect("镜像可读");
    let (code, _stdout, stderr) = run(
        &[
            "resize",
            &format!("{}:1", damaged_scene.image),
            "--end",
            "4096",
            "--no-fs",
            "--dry-run",
        ],
        &damaged_scene.state,
    );
    assert_eq!(code, 3, "双副本损坏必须拒绝：{stderr}");
    let (code, _stdout, stderr) = run(
        &[
            "set",
            &format!("{}:1", damaged_scene.image),
            "name",
            "x",
            "--yes",
        ],
        &damaged_scene.state,
    );
    assert_eq!(code, 3, "双副本损坏必须拒绝：{stderr}");
    assert_eq!(
        std::fs::read(&damaged_scene.image).expect("镜像可读"),
        before,
        "拒绝时不得改镜像"
    );
}

fn build_mbr_sector_image(total_lba: u64, sector_size: u64, start: u32, sectors: u32) -> Vec<u8> {
    let mut bytes = vec![0u8; (total_lba * sector_size) as usize];
    bytes[446 + 4] = 0x83;
    bytes[446 + 8..446 + 12].copy_from_slice(&start.to_le_bytes());
    bytes[446 + 12..446 + 16].copy_from_slice(&sectors.to_le_bytes());
    bytes[510..512].copy_from_slice(&[0x55, 0xAA]);
    bytes
}

#[test]
fn layout_reports_the_explicit_sector_size_over_the_image_fallback() {
    let scene = scene("explicit-sector-empty", fixtures::S2_BASE, "blank.img");
    let (code, stdout, stderr) = run(
        &["layout", &scene.image, "--json", "--sector-size", "4096"],
        &scene.state,
    );
    assert_eq!(code, 0, "{stderr}");
    assert!(
        stdout.contains("\"sector_size\":4096"),
        "显式扇区不得被镜像文件 512 回退覆盖：{stdout}"
    );
}

#[test]
fn an_explicit_sector_that_damages_the_only_candidate_is_refused_without_512_fallback() {
    let scene = custom_scene("explicit-512-mbr-as-4k", |image| {
        // 512 字节 LBA 1000..1999 在 512 扇区容器内有效，但在 4096 扇区候选下
        //（只有 256 个 LBA）越过容器，成为损伤 MBR。
        let bytes = build_mbr_sector_image(2048, 512, 1000, 1000);
        std::fs::write(image, bytes).expect("512 MBR 镜像可写");
    });
    let before = std::fs::read(&scene.image).expect("镜像可读");
    let selector = format!("{}:1", scene.image);
    let (code, stdout, stderr) = run(
        &[
            "resize",
            &selector,
            "--end",
            "1500",
            "--no-fs",
            "--dry-run",
            "--sector-size",
            "4096",
        ],
        &scene.state,
    );
    assert_eq!(
        code, 3,
        "显式扇区下目标表受损必须拒绝，不得回退成 512 扇区表继续：stdout={stdout} stderr={stderr}"
    );
    assert!(
        !stdout.contains("\"sector_size\":512"),
        "不得把显式 4096 的失败回退成 512：{stdout}"
    );
    assert_eq!(std::fs::read(&scene.image).expect("镜像可读"), before);
}

fn ordinary_mbr_image(hybrid: bool, damaged: bool) -> Vec<u8> {
    let total_lba = 8192u64;
    let mut bytes = vec![0u8; (total_lba * 512) as usize];
    let put = |bytes: &mut [u8], slot: usize, kind: u8, start: u32, sectors: u32| {
        let offset = 446 + slot * 16;
        bytes[offset + 4] = kind;
        bytes[offset + 8..offset + 12].copy_from_slice(&start.to_le_bytes());
        bytes[offset + 12..offset + 16].copy_from_slice(&sectors.to_le_bytes());
    };
    bytes[..16].copy_from_slice(&[
        0xeb, 0x3c, 0x90, 0x44, 0x49, 0x53, 0x4b, 0x45, 0x44, 0x49, 0x54, 0x00, 0, 0, 0, 0,
    ]);
    if damaged {
        put(&mut bytes, 0, 0x83, 9000, 100);
    } else if hybrid {
        put(&mut bytes, 0, 0xee, 1, 30);
        put(&mut bytes, 1, 0x83, 5000, 1000);
    } else {
        put(&mut bytes, 0, 0x83, 5000, 1000);
        put(&mut bytes, 1, 0x07, 6100, 1000);
    }
    bytes[510..512].copy_from_slice(&[0x55, 0xAA]);
    bytes
}

#[test]
fn new_gpt_overwrite_data_replaces_an_ordinary_mbr_and_clears_old_slots() {
    let scene = custom_scene("new-gpt-overwrite-ordinary-mbr", |image| {
        std::fs::write(image, ordinary_mbr_image(false, false)).expect("普通 MBR 镜像可写");
    });
    let (code, stdout, stderr) = run(
        &[
            "new",
            &scene.image,
            "--table",
            "gpt",
            "--overwrite-data",
            "--yes",
        ],
        &scene.state,
    );
    assert_eq!(
        code, 0,
        "普通 MBR 上 --overwrite-data 建 GPT 应允许：{stdout} {stderr}"
    );
    let (code, stdout, stderr) = run(&["layout", &scene.image, "--json"], &scene.state);
    assert_eq!(code, 0, "{stderr}");
    let report: serde_json::Value = serde_json::from_str(&stdout).expect("完整 JSON");
    assert_eq!(report["label"], "gpt", "{stdout}");
    let bytes = std::fs::read(&scene.image).expect("镜像可读");
    assert_eq!(bytes[446 + 4], 0xee, "LBA0 必须变成保护 MBR");
    assert_eq!(
        &bytes[446 + 16..446 + 64],
        &[0u8; 48],
        "旧 MBR 的其余分区槽必须被清空"
    );
    assert_eq!(&bytes[..4], &[0xeb, 0x3c, 0x90, 0x44], "引导代码应保留");
}

#[test]
fn new_gpt_overwrite_data_still_refuses_hybrid_and_damaged_mbrs() {
    for (label, bytes) in [
        ("hybrid", ordinary_mbr_image(true, false)),
        ("damaged", ordinary_mbr_image(false, true)),
    ] {
        let expected = "damaged";
        let scene = custom_scene(&format!("new-gpt-overwrite-{label}-mbr"), |image| {
            std::fs::write(image, &bytes).expect("镜像可写");
        });
        let before = std::fs::read(&scene.image).expect("镜像可读");
        let (code, stdout, stderr) = run(
            &[
                "new",
                &scene.image,
                "--table",
                "gpt",
                "--overwrite-data",
                "--yes",
            ],
            &scene.state,
        );
        assert_eq!(code, 3, "{label} MBR 必须拒绝建 GPT：{stdout} {stderr}");
        assert!(stderr.contains(expected), "{label}: {stderr}");
        assert_eq!(
            std::fs::read(&scene.image).expect("镜像可读"),
            before,
            "{label} MBR 被拒时不得改写镜像"
        );
    }
}

#[test]
fn default_image_mbr_uses_the_512_byte_layout_and_explicit_4096_overrides() {
    let scene = custom_scene("mbr-default-and-explicit-4k", |image| {
        let bytes = build_mbr_sector_image(2048, 4096, 34, 100);
        std::fs::write(image, bytes).expect("MBR 镜像可写");
    });
    let before = std::fs::read(&scene.image).expect("镜像可读");
    let (code, stdout, stderr) = run(&["layout", &scene.image, "--json"], &scene.state);
    assert_eq!(code, 0, "镜像默认扇区应照常读出 MBR：{stderr}");
    assert!(stdout.contains("\"sector_size\":512"), "{stdout}");
    let report: serde_json::Value = serde_json::from_str(&stdout).expect("完整 JSON");
    assert_eq!(report["partitions"][0]["first_lba"], 34);
    assert_eq!(report["partitions"][0]["size_bytes"], 100 * 512);
    assert_eq!(std::fs::read(&scene.image).expect("镜像可读"), before);
}

#[test]
fn layout_reads_a_4k_mbr_with_the_explicit_sector_size() {
    let scene = custom_scene("explicit-4k-mbr", |image| {
        let bytes = build_mbr_sector_image(2048, 4096, 34, 100);
        std::fs::write(image, bytes).expect("4K MBR 镜像可写");
    });
    let (code, stdout, stderr) = run(
        &["layout", &scene.image, "--json", "--sector-size", "4096"],
        &scene.state,
    );
    assert_eq!(code, 0, "{stderr}");
    assert!(stdout.contains("\"sector_size\":4096"), "{stdout}");
    let report: serde_json::Value = serde_json::from_str(&stdout).expect("完整 JSON");
    assert_eq!(report["partitions"][0]["first_lba"], 34);
    assert_eq!(report["partitions"][0]["size_bytes"], 100 * 4096);

    let selector = format!("{}:1", scene.image);
    let (code, stdout, stderr) = run(&["check", &selector, "--sector-size", "4096"], &scene.state);
    assert_eq!(
        code, 6,
        "显式 4096 下几何已确定，检查只按未识别内容拒绝（退出码 6）：stdout={stdout} stderr={stderr}"
    );
    assert!(
        stderr.contains("check on unknown is not supported")
            && stderr.contains("filesystem type unrecognized"),
        "拒绝理由必须是内容未识别而不是扇区几何：{stderr}"
    );
    assert!(
        !stderr.contains("ambiguous across candidate sector sizes")
            && !stderr.contains("--sector-size"),
        "显式扇区下不得再给出扇区歧义提示：{stderr}"
    );
}
