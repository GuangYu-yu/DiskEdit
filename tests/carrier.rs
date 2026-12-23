//! 载体对照：同一份在线扩容在来宾里执行。
//!
//! 需要 `DISKEDIT_VM_BUNDLE` 指向一个已组装的 bundle、QEMU 与 `mke2fs`；缺任何
//! 一项时明确回报 `NotApplicable`，不把"没跑"当作通过。`DISKEDIT_REQUIRE_CARRIER=1`
//! 表示本档为必跑：缺件即失败，且不允许退回到宿主路径。
//!
//! 加速方式由 QEMU 自己决定：有可用的 `/dev/kvm` 就用 KVM，没有就退回 TCG 纯软件
//! 模拟。托管 runner 通常没有 `/dev/kvm`，所以这里不把 KVM 当作前置条件。
//!
//! 加速方式与网络隔离不由测试自报：启动前在 PATH 的受信目录里临时放一个同名包装
//! 程序，由它把 QEMU 的真实 argv 记下来再交给真正的 QEMU；证据里的 `acceleration`
//! 与 `no_network` 取自这份 argv。

// 包装程序是"带 shebang 的脚本 + 执行位"，只有 unix 有这套语义，所以本档在
// Windows 上为空；载体实现本身也在 Linux 之下。
#![cfg(unix)]

use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};

use diskedit::platform::TargetIo;
#[cfg(target_os = "linux")]
use diskedit::platform::remove_tree_best_effort;
use diskedit::platform::{HostEnvironment, OnlineRequest, host};
use diskedit_core::fs::FsKind;
use diskedit_core::write::WriteRequest;

mod support;

const SECTOR: u64 = 512;
const PARTITION_START: u64 = 2048;
const PARTITION_SECTORS: u64 = 65536;

/// 每条用例只证明自己那条性质：扩容走通载体；整盘写入走通载体，且启动条件可观测。
const GROWTH_ANCHOR: &str =
    "tests/carrier.rs::the_carrier_grows_a_mounted_filesystem_without_the_host_capability";
const WRITE_ANCHOR: &str =
    "tests/carrier.rs::the_carrier_writes_whole_disk_segments_without_the_host_capability";

/// QEMU argv 里观测到的启动条件。
struct Observed {
    acceleration: String,
    no_network: bool,
}

/// 某条用例真实走通、且启动条件符合要求后，才为它自己的锚点写闭合证据。
fn record_pass(anchor: &str, observed: &Observed) {
    support::evidence::record(&support::evidence::Run {
        gate: "carrier",
        anchors: &[anchor],
        executor: "qemu-system-x86_64",
        acceleration: &observed.acceleration,
        passed: 1,
        failed: 0,
        skipped: 0,
        not_applicable: None,
        no_network: observed.no_network,
    });
}

/// 缺少载体前置条件：必跑档失败，否则明确不适用。
fn record_skip(anchor: &str, why: &str) {
    support::evidence::record(&support::evidence::Run {
        gate: "carrier",
        anchors: &[anchor],
        executor: "qemu-system-x86_64",
        acceleration: "none",
        passed: 0,
        failed: 0,
        skipped: 1,
        not_applicable: Some(why),
        no_network: false,
    });
    if std::env::var("DISKEDIT_REQUIRE_CARRIER").as_deref() == Ok("1") {
        panic!("the carrier suite is required but unavailable: {why}");
    }
    eprintln!("NotApplicable: {why}");
}

macro_rules! skip_carrier {
    ($anchor:expr, $($arg:tt)*) => {{
        record_skip($anchor, &format!($($arg)*));
        return;
    }};
}

/// 一次只允许一个用例改 PATH 里的 QEMU 入口。
static SHIM: Mutex<()> = Mutex::new(());

fn shim_lock() -> MutexGuard<'static, ()> {
    SHIM.lock().unwrap_or_else(|poison| poison.into_inner())
}

fn bundle_path() -> Option<PathBuf> {
    match std::env::var_os("DISKEDIT_VM_BUNDLE") {
        Some(value) if !value.is_empty() => Some(PathBuf::from(value)),
        _ => None,
    }
}

