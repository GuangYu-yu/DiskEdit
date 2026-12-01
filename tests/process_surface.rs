//! 进程面静态核对：来宾生命周期回收与外部命令的结构化 argv。
//!
//! 这些行为属于操作系统进程语义：父进程死亡信号何时送达、先 kill 还是先 wait、
//! 参数是否经过 shell 分词，Rust 类型表达不了，其余类型化测试也覆盖不到；因此这里
//! 按源码位置做最小 census。类型能表达的部分（令牌、声明区间、能力判定）由各自
//! 测试钉住，本文件不重复。

use std::path::Path;

mod support;

fn read(path: &Path) -> String {
    std::fs::read_to_string(path)
        .unwrap_or_else(|error| panic!("读 {} 失败: {error}", path.display()))
}

/// 来宾随父进程死亡被信号带走；句柄销毁时先终止再回收，不留下孤儿进程。
#[test]
fn guest_is_reaped_on_drop_and_bound_to_parent_death() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/platform/linux/carrier");
    let qemu = root.join("qemu.rs");
    let text = read(&qemu);

    // 父进程退出时内核给来宾发 SIGKILL：prctl 的两项参数缺一不可。
    assert!(
        text.contains("PR_SET_PDEATHSIG"),
        "来宾必须绑定父进程死亡信号"
    );
    assert!(text.contains("SIGKILL"), "死亡信号必须是 SIGKILL");

    // terminate 先 kill 再 wait：顺序写在同一块里，wait 排在 kill 之后。
    let kill = text
        .find("self.child.kill()")
        .expect("terminate 必须先 kill");
    let wait = text
        .find("self.child.wait()")
        .expect("kill 之后必须 wait 回收");
    assert!(kill < wait, "必须先终止再回收，不能先 wait 挂起");

    // Drop 委托 terminate：句柄离开作用域即回收，不依赖调用方记得收尾。
    let drop_impl = text
        .find("impl Drop for Guest")
        .expect("Guest 必须实现 Drop");
    let drop_body = &text[drop_impl..];
    assert!(
        drop_body.contains("self.terminate()"),
        "Drop 必须调用 terminate"
    );
}

/// 外部命令一律结构化 argv：不经过 shell，参数不拼进一条命令串。
#[test]
fn platform_commands_never_go_through_a_shell() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/platform");
    const FORBIDDEN: &[&str] = &[
        "/bin/sh",
        "/bin/bash",
        "cmd.exe",
        ".shell(",
        "\"bash\"",
        "\"sh\"",
    ];
    let files =
        support::collect_paths(&[root], &support::WalkOptions::rust_paths()).expect("源码遍历失败");
    for file in files {
        let text = read(&file);
        for needle in FORBIDDEN {
            assert!(
                !text.contains(needle),
                "{} 出现了 shell 入口 `{needle}`；外部命令必须用结构化 argv",
                file.display()
            );
        }
    }
}
