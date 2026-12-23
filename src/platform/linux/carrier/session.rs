//! 宿主侧载体会话：启动来宾、握手、下发一次在线扩容请求并核对结果。
//!
//! 会话只负责把请求送达来宾并把几何带回来；记录、锁与退出码留在宿主。

use std::io::ErrorKind;
use std::path::Path;
use std::time::{Duration, Instant};

use serde_json::Value;

use diskedit_core::fingerprint::Fingerprint;

use crate::platform::{
    DiskWriteRequest, Launched, OnlineReport, OnlineRequest, PlatformError, PlatformResult,
    TargetHandle, TargetIo,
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

    /// 已打开句柄报告的逻辑扇区；普通文件没有这一事实时为 `None`。
    pub fn sector_size(&self) -> Option<u64> {
        self.handle.sector_size()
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
    request: RequestSlot,
}

/// 来宾已启动后的握手：任何失败都发生在 spawn 之后，只能按已启动处理。
fn handshake(
    guest: &mut Guest,
    worker_digest: [u8; 32],
    disk_len: u64,
    sector: u64,
    token: &str,
    boot_deadline: Instant,
) -> PlatformResult<String> {
    expect_until(guest, "boot", boot_deadline)?;
    write_before(
        guest,
        &protocol::hello(token, crate::version::VERSION, disk_len, sector),
        boot_deadline,
        Instant::now(),
    )?;
    let ready = until_until(guest, "ready", boot_deadline)?;
    match verify_ready(&ready, worker_digest, disk_len, sector) {
        Ok(sid) => Ok(sid),
        Err(error) => {
            guest.terminate();
            Err(error)
        }
    }
}

/// 一个会话只接受一次请求：第二次请求（并发或串行复用）在发送任何帧之前拒绝。
#[derive(Default)]
struct RequestSlot {
    used: bool,
}

impl RequestSlot {
    fn begin(&mut self) -> PlatformResult<()> {
        if self.used {
            return Err(PlatformError::parse(
                "a carrier session accepts only one request; open a new session",
            ));
        }
        self.used = true;
        Ok(())
    }
}

impl Session {
    /// 启动来宾并完成握手；`sector` 声明目标逻辑块大小。
    ///
    /// 会话只借用 `Disk` 已打开的句柄；调用方必须让 `Disk` 活过整个会话。
    /// 宿主句柄报告的逻辑扇区与声明不符时在启动 QEMU 之前拒绝。
    ///
    /// 启动前的拒绝返回 `Launched::Unstarted`；来宾一旦 spawn 成功，握手、摘要与
    /// 管道失败都返回 `Launched::Started(Err(..))`，绝不退回 `Unstarted`。
    pub fn open(
        bundle: &Bundle,
        disk: &Disk,
        sector: u64,
        token: String,
    ) -> Launched<PlatformResult<Self>> {
        if let Err(error) = confirm_declared_sector(disk.sector_size(), sector) {
            return Launched::Unstarted(error);
        }
        let Some(fd) = disk.raw_fd() else {
            return Launched::Unstarted(PlatformError::not_supported(
                "this host's target handle exposes no descriptor for the VM carrier",
            ));
        };
        let guest = match Guest::start(&bundle.kernel, &bundle.initramfs, fd, sector, &token) {
            Launched::Unstarted(error) => return Launched::Unstarted(error),
            Launched::Started(Err(error)) => return Launched::Started(Err(error)),
            Launched::Started(Ok(guest)) => guest,
        };
        Self::from_spawned_guest(guest, bundle.worker.digest, disk.len, sector, &token)
    }

    /// 在已建立的 QEMU 子进程上完成握手并包装为已启动阶段结果；测试可直接注入子进程。
    pub(in crate::platform::linux::carrier) fn from_spawned_guest(
        mut guest: Guest,
        worker_digest: [u8; 32],
        disk_len: u64,
        sector: u64,
        token: &str,
    ) -> Launched<PlatformResult<Self>> {
        let boot_deadline = Instant::now() + BOOT_TIMEOUT;
        match handshake(
            &mut guest,
            worker_digest,
            disk_len,
            sector,
            token,
            boot_deadline,
        ) {
            Ok(sid) => Launched::Started(Ok(Self {
                guest,
                sid,
                request: RequestSlot::default(),
            })),
            Err(error) => {
                guest.terminate();
                Launched::Started(Err(error))
            }
        }
    }

    /// 下发在线扩容并等待结果。
    pub fn online_grow(&mut self, request: &OnlineRequest) -> PlatformResult<OnlineReport> {
        self.request.begin()?;
        let frame = protocol::online_grow(
            0,
            &self.sid,
            request.partition,
            request.filesystem,
            request.bytes,
        );
        self.guest.write(&frame)?;
        let deadline = Instant::now() + RESULT_TIMEOUT;
        let reply = until_until(&mut self.guest, "result", deadline)?;
        match protocol::decode_result(&reply, 0, &self.sid)? {
            Reply::Applied(report) => Ok(report),
            Reply::Failed(cause) => Err(PlatformError::not_applicable(format!(
                "the guest could not grow the filesystem: {cause}"
            ))),
        }
    }

    /// 下发整盘离线写入并等待结果。
    pub fn write_disk(&mut self, request: &DiskWriteRequest) -> PlatformResult<()> {
        self.request.begin()?;
        self.guest
            .write(&protocol::write_disk(0, &self.sid, request.writes()))?;
        let deadline = Instant::now() + RESULT_TIMEOUT;
        let reply = until_until(&mut self.guest, "result", deadline)?;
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

/// 核对来宾的亲时候选：版本、容量、扇区、实际运行 worker 的摘要与会话号。
///
/// `ready` 必须报告它自己可执行文件的 SHA-256，并与 bundle 已校验的 worker
/// 制品摘要逐字节相同；只在宿主清单里核对 side file 不能证明来宾运行的是它。
fn verify_ready(
    ready: &Value,
    worker_digest: [u8; 32],
    disk_len: u64,
    sector: u64,
) -> PlatformResult<String> {
    if ready.get("binary_version").and_then(Value::as_str) != Some(crate::version::VERSION) {
        return Err(PlatformError::not_supported(
            "the guest worker version differs from the host",
        ));
    }
    if ready.get("disk_size").and_then(Value::as_u64) != Some(disk_len) {
        return Err(PlatformError::parse(
            "the guest sees a different disk capacity than the host",
        ));
    }
    if ready.get("sector_size").and_then(Value::as_u64) != Some(sector) {
        return Err(PlatformError::parse(
            "the guest sees a different sector size than the host",
        ));
    }
    let reported = ready
        .get("worker_sha256")
        .and_then(Value::as_str)
        .ok_or_else(|| PlatformError::parse("the guest ready frame has no worker digest"))?;
    if reported != digest_hex(worker_digest) {
        return Err(PlatformError::not_supported(
            "the running guest worker does not match the bundle's worker digest",
        ));
    }
    ready
        .get("sid")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| PlatformError::parse("the guest ready frame has no session id"))
}

fn digest_hex(digest: [u8; 32]) -> String {
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// 宿主句柄报告的逻辑扇区必须与载体声明一致；普通文件没有该事实时不猜。
fn confirm_declared_sector(actual: Option<u64>, declared: u64) -> PlatformResult<()> {
    if let Some(actual) = actual
        && actual != declared
    {
        return Err(PlatformError::not_applicable(format!(
            "the declared logical sector size {declared} differs from the target's \
             {actual}-byte logical sectors; no guest was started"
        )));
    }
    Ok(())
}

/// 在同一个绝对截止时间内写出一帧；剩余时间为零时直接按超时失败，不另起写超时。
fn write_before(
    guest: &mut Guest,
    frame: &Value,
    deadline: Instant,
    now: Instant,
) -> PlatformResult<()> {
    let remaining = remaining_for_write(deadline, now)?;
    guest.write_within(frame, remaining)
}

fn remaining_for_write(deadline: Instant, now: Instant) -> PlatformResult<Duration> {
    let remaining = deadline.saturating_duration_since(now);
    if remaining.is_zero() {
        return Err(PlatformError::io(
            Path::new(protocol::CHANNEL),
            std::io::Error::new(
                ErrorKind::TimedOut,
                "no time remains before the session deadline to write a carrier frame",
            ),
        ));
    }
    Ok(remaining)
}

/// 等待指定类型的一帧；其他帧跳过，整次等待共享一个绝对截止时间。
fn until_until(guest: &mut Guest, wanted: &str, deadline: Instant) -> PlatformResult<Value> {
    until_with(
        |remaining| guest.read_within(remaining),
        wanted,
        deadline,
        Instant::now,
    )
}

fn until_with(
    mut read: impl FnMut(Duration) -> PlatformResult<Value>,
    wanted: &str,
    deadline: Instant,
    mut now: impl FnMut() -> Instant,
) -> PlatformResult<Value> {
    loop {
        let remaining = deadline.saturating_duration_since(now());
        if remaining.is_zero() {
            return Err(PlatformError::io(
                Path::new(protocol::CHANNEL),
                std::io::Error::new(
                    ErrorKind::TimedOut,
                    format!("no carrier frame of type {wanted} before the session deadline"),
                ),
            ));
        }
        let frame = read(remaining)?;
        if frame.get("type").and_then(Value::as_str) == Some(wanted) {
            return Ok(frame);
        }
    }
}

fn expect_until(guest: &mut Guest, wanted: &str, deadline: Instant) -> PlatformResult<()> {
    until_until(guest, wanted, deadline).map(|_| ())
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;
    use crate::platform::TargetKind;

    #[test]
    fn noise_frames_do_not_extend_the_total_deadline() {
        let start = Instant::now();
        let elapsed = Cell::new(Duration::ZERO);
        let mut reads = 0usize;
        let result = until_with(
            |remaining| {
                reads += 1;
                assert!(remaining <= Duration::from_millis(300));
                elapsed.set(elapsed.get() + Duration::from_millis(100));
                Ok(serde_json::json!({ "v": 1, "type": "noise" }))
            },
            "ready",
            start + Duration::from_millis(300),
            || start + elapsed.get(),
        );
        let error = result.expect_err("持续噪声帧不得延长总时限");
        assert!(error.to_string().contains("deadline"), "{error}");
        assert_eq!(reads, 3, "总时限 300ms 内只应发生 3 次 100ms 读取");
    }

    #[test]
    fn remaining_time_shrinks_after_each_noise_frame() {
        let start = Instant::now();
        let elapsed = Cell::new(Duration::ZERO);
        let mut observed = Vec::new();
        let result = until_with(
            |remaining| {
                observed.push(remaining);
                elapsed.set(elapsed.get() + Duration::from_millis(50));
                if observed.len() == 2 {
                    Ok(serde_json::json!({ "v": 1, "type": "ready" }))
                } else {
                    Ok(serde_json::json!({ "v": 1, "type": "noise" }))
                }
            },
            "ready",
            start + Duration::from_millis(200),
            || start + elapsed.get(),
        );
        assert!(result.is_ok());
        assert_eq!(observed.len(), 2);
        assert_eq!(observed[0], Duration::from_millis(200));
        assert_eq!(observed[1], Duration::from_millis(150));
    }

    #[test]
    fn a_session_request_slot_accepts_only_one_request() {
        let mut slot = RequestSlot::default();
        slot.begin().expect("首次请求可进入");
        let error = slot.begin().expect_err("同一会话的第二个请求必须拒绝");
        assert!(error.to_string().contains("only one request"), "{error}");
    }

    #[test]
    fn pre_spawn_rejections_are_unstarted_and_preserve_error_kind() {
        let file = std::fs::File::open("/dev/null").expect("open /dev/null");
        let artifact = || crate::platform::linux::carrier::manifest::Artifact {
            path: std::path::PathBuf::from("/dev/null"),
            file: file.try_clone().expect("clone fd"),
            digest: [0u8; 32],
        };
        let bundle = crate::platform::linux::carrier::manifest::Bundle {
            kernel: artifact(),
            initramfs: artifact(),
            worker: artifact(),
        };
        let disk = Disk {
            handle: Box::new(ReopenedHandle {
                identity: None,
                len: 4096,
                writes: AtomicUsize::new(0),
            }),
            len: 4096,
        };
        let sector_mismatch = Session::open(&bundle, &disk, 4096, "tok".to_owned());
        let Launched::Unstarted(error) = sector_mismatch else {
            panic!("扇区不符发生在启动前，必须是 Unstarted");
        };
        assert!(
            matches!(error, PlatformError::NotApplicable(_)),
            "{error:?}"
        );

        let no_fd = Session::open(&bundle, &disk, 512, "tok".to_owned());
        let Launched::Unstarted(error) = no_fd else {
            panic!("句柄无描述符发生在启动前，必须是 Unstarted");
        };
        assert!(matches!(error, PlatformError::NotSupported(_)), "{error:?}");
    }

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
    fn a_declared_sector_that_differs_from_the_target_is_refused_before_launch() {
        confirm_declared_sector(Some(512), 512).expect("一致的扇区应接受");
        confirm_declared_sector(Some(4096), 4096).expect("一致的扇区应接受");
        confirm_declared_sector(None, 512).expect("普通文件没有平台扇区事实时按计划声明");
        let error =
            confirm_declared_sector(Some(4096), 512).expect_err("声明扇区与宿主目标不一致必须拒绝");
        assert!(error.to_string().contains("logical sector size"), "{error}");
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
    #[test]
    fn a_write_with_no_boot_deadline_left_is_a_timeout_not_a_fresh_timeout() {
        let start = Instant::now();
        let error = remaining_for_write(start, start).expect_err("截止时间已到不得重新开始写等待");
        assert!(error.to_string().contains("deadline"), "{error}");
        let remaining = remaining_for_write(start + Duration::from_millis(250), start)
            .expect("未到截止时间应返回剩余时间");
        assert_eq!(remaining, Duration::from_millis(250));
    }

    #[test]
    fn a_running_worker_digest_that_differs_from_the_bundle_is_refused_before_use() {
        let digest = [0x5a; 32];
        let frame = protocol::ready(crate::version::VERSION, 8192, 512, "sid-1", &digest);
        assert_eq!(
            verify_ready(&frame, digest, 8192, 512).expect("匹配的 worker 摘要应接受"),
            "sid-1"
        );
        let mut wrong = digest;
        wrong[0] ^= 0xff;
        let error = verify_ready(&frame, wrong, 8192, 512)
            .expect_err("实际运行 worker 与 bundle 摘要不符必须拒绝");
        assert!(error.to_string().contains("worker digest"), "{error}");
        let mut missing = frame.clone();
        missing
            .as_object_mut()
            .expect("对象")
            .remove("worker_sha256");
        let error = verify_ready(&missing, digest, 8192, 512)
            .expect_err("缺少 worker 摘要的 ready 帧必须拒绝");
        assert!(error.to_string().contains("no worker digest"), "{error}");
    }
}