#[test]
fn the_carrier_grows_a_mounted_filesystem_without_the_host_capability() {
    let _serial = shim_lock();
    let Some(bundle) = bundle_path() else {
        skip_carrier!(GROWTH_ANCHOR, "DISKEDIT_VM_BUNDLE is not set");
    };
    let _ = bundle;
    if support::process::external("mke2fs", "carrier-probe")
        .arg("-V")
        .output()
        .is_err()
    {
        skip_carrier!(GROWTH_ANCHOR, "mke2fs is not installed");
    }
    if support::process::external("qemu-system-x86_64", "carrier-qemu-probe")
        .arg("--version")
        .output()
        .is_err()
    {
        skip_carrier!(GROWTH_ANCHOR, "qemu-system-x86_64 is not installed");
    }
    let platform = host();
    let carrier = match platform.carrier() {
        Ok(Some(carrier)) => carrier,
        Ok(None) => skip_carrier!(GROWTH_ANCHOR, "no carrier is configured"),
        Err(error) => skip_carrier!(GROWTH_ANCHOR, "the bundle was rejected: {error}"),
    };
    let shim = match QemuShim::install() {
        Ok(shim) => shim,
        Err(why) => skip_carrier!(GROWTH_ANCHOR, "{why}"),
    };

    let image = image();
    let before = ext_blocks(&image).expect("初始 ext 文件系统可读");

    let planned_identity = platform
        .identity(&image)
        .unwrap_or_else(|error| panic!("the image identity must be readable: {error}"));
    let known_len = std::fs::metadata(&image)
        .unwrap_or_else(|error| panic!("the image length must be readable: {error}"))
        .len();
    let request = OnlineRequest {
        mount_point: PathBuf::from("/mnt"),
        device: PathBuf::from("/dev/vda1"),
        disk: image.clone(),
        partition: 1,
        filesystem: FsKind::Ext,
        bytes: PARTITION_SECTORS * SECTOR,
        sector_size: SECTOR,
        planned_identity,
        known_len,
    };
    let report = match carrier.online_grow(&request) {
        diskedit::platform::Launched::Started(Ok(report)) => report,
        diskedit::platform::Launched::Started(Err(error)) => panic!("the carrier failed: {error}"),
        diskedit::platform::Launched::Unstarted(error) => {
            panic!("the carrier did not start: {error}")
        }
    };
    let after = ext_blocks(&image).expect("扩容后的 ext 文件系统可读");
    assert!(
        after > before,
        "the carrier should grow the filesystem: {before} -> {after}"
    );
    let (blocks, block_size) = report
        .blocks
        .zip(report.block_size)
        .expect("the carrier reports the grown geometry");
    assert_eq!(
        blocks, after,
        "the carrier's read-back should match the image"
    );
    assert!(blocks * block_size <= PARTITION_SECTORS * SECTOR);
    std::fs::remove_file(&image).ok();

    let observed = require_observed(&shim);
    record_pass(GROWTH_ANCHOR, &observed);
}

