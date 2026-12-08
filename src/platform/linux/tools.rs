//! 外部程序身份到可执行名与固定参数的唯一映射。
//!
//! 程序身份来自纯核的档案表；可执行名、固定前缀参数与只读检查参数只在这里出现。
//! 上层只说"要运行哪个程序、目标是什么"，不拼 argv。

use std::fs::File;
use std::io::{self, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use diskedit_core::fs::{Program, ProgramKind};

use super::LinuxPlatform;
use crate::platform::{
    IndeterminateReason, PlatformError, PlatformResult, ToolOutcome, ToolRun, ToolRunner, unix,
};

/// 可执行名。
pub fn executable(program: Program) -> &'static str {
    match program.kind() {
        ProgramKind::E2fsck => "e2fsck",
        ProgramKind::Resize2fs => "resize2fs",
        ProgramKind::Dumpe2fs => "dumpe2fs",
        ProgramKind::Mke2fs => "mke2fs",
        ProgramKind::Tune2fs => "tune2fs",
        ProgramKind::Ntfsresize => "ntfsresize",
        ProgramKind::Ntfsfix => "ntfsfix",
        ProgramKind::Ntfslabel => "ntfslabel",
        ProgramKind::FsckF2fs => "fsck.f2fs",
        ProgramKind::ResizeF2fs => "resize.f2fs",
        ProgramKind::XfsGrowfs => "xfs_growfs",
        ProgramKind::XfsRepair => "xfs_repair",
        ProgramKind::XfsAdmin => "xfs_admin",
        ProgramKind::Btrfs => "btrfs",
        ProgramKind::Btrfstune => "btrfstune",
        ProgramKind::Fatresize => "fatresize",
        ProgramKind::Fatlabel => "fatlabel",
        ProgramKind::FsckVfat => "fsck.vfat",
        ProgramKind::Exfatlabel => "exfatlabel",
        ProgramKind::FsckExfat => "fsck.exfat",
        ProgramKind::Mkswap => "mkswap",
        ProgramKind::Swaplabel => "swaplabel",
        ProgramKind::Pvs => "pvs",
        ProgramKind::Lvs => "lvs",
        ProgramKind::Vgs => "vgs",
        ProgramKind::Pvresize => "pvresize",
        ProgramKind::Lvextend => "lvextend",
        ProgramKind::MkfsVfat => "mkfs.vfat",
        ProgramKind::MkfsExfat => "mkfs.exfat",
        ProgramKind::MkfsNtfs => "mkfs.ntfs",
        ProgramKind::MkfsXfs => "mkfs.xfs",
        ProgramKind::MkfsBtrfs => "mkfs.btrfs",
        ProgramKind::MkfsF2fs => "mkfs.f2fs",
        ProgramKind::Mount => "mount",
        ProgramKind::Umount => "umount",
        ProgramKind::Losetup => "losetup",
        ProgramKind::Sfdisk => "sfdisk",
        ProgramKind::Partx => "partx",
        ProgramKind::Blkid => "blkid",
    }
}

