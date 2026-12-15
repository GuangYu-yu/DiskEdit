//! 证据写入与校验：由测试 harness 自己生成、自己读取，不接受手写。
//!
//! 证据只有工作树干净时才落盘：它描述的是某个提交的行为，工作树与提交不一致时
//! 写出的结论没有意义。文件名带随机 nonce，避免"不适用"证据覆盖此前的通过证据；
//! 审计按锚点指纹查找，CI 还要求所属运行一致；换锚点、换提交、重跑前的旧证据
//! 或脏工作树都不能闭合。制品落在被 git 忽略的 `tmp/evidence/`，不污染仓库。

use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::OnceLock;

/// 证据目录，相对仓库根；该目录被 git 忽略。
pub const DIR: &str = "tmp/evidence";

static CLEAN_CHECK: OnceLock<Result<(), String>> = OnceLock::new();
static HEAD_SNAPSHOT: OnceLock<Option<String>> = OnceLock::new();
static RUN_ID: OnceLock<String> = OnceLock::new();

/// 本次测试进程的标识。每个测试二进制各有一个值，因此证据闸不能跨二进制
/// 比较进程内值；CI 用 `DISKEDIT_RUN_ID` 把同一作业的所有二进制串起来。
pub fn run_id() -> &'static str {
    RUN_ID.get_or_init(|| std::env::var("DISKEDIT_RUN_ID").unwrap_or_else(|_| nonce()))
}

/// 一次已执行（或明确不适用）的门。
pub struct Run<'a> {
    pub gate: &'a str,
    /// 该门实际证明的锚点；多个锚点各写一份证据。
    pub anchors: &'a [&'a str],
    pub executor: &'a str,
    pub acceleration: &'a str,
    pub passed: usize,
    pub failed: usize,
    pub skipped: usize,
    /// 明确不适用的原因；`None` 表示真实执行过。
    pub not_applicable: Option<&'a str>,
    pub no_network: bool,
}

/// 一份通过校验的证据。
pub struct Verified {
    pub gate: String,
    pub acceleration: String,
    pub no_network: bool,
    pub passed: u64,
}

/// 写出证据。工作树不干净、取不到提交或锚点指纹时返回 `None`：宁可没有证据，
/// 也不把一次本地改动或旧提交的结论记在当前提交名下。
pub fn record(run: &Run<'_>) -> Option<Vec<PathBuf>> {
    if std::env::var("DISKEDIT_EVIDENCE").as_deref() == Ok("0") {
        return None;
    }
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    if !worktree_clean(&root) {
        eprintln!("no evidence: the worktree has uncommitted changes; commit and rerun");
        return None;
    }
    let commit = head(&root)?;
    let nonce = nonce();
    let dir = root.join(DIR);
    fs::create_dir_all(&dir).ok()?;

    let mut written = Vec::new();
    for anchor in run.anchors {
        let fingerprint = sha256(anchor)?;
        let name = format!(
            "{}-{}-{}.json",
            sanitize(run.gate),
            &fingerprint[..12],
            &nonce[..12]
        );
        let body = format!(
            "{{\"gate\":\"{}\",\"commit\":\"{}\",\"anchor\":\"{}\",\"anchor_text\":\"{}\",\
\"run_id\":\"{}\",\"nonce\":\"{}\",\"executor\":\"{}\",\"acceleration\":\"{}\",\"exit\":{},\
\"passed\":{},\"failed\":{},\"skipped\":{},\"not_applicable\":{},\"required\":{},\
\"no_network\":{}{}}}\n",
            escape(run.gate),
            escape(&commit),
            fingerprint,
            escape(anchor),
            run_id(),
            nonce,
            escape(run.executor),
            escape(run.acceleration),
            if run.failed > 0 { 1 } else { 0 },
            run.passed,
            run.failed,
            run.skipped,
            run.not_applicable.is_some(),
            run.not_applicable.is_none(),
            run.no_network,
            run.not_applicable
                .map(|why| format!(",\"why\":\"{}\"", escape(why)))
                .unwrap_or_default(),
        );
        let path = dir.join(name);
        fs::write(&path, body).ok()?;
        written.push(path);
    }
    Some(written)
}

/// 当前提交的完整 SHA。
pub fn head(root: &Path) -> Option<String> {
    HEAD_SNAPSHOT
        .get_or_init(|| git(root, &["rev-parse", "HEAD"]))
        .clone()
}

/// 在 `tmp/evidence/` 里找出一份属于 `anchor`、绑定 `commit` 且通过判定的证据。
///
/// 找到任意一份有效证据即可：同一锚点可能有多份（通过之后的"不适用"运行会另写
/// 一份而不覆盖）；给出 `run` 时还必须属于本次运行，防止重跑被旧证据闭合。
pub fn find_valid(
    root: &Path,
    anchor: &str,
    commit: &str,
    run: Option<&str>,
) -> Result<Verified, String> {
    worktree_status(root)?;
    let fingerprint = sha256(anchor).ok_or("缺少计算摘要的工具（sha256sum/shasum）")?;
    let dir = root.join(DIR);
    let entries =
        fs::read_dir(&dir).map_err(|error| format!("读取 {} 失败：{error}", dir.display()))?;
    let mut reason = String::from("没有匹配锚点的证据");
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|extension| extension.to_str()) != Some("json") {
            continue;
        }
        let Ok(text) = fs::read_to_string(&path) else {
            continue;
        };
        let Ok(value) = serde_json::from_str::<serde_json::Value>(&text) else {
            continue;
        };
        if string(&value, "anchor") != fingerprint {
            continue;
        }
        match verify(&value, commit, run) {
            Ok(verified) => return Ok(verified),
            Err(why) => reason = format!("{}：{why}", path.display()),
        }
    }
    Err(reason)
}