#[test]
fn the_carrier_writes_whole_disk_segments_without_the_host_capability() {
    let _serial = shim_lock();
    let Some(bundle) = bundle_path() else {
        skip_carrier!(WRITE_ANCHOR, "DISKEDIT_VM_BUNDLE is not set");
    };
    let _ = bundle;
    if support::process::external("qemu-system-x86_64", "carrier-qemu-probe")
        .arg("--version")
        .output()
        .is_err()
    {
        skip_carrier!(WRITE_ANCHOR, "qemu-system-x86_64 is not installed");
    }
    let platform = host();
    let carrier = match platform.carrier() {
        Ok(Some(carrier)) => carrier,
        Ok(None) => skip_carrier!(WRITE_ANCHOR, "no carrier is configured"),
        Err(error) => skip_carrier!(WRITE_ANCHOR, "the bundle was rejected: {error}"),
    };
    let shim = match QemuShim::install() {
        Ok(shim) => shim,
        Err(why) => skip_carrier!(WRITE_ANCHOR, "{why}"),
    };

    let image = image();
    let offset = 64 * SECTOR;
    let payload: Vec<u8> = (0..SECTOR).map(|index| (index % 251) as u8).collect();
    let disk_len = std::fs::metadata(&image).expect("镜像元数据可读").len();
    let planned_identity = diskedit::platform::TargetIo::identity(&platform, &image)
        .expect("测试镜像应给出与写计划一致的身份");
    let request = diskedit::platform::DiskWriteRequest::new(
        image.clone(),
        SECTOR,
        vec![WriteRequest::new(offset, payload.clone()).expect("载体写请求非空")],
        disk_len,
        planned_identity,
    )
    .expect("载体写请求合法");
    match carrier.write_disk(&request) {
        diskedit::platform::Launched::Started(Ok(())) => {}
        diskedit::platform::Launched::Started(Err(error)) => panic!("the carrier failed: {error}"),
        diskedit::platform::Launched::Unstarted(error) => {
            panic!("the carrier did not start: {error}")
        }
    }
    let bytes = std::fs::read(&image).expect("镜像可读");
    assert_eq!(
        &bytes[offset as usize..offset as usize + payload.len()],
        payload.as_slice(),
        "来宾应把该段字节写到宿主镜像的同一偏移"
    );
    std::fs::remove_file(&image).ok();

    let observed = require_observed(&shim);
    record_pass(WRITE_ANCHOR, &observed);
}

/// 读取本次启动的 argv，并要求加速方式为 KVM 或 TCG、没有网络设备。
fn require_observed(shim: &QemuShim) -> Observed {
    let observed = shim
        .observe()
        .unwrap_or_else(|why| panic!("无法观测 QEMU 启动：{why}"));
    assert!(
        matches!(observed.acceleration.as_str(), "kvm" | "tcg"),
        "载体必须使用 KVM 或 TCG，实际观测到 {}",
        observed.acceleration
    );
    assert!(
        observed.no_network,
        "来宾启动参数不得接入网络设备：{}",
        shim.log().display()
    );
    observed
}

/// 一个临时替换 `qemu-system-x86_64` 的包装程序：记录真实 argv 后执行原程序。
struct QemuShim {
    path: PathBuf,
    backup: Option<PathBuf>,
    log: PathBuf,
}

/// 产品只在受信目录里找 QEMU；`/usr/local/bin` 是其中靠前且可写的那个。
const SHIM_DIR: &str = "/usr/local/bin";

impl QemuShim {
    /// 装好包装程序。没有真正的 QEMU、`/usr/local/bin` 不可写或它不在 QEMU 的
    /// 查找顺序之前时返回原因，由调用方明确跳过，而不是假装跑过。
    fn install() -> Result<Self, String> {
        let dir = Path::new(SHIM_DIR);
        let search: Vec<PathBuf> = std::env::var_os("PATH")
            .map(|value| std::env::split_paths(&value).collect())
            .unwrap_or_default();
        let index = search
            .iter()
            .position(|entry| entry == dir)
            .ok_or_else(|| format!("{SHIM_DIR} is not in PATH"))?;
        let real = search[index + 1..]
            .iter()
            .map(|entry| entry.join("qemu-system-x86_64"))
            .find(|candidate| is_executable(candidate))
            .ok_or_else(|| {
                "qemu-system-x86_64 is not installed after the shim directory".to_owned()
            })?;

        let path = dir.join("qemu-system-x86_64");
        let stamp = format!(
            "{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|value| value.as_nanos())
                .unwrap_or_default()
        );
        let backup = if path.exists() {
            let backup = dir.join(format!("qemu-system-x86_64.saved-{stamp}"));
            std::fs::rename(&path, &backup)
                .map_err(|error| format!("cannot move {SHIM_DIR} aside: {error}"))?;
            Some(backup)
        } else {
            None
        };
        let log = std::env::temp_dir().join(format!("diskedit-qemu-argv-{stamp}.log"));
        let script = format!(
            "#!/bin/sh\nprintf '%s\\n' \"$@\" >> '{}'\nexec '{}' \"$@\"\n",
            log.display(),
            real.display()
        );
        if let Err(error) = write_script(&path, &script) {
            restore(&path, &backup);
            return Err(format!("cannot install the QEMU wrapper: {error}"));
        }
        Ok(Self { path, backup, log })
    }

