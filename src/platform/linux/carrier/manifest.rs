//! 载体清单校验。
//!
//! 清单声明架构、二进制版本、内核、initramfs 与 worker 制品的相对路径及
//! SHA-256。任何一项不符都在启动来宾之前拒绝——宿主的目标几何不能被一个来路
//! 不明的来宾接走。每件制品只打开、校验并持有同一个句柄：启动 QEMU 时通过该
//! 句柄交给来宾，不按路径二次打开，路径替换不能换掉已校验的对象。

use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::fs::FileExt;
use std::path::{Component, Path, PathBuf};

use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::platform::{PlatformError, PlatformResult};

use super::BUNDLE_ENV;

/// 清单格式版本。
const SCHEMA: u64 = 1;

/// 一件已打开并核对过摘要的 bundle 制品。
pub struct Artifact {
    /// bundle 内解析后的路径，只用于诊断与审计。
    pub path: PathBuf,
    /// 校验摘要时打开的同一个文件句柄。
    pub file: File,
    /// 校验通过的 SHA-256。
    pub digest: [u8; 32],
}

impl Artifact {
    /// 句柄自身的描述符；父进程启动 QEMU 时继承它，不按路径重开。
    pub fn fd(&self) -> RawFd {
        self.file.as_raw_fd()
    }

    /// 子进程里指向同一已打开对象的路径。
    pub fn proc_path(&self) -> PathBuf {
        PathBuf::from(format!("/proc/self/fd/{}", self.fd()))
    }

    /// 在启动 QEMU 之前对已打开对象重新取摘要，拒绝对同一文件的原地改写。
    pub fn ensure_unchanged(&self) -> PlatformResult<()> {
        let mut hasher = Sha256::new();
        let mut buffer = vec![0u8; 1 << 16];
        let mut offset = 0u64;
        loop {
            let read = self
                .file
                .read_at(&mut buffer, offset)
                .map_err(|error| PlatformError::io(&self.path, error))?;
            if read == 0 {
                break;
            }
            hasher.update(&buffer[..read]);
            offset = offset
                .checked_add(read as u64)
                .ok_or_else(|| bad("the bundle artifact offset overflows"))?;
        }
        let actual: [u8; 32] = hasher.finalize().into();
        if actual != self.digest {
            return Err(bad(format!(
                "the bundle's {} changed after manifest verification",
                self.path.display()
            )));
        }
        Ok(())
    }
}

/// 通过校验的包。
pub struct Bundle {
    pub kernel: Artifact,
    pub initramfs: Artifact,
    pub worker: Artifact,
}

impl Bundle {
    /// 读取环境变量指向的包；未配置时为 `None`。
    pub fn resolve() -> PlatformResult<Option<Self>> {
        let Some(root) = std::env::var_os(BUNDLE_ENV) else {
            return Ok(None);
        };
        let root = PathBuf::from(root);
        let manifest = root.join("manifest.json");
        let text = fs::read_to_string(&manifest)
            .map_err(|error| bad(format!("cannot read {}: {error}", manifest.display())))?;
        let value: Value = serde_json::from_str(&text)
            .map_err(|error| bad(format!("{} is not JSON: {error}", manifest.display())))?;
        Ok(Some(Self::load(&root, &value)?))
    }

    fn load(root: &Path, value: &Value) -> PlatformResult<Self> {
        let schema = value.get("schema").and_then(Value::as_u64);
        if schema != Some(SCHEMA) {
            return Err(bad(format!(
                "{BUNDLE_ENV}: manifest schema is {schema:?}, this build reads {SCHEMA}"
            )));
        }
        let arch = field(value, "arch")?;
        if arch != std::env::consts::ARCH {
            return Err(bad(format!(
                "the VM bundle was built for {arch}, this process is {}",
                std::env::consts::ARCH
            )));
        }
        let version = field(value, "binary_version")?;
        if version != crate::version::VERSION {
            return Err(bad(format!(
                "the VM bundle carries worker {version}, this host speaks {}",
                crate::version::VERSION
            )));
        }
        let canonical = fs::canonicalize(root)
            .map_err(|error| bad(format!("cannot resolve {}: {error}", root.display())))?;
        let kernel = artifact(value, "kernel", &canonical)?;
        let initramfs = artifact(value, "initramfs", &canonical)?;
        let worker = artifact(value, "worker", &canonical)?;
        Ok(Self {
            kernel,
            initramfs,
            worker,
        })
    }
}

