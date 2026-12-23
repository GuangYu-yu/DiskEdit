//! Linux 虚拟机载体：清单校验、QEMU 启动、串口会话与来宾工作进程。
//!
//! 宿主做不了的在线文件系统操作交给来宾；记录、锁与退出码仍留在宿主。来宾是同一
//! 二进制的隐藏入口 `__worker`，不对用户开放。只有配置了 `DISKEDIT_VM_BUNDLE`
//! 才存在载体，未配置时上层照常走本机路径。
//!
//! accepted-residual: D-GUEST-SCOPE
//! 威胁模型：宿主信任受保护的 worker 与 bundle，并在事后回读核验计划内分段；
//! 来宾持有整盘块设备描述符，恶意或被控 guest 的越界写不能由宿主侧约束。

pub mod manifest;
pub mod protocol;
pub mod qemu;
pub mod session;
pub mod worker;

use std::collections::HashSet;
use std::os::fd::RawFd;
use std::sync::{Mutex, OnceLock};

use diskedit_core::fingerprint::Fingerprint;

use crate::platform::{
    Carrier, DiskWriteRequest, Launched, OnlineReport, OnlineRequest, PlatformError, PlatformResult,
};

/// 载体 bundle 的环境变量名。
pub const BUNDLE_ENV: &str = "DISKEDIT_VM_BUNDLE";

/// 从环境读取并校验载体；未配置时为 `None`，配置了但任何一项不符都是失败。
///
/// 载体由本平台的 [`crate::platform::HostEnvironment::carrier`] 返回，`VmCarrier`
/// 只携带 bundle；需要宿主能力时（如 `session::Disk::open` 里的
/// [`crate::platform::host()`]）在那里取得 `LinuxPlatform`。
pub fn from_environment() -> PlatformResult<Option<Box<dyn Carrier>>> {
    match manifest::Bundle::resolve()? {
        Some(bundle) => Ok(Some(Box::new(VmCarrier { bundle }))),
        None => Ok(None),
    }
}

/// 一台校验通过的载体。
struct VmCarrier {
    bundle: manifest::Bundle,
}

/// 进程内所有载体实例共用的目标互斥集合：同一实际目标不能由两个会话同时
/// 进入 QEMU。这是进程内门，不提供跨进程文件锁。
type CarrierTargetKey = (u8, [u8; 32]);
static ACTIVE_TARGETS: OnceLock<Mutex<HashSet<CarrierTargetKey>>> = OnceLock::new();

struct CarrierGate {
    key: CarrierTargetKey,
}

impl Drop for CarrierGate {
    fn drop(&mut self) {
        if let Some(active) = ACTIVE_TARGETS.get()
            && let Ok(mut active) = active.lock()
        {
            active.remove(&self.key);
        }
    }
}

/// 进入载体前按计划绑定的目标身份占位；占位失败说明另一载体实例或会话正在
/// 操作同一目标，直接拒绝而不是并行启动两台来宾。
fn acquire_carrier_slot(identity: Fingerprint) -> PlatformResult<CarrierGate> {
    let key = (identity.source_flags(), identity.bytes());
    let active = ACTIVE_TARGETS.get_or_init(|| Mutex::new(HashSet::new()));
    let mut active = active
        .lock()
        .map_err(|_| PlatformError::parse("the carrier target gate lock is poisoned"))?;
    if !active.insert(key) {
        return Err(PlatformError::not_applicable(
            "another carrier request is already in progress for this target",
        ));
    }
    Ok(CarrierGate { key })
}

impl Carrier for VmCarrier {
    fn online_grow(&self, request: &OnlineRequest) -> Launched<PlatformResult<OnlineReport>> {
        let _request = match acquire_carrier_slot(request.planned_identity) {
            Ok(slot) => slot,
            Err(error) => return Launched::Unstarted(error),
        };
        let disk = match session::Disk::open_verified(
            &request.disk,
            request.planned_identity,
            request.known_len,
        ) {
            Ok(disk) => disk,
            Err(error) => return Launched::Unstarted(error),
        };
        let mut guest =
            match session::Session::open(&self.bundle, &disk, request.sector_size, carrier_token())
            {
                Launched::Unstarted(error) => return Launched::Unstarted(error),
                Launched::Started(Err(error)) => return Launched::Started(Err(error)),
                Launched::Started(Ok(guest)) => guest,
            };
        Launched::Started(guest.online_grow(request))
    }

    fn write_disk(&self, request: &DiskWriteRequest) -> Launched<PlatformResult<()>> {
        let _request = match acquire_carrier_slot(request.planned_identity()) {
            Ok(slot) => slot,
            Err(error) => return Launched::Unstarted(error),
        };
        let disk = match session::Disk::open_verified(
            request.disk(),
            request.planned_identity(),
            request.known_len(),
        ) {
            Ok(disk) => disk,
            Err(error) => return Launched::Unstarted(error),
        };
        let mut guest = match session::Session::open(
            &self.bundle,
            &disk,
            request.sector_size(),
            carrier_token(),
        ) {
            Launched::Unstarted(error) => return Launched::Unstarted(error),
            Launched::Started(Err(error)) => return Launched::Started(Err(error)),
            Launched::Started(Ok(guest)) => guest,
        };
        Launched::Started(guest.write_disk(request))
    }
}