/// 按门的类别校验一份证据：重档必须真实执行、不得以不适用闭合；载体还必须
/// 来自 KVM 或 TCG 且没有网络。
fn verify(value: &serde_json::Value, commit: &str, run: Option<&str>) -> Result<Verified, String> {
    if let Some(expected) = run
        && string(value, "run_id") != expected
    {
        return Err("证据不属于本次测试运行".to_owned());
    }
    if string(value, "nonce").is_empty() {
        return Err("缺少 nonce".to_owned());
    }
    if string(value, "commit") != commit {
        return Err(format!("证据提交 {} 不是当前提交", string(value, "commit")));
    }
    if number(value, "exit") != 0 || number(value, "failed") != 0 {
        return Err("证据记录了非零退出或失败".to_owned());
    }
    let gate = string(value, "gate");
    let not_applicable = flag(value, "not_applicable");
    match gate.as_str() {
        "root" | "carrier" | "equivalence" => {
            if string(value, "executor").is_empty() || string(value, "acceleration").is_empty() {
                return Err("重档缺少执行器或加速方式".to_owned());
            }
            if not_applicable {
                return Err("重档不能以不适用闭合".to_owned());
            }
            if number(value, "passed") == 0 || number(value, "skipped") != 0 {
                return Err("重档必须真实执行且没有跳过".to_owned());
            }
            if gate == "carrier"
                && (!matches!(string(value, "acceleration").as_str(), "kvm" | "tcg")
                    || !flag(value, "no_network"))
            {
                return Err("载体证据必须来自 KVM 或 TCG 且无网络".to_owned());
            }
        }
        _ => {
            if not_applicable && (flag(value, "required") || string(value, "why").is_empty()) {
                return Err("不适用证据必须是非必跑并给出原因".to_owned());
            }
        }
    }
    Ok(Verified {
        gate,
        acceleration: string(value, "acceleration"),
        no_network: flag(value, "no_network"),
        passed: number(value, "passed"),
    })
}

fn string(value: &serde_json::Value, key: &str) -> String {
    value
        .get(key)
        .and_then(|field| field.as_str())
        .unwrap_or_default()
        .to_owned()
}

fn number(value: &serde_json::Value, key: &str) -> u64 {
    value
        .get(key)
        .and_then(|field| field.as_u64())
        .unwrap_or_default()
}

fn flag(value: &serde_json::Value, key: &str) -> bool {
    value
        .get(key)
        .and_then(|field| field.as_bool())
        .unwrap_or(false)
}

/// 工作树与当前提交一致；`tmp/` 仅承载本 harness 的 scratch 产物，不参与证据绑定。
pub fn worktree_clean(root: &Path) -> bool {
    worktree_status(root).is_ok()
}

fn worktree_status(root: &Path) -> Result<(), String> {
    CLEAN_CHECK.get_or_init(|| git_status_lines(root)).clone()
}

fn git_status_lines(root: &Path) -> Result<(), String> {
    let output = super::process::git("evidence-git-status")
        .current_dir(root)
        .args([
            "status",
            "--porcelain",
            "--untracked-files=all",
            "--",
            ".",
            ":!tmp",
            ":!target",
            ":!Cargo.lock",
        ])
        .output()
        .map_err(|error| format!("cannot run git status: {error}"))?;
    if !output.status.success() {
        return Err(format!(
            "git status failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    let dirty: Vec<String> = String::from_utf8_lossy(&output.stdout)
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(str::to_owned)
        .collect();
    if dirty.is_empty() {
        Ok(())
    } else {
        Err(format!(
            "工作树有未提交改动，证据不成立：{}",
            dirty.join("; ")
        ))
    }
}

fn git(root: &Path, args: &[&str]) -> Option<String> {
    let output = super::process::git("evidence-git-head")
        .current_dir(root)
        .args(args)
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

/// 锚点指纹。优先 `sha256sum`，退到 `shasum`；都缺失时不写证据。
fn sha256(input: &str) -> Option<String> {
    for (program, args) in [("sha256sum", &[][..]), ("shasum", &["-a", "256"][..])] {
        let Ok(mut child) = super::process::external(program, "evidence-sha256")
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
        else {
            continue;
        };
        use std::io::Write;
        let written = child
            .stdin
            .as_mut()
            .map(|stdin| stdin.write_all(input.as_bytes()).is_ok())
            .unwrap_or(false);
        if !written {
            continue;
        }
        let Ok(output) = child.wait_with_output() else {
            continue;
        };
        if output.status.success() {
            let value = String::from_utf8_lossy(&output.stdout);
            if let Some(hash) = value.split_whitespace().next() {
                return Some(hash.to_owned());
            }
        }
    }
    None
}

fn nonce() -> String {
    let mut bytes = [0u8; 16];
    if let Ok(mut file) = fs::File::open("/dev/urandom")
        && file.read_exact(&mut bytes).is_ok()
    {
        return bytes.iter().map(|byte| format!("{byte:02x}")).collect();
    }
    format!(
        "{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|value| value.as_nanos())
            .unwrap_or_default()
    )
}

fn sanitize(value: &str) -> String {
    value
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '-'
            }
        })
        .collect()
}

fn escape(value: &str) -> String {
    value
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\n', "\\n")
        .replace('\r', "")
}