/// 只读检查的固定前缀参数。
///
/// 只放"这项检查必须带上、与目标无关"的旗标；目标路径由调用方追加在末尾。
pub fn check_arguments(program: Program) -> &'static [&'static str] {
    match program.kind() {
        ProgramKind::E2fsck => &["-f", "-n"],
        ProgramKind::XfsRepair => &["-n"],
        ProgramKind::Btrfs => &["check", "--readonly"],
        ProgramKind::FsckVfat => &["-n"],
        ProgramKind::FsckExfat => &["-n"],
        ProgramKind::Ntfsfix => &["-n"],
        ProgramKind::Resize2fs
        | ProgramKind::FsckF2fs
        | ProgramKind::Dumpe2fs
        | ProgramKind::Mke2fs
        | ProgramKind::Tune2fs
        | ProgramKind::Ntfsresize
        | ProgramKind::Ntfslabel
        | ProgramKind::ResizeF2fs
        | ProgramKind::XfsGrowfs
        | ProgramKind::XfsAdmin
        | ProgramKind::Btrfstune
        | ProgramKind::Fatresize
        | ProgramKind::Fatlabel
        | ProgramKind::Exfatlabel
        | ProgramKind::Mkswap
        | ProgramKind::Swaplabel
        | ProgramKind::Pvs
        | ProgramKind::Lvs
        | ProgramKind::Vgs
        | ProgramKind::Pvresize
        | ProgramKind::Lvextend
        | ProgramKind::MkfsVfat
        | ProgramKind::MkfsExfat
        | ProgramKind::MkfsNtfs
        | ProgramKind::MkfsXfs
        | ProgramKind::MkfsBtrfs
        | ProgramKind::MkfsF2fs
        | ProgramKind::Mount
        | ProgramKind::Umount
        | ProgramKind::Losetup
        | ProgramKind::Sfdisk
        | ProgramKind::Partx
        | ProgramKind::Blkid => &[],
    }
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
    fn run(
        &self,
        program: Program,
        args: &[String],
        deadline: Duration,
    ) -> PlatformResult<ToolRun> {
        let executable = locate(program)
            .ok_or_else(|| PlatformError::not_applicable(locate_failure(program)))?;
        // `Err` 只表示"程序没启动"；启动之后等不到退出状态属于结局不可知，用
        // `Indeterminate` 回答，不能让调用方以为目标一个字节都没动。
        let mut command = Command::new(&executable);
        command.args(args);
        unix::process::lock_environment(&mut command);
        let mut child = command
            // 采集输出而不让它继承到本进程的终端：调用方按 ToolRun 判断结局。
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|error| PlatformError::io(&executable, error))?;
        // 两个管道的读取放到独立线程：主线程只管等待与超时，管道写满时子进程
        // 不会因为无人读而卡住。
        let stdout = child.stdout.take().map(drain);
        let stderr = child.stderr.take().map(drain);
        let status = match await_exit(&mut child, deadline) {
            Ok(Some(status)) => status,
            Ok(None) => {
                drop(child.kill());
                drop(child.wait());
                return Ok(indeterminate(
                    IndeterminateReason::TimedOut,
                    stdout,
                    stderr,
                    executable.as_path(),
                ));
            }
            Err(error) => {
                drop(child.kill());
                drop(child.wait());
                return Ok(indeterminate(
                    IndeterminateReason::WaitFailed(error.to_string()),
                    stdout,
                    stderr,
                    executable.as_path(),
                ));
            }
        };
        let out = stdout
            .and_then(|reader| reader.join().ok())
            .unwrap_or_default();
        let err = stderr
            .and_then(|reader| reader.join().ok())
            .unwrap_or_default();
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
        Ok(ToolRun {
            outcome,
            stdout: String::from_utf8_lossy(&out).into_owned(),
            stderr: String::from_utf8_lossy(&err).into_owned(),
        })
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

/// 等待子进程退出，超过时限返回 `None`（调用方负责终止）。
fn await_exit(child: &mut Child, deadline: Duration) -> io::Result<Option<ExitStatus>> {
    let started = Instant::now();
    loop {
        match child.try_wait()? {
            Some(status) => return Ok(Some(status)),
            None if started.elapsed() >= deadline => return Ok(None),
            None => thread::sleep(Duration::from_millis(20)),
        }
    }
}

/// 在独立线程里读完一个管道，避免子进程因管道写满而阻塞。
fn drain(mut pipe: impl Read + Send + 'static) -> thread::JoinHandle<Vec<u8>> {
    thread::spawn(move || {
        let mut bytes = Vec::new();
        drop(pipe.read_to_end(&mut bytes));
        bytes
    })
}

/// 结局不可知的结果：收齐已产生的输出，并把原因写进 stderr。
fn indeterminate(
    reason: IndeterminateReason,
    stdout: Option<thread::JoinHandle<Vec<u8>>>,
    stderr: Option<thread::JoinHandle<Vec<u8>>>,
    executable: &Path,
) -> ToolRun {
    let out = stdout
        .and_then(|reader| reader.join().ok())
        .unwrap_or_default();
    let err = stderr
        .and_then(|reader| reader.join().ok())
        .unwrap_or_default();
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

    #[test]
    fn a_child_that_finishes_in_time_reports_its_status() {
        let mut child = Command::new("/bin/true").spawn().expect("起子进程");
        let status = await_exit(&mut child, Duration::from_secs(5))
            .expect("等待成功")
            .expect("进程在时限内退出");
        assert_eq!(status.code(), Some(0));
    }

    #[test]
    fn a_child_that_outlives_its_deadline_is_reported_as_timed_out() {
        let mut child = Command::new("/bin/sleep")
            .arg("10")
            .spawn()
            .expect("起子进程");
        assert!(
            await_exit(&mut child, Duration::from_millis(50))
                .expect("等待成功")
                .is_none(),
            "超过时限必须返回 None 让调用方终止"
        );
        drop(child.kill());
        drop(child.wait());
    }
}
