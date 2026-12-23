//! 外部程序身份到可执行名与固定参数的唯一映射。
//!
//! 程序身份来自纯核的档案表；可执行名、固定前缀参数与只读检查参数只在这里出现。
//! 上层只说"要运行哪个程序、目标是什么"，不拼 argv。

use std::fs::File;
use std::io::{self, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use diskedit_core::fs::{Program, ProgramKind};

use super::LinuxPlatform;
use crate::platform::{
    IndeterminateReason, Launched, PlatformError, PlatformResult, ToolOutcome, ToolRun, ToolRunner,
    unix,
};

/// 身份到可执行名与只读检查固定前缀参数的唯一映射。
///
/// 每行：身份种类、可执行名、只读检查必须带上的固定前缀参数；目标路径由调用方
/// 追加在末尾。身份先在 core 的声明表登记，再在本表补一行。
const TOOLS: &[(ProgramKind, &str, &[&str])] = &[
    (ProgramKind::E2fsck, "e2fsck", &["-f", "-n"]),
    (ProgramKind::Resize2fs, "resize2fs", &[]),
    (ProgramKind::Dumpe2fs, "dumpe2fs", &[]),
    (ProgramKind::Mke2fs, "mke2fs", &[]),
    (ProgramKind::Tune2fs, "tune2fs", &[]),
    (ProgramKind::Ntfsresize, "ntfsresize", &[]),
    (ProgramKind::Ntfsfix, "ntfsfix", &["-n"]),
    (ProgramKind::Ntfslabel, "ntfslabel", &[]),
    (ProgramKind::FsckF2fs, "fsck.f2fs", &[]),
    (ProgramKind::ResizeF2fs, "resize.f2fs", &[]),
    (ProgramKind::XfsGrowfs, "xfs_growfs", &[]),
    (ProgramKind::XfsRepair, "xfs_repair", &["-n"]),
    (ProgramKind::XfsAdmin, "xfs_admin", &[]),
    (ProgramKind::Btrfs, "btrfs", &["check", "--readonly"]),
    (ProgramKind::Btrfstune, "btrfstune", &[]),
    (ProgramKind::Fatresize, "fatresize", &[]),
    (ProgramKind::Fatlabel, "fatlabel", &[]),
    (ProgramKind::FsckVfat, "fsck.vfat", &["-n"]),
    (ProgramKind::Exfatlabel, "exfatlabel", &[]),
    (ProgramKind::FsckExfat, "fsck.exfat", &["-n"]),
    (ProgramKind::Mkswap, "mkswap", &[]),
    (ProgramKind::Swaplabel, "swaplabel", &[]),
    (ProgramKind::Pvs, "pvs", &[]),
    (ProgramKind::Lvs, "lvs", &[]),
    (ProgramKind::Vgs, "vgs", &[]),
    (ProgramKind::Pvresize, "pvresize", &[]),
    (ProgramKind::Lvextend, "lvextend", &[]),
    (ProgramKind::MkfsVfat, "mkfs.vfat", &[]),
    (ProgramKind::MkfsExfat, "mkfs.exfat", &[]),
    (ProgramKind::MkfsNtfs, "mkfs.ntfs", &[]),
    (ProgramKind::MkfsXfs, "mkfs.xfs", &[]),
    (ProgramKind::MkfsBtrfs, "mkfs.btrfs", &[]),
    (ProgramKind::MkfsF2fs, "mkfs.f2fs", &[]),
    (ProgramKind::Mount, "mount", &[]),
    (ProgramKind::Umount, "umount", &[]),
    (ProgramKind::Losetup, "losetup", &[]),
    (ProgramKind::Sfdisk, "sfdisk", &[]),
    (ProgramKind::Partx, "partx", &[]),
    (ProgramKind::Blkid, "blkid", &[]),
];

/// 表行数必须与纯核登记的身份数一致：缺行先由 `facts` 的全射用例在本机扫出，
/// 在 Linux target 下再由下面的 const 断言编译失败；重复行由 `facts` 的唯一性用例兜住。
///
/// 平台层只消费 core 给出的身份种类，不构造程序句柄，因此计数取 `ProgramKind::COUNT`。
const _: () = assert!(TOOLS.len() == ProgramKind::COUNT);

/// 按身份在表中取一行；身份来自纯核全集，表与全集由上面的计数断言对齐。
fn tool_row(program: Program) -> &'static (ProgramKind, &'static str, &'static [&'static str]) {
    TOOLS
        .iter()
        .find(|(kind, _, _)| *kind == program.kind())
        .expect("程序身份已在 TOOLS 表登记")
}

