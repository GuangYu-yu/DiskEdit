//! 宿主侧载体会话：启动来宾、握手、下发一次在线扩容请求并核对结果。
//!
//! 会话只负责把请求送达来宾并把几何带回来；记录、锁与退出码留在宿主。

use std::path::Path;
use std::time::Duration;

use serde_json::Value;

use diskedit_core::fingerprint::Fingerprint;

use crate::platform::{
    DiskWriteRequest, OnlineReport, OnlineRequest, PlatformError, PlatformResult, TargetHandle,
    TargetIo,
};

use super::manifest::Bundle;
use super::protocol::{self, Reply};
use super::qemu::Guest;

/// 宿主上的整盘：来宾将通过 virtio-blk 看到它的当前内容。
///
/// 句柄在载体打开时取得并一直持有；会话把这个已打开对象的描述符交给来宾。
pub struct Disk {
    handle: Box<dyn TargetHandle>,
    pub len: u64,
}

impl Disk {
    /// 以载体要求的直接 I/O 打开整盘；会话全程复用这个描述符。
    pub fn open(path: &Path) -> PlatformResult<Self> {
        let handle = crate::platform::host().open_target_direct(path)?;
        let len = handle.len();
        Ok(Self { handle, len })
    }

    /// 按路径重开写目标，并在启动来宾前核对它就是计划绑定的对象。
    pub fn open_verified(
        path: &Path,
        planned_identity: Fingerprint,
        known_len: u64,
    ) -> PlatformResult<Self> {
        let disk = Self::open(path)?;
        verify_reopened(disk.handle.as_ref(), planned_identity, known_len)?;
        Ok(disk)
    }

    /// 已打开句柄的描述符；载体经继承把同一对象交给来宾。
    pub fn raw_fd(&self) -> Option<i32> {
        self.handle.raw_fd()
    }
}

/// 重开路径后的句柄必须重新满足计划身份，并保持已知目标长度。
fn verify_reopened(
    handle: &dyn TargetHandle,
    planned_identity: Fingerprint,
    known_len: u64,
) -> PlatformResult<()> {
    let observed = match handle.identity() {
        Ok(observed) => Some(observed),
        Err(PlatformError::NotSupported(_)) => None,
        Err(error) => {
            return Err(PlatformError::not_applicable(format!(
                "the reopened target cannot attest its identity: {error}"
            )));
        }
    };
    if !planned_identity.accepts(observed) {
        return Err(PlatformError::not_applicable(
            "the reopened target is not the object the plan was made for; no guest write was started",
        ));
    }
    if handle.len() != known_len {
        return Err(PlatformError::not_applicable(format!(
            "the reopened target length {} differs from the planned length {known_len}; no guest write was started",
            handle.len()
        )));
    }
    Ok(())
}

/// 冷启动（boot/ready）的等待上限：没有硬件加速时 QEMU 启动更慢，留足余量。
const BOOT_TIMEOUT: Duration = Duration::from_secs(120);
/// 一次请求结果的等待上限：来宾要完成真实磁盘 I/O，按请求规模留出余量。
const RESULT_TIMEOUT: Duration = Duration::from_secs(600);
/// 关闭帧的上限：Drop 里尽力而为，不因对端卡死而拖住句柄回收。
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(5);

/// 一台已握手的来宾。
pub struct Session {
    guest: Guest,
    sid: String,
}

impl Session {
    /// 启动来宾并完成握手；`sector` 声明目标逻辑块大小。
    ///
    /// 会话只借用 `Disk` 已打开的句柄；调用方必须让 `Disk` 活过整个会话。
    pub fn open(bundle: &Bundle, disk: &Disk, sector: u64, token: String) -> PlatformResult<Self> {
        let fd = disk.raw_fd().ok_or_else(|| {
            PlatformError::not_supported(
                "this host's target handle exposes no descriptor for the VM carrier",
            )
        })?;
        let mut guest = Guest::start(&bundle.kernel, &bundle.initramfs, fd, sector, &token)?;
        expect(&mut guest, "boot", BOOT_TIMEOUT)?;
        guest.write(&protocol::hello(
            &token,
            crate::version::VERSION,
            disk.len,
            sector,
        ))?;
        let ready = until(&mut guest, "ready", BOOT_TIMEOUT)?;
        if ready.get("binary_version").and_then(Value::as_str) != Some(crate::version::VERSION) {
            guest.terminate();
            return Err(PlatformError::not_supported(
                "the guest worker version differs from the host",
            ));
        }
        if ready.get("disk_size").and_then(Value::as_u64) != Some(disk.len) {
            guest.terminate();
            return Err(PlatformError::parse(
                "the guest sees a different disk capacity than the host",
            ));
        }
        if ready.get("sector_size").and_then(Value::as_u64) != Some(sector) {
            guest.terminate();
            return Err(PlatformError::parse(
                "the guest sees a different sector size than the host",
            ));
        }
        let sid = ready
            .get("sid")
            .and_then(Value::as_str)
            .ok_or_else(|| PlatformError::parse("the guest ready frame has no session id"))?
            .to_owned();
        Ok(Self { guest, sid })
    }

    /// 下发在线扩容并等待结果。
    pub fn online_grow(&mut self, request: &OnlineRequest) -> PlatformResult<OnlineReport> {
        let frame = protocol::online_grow(
            0,
            &self.sid,
            request.partition,
            request.filesystem,
            request.bytes,
        );
        self.guest.write(&frame)?;
        let reply = until(&mut self.guest, "result", RESULT_TIMEOUT)?;
        match protocol::decode_result(&reply, 0, &self.sid)? {
            Reply::Applied(report) => Ok(report),
            Reply::Failed(cause) => Err(PlatformError::not_applicable(format!(
                "the guest could not grow the filesystem: {cause}"
            ))),
        }
    }

