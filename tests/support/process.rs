//! 启动被测程序时使用的唯一环境构造点。
//!
//! 默认每次启动都有独立的 HOME、XDG_STATE_HOME 与 TMPDIR，命令对象释放时删除；
//! 需要让连续命令共享记录的测试可显式持有一个 [`Scenario`]。调用方随后设置的同名
//! 变量或 `env_remove` 仍覆盖默认值。

#![allow(dead_code)] // 各测试目标只调用其中一部分入口。

use std::ffi::OsStr;
use std::ops::{Deref, DerefMut};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

static NEXT_TEMP_ROOT: AtomicU64 = AtomicU64::new(0);

/// 一组可跨命令共享的隔离目录；最后一个命令和场景句柄释放后删除。
pub struct Scenario {
    environment: Arc<Environment>,
}

impl Scenario {
    pub fn new(name: &str) -> Self {
        Self {
            environment: Arc::new(Environment::new(name)),
        }
    }

    /// 被测程序路径；需要先保存 `PathBuf` 的场景也从统一入口取。
    pub fn binary() -> &'static str {
        env!("CARGO_BIN_EXE_DiskEdit")
    }

    pub fn root(&self) -> &Path {
        &self.environment.root
    }

    /// 在本场景中启动当前被测程序。
    pub fn diskedit(&self) -> IsolatedCommand {
        self.command(Self::binary())
    }

    /// 在本场景中启动指定程序；基线二进制也使用相同的隔离默认值。
    pub fn command(&self, program: impl AsRef<OsStr>) -> IsolatedCommand {
        IsolatedCommand::with_environment(program, Arc::clone(&self.environment))
    }
}

/// 带临时环境生命周期的命令；用法与 [`Command`] 相同。
pub struct IsolatedCommand {
    command: Command,
    environment: Arc<Environment>,
}

impl IsolatedCommand {
    fn new(program: impl AsRef<OsStr>, scenario: &str) -> Self {
        Self::with_environment(program, Arc::new(Environment::new(scenario)))
    }

    fn with_environment(program: impl AsRef<OsStr>, environment: Arc<Environment>) -> Self {
        let mut command = Command::new(program);
        command
            .env("HOME", environment.home())
            .env("XDG_STATE_HOME", environment.xdg_state_home())
            .env("TMPDIR", environment.tmpdir());
        Self {
            command,
            environment,
        }
    }

    pub fn arg<S: AsRef<OsStr>>(&mut self, arg: S) -> &mut Self {
        self.command.arg(arg);
        self
    }

    pub fn args<I, S>(&mut self, args: I) -> &mut Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        self.command.args(args);
        self
    }

    pub fn env<K, V>(&mut self, key: K, value: V) -> &mut Self
    where
        K: AsRef<OsStr>,
        V: AsRef<OsStr>,
    {
        self.command.env(key, value);
        self
    }

    pub fn env_remove<K: AsRef<OsStr>>(&mut self, key: K) -> &mut Self {
        self.command.env_remove(key);
        self
    }

    pub fn current_dir<P: AsRef<Path>>(&mut self, dir: P) -> &mut Self {
        self.command.current_dir(dir);
        self
    }

    pub fn stdin<S: Into<std::process::Stdio>>(&mut self, cfg: S) -> &mut Self {
        self.command.stdin(cfg);
        self
    }

    pub fn stdout<S: Into<std::process::Stdio>>(&mut self, cfg: S) -> &mut Self {
        self.command.stdout(cfg);
        self
    }

    pub fn stderr<S: Into<std::process::Stdio>>(&mut self, cfg: S) -> &mut Self {
        self.command.stderr(cfg);
        self
    }

    pub fn output(&mut self) -> std::io::Result<std::process::Output> {
        self.command.output()
    }

    pub fn status(&mut self) -> std::io::Result<std::process::ExitStatus> {
        self.command.status()
    }

    /// 启动子进程；环境所有权随子进程句柄保留到句柄释放。
    pub fn spawn(&mut self) -> std::io::Result<IsolatedChild> {
        let child = self.command.spawn()?;
        Ok(IsolatedChild {
            child,
            _environment: Arc::clone(&self.environment),
        })
    }

    /// 本次启动所属的临时根目录。
    pub fn root(&self) -> &Path {
        &self.environment.root
    }

    /// 显式保留调用方的变量；真实 root、Cargo/Rustup 或 Git 配置可按需传回。
    pub fn inherit_vars(&mut self, keys: &[&str]) -> &mut Self {
        for key in keys {
            match std::env::var_os(key) {
                Some(value) => {
                    self.command.env(key, value);
                }
                None => {
                    self.command.env_remove(key);
                }
            }
        }
        self
    }
}