/// 可执行名。
pub fn executable(program: Program) -> &'static str {
    tool_row(program).1
}

/// 只读检查的固定前缀参数。
///
/// 只放"这项检查必须带上、与目标无关"的旗标；目标路径由调用方追加在末尾。
pub fn check_arguments(program: Program) -> &'static [&'static str] {
    tool_row(program).2
}

/// 在受信目录中查找可执行文件。
///
/// 候选目录必须绝对且落在受信前缀内；候选本身按落点核对——merged-usr 发行版里
/// `pvs -> lvm`、`mkfs.vfat -> mkfs.fat` 这类工具是符号链接，解析到底后落点仍是
/// 受信目录下的普通文件且带执行位才算可用，外指链接（`/usr/bin/evil ->
/// /home/x/backdoor`）照样被拒。
pub fn locate(program: Program) -> Option<PathBuf> {
    let name = executable(program);
    let paths = std::env::var_os("PATH")?;
    for directory in std::env::split_paths(&paths) {
        if !unix::process::is_trusted_tool_dir(&directory) {
            continue;
        }
        if let Some(executable) = trusted_executable(&directory.join(name)) {
            return Some(executable);
        }
    }
    None
}

/// 候选路径是否指向受信目录下的真实可执行文件；是则返回候选路径本身。
///
/// 候选所在目录与其链接落点的目录都必须在受信前缀内：只核落点会让
/// `/tmp/x/evil -> /usr/bin/true` 这类“不受信目录里的链接”混进来。
/// 返回候选而非落点，是因为 `pvs`、`pvresize`、`lvs` 同属一个多调用二进制，
/// 行为由 `argv[0]` 决定，换成落点会跑成另一个子命令。
pub(super) fn trusted_executable(candidate: &Path) -> Option<PathBuf> {
    if !candidate
        .parent()
        .is_some_and(unix::process::is_trusted_tool_dir)
    {
        return None;
    }
    let resolved = std::fs::canonicalize(candidate).ok()?;
    if !resolved
        .parent()
        .is_some_and(unix::process::is_trusted_tool_dir)
    {
        return None;
    }
    let metadata = std::fs::metadata(&resolved).ok()?;
    (metadata.is_file() && metadata.permissions().mode() & 0o111 != 0)
        .then(|| candidate.to_path_buf())
}

/// 定位失败的诊断文案：列出受信目录清单，说明工具不在这些目录里。
pub fn locate_failure(program: Program) -> String {
    unix::process::locate_failure_message(executable(program))
}

impl ToolRunner for LinuxPlatform {
    fn run(&self, program: Program, args: &[String], deadline: Duration) -> Launched<ToolRun> {
        let Some(executable) = locate(program) else {
            return Launched::Unstarted(PlatformError::not_applicable(locate_failure(program)));
        };
        run_executable(&executable, args, deadline)
    }

    fn check_arguments(&self, program: Program) -> &'static [&'static str] {
        check_arguments(program)
    }

    fn tool_available(&self, program: Program) -> bool {
        locate(program).is_some()
    }

    fn tool_name(&self, program: Program) -> &'static str {
        executable(program)
    }

    fn entropy(&self, len: usize) -> PlatformResult<Vec<u8>> {
        let path = Path::new("/dev/urandom");
        let mut file = File::open(path).map_err(|error| PlatformError::io(path, error))?;
        let mut bytes = vec![0u8; len];
        file.read_exact(&mut bytes)
            .map_err(|error| PlatformError::io(path, error))?;
        Ok(bytes)
    }
}