/// 读取 fd 的打开标志；块层要求继承 fd 以读写方式打开且带 `O_DIRECT`，
/// 才能与 `-blockdev` 的 `cache.direct=on` 一致。
pub(super) fn fd_flags(fd: RawFd) -> std::io::Result<i32> {
    // SAFETY: fcntl 只读取该描述符自身的状态标志。
    unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFL);
        if flags == -1 {
            Err(std::io::Error::last_os_error())
        } else {
            Ok(flags)
        }
    }
}

/// 描述符是否以读写方式打开且保留了 `O_DIRECT`。
pub(super) fn direct_io_matches(flags: i32) -> bool {
    (flags & libc::O_ACCMODE) == libc::O_RDWR && (flags & libc::O_DIRECT) != 0
}

/// 会话令牌：只用来发现宿主与来宾接错通道，不承担安全边界。
///
/// 令牌随内核命令行进入来宾，双方只做一次相等比较，猜中它得不到额外权限。
fn carrier_token() -> String {
    use std::hash::{BuildHasher, Hasher};
    use std::time::{SystemTime, UNIX_EPOCH};
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|value| value.as_nanos())
        .unwrap_or(0);
    let mut hasher = std::collections::hash_map::RandomState::new().build_hasher();
    hasher.write_u128(nanos);
    let seed = hasher.finish();
    let mut hasher = std::collections::hash_map::RandomState::new().build_hasher();
    hasher.write_u64(seed ^ u64::from(std::process::id()));
    format!("{seed:016x}{:016x}", hasher.finish())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn concurrent_carrier_slots_for_the_same_target_are_refused_across_instances() {
        let identity = Fingerprint::strong([0x71; 32]);
        let other = Fingerprint::strong([0x72; 32]);
        let first = acquire_carrier_slot(identity).expect("首个占位应成功");
        let error = acquire_carrier_slot(identity)
            .err()
            .expect("同一目标的第二个载体实例必须拒绝");
        assert!(error.to_string().contains("already in progress"), "{error}");
        assert!(acquire_carrier_slot(other).is_ok(), "不同目标仍可各自占位");
        drop(first);
        acquire_carrier_slot(identity).expect("释放后同一目标可再次占位");
    }

    fn dummy_bundle() -> manifest::Bundle {
        let file = std::fs::File::open("/dev/null").expect("open /dev/null");
        let artifact = || manifest::Artifact {
            path: std::path::PathBuf::from("/dev/null"),
            file: file.try_clone().expect("clone fd"),
            digest: [0u8; 32],
        };
        manifest::Bundle {
            kernel: artifact(),
            initramfs: artifact(),
            worker: artifact(),
        }
    }

    fn online_request(identity: Fingerprint) -> OnlineRequest {
        OnlineRequest {
            mount_point: std::path::PathBuf::from("/mnt"),
            device: std::path::PathBuf::from("/dev/sda1"),
            disk: std::path::PathBuf::from("/dev/sda"),
            partition: 1,
            filesystem: diskedit_core::fs::FsKind::Ext,
            bytes: 4096,
            sector_size: 512,
            planned_identity: identity,
            known_len: 8192,
        }
    }

    #[test]
    fn slot_contention_before_spawn_is_reported_unstarted_with_original_reason() {
        let identity = Fingerprint::strong([0x73; 32]);
        let held = acquire_carrier_slot(identity).expect("首个占位应成功");
        let carrier = VmCarrier {
            bundle: dummy_bundle(),
        };
        let request = online_request(identity);
        let outcome = carrier.online_grow(&request);
        assert!(
            outcome.is_unstarted(),
            "槽位并发占用发生在 spawn 前，必须归为 Unstarted：{outcome:?}"
        );
        let Launched::Unstarted(error) = outcome else {
            unreachable!()
        };
        assert!(error.to_string().contains("already in progress"), "{error}");

        let writes = diskedit_core::write::WriteRequest::new(0, vec![1u8; 512]).expect("写请求");
        let disk_write = DiskWriteRequest::new(
            std::path::PathBuf::from("/dev/sda"),
            512,
            vec![writes],
            8192,
            identity,
        )
        .expect("整盘写请求");
        assert!(carrier.write_disk(&disk_write).is_unstarted());
        drop(held);
    }

    #[test]
    fn post_spawn_handshake_failure_never_classifies_as_unstarted() {
        use crate::platform::linux::tools::ProcessLauncher;

        // 子进程立即退出并关闭输出管道：非阻塞握手读到 EOF 映射为通道 I/O 错误，不需要 QEMU 或 root。
        let child = ProcessLauncher::spawn_guest(std::path::Path::new("/bin/true"), &[], || Ok(()))
            .expect("spawn /bin/true");
        let guest = crate::platform::linux::carrier::qemu::Guest::from_spawned(child);
        let result = session::Session::from_spawned_guest(guest, [0u8; 32], 8192, 512, "tok");
        assert!(
            result.is_started(),
            "spawn 已成功后握手失败必须归为 Started"
        );
        let Launched::Started(Err(error)) = result else {
            panic!("握手失败应在 Started 内携带 Err");
        };
        assert!(
            matches!(error, PlatformError::Io { .. } | PlatformError::Parse(_)),
            "握手通道失败应是 I/O 或协议解析错误，而非能力不支持错误：{error}"
        );
    }
}
