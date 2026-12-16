//! CLI 终态、实参编码与参数边界的进程级契约。
//!
//! 每条用例核对退出码、输出文案与目标字节：成功回滚必须报告结果，非 UTF-8
//! 实参必须拒绝且不折叠，`set` 的多余状态参数必须在解析期拒绝。

#![cfg(unix)]

mod fixtures;
mod support;

use std::ffi::OsString;
use std::path::{Path, PathBuf};

use diskedit_core::fingerprint::Fingerprint;
use diskedit_core::record::{
    Frame, FrameKind, Preimage, RecordBody, encode, length_generation, seal,
};
use sha2::{Digest, Sha256};

const TOTAL: u64 = 4 * 1024 * 1024;
const OFFSET: u64 = 4096;
const LEN: u64 = 16;

struct RemoveRoot(PathBuf);

impl Drop for RemoveRoot {
    fn drop(&mut self) {
        drop(std::fs::remove_dir_all(&self.0));
    }
}

fn unique_root(tag: &str) -> PathBuf {
    let unique = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("时钟晚于纪元")
        .as_nanos();
    let root = std::env::temp_dir().join(format!(
        "diskedit-cli-batch4-{tag}-{}-{unique}",
        std::process::id()
    ));
    std::fs::create_dir_all(&root).expect("临时目录可建");
    root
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

#[test]
fn undo_success_reports_the_rollback_note() {
    fixtures::prepare();
    let root = unique_root("undo");
    let _cleanup = RemoveRoot(root.clone());
    let state = root.join("state");
    std::fs::create_dir_all(&state).expect("状态目录可建");
    let image = root.join("disk.img");
    std::fs::copy(Path::new(fixtures::S2_BASE).join("blank.img"), &image).expect("夹具可复制");

    let original = [0x11u8; LEN as usize];
    let written = [0x22u8; LEN as usize];
    let mut bytes = std::fs::read(&image).expect("镜像可读");
    bytes[OFFSET as usize..OFFSET as usize + LEN as usize].copy_from_slice(&written);
    std::fs::write(&image, &bytes).expect("写入后镜像可写");

    let identity = fingerprint(&image);
    let record_dir = state.join("diskedit").join("images").join(hex16(identity));
    std::fs::create_dir_all(&record_dir).expect("记录目录可建");
    let frame = Frame {
        seq: 0,
        kind: FrameKind::Preimage,
        completed: false,
        irreversible: false,
        intent: Vec::new(),
        regions: vec![Preimage {
            offset: OFFSET,
            len: LEN,
            digest: seal::content_digest16(&original),
            data: original.to_vec(),
            after: written.to_vec(),
        }],
    };
    let body = RecordBody {
        target: identity,
        length_generation: length_generation(TOTAL),
        plan_digest: [0x11; 32],
    };
    std::fs::write(
        record_dir.join("record"),
        encode(&body, &[frame]).expect("记录可编码"),
    )
    .expect("记录可写");

    let output = support::process::diskedit("cli-batch4-undo")
        .args(["undo", image.to_str().expect("路径为 UTF-8"), "--yes"])
        .env("XDG_STATE_HOME", &state)
        .output()
        .expect("运行 undo");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(0), "{stderr}");
    assert!(
        stdout.contains("rolled back the recorded write and removed the recovery record"),
        "成功回滚必须打印结果说明：{stdout}"
    );
    let restored = std::fs::read(&image).expect("回滚后镜像可读");
    assert_eq!(
        &restored[OFFSET as usize..OFFSET as usize + LEN as usize],
        &original,
        "回滚应恢复原像"
    );
    assert!(!record_dir.join("record").exists(), "回滚后记录应被清理");
}

