//! QEMU 启动：把目标作为 virtio-blk 交给来宾，串口承载协议帧。
//!
//! 目标以继承的文件描述符进入虚拟机（`-add-fd` + `/dev/fdset`）；宿主已持有的
//! 句柄在会话期间不再写目标。逻辑扇区尺寸只接受 512 或 4096，其他几何在启动前
//! 拒绝，避免来宾看到与宿主不同的块尺寸。

use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::time::Duration;

use crate::platform::{PlatformError, PlatformResult, execution};

use super::protocol;

/// 来宾看到的整盘设备。
pub const GUEST_DISK: &str = "/dev/vda";

/// 写出一帧的上限：管道可写即返回，只有对端长期不读才会触发。
pub const WRITE_TIMEOUT: Duration = Duration::from_secs(60);

/// 一台已启动的来宾。
pub struct Guest {
    child: Child,
    stdin: Option<std::process::ChildStdin>,
    stdout: Option<std::io::BufReader<std::process::ChildStdout>>,
}

impl Guest {
    /// 启动来宾。`fd` 是宿主已打开整盘的描述符；QEMU 经继承的副本访问同一对象，
    /// 不在来宾启动时按路径另开一份。
    pub fn start(
        kernel: &Path,
        initramfs: &Path,
        fd: i32,
        sector_size: u64,
        token: &str,
    ) -> PlatformResult<Self> {
        check_sector(sector_size)?;
        let (program, machine, console) = emulator(std::env::consts::ARCH).ok_or_else(|| {
            PlatformError::not_supported(format!(
                "no virtual machine carrier is available for architecture {}",
                std::env::consts::ARCH
            ))
        })?;
        let executable = locate(program)?;
        let (accel, cpu) = acceleration();
        let args = arguments(
            kernel,
            initramfs,
            sector_size,
            token,
            program,
            machine,
            console,
            fd,
            accel,
            cpu,
        );
        let mut command = Command::new(&executable);
        command.args(&args);
        execution::lock_environment(&mut command);
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit());
        // SAFETY: pre_exec 只做 fcntl/prctl 两个 async-signal-safe 调用。
        unsafe {
            command.pre_exec(move || {
                if libc::fcntl(fd, libc::F_SETFD, 0) == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL);
                Ok(())
            });
        }
        let mut child = command.spawn().map_err(|error| {
            PlatformError::not_supported(format!("cannot start {program}: {error}"))
        })?;
        let stdin = child.stdin.take();
        let stdout = child.stdout.take();
        // 会话用 poll 给每帧读写设截止时间；管道必须非阻塞，等待才能被截止时间打断。
        if let Err(error) = make_nonblocking(&stdin, &stdout) {
            drop(child.kill());
            drop(child.wait());
            return Err(PlatformError::io(Path::new(GUEST_DISK), error));
        }
        let stdout = stdout.map(std::io::BufReader::new);
        Ok(Self {
            child,
            stdin,
            stdout,
        })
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
            .map_err(|error| PlatformError::io(Path::new(GUEST_DISK), error))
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
        drop(self.child.kill());
        drop(self.child.wait());
    }
}

impl Drop for Guest {
    fn drop(&mut self) {
        self.terminate();
    }
}

/// 把承载协议的管道置为非阻塞；失败时调用方负责回收已启动的子进程。
fn make_nonblocking(
    stdin: &Option<ChildStdin>,
    stdout: &Option<ChildStdout>,
) -> std::io::Result<()> {
    let fds: [Option<RawFd>; 2] = [
        stdin.as_ref().map(AsRawFd::as_raw_fd),
        stdout.as_ref().map(AsRawFd::as_raw_fd),
    ];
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

/// QEMU 程序名、机器类型与控制台名。
fn emulator(arch: &str) -> Option<(&'static str, &'static str, &'static str)> {
    match arch {
        "x86_64" => Some(("qemu-system-x86_64", "q35", "ttyS0")),
        "aarch64" => Some(("qemu-system-aarch64", "virt", "ttyAMA0")),
        _ => None,
    }
}

/// 在受信目录中查找 QEMU：目录受信、非符号链接、带可执行位。
fn locate(name: &str) -> PlatformResult<PathBuf> {
    let path = std::env::var_os("PATH").unwrap_or_default();
    for directory in std::env::split_paths(&path) {
        if !execution::is_trusted_tool_dir(&directory) {
            continue;
        }
        let candidate = directory.join(name);
        let metadata = match std::fs::symlink_metadata(&candidate) {
            Ok(metadata) => metadata,
            Err(_) => continue,
        };
        let file_type = metadata.file_type();
        if file_type.is_symlink() || !file_type.is_file() {
            continue;
        }
        if metadata.permissions().mode() & 0o111 == 0 {
            continue;
        }
        return Ok(candidate);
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
        "-object".into(),
        "rng-random,filename=/dev/urandom,id=rng0".into(),
        "-device".into(),
        "virtio-rng-pci,rng=rng0".into(),
        "-kernel".into(),
        kernel.display().to_string(),
        "-initrd".into(),
        initramfs.display().to_string(),
        "-append".into(),
        format!("console={console},115200 quiet loglevel=3 diskedit.token={token}"),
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
            7,
            "tcg",
            "max",
        )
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
}