fn bad(why: impl Into<String>) -> PlatformError {
    PlatformError::not_supported(why.into())
}

fn artifact(value: &Value, name: &str, root: &Path) -> PlatformResult<Artifact> {
    let entry = value
        .get(name)
        .ok_or_else(|| bad(format!("manifest has no `{name}` entry")))?;
    let relative = field(entry, "path")?;
    let path = inside(root, relative, name)?;
    let declared = hex32(field(entry, "sha256")?, &format!("manifest.{name}.sha256"))?;
    // 只打开一次：摘要读取与随后交给 QEMU 的句柄是同一个对象，路径替换不影响
    // 已校验的对象。
    let mut handle = File::open(&path).map_err(|error| PlatformError::io(&path, error))?;
    let actual = digest_handle(&mut handle, &path)?;
    if declared != actual {
        return Err(bad(format!(
            "the bundle's {name} does not match manifest.{name}.sha256 (declared {}, read {})",
            show(&declared),
            show(&actual)
        )));
    }
    handle
        .seek(SeekFrom::Start(0))
        .map_err(|error| PlatformError::io(&path, error))?;
    Ok(Artifact {
        path,
        file: handle,
        digest: actual,
    })
}

/// 只接受落在包目录内的纯相对路径。
fn inside(root: &Path, relative: &str, name: &str) -> PlatformResult<PathBuf> {
    let path = Path::new(relative);
    let mut normal = false;
    for component in path.components() {
        match component {
            Component::Normal(_) => normal = true,
            Component::CurDir
            | Component::ParentDir
            | Component::RootDir
            | Component::Prefix(_) => {
                return Err(bad(format!(
                    "manifest.{name}.path `{relative}` is not a plain relative path"
                )));
            }
        }
    }
    if !normal {
        return Err(bad(format!("manifest.{name}.path must not be empty")));
    }
    let joined = root.join(path);
    let canonical = fs::canonicalize(&joined)
        .map_err(|error| bad(format!("cannot resolve {}: {error}", joined.display())))?;
    if !canonical.starts_with(root) {
        return Err(bad(format!(
            "manifest.{name}.path escapes the bundle: {relative}"
        )));
    }
    Ok(canonical)
}

fn field<'a>(value: &'a Value, name: &str) -> PlatformResult<&'a str> {
    value
        .get(name)
        .and_then(Value::as_str)
        .ok_or_else(|| bad(format!("manifest field {name} is missing or not a string")))
}

fn hex32(text: &str, name: &str) -> PlatformResult<[u8; 32]> {
    if text.len() != 64 {
        return Err(bad(format!("{name} must be a 64-digit hex digest")));
    }
    let mut bytes = [0u8; 32];
    for (index, chunk) in text.as_bytes().chunks(2).enumerate() {
        let pair =
            std::str::from_utf8(chunk).map_err(|_| bad(format!("{name} is not ASCII hex")))?;
        bytes[index] =
            u8::from_str_radix(pair, 16).map_err(|_| bad(format!("{name} is not hex")))?;
    }
    Ok(bytes)
}