#[test]
fn non_utf8_arguments_are_usage_errors_and_never_fold_to_replacement_paths() {
    use std::os::unix::ffi::OsStringExt;

    fixtures::prepare();
    let root = unique_root("non-utf8");
    let _cleanup = RemoveRoot(root.clone());
    let replacement = root.join("disk\u{FFFD}.img");
    std::fs::copy(Path::new(fixtures::S2_BASE).join("blank.img"), &replacement)
        .expect("夹具可复制");
    let before = std::fs::read(&replacement).expect("占位镜像可读");

    let mut raw = root.as_os_str().as_encoded_bytes().to_vec();
    raw.extend_from_slice(b"/disk\xFF.img");
    let target = OsString::from_vec(raw);

    let args = vec![
        OsString::from("diskedit"),
        OsString::from("new"),
        target.clone(),
        OsString::from("--yes"),
    ];
    let code = diskedit::app::cli::dispatch_with(&diskedit::platform::host(), args);
    assert_eq!(code, diskedit::app::report::exit::USAGE);
    assert_eq!(
        std::fs::read(&replacement).expect("占位镜像可读"),
        before,
        "非 UTF-8 实参不得折叠到 U+FFFD 同名路径"
    );
    assert!(
        !PathBuf::from(target.clone()).exists(),
        "非 UTF-8 目标不得被创建"
    );

    let output = support::process::diskedit("cli-batch4-non-utf8")
        .arg("new")
        .arg(&target)
        .arg("--yes")
        .output()
        .expect("运行非 UTF-8 实参");
    assert_eq!(output.status.code(), Some(2));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("arguments must be valid UTF-8"),
        "非 UTF-8 实参应点名原因：{stderr}"
    );
    assert_eq!(std::fs::read(&replacement).expect("占位镜像可读"), before);

    // 合法 UTF-8 路径照常工作。
    let valid = root.join("gpt.img");
    std::fs::copy(Path::new(fixtures::BASE).join("gpt.img"), &valid).expect("夹具可复制");
    let args = vec![
        OsString::from("diskedit"),
        OsString::from("layout"),
        valid.as_os_str().to_owned(),
    ];
    assert_eq!(
        diskedit::app::cli::dispatch_with(&diskedit::platform::host(), args),
        0,
        "合法 UTF-8 目标应正常读取布局"
    );
}

#[test]
fn set_value_properties_reject_extra_state_arguments_as_usage_errors() {
    fixtures::prepare();
    let root = unique_root("set-extra");
    let _cleanup = RemoveRoot(root.clone());
    let state = root.join("state");
    std::fs::create_dir_all(&state).expect("状态目录可建");
    let image = root.join("disk.img");
    std::fs::copy(Path::new(fixtures::BASE).join("gpt.img"), &image).expect("夹具可复制");
    let image_text = image.to_str().expect("路径为 UTF-8");
    let before = std::fs::read(&image).expect("镜像可读");

    for extra in ["off", ""] {
        for (key, value) in [
            ("name", "x"),
            ("label", "x"),
            ("type", "0FC63DAF-8483-4772-8E79-3D69D8477DE4"),
        ] {
            let target = format!("{image_text}:1");
            let output = support::process::diskedit("cli-batch4-set-extra")
                .args(["set", &target, key, value, extra, "--yes"])
                .env("XDG_STATE_HOME", &state)
                .output()
                .expect("运行 set");
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert_eq!(
                output.status.code(),
                Some(2),
                "`set {key} {value} {extra:?}` 应为解析期用法错误：{stderr}"
            );
            assert!(stderr.contains("takes no state argument"), "{stderr}");
            assert_eq!(
                std::fs::read(&image).expect("镜像可读"),
                before,
                "解析拒绝不得改动目标"
            );
        }
    }

    let target = format!("{image_text}:1");
    let output = support::process::diskedit("cli-batch4-set-extra")
        .args(["set", &target, "flag", "hidden", "on", "--yes"])
        .env("XDG_STATE_HOME", &state)
        .output()
        .expect("运行 set flag");
    assert_eq!(
        output.status.code(),
        Some(0),
        "`set flag` 的两段状态参数仍应生效：{}",
        String::from_utf8_lossy(&output.stderr)
    );
}