/// 持有子进程及其隔离环境，避免 spawn 后提前删除 HOME/TMPDIR。
pub struct IsolatedChild {
    child: std::process::Child,
    _environment: Arc<Environment>,
}

impl IsolatedChild {
    /// 等待并收集输出；环境所有权保留到子进程与输出都不再需要。
    pub fn wait_with_output(self) -> std::io::Result<std::process::Output> {
        let Self {
            child,
            _environment,
        } = self;
        child.wait_with_output()
    }
}

impl Deref for IsolatedChild {
    type Target = std::process::Child;

    fn deref(&self) -> &Self::Target {
        &self.child
    }
}

impl DerefMut for IsolatedChild {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.child
    }
}

impl Deref for IsolatedCommand {
    type Target = Command;

    fn deref(&self) -> &Self::Target {
        &self.command
    }
}

struct Environment {
    root: PathBuf,
}

impl Environment {
    fn new(scenario: &str) -> Self {
        let serial = NEXT_TEMP_ROOT.fetch_add(1, Ordering::Relaxed);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("时钟晚于纪元")
            .as_nanos();
        let scenario: String = scenario
            .chars()
            .map(|ch| {
                if ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-') {
                    ch
                } else {
                    '_'
                }
            })
            .take(48)
            .collect();
        let scenario = if scenario.is_empty() {
            "diskedit"
        } else {
            &scenario
        };
        let crate_name = option_env!("CARGO_CRATE_NAME").unwrap_or("test");
        let root = std::env::temp_dir().join(format!(
            "diskedit-test-{crate_name}-{scenario}-{}-{nanos}-{serial}",
            std::process::id()
        ));
        std::fs::create_dir_all(root.join("home")).expect("测试 HOME 可建");
        std::fs::create_dir_all(root.join("xdg")).expect("测试 XDG 根可建");
        std::fs::create_dir_all(root.join("tmp")).expect("测试 TMPDIR 可建");
        Self { root }
    }

    fn home(&self) -> PathBuf {
        self.root.join("home")
    }

    fn xdg_state_home(&self) -> PathBuf {
        self.root.join("xdg")
    }

    fn tmpdir(&self) -> PathBuf {
        self.root.join("tmp")
    }
}

impl Drop for Environment {
    fn drop(&mut self) {
        drop(std::fs::remove_dir_all(&self.root));
    }
}

/// 以当前测试二进制作为被测程序启动，并为本次启动建立独立环境。
pub fn diskedit(scenario: &str) -> IsolatedCommand {
    product(Scenario::binary(), scenario)
}

/// 以被测 DiskEdit 或对照基线程序启动，并为本次启动建立独立环境。
pub fn product(program: impl AsRef<OsStr>, scenario: &str) -> IsolatedCommand {
    IsolatedCommand::new(program, scenario)
}

/// 启动 git、文件系统工具等外部程序；默认使用本次调用的临时 HOME/XDG/TMP。
pub fn external(program: impl AsRef<OsStr>, scenario: &str) -> IsolatedCommand {
    IsolatedCommand::new(program, scenario)
}

