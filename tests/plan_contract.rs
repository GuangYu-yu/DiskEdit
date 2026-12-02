//! 仓库级结构约束：CI 作业形态、工具链不锁版本、载体包的定义与消费方式。
//!
//! 这些性质只能靠读工作树判定；证据由 harness 自己写，不依赖手填或只在评审时
//! 目测。YAML 只在这里解析一次，审计脚本不再重复解析。

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

mod support;

fn root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn read(path: &Path) -> String {
    std::fs::read_to_string(path)
        .unwrap_or_else(|error| panic!("读 {} 失败: {error}", path.display()))
}

/// 取出 YAML 顶层作业块；作业键固定两空格缩进，遇到下一个顶层键即结束。
fn job_block(text: &str, job: &str) -> String {
    let header = format!("  {job}:");
    let mut block = String::new();
    let mut inside = false;
    for line in text.lines() {
        if line == header {
            inside = true;
        } else if inside && line.starts_with("  ") && !line.starts_with("    ") {
            break;
        }
        if inside {
            block.push_str(line);
            block.push('\n');
        }
    }
    assert!(!block.is_empty(), "找不到作业 {job}");
    block
}

/// `tests.yml` 里 `jobs:` 下的作业名集合。
fn job_names(text: &str) -> BTreeSet<String> {
    let mut names = BTreeSet::new();
    let mut inside = false;
    for line in text.lines() {
        if line.trim().is_empty() || line.trim_start().starts_with('#') {
            continue;
        }
        if line == "jobs:" {
            inside = true;
            continue;
        }
        if !inside {
            continue;
        }
        if !line.starts_with(' ') {
            break;
        }
        if let Some(rest) = line.strip_prefix("  ")
            && !rest.starts_with(' ')
            && let Some(name) = rest.strip_suffix(':')
            && !name.is_empty()
        {
            names.insert(name.to_owned());
        }
    }
    names
}

fn workflow_texts() -> Vec<String> {
    let dir = root().join(".github/workflows");
    let mut texts = Vec::new();
    for entry in std::fs::read_dir(&dir).expect("读 workflows 目录失败") {
        let path = entry.expect("workflows 条目可读").path();
        if matches!(
            path.extension().and_then(|extension| extension.to_str()),
            Some("yml" | "yaml")
        ) {
            texts.push(read(&path));
        }
    }
    texts.sort();
    texts
}

const CARRIER_BUNDLE_DIR: &str = "${{ github.workspace }}/target/carrier-bundle";

fn record(anchor: &str) {
    drop(support::evidence::record(&support::evidence::Run {
        gate: "ci",
        anchors: &[anchor],
        executor: "cargo-test",
        acceleration: "none",
        passed: 1,
        failed: 0,
        skipped: 0,
        not_applicable: None,
        no_network: false,
    }));
}

/// 发布流程显式关闭等价对照：调用方传 `equivalence: false`，被调作业以该输入为
/// 执行条件。两半都读到才构成"发布不跑对照"，只查一侧会在删掉 `if` 后仍然为真。
#[test]
fn release_does_not_gate_on_equivalence() {
    let build = read(&root().join(".github/workflows/build.yml"));
    let caller = job_block(&build, "test");
    assert!(
        caller.contains("equivalence: false"),
        "发布流程必须以 equivalence: false 调用测试"
    );
    let tests = read(&root().join(".github/workflows/tests.yml"));
    let job = job_block(&tests, "equivalence");
    assert!(
        job.contains("if: ${{ inputs.equivalence }}"),
        "等价对照作业必须由 equivalence 输入决定是否执行"
    );
    record("tests/plan_contract.rs::release_does_not_gate_on_equivalence");
}

/// root 档必须把场景输出放出来，不能只留一句测试框架摘要。
#[test]
fn the_root_job_keeps_scenario_output() {
    let text = read(&root().join(".github/workflows/tests.yml"));
    let block = job_block(&text, "root");
    assert!(
        block.contains("--nocapture"),
        "root 档必须以 --nocapture 运行，保留每个场景的结论"
    );
    record("tests/plan_contract.rs::the_root_job_keeps_scenario_output");
}