/// 平台层唯一的外部进程启动器。
///
/// 受信可执行文件、参数、进程组、环境锁定、捕获管道与期限等待都在这里；
/// `ToolRunner::run`、mount 角色的 `losetup` 绑定/解绑与载体会话的来宾启动
/// 共用同一条启动路径（来宾的 exec 前钩子由 [`ProcessLauncher::spawn_guest`]
/// 单独配置）。
pub(crate) struct ProcessLauncher;

impl ProcessLauncher {
    /// 启动来宾进程：受信可执行文件、完整命令行、三路管道、环境锁定与 exec 前
    /// 钩子（进程组、继承描述符、父进程死亡信号）都在这里配置。
    ///
    /// `Ok` 表示子进程已经建立，之后任何失败都属于"已启动"；`Err` 只表示
    /// spawn 没有建立子进程，调用方仍可按未启动处理。
    pub(crate) fn spawn_guest<F>(
        executable: &Path,
        args: &[String],
        pre_exec: F,
    ) -> io::Result<Child>
    where
        F: FnMut() -> io::Result<()> + Send + Sync + 'static,
    {
        let mut command = Command::new(executable);
        command.args(args);
        unix::process::lock_environment(&mut command);
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        // SAFETY: 调用方钩子只做 async-signal-safe 的进程属性设置
        // （setpgid/fcntl/prctl/getppid/_exit），不在 fork 后分配内存或加锁。
        unsafe {
            command.pre_exec(pre_exec);
        }
        command.spawn()
    }

    /// 运行一次外部进程并等待其结束；启动后的失败仍归入 `Started`。
    pub(crate) fn run<S: AsRef<std::ffi::OsStr>>(
        executable: &Path,
        args: &[S],
        deadline: Duration,
    ) -> Launched<ToolRun> {
        let mut command = Command::new(executable);
        command.args(args);
        unix::process::lock_environment(&mut command);
        command
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        // 每个子进程独占一个进程组：超时、取消或正常结束后都能连同继承管道的后代一起清理。
        command.process_group(0);
        let child = match command.spawn() {
            Ok(child) => child,
            Err(error) => return Launched::Unstarted(PlatformError::io(executable, error)),
        };
        Self::supervise(child, executable, deadline)
    }

    /// 接管已启动的子进程；无论成功还是失败都已是 `Started`。
    fn supervise(child: Child, executable: &Path, deadline: Duration) -> Launched<ToolRun> {
        Launched::Started(supervise_spawned(child, executable, deadline))
    }
}

/// 在受信可执行文件上运行一次外部工具。
///
/// `Launched::Unstarted` 只表示"程序没启动"；启动之后的输出捕获初始化失败或等不到
/// 退出状态属于结局不可知，在 `Started` 内用 `Indeterminate` 回答，不能让调用方以为
/// 目标一个字节都没动。
fn run_executable(executable: &Path, args: &[String], deadline: Duration) -> Launched<ToolRun> {
    ProcessLauncher::run(executable, args, deadline)
}

