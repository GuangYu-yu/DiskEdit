//! Linux 虚拟机载体：清单校验、QEMU 启动、串口会话与来宾工作进程。
//!
//! 宿主做不了的在线文件系统操作交给来宾；记录、锁与退出码仍留在宿主。来宾是同一
//! 二进制的隐藏入口 `__worker`，不对用户开放。只有配置了 `DISKEDIT_VM_BUNDLE`
//! 才存在载体，未配置时上层照常走本机路径。

pub mod manifest;
pub mod protocol;
pub mod qemu;
pub mod session;
pub mod worker;

use std::os::fd::RawFd;

use crate::platform::{
    Carrier, DiskWriteRequest, OnlineReport, OnlineRequest, PlatformError, PlatformResult,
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

impl Carrier for VmCarrier {
    fn online_grow(&self, request: &OnlineRequest) -> PlatformResult<OnlineReport> {
        let disk = session::Disk::open_verified(
            &request.disk,
            request.planned_identity,
            request.known_len,
        )
        .map_err(|error| match error {
            PlatformError::NotSupported(_) => error,
            other @ (PlatformError::Io { .. }
            | PlatformError::RecordStateUncertain { .. }
            | PlatformError::Parse(_)
            | PlatformError::NotApplicable(_)
            | PlatformError::CarrierNotStarted(_)) => {
                PlatformError::carrier_not_started(other.to_string())
            }
        })?;
        let mut guest =
            session::Session::open(&self.bundle, &disk, request.sector_size, carrier_token())?;
        let report = guest.online_grow(request)?;
        Ok(report)
    }

    fn write_disk(&self, request: &DiskWriteRequest) -> PlatformResult<()> {
        let disk = session::Disk::open_verified(
            request.disk(),
            request.planned_identity(),
            request.known_len(),
        )?;
        let mut guest =
            session::Session::open(&self.bundle, &disk, request.sector_size(), carrier_token())?;
        guest.write_disk(request)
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
