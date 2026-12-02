//! 宿主侧载体会话：启动来宾、握手、下发一次在线扩容请求并核对结果。
//!
//! 会话只负责把请求送达来宾并把几何带回来；记录、锁与退出码留在宿主。

use std::path::Path;
use std::time::Duration;

use serde_json::Value;

use crate::platform::{
    DiskWriteRequest, OnlineReport, OnlineRequest, Platform, PlatformError, PlatformResult,
    TargetHandle,
};

use super::manifest::Bundle;
use super::protocol::{self, Reply};
use super::qemu::Guest;
use super::{direct_io_matches, fd_flags};

/// 宿主上的整盘：来宾将通过 virtio-blk 看到它的当前内容。
///
/// 句柄在打开时取得并一直持有；载体转交的是这个已打开、已加锁的对象，不再按路径
/// 重新打开一份——路径在打开之后被换成别的文件，来宾看到的仍是原对象。
pub struct Disk {
    handle: Box<dyn TargetHandle>,
    pub len: u64,
    pub sector: u64,
}

impl Disk {
    pub fn open(path: &Path) -> PlatformResult<Self> {
        let handle = crate::platform::host().open_target(path)?;
        let sector = handle.resolved_sector_size().ok_or_else(|| {
            PlatformError::not_supported("the disk does not report a logical sector size")
        })?;
        let len = handle.len();
        Ok(Self {
            handle,
            len,
            sector,
        })
    }

    /// 打开时使用的路径，只用于诊断与报文，不用于重新打开对象。
    pub fn path(&self) -> &Path {
        self.handle.path()
    }

    /// 已打开句柄的描述符；载体经继承把同一对象交给来宾。
    pub fn raw_fd(&self) -> Option<i32> {
        self.handle.raw_fd()
    }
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
    /// 交给来宾的 O_DIRECT 句柄；来宾运行期间必须保持打开。
    _target: Box<dyn TargetHandle>,
}

impl Session {
    /// 启动来宾并完成握手；`sector` 声明目标逻辑块大小。
    pub fn open(bundle: &Bundle, disk: &Disk, sector: u64, token: String) -> PlatformResult<Self> {
        let target = crate::platform::host().open_target_direct(disk.path())?;
        let fd = target.raw_fd().ok_or_else(|| {
            PlatformError::not_supported(
                "this host's target handle exposes no descriptor for the VM carrier",
            )
        })?;
        // open 接受 O_DIRECT 不等于内核保留了它；来宾按 cache.direct=on 读同一描述符。
        let flags = fd_flags(fd).map_err(|error| PlatformError::io(disk.path(), error))?;
        if !direct_io_matches(flags) {
            return Err(PlatformError::not_supported(
                "the opened target did not retain O_DIRECT for the carrier",
            ));
        }
        let mut guest = Guest::start(&bundle.kernel, &bundle.initramfs, fd, sector, &token)?;
        expect(&mut guest, "boot", BOOT_TIMEOUT)?;
        guest.write(&protocol::hello(
            &token,
            env!("CARGO_PKG_VERSION"),
            disk.len,
            sector,
        ))?;
        let ready = until(&mut guest, "ready", BOOT_TIMEOUT)?;
        if ready.get("binary_version").and_then(Value::as_str) != Some(env!("CARGO_PKG_VERSION")) {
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
        Ok(Self {
            guest,
            sid,
            _target: target,
        })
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
        let writes: Vec<(u64, &[u8])> = request
            .writes
            .iter()
            .map(|write| (write.offset, write.bytes.as_slice()))
            .collect();
        self.guest
            .write(&protocol::write_disk(0, &self.sid, &writes))?;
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
    use super::*;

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
