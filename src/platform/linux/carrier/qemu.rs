//! QEMU 启动：把目标作为 virtio-blk 交给来宾，第二个串口承载协议帧。
//!
//! 目标以继承的文件描述符进入虚拟机（`-add-fd` + `/dev/fdset`）；宿主已持有的
//! 句柄在会话期间保持只读。逻辑扇区尺寸只接受 512 或 4096，其他几何在启动前
//! 拒绝，避免来宾看到与宿主不同的块尺寸。
//!
//! 内核控制台与协议各占一个串口：控制台写到 stderr 供诊断，协议独占 stdio。
//! 两路混在一根串口上时，内核的启动日志会插进帧流，把一次正常启动判成协议错误。

use std::io::{Read, Write};
use std::os::fd::{AsRawFd, RawFd};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStderr};
use std::sync::mpsc::{Receiver, channel};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crate::platform::linux::tools::ProcessLauncher;
use crate::platform::{Launched, PlatformError, PlatformResult, unix};

use super::manifest::Artifact;
use super::{direct_io_matches, fd_flags, protocol};

/// 来宾看到的整盘设备。
pub const GUEST_DISK: &str = "/dev/vda";

/// 写出一帧的上限：管道可写即返回，只有对端长期不读才会触发。
pub const WRITE_TIMEOUT: Duration = Duration::from_secs(60);
/// SIGTERM 之后等待进程组退出的有界宽限。
const KILL_GRACE: Duration = Duration::from_millis(200);
/// 进程组 SIGKILL 之后回收直接子进程的有界宽限。
const REAP_GRACE: Duration = Duration::from_millis(500);
/// 控制台单行与整段会话的保留上限。
const CONSOLE_LINE_LIMIT: usize = 4096;
const CONSOLE_TOTAL_LIMIT: usize = 1 << 20;

/// 启动前的全部核对与命令行准备；返回前尚未建立子进程。
struct Prepared {
    executable: PathBuf,
    program: &'static str,
    args: Vec<String>,
    inherited: [RawFd; 3],
    parent: libc::pid_t,
}

/// 在建立子进程之前完成扇区、描述符、制品一致性与参数构造。
///
/// 这里的任何失败都还没有启动来宾，由调用方统一归成"启动前拒绝"。
fn prepare_guest(
    kernel: &Artifact,
    initramfs: &Artifact,
    fd: i32,
    sector_size: u64,
    token: &str,
) -> PlatformResult<Prepared> {
    check_sector(sector_size)?;
    let inherited = [fd, kernel.fd(), initramfs.fd()];
    check_inherited_fds(&inherited)?;
    let fd_flags = fd_flags(fd).map_err(|error| PlatformError::io(Path::new(GUEST_DISK), error))?;
    if !direct_io_matches(fd_flags) {
        return Err(PlatformError::not_supported(
            "carrier block device fd was not opened with O_DIRECT",
        ));
    }
    kernel.ensure_unchanged()?;
    initramfs.ensure_unchanged()?;
    let (program, machine, console, serial) =
        emulator(std::env::consts::ARCH).ok_or_else(|| {
            PlatformError::not_supported(format!(
                "no virtual machine carrier is available for architecture {}",
                std::env::consts::ARCH
            ))
        })?;
    let executable = locate(program)?;
    let (accel, cpu) = acceleration();
    let kernel_path = kernel.proc_path();
    let initramfs_path = initramfs.proc_path();
    let args = arguments(
        &kernel_path,
        &initramfs_path,
        sector_size,
        token,
        program,
        machine,
        console,
        serial,
        fd,
        accel,
        cpu,
    );
    Ok(Prepared {
        executable,
        program,
        args,
        inherited,
        parent: std::process::id() as libc::pid_t,
    })
}

/// 一台已启动的来宾。
pub struct Guest {
    child: Child,
    terminated: bool,
    stdin: Option<std::process::ChildStdin>,
    stdout: Option<std::io::BufReader<std::process::ChildStdout>>,
    console: Option<(JoinHandle<()>, Receiver<()>)>,
}