/// 启动 Git，并保留调用方的全局配置位置。
pub fn git(scenario: &str) -> IsolatedCommand {
    let mut command = external("git", scenario);
    command.inherit_vars(&[
        "HOME",
        "XDG_CONFIG_HOME",
        "GIT_CONFIG_GLOBAL",
        "GIT_CONFIG_SYSTEM",
    ]);
    command
}

/// 启动 Cargo。依赖解析与编译器组件仍使用调用方的 Cargo/Rustup 安装，临时目录
/// 只隔离运行期状态，避免覆盖宿主缓存或工具链配置。
pub fn cargo(scenario: &str) -> IsolatedCommand {
    let program = std::env::var_os("CARGO").unwrap_or_else(|| OsStr::new("cargo").to_owned());
    let mut command = external(program, scenario);
    command.inherit_vars(&["HOME", "CARGO_HOME", "RUSTUP_HOME"]);
    command
}

/// 启动仓库文档生成器。
pub fn docsgen() -> IsolatedCommand {
    external(env!("CARGO_BIN_EXE_docsgen"), "docsgen")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_set_all_three_directories_and_clean_up_after_the_command() {
        let command = diskedit("environment-self-test");
        let root = command.root().to_owned();
        let values: Vec<(&OsStr, Option<&OsStr>)> = command
            .get_envs()
            .filter(|(key, _)| matches!(key.to_str(), Some("HOME" | "XDG_STATE_HOME" | "TMPDIR")))
            .collect();
        assert_eq!(values.len(), 3, "三个变量都必须显式设置：{values:?}");
        assert!(root.join("home").is_dir());
        assert!(root.join("xdg").is_dir());
        assert!(root.join("tmp").is_dir());
        drop(command);
        assert!(!root.exists(), "命令释放后不得留下状态或临时目录");
    }

    #[test]
    fn a_spawned_child_keeps_its_environment_alive() {
        let mut command = diskedit("environment-spawn-test");
        let root = command.root().to_owned();
        command.arg("--version");
        let mut child = command.spawn().expect("产品 --version 可启动");
        drop(command);
        assert!(root.exists(), "子进程句柄仍持有环境，不能提前删除");
        child.wait().expect("子进程应退出");
        drop(child);
        assert!(!root.exists(), "子进程句柄释放后清理");
    }

    #[test]
    fn a_chained_spawn_keeps_the_scenario_environment_alive() {
        let scenario = Scenario::new("environment-chained-spawn-test");
        let root = scenario.root().to_owned();
        let mut child = scenario
            .diskedit()
            .arg("--version")
            .stdout(std::process::Stdio::null())
            .spawn()
            .expect("产品 --version 可启动");
        drop(scenario);
        assert!(
            root.exists(),
            "链式 spawn 必须返回持有环境的 IsolatedChild，不能在语句末释放场景"
        );
        child.wait().expect("子进程应退出");
        drop(child);
        assert!(!root.exists(), "子进程句柄释放后清理");
    }

    #[test]
    fn a_scenario_can_span_commands_and_cleans_up_once() {
        let scenario = Scenario::new("environment-scenario-test");
        let first = scenario.diskedit();
        let second = scenario.diskedit();
        assert_eq!(first.root(), second.root());
        let root = scenario.root().to_owned();
        drop(first);
        assert!(root.exists(), "仍有场景和第二个命令时不能删除");
        drop(second);
        drop(scenario);
        assert!(!root.exists());
    }

    #[test]
    fn caller_environment_changes_remain_allowed() {
        let mut command = diskedit("environment-override");
        command.env("HOME", "/tmp/caller-home");
        command.env_remove("XDG_STATE_HOME");
        let home = command
            .get_envs()
            .find(|(key, _)| *key == OsStr::new("HOME"))
            .and_then(|(_, value)| value)
            .expect("调用方 HOME 覆盖仍可读取");
        assert_eq!(home, OsStr::new("/tmp/caller-home"));
        assert!(
            command
                .get_envs()
                .any(|(key, value)| { key == OsStr::new("XDG_STATE_HOME") && value.is_none() }),
            "env_remove 必须能移除默认 XDG"
        );
    }
}