    /// 下发整盘离线写入并等待结果。
    pub fn write_disk(&mut self, request: &DiskWriteRequest) -> PlatformResult<()> {
        self.guest
            .write(&protocol::write_disk(0, &self.sid, request.writes()))?;
        let reply = until(&mut self.guest, "result", RESULT_TIMEOUT)?;
        match protocol::decode_result(&reply, 0, &self.sid)? {
            Reply::Applied(_) => Ok(()),
            Reply::Failed(cause) => Err(PlatformError::not_applicable(format!(
                "the guest could not write the disk: {cause}"
            ))),
        }
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        // 关闭是尽力而为：即使来宾已经卡死，也只等到 SHUTDOWN_TIMEOUT 就交给 Guest::drop。
        drop(
            self.guest
                .write_within(&protocol::shutdown(&self.sid), SHUTDOWN_TIMEOUT),
        );
    }
}

/// 等待指定类型的一帧；其他帧跳过，每帧等待都受 `timeout` 约束。
fn until(guest: &mut Guest, wanted: &str, timeout: Duration) -> PlatformResult<Value> {
    loop {
        let frame = guest.read_within(timeout)?;
        if frame.get("type").and_then(Value::as_str) == Some(wanted) {
            return Ok(frame);
        }
    }
}

fn expect(guest: &mut Guest, wanted: &str, timeout: Duration) -> PlatformResult<()> {
    until(guest, wanted, timeout).map(|_| ())
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;
    use crate::platform::TargetKind;

    struct ReopenedHandle {
        identity: Option<Fingerprint>,
        len: u64,
        writes: AtomicUsize,
    }

    impl TargetHandle for ReopenedHandle {
        fn path(&self) -> &Path {
            Path::new("reopened")
        }

        fn len(&self) -> u64 {
            self.len
        }

        fn kind(&self) -> TargetKind {
            TargetKind::File
        }

        fn identity(&self) -> PlatformResult<Fingerprint> {
            self.identity
                .ok_or_else(|| PlatformError::not_supported("the test handle gives no identity"))
        }

        fn raw_fd(&self) -> Option<i32> {
            None
        }

        fn sector_size(&self) -> Option<u64> {
            Some(512)
        }

        fn read_at(&self, _offset: u64, _buf: &mut [u8]) -> PlatformResult<usize> {
            Ok(0)
        }

        fn write_at(&mut self, _offset: u64, _buf: &[u8]) -> PlatformResult<usize> {
            self.writes.fetch_add(1, Ordering::SeqCst);
            Ok(0)
        }

        fn barrier(&mut self) -> PlatformResult<()> {
            Ok(())
        }

        fn refresh_partitions(&mut self) -> PlatformResult<()> {
            Ok(())
        }
    }

    #[test]
    fn a_reopened_different_identity_is_refused_before_any_write() {
        let planned = Fingerprint::strong([0x42; 32]);
        let handle = ReopenedHandle {
            identity: Some(Fingerprint::strong([0x43; 32])),
            len: 8192,
            writes: AtomicUsize::new(0),
        };
        let error = verify_reopened(&handle, planned, 8192)
            .expect_err("路径换成另一份强身份对象后必须拒绝");
        assert!(error.to_string().contains("not the object"), "{error}");
        assert_eq!(handle.writes.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn a_declared_identity_uses_the_same_limited_acceptance_after_reopen() {
        let planned = Fingerprint::declared("lab-disk");
        for observed in [None, Some(Fingerprint::unusable([0x42; 32]))] {
            let handle = ReopenedHandle {
                identity: observed,
                len: 8192,
                writes: AtomicUsize::new(0),
            };
            verify_reopened(&handle, planned, 8192).expect("声明身份在重开后仍只接受不可比观测");
            assert_eq!(handle.writes.load(Ordering::SeqCst), 0);
        }

        let handle = ReopenedHandle {
            identity: Some(Fingerprint::strong([0x42; 32])),
            len: 8192,
            writes: AtomicUsize::new(0),
        };
        assert!(verify_reopened(&handle, planned, 8192).is_err());
    }

    #[test]
    fn a_reopened_disk_with_a_different_length_is_refused() {
        let planned = Fingerprint::strong([0x42; 32]);
        let handle = ReopenedHandle {
            identity: Some(planned),
            len: 4096,
            writes: AtomicUsize::new(0),
        };
        let error =
            verify_reopened(&handle, planned, 8192).expect_err("容量变化后不能把写段交给来宾");
        assert!(error.to_string().contains("length"), "{error}");
        assert_eq!(handle.writes.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn an_einval_open_is_reported_as_unsupported() {
        let error = PlatformError::direct_io(
            Path::new("/tmp/image.img"),
            std::io::Error::from_raw_os_error(libc::EINVAL),
        );
        assert!(matches!(error, PlatformError::NotSupported(_)), "{error:?}");
        assert!(error.to_string().contains("O_DIRECT"), "{error}");
    }

    #[test]
    fn other_open_failures_keep_the_path_and_the_os_error() {
        let error = PlatformError::direct_io(
            Path::new("/tmp/image.img"),
            std::io::Error::from_raw_os_error(libc::EACCES),
        );
        assert!(matches!(error, PlatformError::Io { .. }), "{error:?}");
        assert!(error.to_string().contains("/tmp/image.img"), "{error}");
    }
}