impl Guest {
    /// 启动来宾。`fd` 必须以 `O_RDWR|O_DIRECT` 打开；QEMU 经继承的副本访问同一对象，
    /// 不在来宾启动时按路径另开一份。内核与 initramfs 同样以已校验的打开对象交给
    /// QEMU，不按 bundle 路径二次打开。
    ///
    /// 返回 [`Launched::Unstarted`] 只表示 QEMU 子进程未建立（准备核对失败或 spawn
    /// 失败）；spawn 之后管道非阻塞设置失败返回 `Launched::Started(Err(..))`，
    /// 已建立的子进程在返回前终止并回收。
    pub fn start(
        kernel: &Artifact,
        initramfs: &Artifact,
        fd: i32,
        sector_size: u64,
        token: &str,
    ) -> Launched<PlatformResult<Self>> {
        let Prepared {
            executable,
            program,
            args,
            inherited,
            parent,
        } = match prepare_guest(kernel, initramfs, fd, sector_size, token) {
            Ok(prepared) => prepared,
            Err(error) => return Launched::Unstarted(error),
        };
        let child = match ProcessLauncher::spawn_guest(&executable, &args, move || {
            // SAFETY: pre_exec 只做 setpgid/fcntl/prctl/getppid/_exit 这些
            // async-signal-safe 调用；启动由平台层唯一启动器完成。
            unsafe {
                // 直接派生的 QEMU 成为新进程组首，PGID 等于其 PID；终止时只向
                // 这个组发信号。自行 setsid 脱离组的后代不在这层覆盖范围内。
                if libc::setpgid(0, 0) == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                for inherited_fd in inherited {
                    if libc::fcntl(inherited_fd, libc::F_SETFD, 0) == -1 {
                        return Err(std::io::Error::last_os_error());
                    }
                }
                libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL);
                // 父进程可能在 fork 之后、prctl 之前退出；此时 PDEATHSIG 不会补发。
                if libc::getppid() != parent {
                    libc::_exit(127);
                }
                Ok(())
            }
        }) {
            Ok(child) => child,
            Err(error) => {
                return Launched::Unstarted(PlatformError::not_supported(format!(
                    "cannot start {program}: {error}"
                )));
            }
        };
        let mut guest = Self::from_spawned(child);
        // 会话用 poll 给每帧读写设截止时间；管道必须非阻塞，等待才能被截止时间打断。
        if let Err(error) = make_nonblocking(
            guest.stdin.as_ref().map(AsRawFd::as_raw_fd),
            guest
                .stdout
                .as_ref()
                .map(|reader| reader.get_ref().as_raw_fd()),
        ) {
            guest.terminate();
            return Launched::Started(Err(PlatformError::io(Path::new(protocol::CHANNEL), error)));
        }
        Launched::Started(Ok(guest))
    }

    /// 接管已经 spawn 成功的子进程及其三路管道；调用方负责后续非阻塞与握手检查。
    pub(in crate::platform::linux::carrier) fn from_spawned(mut child: Child) -> Self {
        let stdin = child.stdin.take();
        let stdout = child.stdout.take().map(std::io::BufReader::new);
        let console = child.stderr.take().map(spawn_console_sanitizer);
        Self {
            child,
            terminated: false,
            stdin,
            stdout,
            console,
        }
    }

    pub fn write(&mut self, frame: &serde_json::Value) -> PlatformResult<()> {
        self.write_within(frame, WRITE_TIMEOUT)
    }

    pub fn write_within(
        &mut self,
        frame: &serde_json::Value,
        timeout: Duration,
    ) -> PlatformResult<()> {
        let stdin = self
            .stdin
            .as_mut()
            .ok_or_else(|| PlatformError::parse("the guest has no protocol input"))?;
        let fd = stdin.as_raw_fd();
        protocol::emit_within(stdin, fd, frame, timeout)
            .map_err(|error| PlatformError::io(Path::new(protocol::CHANNEL), error))
    }

    pub fn read_within(&mut self, timeout: Duration) -> PlatformResult<serde_json::Value> {
        let stdout = self
            .stdout
            .as_mut()
            .ok_or_else(|| PlatformError::parse("the guest has no protocol output"))?;
        let fd = stdout.get_ref().as_raw_fd();
        protocol::read_frame_within(stdout, fd, timeout)
    }

    pub fn terminate(&mut self) {
        if self.terminated {
            return;
        }
        let pid = self.child.id() as libc::pid_t;
        kill_process_group(&mut self.child);
        self.wait_bounded(REAP_GRACE);
        wait_group_gone(pid, REAP_GRACE);
        self.terminated = true;
        if let Some((handle, done)) = self.console.take() {
            match done.recv_timeout(REAP_GRACE) {
                Ok(()) | Err(_) => {}
            }
            drop(handle);
        }
    }

    /// 有界回收直接子进程：SIGKILL 之后也不无限等待，避免宿主卡死。
    fn wait_bounded(&mut self, grace: Duration) -> bool {
        reap_bounded(&mut self.child, grace)
    }
}