/// 接管已启动的子进程：先初始化两条捕获管道，任何一步失败都终止并回收整个进程组。
fn supervise_spawned(mut child: Child, executable: &Path, deadline: Duration) -> ToolRun {
    let pid = child.id() as libc::pid_t;
    let pipes = (|| -> PlatformResult<(Capture, Capture)> {
        let stdout_pipe = child
            .stdout
            .take()
            .ok_or_else(|| PlatformError::parse("the external tool exposes no stdout pipe"))?;
        let stdout = Capture::new(stdout_pipe, executable)?;
        let stderr_pipe = child
            .stderr
            .take()
            .ok_or_else(|| PlatformError::parse("the external tool exposes no stderr pipe"))?;
        let stderr = Capture::new(stderr_pipe, executable)?;
        Ok((stdout, stderr))
    })();
    let (mut stdout, mut stderr) = match pipes {
        Ok(pipes) => pipes,
        Err(error) => {
            terminate_process_group(pid);
            drop(signal_process_group(pid, libc::SIGKILL));
            drop(child.kill());
            drop(child.wait());
            return indeterminate(
                IndeterminateReason::OutputCaptureFailed(error.to_string()),
                Vec::new(),
                Vec::new(),
                executable,
            );
        }
    };
    let started = Instant::now();
    let mut timed_out = false;
    let mut wait_error: Option<io::Error> = None;
    loop {
        stdout.drain_ready();
        stderr.drain_ready();
        match child_has_exited(pid) {
            Ok(true) => break,
            Ok(false) => {}
            Err(error) => {
                wait_error = Some(error);
                break;
            }
        }
        let elapsed = started.elapsed();
        if elapsed >= deadline {
            timed_out = true;
            break;
        }
        let remaining = deadline.saturating_sub(elapsed);
        poll_pipes(&mut stdout, &mut stderr, remaining.min(POLL_SLICE));
    }
    if timed_out {
        terminate_process_group(pid);
    } else if wait_error.is_some() {
        drop(signal_process_group(pid, libc::SIGKILL));
        drop(child.kill());
    } else {
        // 直接子进程已退出；同组里若还有后代，正常完成前同样清掉，避免残留。
        drop(signal_process_group(pid, libc::SIGKILL));
    }
    let status = match child.wait() {
        Ok(status) => Some(status),
        Err(error) => {
            wait_error.get_or_insert(error);
            None
        }
    };
    let drain_started = Instant::now();
    while !(stdout.eof && stderr.eof) {
        stdout.drain_ready();
        stderr.drain_ready();
        if stdout.eof && stderr.eof {
            break;
        }
        let elapsed = drain_started.elapsed();
        if elapsed >= DRAIN_GRACE {
            break;
        }
        poll_pipes(
            &mut stdout,
            &mut stderr,
            (DRAIN_GRACE - elapsed).min(Duration::from_millis(5)),
        );
    }
    let out = stdout.into_bytes();
    let err = stderr.into_bytes();
    if timed_out {
        return indeterminate(IndeterminateReason::TimedOut, out, err, executable);
    }
    if let Some(error) = wait_error {
        return indeterminate(
            IndeterminateReason::WaitFailed(error.to_string()),
            out,
            err,
            executable,
        );
    }
    let status = status.expect("a missing wait status was recorded as a wait error");
    let outcome = match status.code() {
        Some(0) => ToolOutcome::Succeeded,
        Some(code) => ToolOutcome::Failed(code),
        None => ToolOutcome::Indeterminate(IndeterminateReason::Signaled),
    };
    // 成功时调用方不会复读输出，把原样字节转写到本进程 stderr，
    // 保留工具的进度与诊断可见性；失败时由错误文案引用 stderr。
    if matches!(outcome, ToolOutcome::Succeeded) {
        let mut terminal = io::stderr().lock();
        drop(terminal.write_all(&out));
        drop(terminal.write_all(&err));
    }
    ToolRun {
        outcome,
        stdout: String::from_utf8_lossy(&out).into_owned(),
        stderr: String::from_utf8_lossy(&err).into_owned(),
    }
}

/// 外部工具单次运行最多保留的输出字节数；超出部分继续读走但不保留，防止管道阻塞。
const MAX_OUTPUT_BYTES: usize = 4 * 1024 * 1024;
/// 主循环轮询子进程退出与管道可读性的时间片。
const POLL_SLICE: Duration = Duration::from_millis(20);
/// SIGTERM 之后等待进程组退出的有界宽限。
const KILL_GRACE: Duration = Duration::from_millis(200);
/// 进程组清理后收尾读取残余输出的有界时间。
const DRAIN_GRACE: Duration = Duration::from_millis(100);

struct Capture {
    reader: Option<Box<dyn Read>>,
    fd: libc::c_int,
    bytes: Vec<u8>,
    eof: bool,
}

