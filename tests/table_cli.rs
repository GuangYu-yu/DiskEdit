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
    let state = base.join("state");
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
        "主副本被覆盖必须显示待修复：{stdout}"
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