fn reap_bounded(child: &mut Child, grace: Duration) -> bool {
    let started = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(_)) => return true,
            Ok(None) => {}
            Err(_) => return false,
        }
        if started.elapsed() >= grace {
            return false;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// 子进程在 `exec` 前已把自己置为组首；先发 SIGTERM，宽限后仍存活则向组发
/// SIGKILL，并仍对直接子进程执行 kill 兜底。直接子进程退出不等于组已清空：
/// 忽略 SIGTERM 的后代仍留在同组，宽限结束必须向整个组补发 SIGKILL。
fn kill_process_group(child: &mut Child) {
    let pid = child.id() as libc::pid_t;
    // SAFETY: pid 来自本次成功 spawn 的直接子进程；0 与负数均未传入。
    unsafe { libc::kill(-pid, libc::SIGTERM) };
    let started = Instant::now();
    while started.elapsed() < KILL_GRACE {
        // 回收直接子进程，但继续等待整个进程组消失。
        if let Ok(Some(_)) = child.try_wait()
            && group_is_gone(pid)
        {
            break;
        }
        if group_is_gone(pid) {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    // SAFETY: pid 来自本次成功 spawn 的直接子进程；负 PID 只命中该进程组。
    unsafe { libc::kill(-pid, libc::SIGKILL) };
    drop(child.kill());
}

fn group_is_gone(pid: libc::pid_t) -> bool {
    // SAFETY: 信号 0 只探测进程组是否存在。
    unsafe { libc::kill(-pid, 0) != 0 }
}

/// SIGKILL 之后有界等待进程组从内核消失；直接子进程由调用方另行回收。
fn wait_group_gone(pid: libc::pid_t, grace: Duration) {
    let started = Instant::now();
    while started.elapsed() < grace {
        if group_is_gone(pid) {
            return;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// 继承给 QEMU 的描述符必须高于 stdio（0/1/2），且互不重复：目标、
/// 内核与 initramfs 不能被误当成协议管道或终端描述符。
fn check_inherited_fds(fds: &[RawFd]) -> PlatformResult<()> {
    for (index, fd) in fds.iter().enumerate() {
        if *fd <= 2 {
            return Err(PlatformError::not_supported(format!(
                "cannot hand descriptor {fd} to the VM carrier: it may alias a standard \
                 stream or protocol pipe"
            )));
        }
        if fds[..index].contains(fd) {
            return Err(PlatformError::not_applicable(format!(
                "the VM carrier received the same descriptor {fd} twice"
            )));
        }
    }
    Ok(())
}

/// QEMU 的 stderr（含来宾控制台）经管道交给宿主净化线程：按行加固定前缀并转义
/// 控制字符，来宾输出不能伪造宿主日志行或注入终端控制序列；保留量有上限。
fn spawn_console_sanitizer(mut stderr: ChildStderr) -> (JoinHandle<()>, Receiver<()>) {
    let (done, finished) = channel();
    let handle = std::thread::spawn(move || {
        let mut line = String::new();
        let mut emitted = 0usize;
        let mut buffer = [0u8; 4096];
        let flush = |line: &mut String, emitted: &mut usize| {
            if line.is_empty() {
                return;
            }
            let text = format!("[qemu console] {}\n", protocol::sanitize_for_log(line));
            line.clear();
            if *emitted >= CONSOLE_TOTAL_LIMIT {
                return;
            }
            let room = CONSOLE_TOTAL_LIMIT - *emitted;
            let bytes = text.as_bytes();
            let keep = room.min(bytes.len());
            let mut terminal = std::io::stderr().lock();
            drop(terminal.write_all(&bytes[..keep]));
            drop(terminal.flush());
            *emitted += keep;
        };
        loop {
            match stderr.read(&mut buffer) {
                Ok(0) => break,
                Ok(read) => {
                    for ch in String::from_utf8_lossy(&buffer[..read]).chars() {
                        if ch == '\n' {
                            flush(&mut line, &mut emitted);
                        } else if ch == '\r' {
                            continue;
                        } else if line.len() < CONSOLE_LINE_LIMIT {
                            line.push(ch);
                        }
                    }
                }
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
        flush(&mut line, &mut emitted);
        match done.send(()) {
            Ok(()) | Err(_) => {}
        }
    });
    (handle, finished)
}

impl Drop for Guest {
    fn drop(&mut self) {
        self.terminate();
    }
}

/// 把承载协议的管道置为非阻塞；失败时调用方负责回收已启动的子进程。
fn make_nonblocking(stdin: Option<RawFd>, stdout: Option<RawFd>) -> std::io::Result<()> {
    let fds: [Option<RawFd>; 2] = [stdin, stdout];
    for fd in fds.into_iter().flatten() {
        // SAFETY: fcntl 只读写该描述符自身的状态标志。
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
        if flags == -1 {
            return Err(std::io::Error::last_os_error());
        }
        if unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } == -1 {
            return Err(std::io::Error::last_os_error());
        }
    }
    Ok(())
}

/// QEMU 程序名、机器类型、内核控制台与协议串口。
fn emulator(arch: &str) -> Option<(&'static str, &'static str, &'static str, &'static str)> {
    match arch {
        "x86_64" => Some(("qemu-system-x86_64", "q35", "ttyS0", "ttyS1")),
        "aarch64" => Some(("qemu-system-aarch64", "virt", "ttyAMA0", "ttyAMA1")),
        _ => None,
    }
}

/// 在受信目录中查找 QEMU：目录受信、落点是真实可执行文件（符号链接解析后核对）。
fn locate(name: &str) -> PlatformResult<PathBuf> {
    let path = std::env::var_os("PATH").unwrap_or_default();
    for directory in std::env::split_paths(&path) {
        if !unix::process::is_trusted_tool_dir(&directory) {
            continue;
        }
        if let Some(executable) =
            crate::platform::linux::tools::trusted_executable(&directory.join(name))
        {
            return Ok(executable);
        }
    }
    Err(PlatformError::not_supported(format!(
        "cannot find {name} in PATH; install QEMU or point DISKEDIT_VM_BUNDLE at a usable carrier"
    )))
}

/// 有 `/dev/kvm` 就用硬件加速，否则退回纯软件模拟。
fn acceleration() -> (&'static str, &'static str) {
    if Path::new("/dev/kvm").exists() {
        ("kvm", "host")
    } else {
        ("tcg", "max")
    }
}

/// 只接受 512 或 4096 字节逻辑扇区。
fn check_sector(sector: u64) -> PlatformResult<()> {
    if sector == 512 || sector == 4096 {
        Ok(())
    } else {
        Err(PlatformError::not_supported(format!(
            "target logical sector size {sector} is not supported by the virtual machine carrier; \
             only 512 or 4096 is accepted"
        )))
    }
}

// 命令行参数按入口顺序一一列出；拆成结构体只会把同一组参数再抄一遍。
#[allow(clippy::too_many_arguments)]
fn arguments(
    kernel: &Path,
    initramfs: &Path,
    sector: u64,
    token: &str,
    program: &str,
    machine: &str,
    console: &str,
    protocol: &str,
    fd: i32,
    accel: &str,
    cpu: &str,
) -> Vec<String> {
    let mut args: Vec<String> = vec![
        "-nodefaults".into(),
        "-no-user-config".into(),
        "-m".into(),
        "1024".into(),
        "-smp".into(),
        "1".into(),
        "-display".into(),
        "none".into(),
        "-monitor".into(),
        "none".into(),
        // 串口 0 只承接内核控制台，写到 stderr 供诊断；串口 1 只承接协议，走 stdio。
        "-chardev".into(),
        "file,id=console,path=/dev/stderr".into(),
        "-serial".into(),
        "chardev:console".into(),
        "-serial".into(),
        "stdio".into(),
        "-no-reboot".into(),
        "-add-fd".into(),
        format!("fd={fd},set=1"),
        "-blockdev".into(),
        "driver=file,filename=/dev/fdset/1,node-name=target-file,cache.direct=on,aio=threads"
            .into(),
        "-blockdev".into(),
        "driver=raw,file=target-file,node-name=target".into(),
        "-device".into(),
        format!(
            "virtio-blk-pci,drive=target,logical_block_size={sector},physical_block_size={sector}"
        ),
        "-kernel".into(),
        kernel.display().to_string(),
        "-initrd".into(),
        initramfs.display().to_string(),
        "-append".into(),
        format!(
            "console={console},115200 quiet loglevel=3 diskedit.protocol=/dev/{protocol} diskedit.token={token}"
        ),
        "-machine".into(),
        format!("{machine},accel={accel}"),
        "-cpu".into(),
        cpu.into(),
    ];
    if program == "qemu-system-x86_64" {
        args.push("-device".into());
        args.push("isa-debug-exit,iobase=0xf4,iosize=0x04".into());
    }
    args
}

#[cfg(test)]
mod tests {
    use std::os::unix::process::CommandExt;
    use std::process::{Command, Stdio};

    use super::*;

    fn args(sector: u64) -> Vec<String> {
        arguments(
            Path::new("/bundle/kernel"),
            Path::new("/bundle/initramfs"),
            sector,
            "token",
            "qemu-system-x86_64",
            "q35",
            "ttyS0",
            "ttyS1",
            7,
            "tcg",
            "max",
        )
    }

    /// 内核控制台和协议各占一个串口；控制台的启动日志不能进入承载帧的 stdio。
    #[test]
    fn the_kernel_console_and_the_protocol_use_separate_serials() {
        let args = args(512);
        let serials: Vec<&str> = args
            .windows(2)
            .filter(|pair| pair[0] == "-serial")
            .map(|pair| pair[1].as_str())
            .collect();
        assert_eq!(
            serials,
            ["chardev:console", "stdio"],
            "串口 0 必须是控制台、串口 1 必须是协议：{args:?}"
        );
        let chardev = args
            .windows(2)
            .find(|pair| pair[0] == "-chardev")
            .map(|pair| pair[1].as_str())
            .expect("控制台 chardev 参数");
        assert_eq!(chardev, "file,id=console,path=/dev/stderr");
        let append = args
            .windows(2)
            .find(|pair| pair[0] == "-append")
            .map(|pair| pair[1].as_str())
            .expect("内核命令行");
        assert!(append.contains("console=ttyS0,"), "{append}");
        assert!(append.contains("diskedit.protocol=/dev/ttyS1"), "{append}");
    }

    #[test]
    fn the_target_is_attached_as_virtio_blk_with_the_declared_sector() {
        let text = args(4096).join(" ");
        assert!(text.contains("-add-fd fd=7,set=1"), "{text}");
        assert!(text.contains("cache.direct=on"), "{text}");
        assert!(
            text.contains("logical_block_size=4096,physical_block_size=4096"),
            "{text}"
        );
        assert!(text.contains("-machine q35,accel=tcg"), "{text}");
        assert!(text.contains("diskedit.token=token"), "{text}");
        // 来宾的 init 没有模块加载能力，而且 worker 不需要熵设备；传入就是一台死设备。
        assert!(
            !text.contains("virtio-rng") && !text.contains("rng-random"),
            "{text}"
        );
    }

    #[test]
    fn direct_cache_declaration_matches_fd_open_flags() {
        assert!(direct_io_matches(libc::O_RDWR | libc::O_DIRECT));
        assert!(!direct_io_matches(libc::O_RDONLY | libc::O_DIRECT));
        assert!(!direct_io_matches(libc::O_RDWR));
        let blockdev = args(512)
            .into_iter()
            .find(|argument| argument.starts_with("driver=file,"))
            .expect("file blockdev argument");
        assert!(blockdev.contains("cache.direct=on"), "{blockdev}");
    }

    #[test]
    fn an_unsupported_sector_size_is_refused_before_launch() {
        assert!(check_sector(1024).is_err());
        assert!(check_sector(512).is_ok());
        assert!(check_sector(4096).is_ok());
    }

    #[test]
    fn an_unknown_architecture_has_no_emulator() {
        assert!(emulator("riscv64").is_none());
    }

    #[test]
    fn inherited_descriptors_must_not_alias_stdio_or_repeat() {
        assert!(check_inherited_fds(&[3, 4, 5]).is_ok());
        for bad in [[0, 4, 5], [3, 1, 5], [3, 4, 2]] {
            let error = check_inherited_fds(&bad).expect_err("stdio 描述符不得交给 QEMU");
            assert!(error.to_string().contains("descriptor"), "{error}");
        }
        assert!(check_inherited_fds(&[3, 4, 3]).is_err());
    }

    #[test]
    fn a_descendant_that_ignores_sigterm_is_killed_after_the_direct_child_exits() {
        use std::os::unix::fs::PermissionsExt;

        let root = std::env::temp_dir().join(format!(
            "diskedit-qemu-term-ignoring-{}",
            std::process::id()
        ));
        drop(std::fs::remove_dir_all(&root));
        std::fs::create_dir_all(&root).expect("临时目录可建");
        let pidfile = root.join("descendant.pid");
        let script = root.join("fake-qemu");
        std::fs::write(
            &script,
            "#!/usr/bin/env sh\ntrap 'exit 0' TERM\nsh -c 'trap \"\" TERM; while :; do sleep 1; done' &\necho $! > \"$1\"\nwait\n",
        )
        .expect("写脚本");
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))
            .expect("赋予执行位");
        let mut child = Command::new(&script)
            .arg(&pidfile)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .process_group(0)
            .spawn()
            .expect("启动脚本");
        let started = Instant::now();
        while !pidfile.is_file() && started.elapsed() < Duration::from_secs(2) {
            std::thread::sleep(Duration::from_millis(10));
        }
        let pid: libc::pid_t = std::fs::read_to_string(&pidfile)
            .expect("后代 pid 应已写出")
            .trim()
            .parse()
            .expect("后代 pid 可解析");
        kill_process_group(&mut child);
        reap_bounded(&mut child, REAP_GRACE);
        let gone = Instant::now();
        loop {
            // SAFETY: 信号 0 只探测该后代是否仍存活。
            if unsafe { libc::kill(pid, 0) } != 0 {
                break;
            }
            if gone.elapsed() >= Duration::from_secs(1) {
                // SAFETY: 清理失败用例遗留的测试后代。
                unsafe { libc::kill(pid, libc::SIGKILL) };
                panic!("忽略 SIGTERM 的后代进程 {pid} 仍存活，进程组未清理");
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        std::fs::remove_dir_all(&root).expect("清理临时目录");
    }
    #[test]
    fn terminating_a_process_group_is_bounded_and_kills_descendants() {
        use std::os::unix::fs::PermissionsExt;

        let root =
            std::env::temp_dir().join(format!("diskedit-qemu-cleanup-{}", std::process::id()));
        drop(std::fs::remove_dir_all(&root));
        std::fs::create_dir_all(&root).expect("临时目录可建");
        let pidfile = root.join("descendant.pid");
        let script = root.join("fake-qemu");
        std::fs::write(
            &script,
            "#!/usr/bin/env sh\nsleep 30 &\necho $! > \"$1\"\nsleep 30\n",
        )
        .expect("写脚本");
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))
            .expect("赋予执行位");
        let mut child = Command::new(&script)
            .arg(&pidfile)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .process_group(0)
            .spawn()
            .expect("启动脚本");
        let started = Instant::now();
        while !pidfile.is_file() && started.elapsed() < Duration::from_secs(2) {
            std::thread::sleep(Duration::from_millis(10));
        }
        let pid: libc::pid_t = std::fs::read_to_string(&pidfile)
            .expect("后代 pid 应已写出")
            .trim()
            .parse()
            .expect("后代 pid 可解析");
        kill_process_group(&mut child);
        reap_bounded(&mut child, REAP_GRACE);
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "回收必须在有界时间内返回：{:?}",
            started.elapsed()
        );
        let gone = Instant::now();
        loop {
            // SAFETY: 信号 0 只探测该后代是否仍存活。
            if unsafe { libc::kill(pid, 0) } != 0 {
                break;
            }
            if gone.elapsed() >= Duration::from_millis(500) {
                panic!("后代进程 {pid} 仍存活，进程组未清理");
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        std::fs::remove_dir_all(&root).expect("清理临时目录");
    }
    #[test]
    fn writing_to_a_guest_that_stops_reading_times_out_within_the_given_deadline() {
        let mut child = Command::new("sleep")
            .arg("5")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .process_group(0)
            .spawn()
            .expect("启动不读 stdin 的测试子进程");
        let stdin = child.stdin.take();
        make_nonblocking(stdin.as_ref().map(AsRawFd::as_raw_fd), None).expect("管道应可置非阻塞");
        let mut guest = Guest {
            child,
            terminated: false,
            stdin,
            stdout: None,
            console: None,
        };
        let frame = serde_json::json!({
            "v": 1,
            "type": "hello",
            "pad": "x".repeat(protocol::MAX_FRAME - 512),
        });
        let error = guest
            .write_within(&frame, Duration::from_millis(50))
            .expect_err("对端不读 stdin 时写入必须有界超时");
        assert!(error.to_string().contains("timed out"), "{error}");
        guest.terminate();
    }
}