    fn log(&self) -> &Path {
        &self.log
    }

    /// 从包装程序记下的 argv 里读出加速方式与是否接入网络。
    fn observe(&self) -> Result<Observed, String> {
        let text = std::fs::read_to_string(&self.log).map_err(|error| {
            format!("QEMU was never launched or the argv log is unreadable: {error}")
        })?;
        observed_from(&text)
    }
}

/// 解析逐行记录的 argv：`accel=` 决定加速方式，出现任一网络设备即视为接入网络。
fn observed_from(text: &str) -> Result<Observed, String> {
    let mut acceleration = None;
    let mut network = false;
    for line in text.lines() {
        if let Some(rest) = line.split("accel=").nth(1) {
            acceleration = Some(rest.split([',', ' ']).next().unwrap_or(rest).to_owned());
        }
        if line == "-netdev"
            || line == "-nic"
            || line == "-net"
            || line.contains("virtio-net")
            || line.contains("e1000")
        {
            network = true;
        }
    }
    let acceleration =
        acceleration.ok_or_else(|| "the observed QEMU argv has no accel= setting".to_owned())?;
    Ok(Observed {
        acceleration,
        no_network: !network,
    })
}

#[test]
fn the_argv_observation_reads_acceleration_and_network_isolation() {
    let quiet = "-nodefaults\n-machine\nq35,accel=kvm\n-device\nvirtio-blk-pci,drive=target\n";
    let observed = observed_from(quiet).expect("应有 accel=");
    assert_eq!(observed.acceleration, "kvm");
    assert!(observed.no_network, "没有网络参数时应判定为无网络");

    let networked = "-machine\nq35,accel=tcg\n-netdev\nuser,id=n0\n";
    let observed = observed_from(networked).expect("应有 accel=");
    assert_eq!(observed.acceleration, "tcg");
    assert!(!observed.no_network, "出现 -netdev 时必须判定为接入网络");

    assert!(
        observed_from("-nodefaults\n").is_err(),
        "缺少 accel= 应报错"
    );
}

impl Drop for QemuShim {
    fn drop(&mut self) {
        restore(&self.path, &self.backup);
        drop(std::fs::remove_file(&self.log));
    }
}

fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path)
        .map(|metadata| metadata.is_file() && metadata.permissions().mode() & 0o111 != 0)
        .unwrap_or(false)
}

fn write_script(path: &Path, body: &str) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::write(path, body)?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755))
}

/// 撤掉包装程序，恢复原来占位的那个可执行文件。
fn restore(path: &Path, backup: &Option<PathBuf>) {
    drop(std::fs::remove_file(path));
    if let Some(backup) = backup {
        drop(std::fs::rename(backup, path));
    }
}

/// 建一个 32 MiB 分区、里面装着 16 MiB ext4 的 64 MiB 镜像。
/// 载体镜像放在 `CARGO_TARGET_TMPDIR`：它随仓库落在常规文件系统上，不把测试
/// 绑到 `/tmp` 的具体文件系统类型。
fn carrier_dir() -> PathBuf {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("carrier");
    std::fs::create_dir_all(&dir).expect("镜像目录可建");
    dir
}