/// 载体独立成档，并有必跑闸；包由同一作业内的生产者写入唯一常量目录，消费者只读该目录。
#[test]
fn the_carrier_has_its_own_gated_job() {
    let text = read(&root().join(".github/workflows/tests.yml"));
    let block = job_block(&text, "carrier");
    assert!(
        block.contains("DISKEDIT_REQUIRE_CARRIER=1"),
        "载体作业必须以必跑闸运行"
    );
    assert!(
        !block.contains("test -r /dev/kvm") && !block.contains("test -w /dev/kvm"),
        "载体作业不得以 /dev/kvm 为前置条件；没有 KVM 时退回 TCG"
    );
    assert!(
        text.contains(format!("CARRIER_BUNDLE_DIR: {CARRIER_BUNDLE_DIR}").as_str()),
        "包目录常量必须在工作流顶层只定义一次"
    );
    assert!(
        block.contains("cpio -o -H newc"),
        "initramfs 必须在载体作业内打包"
    );
    assert!(
        block.contains("$CARRIER_BUNDLE_DIR/manifest.json"),
        "manifest 必须在载体作业内生成"
    );
    assert!(
        block.contains("DISKEDIT_VM_BUNDLE: ${{ env.CARRIER_BUNDLE_DIR }}"),
        "载体消费者必须读取唯一包目录常量"
    );
    assert!(
        !block.contains("vars.DISKEDIT_VM_BUNDLE"),
        "载体输入不得经由仓库变量间接提供"
    );
    assert!(block.contains("CONFIG_DEVTMPFS"), "内核必须内建 devtmpfs");
    assert!(
        block.contains("mount -t proc proc /proc") && block.contains("mount -t sysfs sysfs /sys"),
        "init 必须先挂好 proc 与 sys，才能读取内核命令行"
    );
    assert!(
        block.contains("diskedit.protocol="),
        "协议串口必须由内核命令行下发，init 不得硬编码 tty"
    );
    assert!(
        !block.contains("/dev/ttyS") && !block.contains("/dev/ttyAMA"),
        "init 不得硬编码协议串口；串口由宿主参数决定"
    );
    assert!(
        block.contains("copy_libs \"$src\""),
        "内嵌工具的共享库必须随工具一起打包"
    );
    record("tests/plan_contract.rs::the_carrier_has_its_own_gated_job");
}

/// 本档作业集合与清单一致；新增或删除作业都要显式更新这里，而不是让未归类的
/// 作业悄悄溜过去。
#[test]
fn the_ci_jobs_are_the_expected_set() {
    let text = read(&root().join(".github/workflows/tests.yml"));
    let found = job_names(&text);
    let expected: BTreeSet<String> = ["cargo-test", "carrier", "equivalence", "lint", "root"]
        .iter()
        .map(|name| (*name).to_owned())
        .collect();
    assert_eq!(found, expected, "tests.yml 的作业集合发生了变化");
    record("tests/plan_contract.rs::the_ci_jobs_are_the_expected_set");
}

/// 运行期重装来宾的入口已彻底删除，而不是只剩一个空壳。
#[test]
fn the_runtime_reinstall_entry_is_gone() {
    assert!(
        !root().join("tests/qemu_suite.rs").exists(),
        "运行期重装来宾的测试入口不得保留"
    );
    record("tests/plan_contract.rs::the_runtime_reinstall_entry_is_gone");
}

/// 工具链取最新稳定版：没有版本锁文件，CI 也不安装固定版本。
#[test]
fn the_toolchain_is_not_pinned() {
    for name in ["rust-toolchain", "rust-toolchain.toml"] {
        assert!(!root().join(name).exists(), "不得恢复工具链版本锁：{name}");
    }
    for text in workflow_texts() {
        for line in text.lines() {
            let line = line.trim();
            if line.starts_with('#') {
                continue;
            }
            if let Some(rest) = line.strip_prefix("toolchain:") {
                assert_eq!(rest.trim(), "stable", "工具链输入只允许 stable：{line}");
            }
            assert!(
                !line.contains("rustup toolchain install"),
                "CI 不得安装固定工具链版本：{line}"
            );
        }
    }
    record("tests/plan_contract.rs::the_toolchain_is_not_pinned");
}