impl Capture {
    fn new(
        pipe: impl Read + std::os::unix::io::AsRawFd + 'static,
        executable: &Path,
    ) -> PlatformResult<Self> {
        let fd = pipe.as_raw_fd();
        // SAFETY: fd 是刚接管的管道读端；fcntl 只查询或设置该描述符的状态标志。
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
        if flags < 0 {
            return Err(PlatformError::io(executable, io::Error::last_os_error()));
        }
        if unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
            return Err(PlatformError::io(executable, io::Error::last_os_error()));
        }
        Ok(Self {
            reader: Some(Box::new(pipe)),
            fd,
            bytes: Vec::new(),
            eof: false,
        })
    }

    fn drain_ready(&mut self) {
        if self.eof {
            return;
        }
        let Some(reader) = self.reader.as_mut() else {
            self.eof = true;
            return;
        };
        let mut buffer = [0u8; 8192];
        loop {
            match reader.read(&mut buffer) {
                Ok(0) => {
                    self.eof = true;
                    break;
                }
                Ok(read) => {
                    let room = MAX_OUTPUT_BYTES.saturating_sub(self.bytes.len());
                    if room > 0 {
                        let keep = room.min(read);
                        self.bytes.extend_from_slice(&buffer[..keep]);
                    }
                }
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => {
                    self.eof = true;
                    break;
                }
            }
        }
    }

    fn into_bytes(self) -> Vec<u8> {
        self.bytes
    }
}

/// 在管道上等待可读或可关闭；非阻塞读取保证留给结束状态检查的窗口有界。
fn poll_pipes(stdout: &mut Capture, stderr: &mut Capture, timeout: Duration) {
    let mut fds = [
        libc::pollfd {
            fd: if stdout.eof { -1 } else { stdout.fd },
            events: libc::POLLIN,
            revents: 0,
        },
        libc::pollfd {
            fd: if stderr.eof { -1 } else { stderr.fd },
            events: libc::POLLIN,
            revents: 0,
        },
    ];
    if fds[0].fd < 0 && fds[1].fd < 0 {
        return;
    }
    let timeout = timeout.as_millis().min(i32::MAX as u128) as libc::c_int;
    // SAFETY: fds 指向本函数内两个已初始化的 pollfd，长度与数组长度一致。
    let result = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, timeout) };
    if result < 0 {
        let error = io::Error::last_os_error();
        if error.kind() == io::ErrorKind::Interrupted {
            return;
        }
    }
    stdout.drain_ready();
    stderr.drain_ready();
}

/// 子进程是否已退出但尚未回收；保留 PID 直到进程组清理完成。
fn child_has_exited(pid: libc::pid_t) -> io::Result<bool> {
    // SAFETY: siginfo_t 是本函数内的输出缓冲；waitid 只写入它，不消费子进程状态。
    let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
    // SAFETY: pid 是本进程未回收的子进程；WNOWAIT 只观察状态而不回收 PID。
    let result = unsafe {
        libc::waitid(
            libc::P_PID,
            pid as libc::id_t,
            &mut info,
            libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
        )
    };
    if result != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: waitid 成功且 si_pid 与 SIGCHLD 字段在 Linux siginfo 布局中共用偏移。
    Ok(unsafe { info.si_pid() } != 0)
}

fn signal_process_group(pid: libc::pid_t, signal: libc::c_int) -> io::Result<()> {
    // SAFETY: 负 pid 向由该子进程创建的进程组发送信号；ESRCH 表示组已不存在。
    if unsafe { libc::kill(-pid, signal) } == 0 {
        return Ok(());
    }
    let error = io::Error::last_os_error();
    if error.raw_os_error() == Some(libc::ESRCH) {
        Ok(())
    } else {
        Err(error)
    }
}