fn image() -> PathBuf {
    // 两条用例串行运行；仍带上序号，避免上一次残留的镜像被复用。
    static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let serial = NEXT.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    let dir = carrier_dir();
    let path = dir.join(format!(
        "diskedit-carrier-{}-{serial}.img",
        std::process::id()
    ));
    std::fs::write(&path, vec![0u8; 64 << 20]).expect("镜像可写");
    let binary = support::process::Scenario::binary();
    run(&[binary, "new", path.to_str().unwrap(), "--yes"]);
    run(&[
        binary,
        "add",
        path.to_str().unwrap(),
        "32M",
        "--start",
        &PARTITION_START.to_string(),
        "--yes",
        "--type-guid",
        "0FC63DAF-8483-4772-8E79-3D69D8477DE4",
    ]);
    let status = support::process::external("mke2fs", "carrier-mke2fs")
        .args([
            "-F",
            "-q",
            "-t",
            "ext4",
            "-b",
            "1024",
            "-E",
            &format!("offset={}", PARTITION_START * SECTOR),
        ])
        .arg(&path)
        .arg("16384")
        .status()
        .expect("mke2fs 可运行");
    assert!(status.success(), "mke2fs 应成功");
    path
}

fn run(argv: &[&str]) {
    let output = support::process::product(argv[0], "carrier")
        .args(&argv[1..])
        .output()
        .unwrap_or_else(|error| panic!("运行 {argv:?} 失败: {error}"));
    assert!(
        output.status.success(),
        "{argv:?} 失败: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

/// 载体只按路径打开一次整盘：句柄描述符与路径指向同一 inode，会话复用这个描述符，
/// 而不是再按路径打开第二份。路径事后被换成别的文件也不影响已持有的句柄。
#[cfg(target_os = "linux")]
#[test]
fn the_carrier_keeps_the_opened_handle_instead_of_reopening_by_path() {
    use std::os::unix::fs::MetadataExt;

    use diskedit::platform::PlatformError;
    use diskedit::platform::linux::carrier::session::Disk;

    let root = carrier_dir().join(format!("opened-handle-{}", std::process::id()));
    drop(std::fs::remove_dir_all(&root));
    std::fs::create_dir_all(&root).expect("临时根可建");
    let image = root.join("image.img");
    std::fs::write(&image, vec![0u8; 4096]).expect("镜像可写");
    let other = root.join("other.img");
    std::fs::write(&other, vec![0u8; 8192]).expect("另一镜像可写");

    // 载体必须用 O_DIRECT 打开目标；所在文件系统不支持时明确跳过，而不是假装通过。
    let disk = match Disk::open(&image) {
        Ok(disk) => disk,
        Err(PlatformError::NotSupported(message)) => {
            eprintln!("跳过：宿主文件系统不支持 O_DIRECT：{message}");
            remove_tree_best_effort(&host(), &root);
            return;
        }
        Err(error) => panic!("句柄可打开: {error}"),
    };
    let fd = disk.raw_fd().expect("Linux 句柄提供描述符");

    let mut stat = std::mem::MaybeUninit::<libc::stat>::uninit();
    // SAFETY: fd 来自已打开的句柄；stat 缓冲由本函数持有。
    let rc = unsafe { libc::fstat(fd, stat.as_mut_ptr()) };
    assert_eq!(rc, 0, "fstat 成功");
    let fd_stat = unsafe { stat.assume_init() };
    let image_meta = std::fs::metadata(&image).expect("路径元数据可读");
    assert_eq!(
        fd_stat.st_dev,
        image_meta.dev(),
        "描述符必须指向打开时的对象"
    );
    assert_eq!(
        fd_stat.st_ino,
        image_meta.ino(),
        "描述符必须指向打开时的对象"
    );
    let other_meta = std::fs::metadata(&other).expect("另一镜像元数据可读");
    assert_ne!(
        fd_stat.st_ino,
        other_meta.ino(),
        "不得按路径重开到另一份对象"
    );
    assert_eq!(disk.len, image_meta.len());

    // 临时根里有镜像与挂载点，必须整棵删掉；清理失败不影响本条判定，故走 best-effort 入口。
    remove_tree_best_effort(&host(), &root);
}

/// 载体契约：交给来宾的句柄要么保留 `O_DIRECT`，要么被明确报成能力缺口。
/// tmpfs 是否接受该标志随内核变化，不作为断言对象；`/dev/shm` 不是 tmpfs 时跳过。
#[cfg(target_os = "linux")]
#[test]
fn a_target_either_opens_with_direct_io_or_reports_the_gap() {
    use diskedit::platform::PlatformError;

    let directory = std::path::Path::new("/dev/shm");
    let probe = support::process::external("stat", "carrier-stat")
        .args(["-f", "-c", "%T"])
        .arg(directory)
        .output();
    let tmpfs = probe.is_ok_and(|output| {
        output.status.success() && String::from_utf8_lossy(&output.stdout).trim() == "tmpfs"
    });
    if !tmpfs {
        eprintln!("跳过：/dev/shm 不是 tmpfs");
        return;
    }
    let path = directory.join(format!("diskedit-direct-{}.img", std::process::id()));
    std::fs::write(&path, vec![0u8; 4096]).expect("镜像可写");
    let result = diskedit::platform::host().open_target_direct(&path);
    drop(std::fs::remove_file(&path));
    match result {
        Ok(handle) => {
            let fd = handle.raw_fd().expect("打开成功的载体目标必须暴露描述符");
            // SAFETY: fcntl 只读取该描述符自身的状态标志。
            let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
            assert!(flags >= 0, "读取打开标志失败");
            assert_ne!(flags & libc::O_DIRECT, 0, "O_DIRECT 未被保留");
        }
        Err(PlatformError::NotSupported(message)) => {
            assert!(message.contains("O_DIRECT"), "{message}");
        }
        Err(other) => panic!("未预期的错误类型: {other:?}"),
    }
}

/// 隐藏 worker 入口的帧边界：缺少换行的 hello 必须立即按协议错误退出，
/// 不能进入 token 校验或打开来宾磁盘；错误 token 也保证不会打开真实设备。
#[cfg(target_os = "linux")]
#[test]
fn the_worker_rejects_a_hello_without_a_trailing_newline() {
    use std::io::Write;

    let scenario = support::process::Scenario::new("carrier-worker-framing");
    let mut command = scenario.diskedit();
    command.arg("__worker");
    command.env("DISKEDIT_WORKER_TOKEN", "expected-token");
    command.env("DISKEDIT_WORKER_FROM_INIT", "1");
    command.stdin(std::process::Stdio::piped());
    command.stdout(std::process::Stdio::piped());
    command.stderr(std::process::Stdio::piped());
    let mut child = command.spawn().expect("启动 worker");
    {
        let mut stdin = child.stdin.take().expect("worker stdin");
        write!(
            stdin,
            "{{\"v\":1,\"type\":\"hello\",\"token\":\"wrong-token\",\"binary_version\":\"{}\",\
             \"disk_size\":4096,\"sector_size\":512}}",
            diskedit::version::VERSION
        )
        .expect("写无换行 hello");
    }
    let output = child.wait_with_output().expect("等待 worker");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(
        output.status.code(),
        Some(5),
        "缺少换行的帧必须按协议错误退出，stderr={stderr}"
    );
    assert!(
        stderr.contains("newline") || stderr.contains("truncated") || stderr.contains("ended"),
        "stderr 应说明帧缺少换行：{stderr}"
    );
}

/// 帧读写的超时闸门：不回帧的对端不得让宿主线程永久挂起。
#[cfg(target_os = "linux")]
mod bounded {
    use std::io::{BufReader, ErrorKind, Read, Write};
    use std::os::fd::AsRawFd;
    use std::os::unix::net::UnixStream;
    use std::time::{Duration, Instant};

    use diskedit::platform::linux::carrier::protocol;
    use diskedit_core::write::WriteRequest;

    const WAIT: Duration = Duration::from_millis(100);

    #[test]
    fn a_silent_peer_times_out_and_releases_the_channel() {
        // 对端持有写端却从不回帧：读取必须在截止时间返回，而不是永久阻塞。
        let (ours, mut theirs) = UnixStream::pair().expect("建立本地套接字对");
        ours.set_nonblocking(true).expect("本端非阻塞");
        let fd = ours.as_raw_fd();
        let mut reader = BufReader::new(ours);

        let started = Instant::now();
        let error =
            protocol::read_frame_within(&mut reader, fd, WAIT).expect_err("从不回帧的对端必须超时");
        assert!(
            error.to_string().contains("no carrier frame within"),
            "{error}"
        );
        assert!(started.elapsed() < Duration::from_secs(5), "等待必须有界");

        drop(reader);
        // 句柄随读取端一起释放：对端再读得到 EOF，而不是继续等待一个活着的连接。
        theirs
            .set_read_timeout(Some(Duration::from_secs(5)))
            .expect("设置对端读超时");
        let mut byte = [0u8; 1];
        assert_eq!(
            theirs.read(&mut byte).expect("对端可读"),
            0,
            "超时后读取端必须关闭"
        );
    }

    #[test]
    fn a_half_written_frame_still_times_out() {
        // 对端只写了半帧、永不换行：读取不能因为缓冲里有字节就无限等下去。
        let (ours, mut theirs) = UnixStream::pair().expect("建立本地套接字对");
        theirs.write_all(b"{\"v\":1,\"type\":").expect("写半帧");
        ours.set_nonblocking(true).expect("本端非阻塞");
        let fd = ours.as_raw_fd();
        let mut reader = BufReader::new(ours);

        let started = Instant::now();
        let error =
            protocol::read_frame_within(&mut reader, fd, WAIT).expect_err("半帧之后必须超时");
        assert!(
            error.to_string().contains("no carrier frame within"),
            "{error}"
        );
        assert!(started.elapsed() < Duration::from_secs(5), "等待必须有界");
    }

    #[test]
    fn a_delivered_frame_is_still_read_within_the_deadline() {
        // 超时机制不得改变成功路径：正常帧要照旧解析出来。
        let (ours, mut theirs) = UnixStream::pair().expect("建立本地套接字对");
        theirs
            .write_all(b"{\"v\":1,\"type\":\"ready\"}\n")
            .expect("写完整帧");
        ours.set_nonblocking(true).expect("本端非阻塞");
        let fd = ours.as_raw_fd();
        let mut reader = BufReader::new(ours);

        let frame = protocol::read_frame_within(&mut reader, fd, Duration::from_secs(5))
            .expect("完整帧应可读");
        assert_eq!(frame["type"], "ready");
    }

    #[test]
    fn a_peer_that_never_reads_limits_writes_to_the_deadline() {
        // 对端从不读：写满套接字缓冲后必须按截止时间失败，而不是永久阻塞。
        let (ours, _theirs) = UnixStream::pair().expect("建立本地套接字对");
        ours.set_nonblocking(true).expect("本端非阻塞");
        let fd = ours.as_raw_fd();
        let mut ours = ours;
        // 帧本身必须落在 MAX_FRAME 以内；十六进制编码后仍足以填满套接字缓冲。
        let payload = vec![0u8; 256 * 1024];
        let request = WriteRequest::new(0, payload).expect("非空写请求");
        let frame = protocol::write_disk(0, "sid", &[request]);

        let started = Instant::now();
        let error = protocol::emit_within(&mut ours, fd, &frame, WAIT)
            .expect_err("对端不读时写出必须有界失败");
        assert_eq!(error.kind(), ErrorKind::TimedOut, "{error}");
        assert!(error.to_string().contains("timed out writing"), "{error}");
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "写出等待必须有界"
        );
    }
}

/// 从分区里的 ext 超级块读块数；超级块在分区起点后 1024 字节。
fn ext_blocks(image: &Path) -> Option<u64> {
    use std::io::{Read, Seek, SeekFrom};
    let mut file = std::fs::File::open(image).ok()?;
    file.seek(SeekFrom::Start(PARTITION_START * SECTOR + 1024))
        .ok()?;
    let mut superblock = [0u8; 64];
    file.read_exact(&mut superblock).ok()?;
    if u16::from_le_bytes([superblock[56], superblock[57]]) != 0xEF53 {
        return None;
    }
    Some(u64::from(u32::from_le_bytes([
        superblock[4],
        superblock[5],
        superblock[6],
        superblock[7],
    ])))
}
