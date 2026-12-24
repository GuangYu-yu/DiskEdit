//! 恢复入口的进程级契约：记录现场、校验、回滚、回放、放弃与归档。
//!
//! 记录字节直接由编码器构造，目标字节按真实磁盘布局改动；每条用例同时核对
//! 退出码、残留记录与目标字节，避免只验证一条输出路径。

// 记录指纹取设备的 dev/ino，只有 unix 提供；本档在其它平台为空。
#![cfg(unix)]

mod fixtures;
mod support;

use std::path::{Path, PathBuf};

use diskedit_core::fingerprint::Fingerprint;
use diskedit_core::record::{
    Frame, FrameKind, Preimage, RecordBody, encode, length_generation, seal,
};
use sha2::{Digest, Sha256};

const TOTAL: u64 = 4 * 1024 * 1024;
const OFFSET: u64 = 4096;
const LEN: u64 = 16;

fn run(argv: &[&str], state: &str) -> (i32, String, String) {
    let output = support::process::diskedit("recovery-cli")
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

/// 一份只属于本用例的镜像、隔离状态根与记录目录。
struct Scene {
    image: String,
    state: String,
    record_dir: PathBuf,
    identity: Fingerprint,
}

fn scene(name: &str) -> Scene {
    scene_from(name, fixtures::S2_BASE, "blank.img")
}

fn scene_from(name: &str, directory: &str, fixture: &str) -> Scene {
    fixtures::prepare();
    let base = Path::new("target/fixtures/recovery").join(name);
    drop(std::fs::remove_dir_all(&base));
    std::fs::create_dir_all(&base).expect("用例目录可建");
    let image = base.join("disk.img");
    std::fs::copy(Path::new(directory).join(fixture), &image).expect("夹具可复制");
    let state = std::path::absolute(base.join("state")).expect("状态根绝对路径");
    let identity = fingerprint(&image);
    let record_dir = state.join("diskedit").join("images").join(hex16(identity));
    Scene {
        image: image.to_string_lossy().into_owned(),
        state: state.to_string_lossy().into_owned(),
        record_dir,
        identity,
    }
}

fn fingerprint(path: &Path) -> Fingerprint {
    use std::os::unix::fs::MetadataExt;
    let metadata = std::fs::metadata(path).expect("镜像可读");
    let mut hasher = Sha256::new();
    hasher.update(b"file\0");
    hasher.update(metadata.dev().to_le_bytes());
    hasher.update(metadata.ino().to_le_bytes());
    hasher.update(metadata.len().to_le_bytes());
    Fingerprint::strong(hasher.finalize().into())
}

fn hex16(identity: Fingerprint) -> String {
    identity.bytes()[..16]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn body(scene: &Scene) -> RecordBody {
    RecordBody {
        target: scene.identity,
        length_generation: length_generation(TOTAL),
        plan_digest: [0x11; 32],
    }
}

fn preimage_frame(data: &[u8], after: &[u8]) -> Frame {
    Frame {
        seq: 0,
        kind: FrameKind::Preimage,
        completed: false,
        irreversible: false,
        intent: Vec::new(),
        regions: vec![Preimage {
            offset: OFFSET,
            len: LEN,
            digest: seal::content_digest16(data),
            data: data.to_vec(),
            after: after.to_vec(),
        }],
    }
}

fn irreversible_frame(seq: u32) -> Frame {
    Frame {
        seq,
        kind: FrameKind::Intent,
        completed: true,
        irreversible: true,
        intent: b"move-data".to_vec(),
        regions: Vec::new(),
    }
}

fn write_record(scene: &Scene, bytes: &[u8]) -> PathBuf {
    std::fs::create_dir_all(&scene.record_dir).expect("记录目录可建");
    let record = scene.record_dir.join("record");
    std::fs::write(&record, bytes).expect("记录可写");
    record
}

fn patch(path: &str, offset: u64, data: &[u8]) {
    use std::io::{Seek, SeekFrom, Write};
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .open(path)
        .expect("镜像可写");
    file.seek(SeekFrom::Start(offset)).expect("定位可写");
    file.write_all(data).expect("区间可写");
}

fn read_at(path: &str, offset: u64, len: usize) -> Vec<u8> {
    use std::io::{Read, Seek, SeekFrom};
    let mut file = std::fs::File::open(path).expect("镜像可读");
    file.seek(SeekFrom::Start(offset)).expect("定位可读");
    let mut bytes = vec![0u8; len];
    file.read_exact(&mut bytes).expect("区间可读");
    bytes
}

fn record_id(bytes: &[u8]) -> String {
    Sha256::digest(bytes)[..16]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

#[test]
fn records_show_reports_absent_when_the_anchor_exists() {
    let scene = scene("show-absent");
    std::fs::create_dir_all(&scene.record_dir).expect("记录目录可建");
    let (code, stdout, stderr) = run(&["records", "show", &scene.image], &scene.state);
    assert_eq!(code, 0, "{stderr}");
    assert!(stdout.contains("record: absent"), "{stdout}");
}

#[test]
fn records_show_reports_a_present_record() {
    let scene = scene("show-present");
    let bytes = encode(&body(&scene), &[]).expect("记录可编码");
    write_record(&scene, &bytes);
    let (code, stdout, stderr) = run(&["records", "show", &scene.image], &scene.state);
    assert_eq!(code, 0, "{stderr}");
    assert!(stdout.contains("record: present"), "{stdout}");
    assert!(stdout.contains("request digest"), "{stdout}");
}

#[test]
fn release_without_a_record_is_a_successful_no_op() {
    let scene = scene("release-none");
    let before = std::fs::read(&scene.image).expect("镜像可读");
    let (code, stdout, stderr) = run(&["release", &scene.image, "--yes"], &scene.state);
    assert_eq!(code, 0, "{stderr}");
    assert!(stdout.contains("nothing to release"), "{stdout}");
    assert_eq!(std::fs::read(&scene.image).expect("镜像可读"), before);
}

#[test]
fn records_verify_finds_the_record_it_names() {
    let scene = scene("verify");
    let bytes = encode(&body(&scene), &[]).expect("记录可编码");
    write_record(&scene, &bytes);
    let id = record_id(&bytes);
    let (code, stdout, stderr) = run(&["records", "verify", &scene.image, &id], &scene.state);
    assert_eq!(code, 0, "{stderr}");
    assert!(stdout.contains(&id), "{stdout}");

    // 参数顺序固定为 <TARGET> <ID>；颠倒后 ID 位置不是十六进制串。
    let (code, _stdout, _stderr) = run(&["records", "verify", &id, &scene.image], &scene.state);
    assert_eq!(code, 2, "颠倒参数顺序应退 2");
}

#[test]
fn records_list_keeps_a_damaged_record_visible() {
    let scene = scene("list-damaged");
    let mut garbage = vec![0x5Au8; 200];
    garbage[..4].copy_from_slice(&diskedit_core::record::MAGIC);
    write_record(&scene, &garbage);
    let (code, stdout, stderr) = run(&["records", "list", &scene.image], &scene.state);
    assert_eq!(code, 0, "损坏记录仍应被列出：{stderr}");
    assert!(stdout.contains(&record_id(&garbage)), "{stdout}");
    assert!(stdout.contains("unreadable"), "{stdout}");
}

#[test]
fn a_corrupt_record_is_refused_without_writing() {
    let scene = scene("corrupt");
    let frames = [preimage_frame(&[0x11; LEN as usize], &[0x22; LEN as usize])];
    let mut bytes = encode(&body(&scene), &frames).expect("记录可编码");
    // 记录体紧随 16 字节头部；翻转载荷中的一个字节，CRC 不再成立。
    bytes[16 + 5] ^= 0xFF;
    let record = write_record(&scene, &bytes);
    let before = std::fs::read(&scene.image).expect("镜像可读");
    let (code, _stdout, stderr) = run(&["undo", &scene.image, "--yes"], &scene.state);
    assert_eq!(code, 3, "损坏记录必须拒绝：{stderr}");
    assert!(stderr.contains("CRC"), "{stderr}");
    assert_eq!(std::fs::read(&scene.image).expect("镜像可读"), before);
    assert_eq!(std::fs::read(&record).expect("记录可读"), bytes);
}

#[test]
fn empty_record_files_are_damaged_and_kept_by_undo_and_replay() {
    for command in ["undo", "replay"] {
        let scene = scene(&format!("empty-{command}"));
        let before = std::fs::read(&scene.image).expect("镜像可读");
        let record = write_record(&scene, b"");
        let (code, stdout, stderr) = run(&[command, &scene.image, "--yes"], &scene.state);
        assert_eq!(code, 3, "{command} 不得把空文件当缺席：{stderr}");
        assert!(
            stderr.contains("record") && stderr.contains("empty"),
            "{stderr}"
        );
        assert!(!stderr.contains("no recovery record"), "{stderr}");
        assert!(
            stderr.contains("if it is a leftover")
                && stderr.contains("remove that empty record file by hand after inspection"),
            "{command} 必须说明空记录需人工确认遗留后删除：{stderr}"
        );
        assert!(
            !stderr.contains("only `diskedit release` may abandon"),
            "不得声称 release 可以放弃空记录：{stderr}"
        );
        assert!(!stdout.contains("nothing to"), "{stdout}");
        assert_eq!(std::fs::read(&record).expect("空记录仍在"), b"");
        assert_eq!(std::fs::read(&scene.image).expect("镜像未写"), before);
    }
}

#[test]
fn foreign_magic_refuses_new_and_add_without_overwriting_the_record() {
    let foreign = b"ZZZZ\x00\x00\x00\x00foreign-payload".to_vec();

    let new_scene = scene("foreign-new");
    let new_before = std::fs::read(&new_scene.image).expect("镜像可读");
    let new_record = write_record(&new_scene, &foreign);
    let (code, _stdout, stderr) = run(&["new", &new_scene.image, "--yes"], &new_scene.state);
    assert_eq!(code, 3, "new 必须拒绝外来记录：{stderr}");
    assert!(stderr.contains("foreign"), "{stderr}");
    assert!(!stderr.contains("cannot be decoded"), "{stderr}");
    assert_eq!(std::fs::read(&new_record).expect("记录保留"), foreign);
    assert_eq!(
        std::fs::read(&new_scene.image).expect("镜像未写"),
        new_before
    );

    let add_scene = scene_from("foreign-add", fixtures::BASE, "gpt.img");
    let add_before = std::fs::read(&add_scene.image).expect("镜像可读");
    let add_record = write_record(&add_scene, &foreign);
    let (code, _stdout, stderr) = run(
        &[
            "add",
            &add_scene.image,
            "1M",
            "--yes",
            "--type-guid",
            "0FC63DAF-8483-4772-8E79-3D69D8477DE4",
        ],
        &add_scene.state,
    );
    assert_eq!(code, 3, "add 必须拒绝外来记录：{stderr}");
    assert!(stderr.contains("foreign"), "{stderr}");
    assert!(!stderr.contains("cannot be decoded"), "{stderr}");
    assert_eq!(std::fs::read(&add_record).expect("记录保留"), foreign);
    assert_eq!(
        std::fs::read(&add_scene.image).expect("镜像未写"),
        add_before
    );
}

#[test]
fn undo_restores_the_recorded_preimage() {
    let scene = scene("undo-restore");
    let original = [0x11u8; LEN as usize];
    let written = [0x22u8; LEN as usize];
    patch(&scene.image, OFFSET, &written);
    let frames = [preimage_frame(&original, &written)];
    write_record(&scene, &encode(&body(&scene), &frames).expect("记录可编码"));

    let (code, _stdout, stderr) = run(&["undo", &scene.image, "--yes"], &scene.state);
    assert_eq!(code, 0, "{stderr}");
    assert_eq!(read_at(&scene.image, OFFSET, LEN as usize), original);
    assert!(
        !scene.record_dir.join("record").exists(),
        "回滚后记录应被清理"
    );
}

#[test]
fn undo_settles_a_committed_record_without_touching_the_target() {
    let scene = scene("undo-committed");
    patch(&scene.image, OFFSET, &[0x33; LEN as usize]);
    let before = std::fs::read(&scene.image).expect("镜像可读");
    let mut done = preimage_frame(&[0x11; LEN as usize], &[0x33; LEN as usize]);
    done.completed = true;
    let committed = Frame {
        seq: 1,
        kind: FrameKind::Committed,
        completed: true,
        irreversible: false,
        intent: Vec::new(),
        regions: Vec::new(),
    };
    write_record(
        &scene,
        &encode(&body(&scene), &[done, committed]).expect("记录可编码"),
    );

    let (code, stdout, stderr) = run(&["undo", &scene.image, "--yes"], &scene.state);
    assert_eq!(code, 0, "{stderr}");
    assert!(stdout.contains("already committed"), "{stdout}");
    assert_eq!(std::fs::read(&scene.image).expect("镜像可读"), before);
    assert!(!scene.record_dir.join("record").exists());
}

#[test]
fn replay_writes_the_recorded_table_postimage() {
    let scene = scene("replay");
    let original = [0x44u8; LEN as usize];
    let after = [0x55u8; LEN as usize];
    patch(&scene.image, OFFSET, &original);
    let frames = [preimage_frame(&original, &after)];
    write_record(&scene, &encode(&body(&scene), &frames).expect("记录可编码"));

    let (code, stdout, stderr) = run(&["replay", &scene.image, "--yes"], &scene.state);
    assert_eq!(code, 0, "{stderr}");
    assert!(
        stdout.contains("replayed"),
        "成功回放应说明向前补齐：{stdout}"
    );
    assert!(stdout.contains("forward"), "{stdout}");
    assert!(
        !stdout.contains("rolled back"),
        "replay 成功不得说成回滚：{stdout}"
    );
    assert_eq!(read_at(&scene.image, OFFSET, LEN as usize), after);
    assert!(!scene.record_dir.join("record").exists());
}

#[test]
fn replay_refuses_a_record_without_a_table_snapshot() {
    let scene = scene("replay-no-table");
    write_record(
        &scene,
        &encode(&body(&scene), &[irreversible_frame(0)]).expect("记录可编码"),
    );
    let before = std::fs::read(&scene.image).expect("镜像可读");
    let (code, _stdout, stderr) = run(&["replay", &scene.image, "--yes"], &scene.state);
    assert_eq!(code, 3, "{stderr}");
    assert!(stderr.contains("no restorable preimage"), "{stderr}");
    assert_eq!(std::fs::read(&scene.image).expect("镜像可读"), before);
    assert!(scene.record_dir.join("record").exists(), "拒绝不得删记录");
}

#[test]
fn undo_refuses_after_an_external_edit() {
    let scene = scene("undo-external");
    let original = [0x66u8; LEN as usize];
    let after = [0x77u8; LEN as usize];
    patch(&scene.image, OFFSET, &[0x88; LEN as usize]);
    let frames = [preimage_frame(&original, &after)];
    write_record(&scene, &encode(&body(&scene), &frames).expect("记录可编码"));
    let before = std::fs::read(&scene.image).expect("镜像可读");

    let (code, _stdout, stderr) = run(&["undo", &scene.image, "--yes"], &scene.state);
    assert_eq!(
        code, 5,
        "已接手记录的恢复遇到外部改写必须按待恢复保留风险：{stderr}"
    );
    assert!(stderr.contains("changed outside this tool"), "{stderr}");
    assert!(stderr.contains("may already have been changed"), "{stderr}");
    assert_eq!(std::fs::read(&scene.image).expect("镜像可读"), before);
    assert!(scene.record_dir.join("record").exists(), "拒绝后记录保留");
}

#[test]
fn undo_points_an_irreversible_record_at_release() {
    let scene = scene("undo-irreversible");
    write_record(
        &scene,
        &encode(&body(&scene), &[irreversible_frame(0)]).expect("记录可编码"),
    );
    let (code, _stdout, stderr) = run(&["undo", &scene.image, "--yes"], &scene.state);
    assert_eq!(code, 3, "{stderr}");
    assert!(stderr.contains("diskedit replay"), "{stderr}");

    let before = std::fs::read(&scene.image).expect("镜像可读");
    let (code, stdout, stderr) = run(&["release", &scene.image, "--yes"], &scene.state);
    assert_eq!(code, 0, "{stderr}");
    assert!(stdout.contains("released"), "{stdout}");
    assert!(stdout.contains("archived"), "{stdout}");
    assert!(stdout.contains("not a hidden deletion"), "{stdout}");
    assert!(scene.record_dir.join("record.1.abandoned").exists());
    assert_eq!(std::fs::read(&scene.image).expect("镜像可读"), before);
}

#[test]
fn a_foreign_record_in_the_slot_refuses_writes() {
    let scene = scene_from("foreign", fixtures::BASE, "gpt.img");
    let foreign = RecordBody {
        target: Fingerprint::strong([0x99; 32]),
        length_generation: length_generation(TOTAL),
        plan_digest: [0x22; 32],
    };
    let bytes = encode(&foreign, &[]).expect("记录可编码");
    let record = write_record(&scene, &bytes);
    let before = std::fs::read(&scene.image).expect("镜像可读");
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
    assert_eq!(code, 3, "{stderr}");
    assert!(stderr.contains("record"), "{stderr}");
    assert_eq!(std::fs::read(&scene.image).expect("镜像可读"), before);
    assert_eq!(std::fs::read(&record).expect("记录可读"), bytes);
}

#[test]
fn a_pending_record_refuses_a_different_request() {
    let scene = scene_from("pending", fixtures::BASE, "gpt.img");
    let bytes = encode(&body(&scene), &[]).expect("记录可编码");
    let record = write_record(&scene, &bytes);
    let before = std::fs::read(&scene.image).expect("镜像可读");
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
    assert_eq!(code, 3, "未收尾记录上的异请求必须拒绝：{stderr}");
    assert_eq!(std::fs::read(&scene.image).expect("镜像可读"), before);
    assert_eq!(std::fs::read(&record).expect("记录可读"), bytes);
}

#[test]
fn a_renamed_image_still_lists_and_releases_its_scene() {
    let scene = scene("renamed");
    let bytes = encode(&body(&scene), &[]).expect("记录可编码");
    write_record(&scene, &bytes);
    let renamed = Path::new(&scene.image).with_file_name("renamed.img");
    std::fs::rename(&scene.image, &renamed).expect("镜像可改名");
    let renamed = renamed.to_string_lossy().into_owned();

    let (code, stdout, stderr) = run(&["records", "show", &renamed], &scene.state);
    assert_eq!(code, 0, "{stderr}");
    assert!(stdout.contains("record: present"), "{stdout}");

    let (code, _stdout, stderr) = run(&["release", &renamed, "--yes"], &scene.state);
    assert_eq!(code, 0, "{stderr}");
    assert!(scene.record_dir.join("record.1.abandoned").exists());
}

#[test]
fn a_second_release_is_idempotent() {
    let scene = scene("release-twice");
    let bytes = encode(&body(&scene), &[]).expect("记录可编码");
    write_record(&scene, &bytes);
    let (code, _stdout, stderr) = run(&["release", &scene.image, "--yes"], &scene.state);
    assert_eq!(code, 0, "{stderr}");
    let first = std::fs::read(scene.record_dir.join("record.1.abandoned")).expect("归档可读");

    let (code, stdout, stderr) = run(&["release", &scene.image, "--yes"], &scene.state);
    assert_eq!(code, 0, "{stderr}");
    assert!(stdout.contains("nothing to release"), "{stdout}");
    assert_eq!(
        std::fs::read(scene.record_dir.join("record.1.abandoned")).expect("归档可读"),
        first
    );
    assert!(!scene.record_dir.join("record.2.abandoned").exists());
}

#[test]
fn quarantine_never_overwrites_an_existing_entry() {
    let scene = scene("quarantine");
    std::fs::create_dir_all(&scene.record_dir).expect("记录目录可建");
    std::fs::write(scene.record_dir.join("record.1.abandoned"), b"first").expect("归档可写");
    write_record(&scene, &encode(&body(&scene), &[]).expect("记录可编码"));

    let (code, _stdout, stderr) = run(&["release", &scene.image, "--yes"], &scene.state);
    assert_eq!(code, 0, "{stderr}");
    assert_eq!(
        std::fs::read(scene.record_dir.join("record.1.abandoned")).expect("归档可读"),
        b"first"
    );
    assert!(scene.record_dir.join("record.2.abandoned").exists());
}

#[test]
fn a_sibling_images_record_is_not_touched() {
    let scene = scene("siblings");
    let bytes = encode(&body(&scene), &[]).expect("记录可编码");
    write_record(&scene, &bytes);

    let other = Path::new(&scene.image).with_file_name("other.img");
    std::fs::copy(&scene.image, &other).expect("第二份镜像可复制");
    let other = other.to_string_lossy().into_owned();
    let other_scene = Scene {
        image: other.clone(),
        state: scene.state.clone(),
        record_dir: Path::new(&scene.state)
            .join("diskedit")
            .join("images")
            .join(hex16(fingerprint(Path::new(&other)))),
        identity: fingerprint(Path::new(&other)),
    };
    let other_bytes = encode(
        &RecordBody {
            target: other_scene.identity,
            length_generation: length_generation(TOTAL),
            plan_digest: [0x33; 32],
        },
        &[],
    )
    .expect("记录可编码");
    write_record(&other_scene, &other_bytes);

    let (code, _stdout, stderr) = run(&["release", &scene.image, "--yes"], &scene.state);
    assert_eq!(code, 0, "{stderr}");
    assert!(
        other_scene.record_dir.join("record").exists(),
        "另一个镜像的记录不得被本目标释放"
    );
}