fn show(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// 对已打开的句柄取摘要；`path` 只用于错误文案。
fn digest_handle(file: &mut File, path: &Path) -> PlatformResult<[u8; 32]> {
    let mut hasher = Sha256::new();
    let mut buffer = vec![0u8; 1 << 16];
    loop {
        let read = file
            .read(&mut buffer)
            .map_err(|error| PlatformError::io(path, error))?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(hasher.finalize().into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    static ENV: Mutex<()> = Mutex::new(());

    fn scratch(name: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|value| value.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!("diskedit-{name}-{nanos}"));
        fs::create_dir_all(&dir).expect("建立临时目录");
        dir
    }

    fn digest_of(bytes: &[u8]) -> [u8; 32] {
        let mut hasher = Sha256::new();
        hasher.update(bytes);
        hasher.finalize().into()
    }

    fn manifest(_root: &Path, kernel: &str) -> Value {
        serde_json::json!({
            "schema": 1,
            "arch": std::env::consts::ARCH,
            "binary_version": crate::version::VERSION,
            "kernel": { "path": kernel, "sha256": show(&digest_of(b"kernel")) },
            "initramfs": { "path": "initramfs", "sha256": show(&digest_of(b"initramfs")) },
            "worker": { "path": "worker", "sha256": show(&digest_of(b"worker")) },
        })
    }

    fn prepare(root: &Path) -> Value {
        fs::write(root.join("kernel"), b"kernel").expect("写内核");
        fs::write(root.join("initramfs"), b"initramfs").expect("写 initramfs");
        fs::write(root.join("worker"), b"worker").expect("写 worker");
        let value = manifest(root, "kernel");
        fs::write(
            root.join("manifest.json"),
            serde_json::to_vec(&value).expect("序列化清单"),
        )
        .expect("写清单");
        value
    }

    fn with_bundle<T>(root: &Path, body: impl FnOnce() -> T) -> T {
        let _guard = ENV.lock().expect("环境锁");
        let previous = std::env::var_os(BUNDLE_ENV);
        // SAFETY: 测试用同一把锁串行化进程环境。
        unsafe { std::env::set_var(BUNDLE_ENV, root) };
        let result = body();
        match previous {
            Some(value) => unsafe { std::env::set_var(BUNDLE_ENV, value) },
            None => unsafe { std::env::remove_var(BUNDLE_ENV) },
        }
        result
    }

    #[test]
    fn a_worker_artifact_that_does_not_match_manifest_is_refused() {
        let root = scratch("bundle-worker-digest");
        let mut value = prepare(&root);
        value["worker"] = serde_json::json!({
            "path": "worker",
            "sha256": "00".repeat(32),
        });
        fs::write(
            root.join("manifest.json"),
            serde_json::to_vec(&value).unwrap(),
        )
        .unwrap();
        assert!(
            with_bundle(&root, Bundle::resolve).is_err(),
            "worker.path 指向的制品摘要必须与 manifest.worker.sha256 相符"
        );
        crate::platform::remove_tree_best_effort(&crate::platform::host(), &root);
    }

    #[test]
    fn a_worker_path_leaving_the_bundle_is_refused() {
        let root = scratch("bundle-worker-escape");
        let mut value = prepare(&root);
        value["worker"] = serde_json::json!({
            "path": "../worker",
            "sha256": "00".repeat(32),
        });
        fs::write(
            root.join("manifest.json"),
            serde_json::to_vec(&value).unwrap(),
        )
        .unwrap();
        assert!(
            with_bundle(&root, Bundle::resolve).is_err(),
            "worker 路径必须留在 bundle 内"
        );
        crate::platform::remove_tree_best_effort(&crate::platform::host(), &root);
    }

    #[test]
    fn a_matching_bundle_is_accepted() {
        let root = scratch("bundle-ok");
        prepare(&root);
        let result = with_bundle(&root, || {
            Bundle::resolve().map(|bundle| {
                let bundle = bundle.expect("已配置 bundle");
                (
                    bundle.kernel.digest,
                    bundle.initramfs.digest,
                    bundle.worker.digest,
                )
            })
        });
        let digests = result.expect("匹配清单应接受");
        assert_eq!(digests.0, digest_of(b"kernel"));
        assert_eq!(digests.2, digest_of(b"worker"));
        crate::platform::remove_tree_best_effort(&crate::platform::host(), &root);
    }

    #[test]
    fn a_replaced_artifact_path_does_not_change_the_opened_bundle_object() {
        let root = scratch("bundle-replace");
        prepare(&root);
        let bundle = with_bundle(&root, || Bundle::resolve().expect("可读").expect("存在"));
        let original = bundle.kernel.digest;
        let replacement = root.join("replacement");
        fs::write(&replacement, b"evil kernel").expect("写替换文件");
        // 校验之后把路径换成另一 inode 的文件：已打开句柄仍指向原对象。
        fs::rename(&replacement, root.join("kernel")).expect("替换路径");
        let mut bytes = Vec::new();
        let mut file = bundle.kernel.file.try_clone().expect("复制句柄");
        file.seek(SeekFrom::Start(0)).expect("定位到开头");
        file.read_to_end(&mut bytes).expect("读取已打开对象");
        assert_eq!(bytes, b"kernel");
        assert_eq!(bundle.kernel.digest, original);
        assert!(
            bundle
                .kernel
                .proc_path()
                .to_string_lossy()
                .starts_with("/proc/self/fd/"),
            "QEMU 必须收到已打开对象的描述符路径，而不是 bundle 内的可变路径"
        );
        bundle.kernel.ensure_unchanged().expect("原对象未变");
        crate::platform::remove_tree_best_effort(&crate::platform::host(), &root);
    }

    #[test]
    fn an_in_place_rewrite_is_detected_before_qemu_starts() {
        let root = scratch("bundle-rewrite");
        prepare(&root);
        let bundle = with_bundle(&root, || Bundle::resolve().expect("可读").expect("存在"));
        fs::write(root.join("initramfs"), b"tampered").expect("原地改写");
        assert!(
            bundle.initramfs.ensure_unchanged().is_err(),
            "启动前必须发现已校验对象的原地改写"
        );
        crate::platform::remove_tree_best_effort(&crate::platform::host(), &root);
    }

    #[test]
    fn a_digest_mismatch_is_refused_before_boot() {
        let root = scratch("bundle-digest");
        let mut value = prepare(&root);
        value["kernel"]["sha256"] = Value::String("00".repeat(32));
        fs::write(
            root.join("manifest.json"),
            serde_json::to_vec(&value).unwrap(),
        )
        .unwrap();
        assert!(with_bundle(&root, Bundle::resolve).is_err());
        crate::platform::remove_tree_best_effort(&crate::platform::host(), &root);
    }

    #[test]
    fn a_path_leaving_the_bundle_is_refused() {
        let root = scratch("bundle-escape");
        let value = prepare(&root);
        let mut escape = value;
        escape["kernel"]["path"] = Value::String("../kernel".to_owned());
        fs::write(
            root.join("manifest.json"),
            serde_json::to_vec(&escape).unwrap(),
        )
        .unwrap();
        assert!(with_bundle(&root, Bundle::resolve).is_err());
        crate::platform::remove_tree_best_effort(&crate::platform::host(), &root);
    }

    #[test]
    fn a_malformed_worker_digest_or_a_different_version_is_refused() {
        let root = scratch("bundle-worker");
        let mut value = prepare(&root);
        value["worker"]["sha256"] = Value::String("not-a-digest".to_owned());
        fs::write(
            root.join("manifest.json"),
            serde_json::to_vec(&value).unwrap(),
        )
        .unwrap();
        assert!(with_bundle(&root, Bundle::resolve).is_err());

        let mut value = prepare(&root);
        value["binary_version"] = Value::String("9.9.9".to_owned());
        fs::write(
            root.join("manifest.json"),
            serde_json::to_vec(&value).unwrap(),
        )
        .unwrap();
        assert!(with_bundle(&root, Bundle::resolve).is_err());
        crate::platform::remove_tree_best_effort(&crate::platform::host(), &root);
    }
}