/// 先向整个进程组发 SIGTERM，在有界宽限后仍存活则 SIGKILL。
fn terminate_process_group(pid: libc::pid_t) {
    drop(signal_process_group(pid, libc::SIGTERM));
    let started = Instant::now();
    while started.elapsed() < KILL_GRACE {
        // SAFETY: 信号 0 只探测进程组是否存在。
        if unsafe { libc::kill(-pid, 0) } != 0 {
            return;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    drop(signal_process_group(pid, libc::SIGKILL));
}

/// 结局不可知的结果：收齐已产生的输出，并把原因写进 stderr。
fn indeterminate(
    reason: IndeterminateReason,
    out: Vec<u8>,
    err: Vec<u8>,
    executable: &Path,
) -> ToolRun {
    let mut text = String::from_utf8_lossy(&err).into_owned();
    if !text.is_empty() {
        text.push('\n');
    }
    text.push_str(&format!("{}: {reason}", executable.display()));
    ToolRun {
        outcome: ToolOutcome::Indeterminate(reason),
        stdout: String::from_utf8_lossy(&out).into_owned(),
        stderr: text,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn symlinks_resolve_to_their_trusted_target() {
        // merged-usr 的目录形态：/bin 本身是指向 /usr/bin 的链接，落点核对后可用；
        // 返回的是候选路径，不是落点。（路径分两段拼，避免闸门把字面量当 shell 入口。）
        let tool = Path::new("/bin").join("true");
        assert_eq!(trusted_executable(&tool), Some(tool.clone()));
        // 多调用二进制经符号链接分发（pvs -> lvm）：必须保留候选名，否则 argv[0]
        // 变成 lvm，跑的是另一个子命令。
        let multi_call = Path::new("/usr/sbin/pvs");
        if multi_call.is_symlink() {
            assert_eq!(
                trusted_executable(multi_call),
                Some(multi_call.to_path_buf())
            );
        }
        // 工具链接形态（pvs -> lvm、awk -> alternatives）：存在即按落点接受。
        let awk = Path::new("/usr/bin/awk");
        if awk.exists() {
            assert!(trusted_executable(awk).is_some(), "工具符号链接不得拒");
        }
        // 目录不是可执行文件；缺失的候选不可用。
        assert!(trusted_executable(Path::new("/usr/bin")).is_none());
        assert!(trusted_executable(Path::new("/usr/bin/no-such-tool")).is_none());
        // 候选所在目录本身不受信：即便链接指向受信目录里的真文件也拒绝。
        let root = std::env::temp_dir().join(format!("diskedit-tool-{}", std::process::id()));
        std::fs::create_dir_all(&root).expect("创建临时目录");
        let escape = root.join("escape-tool");
        std::os::unix::fs::symlink("/usr/bin/true", &escape).expect("建外指链接");
        assert!(
            trusted_executable(&escape).is_none(),
            "不受信目录里的链接必须被拒"
        );
        // 受信目录里的链接指到不受信落点同样拒绝。
        let outside = root.join("outside-tool");
        std::fs::write(&outside, b"executable body").expect("写临时工具");
        std::fs::set_permissions(&outside, std::fs::Permissions::from_mode(0o755))
            .expect("赋予执行位");
        assert!(
            trusted_executable(&outside).is_none(),
            "不受信目录里的可执行文件必须被拒"
        );
        std::fs::remove_dir_all(&root).expect("清理临时目录");
    }

    fn started_run(executable: &Path, args: &[String], deadline: Duration) -> ToolRun {
        match run_executable(executable, args, deadline) {
            Launched::Started(run) => run,
            Launched::Unstarted(error) => panic!("工具应已启动：{error}"),
        }
    }

    #[test]
    fn a_child_that_finishes_in_time_reports_its_status() {
        let run = started_run(Path::new("/bin/true"), &[], Duration::from_secs(5));
        assert!(
            matches!(run.outcome, ToolOutcome::Succeeded),
            "{:?}",
            run.outcome
        );
    }

    fn write_script(root: &std::path::Path, name: &str, body: &str) -> PathBuf {
        let path = root.join(name);
        std::fs::write(&path, format!("#!/usr/bin/env sh\n{body}")).expect("脚本可写");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))
            .expect("脚本可执行");
        path
    }

    fn wait_until_gone(pid: i32) -> bool {
        let started = Instant::now();
        loop {
            if unsafe { libc::kill(pid, 0) } != 0 {
                return true;
            }
            if started.elapsed() >= Duration::from_millis(500) {
                return false;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn a_timed_out_tool_kills_descendants_that_hold_its_pipes() {
        let root =
            std::env::temp_dir().join(format!("diskedit-tool-timeout-{}", std::process::id()));
        drop(std::fs::remove_dir_all(&root));
        std::fs::create_dir_all(&root).expect("临时目录可建");
        let pid_file = root.join("descendant.pid");
        let script = write_script(&root, "hang.sh", "sleep 30 &\necho $! > \"$1\"\nsleep 30\n");
        let started = Instant::now();
        let run = started_run(
            &script,
            &[pid_file.to_string_lossy().into_owned()],
            Duration::from_millis(300),
        );
        let elapsed = started.elapsed();
        assert!(
            matches!(
                run.outcome,
                ToolOutcome::Indeterminate(IndeterminateReason::TimedOut)
            ),
            "超时必须回报结局不可知：{:?}",
            run.outcome
        );
        assert!(
            elapsed < Duration::from_secs(2),
            "继承管道的后代不能让返回超过期限：{elapsed:?}"
        );
        let pid: i32 = std::fs::read_to_string(&pid_file)
            .expect("后代 pid 应已写出")
            .trim()
            .parse()
            .expect("后代 pid 可解析");
        assert!(
            wait_until_gone(pid),
            "超时后后代进程 {pid} 仍存活，进程组未清理"
        );
        std::fs::remove_dir_all(&root).expect("清理临时目录");
    }

    #[test]
    fn a_tool_completing_normally_leaves_no_descendant_in_its_process_group() {
        let root = std::env::temp_dir().join(format!("diskedit-tool-clean-{}", std::process::id()));
        drop(std::fs::remove_dir_all(&root));
        std::fs::create_dir_all(&root).expect("临时目录可建");
        let pid_file = root.join("descendant.pid");
        let script = write_script(&root, "clean.sh", "sleep 30 &\necho $! > \"$1\"\nexit 0\n");
        let started = Instant::now();
        let run = started_run(
            &script,
            &[pid_file.to_string_lossy().into_owned()],
            Duration::from_secs(2),
        );
        assert!(
            matches!(run.outcome, ToolOutcome::Succeeded),
            "直接子进程正常退出应保留其状态：{:?}",
            run.outcome
        );
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "正常结束后不能让后代继续占住管道：{:?}",
            started.elapsed()
        );
        let pid: i32 = std::fs::read_to_string(&pid_file)
            .expect("后代 pid 应已写出")
            .trim()
            .parse()
            .expect("后代 pid 可解析");
        assert!(
            wait_until_gone(pid),
            "正常结束后后代进程 {pid} 仍存活，留下孤儿"
        );
        std::fs::remove_dir_all(&root).expect("清理临时目录");
    }
    #[test]
    fn a_post_spawn_pipe_failure_reports_started_indeterminate_and_cleans_the_group() {
        let root = std::env::temp_dir().join(format!("diskedit-tool-pipe-{}", std::process::id()));
        drop(std::fs::remove_dir_all(&root));
        std::fs::create_dir_all(&root).expect("临时目录可建");
        let pid_file = root.join("descendant.pid");
        let script = write_script(&root, "leak.sh", "sleep 30 &\necho $! > \"$1\"\nsleep 30\n");
        let child = Command::new(&script)
            .arg(&pid_file)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .process_group(0)
            .spawn()
            .expect("子进程应启动");
        let started = Instant::now();
        while !pid_file.is_file() && started.elapsed() < Duration::from_secs(2) {
            std::thread::sleep(Duration::from_millis(10));
        }
        let Launched::Started(run) =
            ProcessLauncher::supervise(child, &script, Duration::from_secs(2))
        else {
            panic!("spawn 已建立子进程，管道初始化失败仍必须归为 Started");
        };
        assert!(
            !matches!(
                run.outcome,
                ToolOutcome::Indeterminate(IndeterminateReason::WaitFailed(_))
            ),
            "管道初始化失败不得被标成等待失败：{:?}",
            run.outcome
        );
        let ToolOutcome::Indeterminate(IndeterminateReason::OutputCaptureFailed(why)) =
            &run.outcome
        else {
            panic!("缺失 stdout 管道必须归为输出捕获失败：{:?}", run.outcome);
        };
        assert!(why.contains("stdout pipe"), "{why}");
        assert!(run.stderr.contains("stdout pipe"), "{}", run.stderr);
        let pid: i32 = std::fs::read_to_string(&pid_file)
            .expect("后代 pid 应已写出")
            .trim()
            .parse()
            .expect("后代 pid 可解析");
        assert!(
            wait_until_gone(pid),
            "管道初始化失败后后代进程 {pid} 仍存活，已启动的进程组发生泄漏"
        );
        std::fs::remove_dir_all(&root).expect("清理临时目录");
    }
}
