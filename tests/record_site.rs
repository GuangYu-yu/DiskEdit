//! 记录位置：唯一入口与 no-follow 行为。
//!
//! 记录目录里存着写前原像，父目录或叶子被换成符号链接时，读、写、删、改名都必须
//! 拒绝，而不是顺着链接作用到别处。记录字节只经记录端口进出；通用状态文件入口
//! 已经删除，这里用扫描防止它被重新引入。

// no-follow 与符号链接语义只有 unix 有；本档在其它平台为空。
#![cfg(unix)]

use std::path::PathBuf;

mod support;

use support::code_only;

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

#[test]
fn records_never_go_through_generic_state_file_io() {
    const GENERIC: [&str; 6] = [
        "read_file(",
        "write_state_file(",
        "append_state_file(",
        "remove_state_file(",
        "sync_directory(",
        "list_files(",
    ];
    let files = support::collect_paths(
        &[repo_root().join("src/app")],
        &support::WalkOptions::rust_paths(),
    )
    .expect("源码遍历失败");
    let mut found = Vec::new();
    for file in files {
        let text = std::fs::read_to_string(&file).expect("源文件可读");
        let code = code_only(&text);
        for needle in GENERIC {
            if code.contains(needle) {
                found.push(format!("{}: {needle}", file.display()));
            }
        }
    }
    assert!(
        found.is_empty(),
        "记录路径只能经记录端口；这些调用回到了通用状态文件入口：{found:#?}"
    );
}

#[cfg(target_os = "linux")]
mod linux {
    use std::path::PathBuf;

    use diskedit::platform::{RecordEntry, RecordStore, host};

    fn records_list_without_target(
        state_home: &std::path::Path,
        tmp: &std::path::Path,
    ) -> (i32, String, String) {
        let output = crate::support::process::diskedit("record-site")
            .args(["records", "list"])
            .env("XDG_STATE_HOME", state_home)
            .env("TMPDIR", tmp)
            .env("DISKEDIT_EVIDENCE", "0")
            .output()
            .expect("运行无目标 records list");
        (
            output.status.code().unwrap_or(-1),
            String::from_utf8_lossy(&output.stdout).into_owned(),
            String::from_utf8_lossy(&output.stderr).into_owned(),
        )
    }

    fn fixture_path(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "diskedit-record-site-{}-{name}",
            std::process::id()
        ))
    }

    fn fixture(name: &str) -> crate::support::OwnedDir {
        crate::support::OwnedDir::create(fixture_path(name)).expect("夹具目录可建")
    }

    #[test]
    fn a_preexisting_fixture_directory_is_refused_and_left_unchanged() {
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("时钟晚于纪元")
            .as_nanos();
        let path = fixture_path(&format!("preexisting-{unique}"));
        std::fs::create_dir(&path).expect("预置目录可建");
        std::fs::write(path.join("keep"), b"original").expect("预置内容可写");

        let created = crate::support::OwnedDir::create(path.clone());
        assert!(created.is_err(), "同名目录已存在时不能视为本次创建");
        assert_eq!(
            std::fs::read(path.join("keep")).expect("预置内容可读"),
            b"original",
            "构造失败后原目录内容不变"
        );
        std::fs::remove_dir_all(&path).expect("预置目录可清理");
    }

    #[test]
    fn reading_separates_absent_contents_and_non_files() {
        let platform = host();
        let directory = fixture("read");
        let record = directory.join("record");

        assert_eq!(
            platform.read_record(&record).expect("读记录"),
            RecordEntry::Absent
        );

        platform.write_record(&record, b"abc").expect("写记录");
        assert_eq!(
            platform.read_record(&record).expect("读记录"),
            RecordEntry::Contents(b"abc".to_vec())
        );

        std::fs::remove_file(&record).expect("删记录");
        std::fs::create_dir(&record).expect("建同名目录");
        assert_eq!(
            platform.read_record(&record).expect("读记录"),
            RecordEntry::NotARecoveryFile,
            "目录不是恢复记录"
        );
        std::fs::remove_dir(&record).expect("删目录");

        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            let target = directory.join("elsewhere");
            std::fs::write(&target, b"zzz").expect("写链接目标");
            symlink(&target, &record).expect("建链接");
            assert_eq!(
                platform.read_record(&record).expect("读记录"),
                RecordEntry::NotARecoveryFile,
                "符号链接不是恢复记录"
            );
        }
    }

    #[test]
    fn a_regular_record_file_is_read() {
        let platform = host();
        let directory = fixture("regular");
        let path = directory.join("record");
        std::fs::write(&path, b"payload").expect("记录可写");
        assert_eq!(
            platform.read_record(&path).expect("普通文件可读"),
            RecordEntry::Contents(b"payload".to_vec())
        );
    }

    #[test]
    fn a_missing_record_is_absent() {
        let platform = host();
        let directory = fixture("missing");
        assert_eq!(
            platform
                .read_record(&directory.join("record"))
                .expect("缺失可回答"),
            RecordEntry::Absent
        );
    }

    #[test]
    fn a_symbolic_link_at_the_last_component_is_not_a_record() {
        let platform = host();
        let directory = fixture("link-last");
        let target = directory.join("elsewhere");
        std::fs::write(&target, b"payload").expect("目标可写");
        let path = directory.join("record");
        std::os::unix::fs::symlink(&target, &path).expect("链接可建");
        assert_eq!(
            platform.read_record(&path).expect("链接可回答"),
            RecordEntry::NotARecoveryFile,
            "指向别处字节的链接不能被当成本目标的记录"
        );
    }

    #[test]
    fn a_symbolic_link_in_the_parent_chain_is_not_a_record() {
        let platform = host();
        let directory = fixture("link-parent");
        let real = directory.join("real");
        std::fs::create_dir_all(&real).expect("目录可建");
        std::fs::write(real.join("record"), b"payload").expect("记录可写");
        let anchor = directory.join("anchor");
        std::os::unix::fs::symlink(&real, &anchor).expect("链接可建");
        assert_eq!(
            platform
                .read_record(&anchor.join("record"))
                .expect("链接可回答"),
            RecordEntry::NotARecoveryFile,
            "父目录是链接时整条路径都不算记录"
        );
    }

    #[test]
    fn a_directory_at_the_record_path_is_not_a_record() {
        let platform = host();
        let directory = fixture("directory");
        let path = directory.join("record");
        std::fs::create_dir_all(&path).expect("目录可建");
        assert_eq!(
            platform.read_record(&path).expect("目录可回答"),
            RecordEntry::NotARecoveryFile
        );
    }

    #[test]
    fn a_fifo_at_the_record_path_is_not_a_record_and_does_not_block() {
        let platform = host();
        let directory = fixture("fifo");
        let path = directory.join("record");
        let name = std::ffi::CString::new(path.as_os_str().as_encoded_bytes()).expect("路径无 NUL");
        let made = unsafe { libc::mkfifo(name.as_ptr(), 0o600) };
        assert_eq!(made, 0, "FIFO 可建");

        // 在独立线程里调用，并用有界等待把“打开 FIFO 被阻塞”变成断言失败。
        // 不能用 thread::scope：作用域退出会等待这个永远阻塞的线程。超时后直接
        // panic，测试进程结束时由 OS 关闭描述符；JoinHandle 丢弃即分离。
        let (sender, receiver) = std::sync::mpsc::channel();
        let reader = std::thread::spawn(move || {
            sender
                .send(platform.read_record(&path))
                .expect("测试接收端仍在等待");
        });
        let result = receiver
            .recv_timeout(std::time::Duration::from_secs(2))
            .unwrap_or_else(|_| {
                panic!("FIFO 读取超过 2 秒：打开路径必须带 O_NONBLOCK，且不能等待写入端")
            });
        if let Err(error) = reader.join() {
            panic!("FIFO 读取线程 panic：{error:?}");
        }
        assert_eq!(
            result.expect("FIFO 可回答"),
            RecordEntry::NotARecoveryFile,
            "FIFO 不算记录，也不能把读取挂住"
        );
    }

    #[test]
    fn records_list_without_a_target_enumerates_every_state_record() {
        let base = fixture("global-records");
        let state_home = base.join("xdg");
        let state = state_home.join("diskedit");
        let tmp = base.join("tmp");
        std::fs::create_dir_all(state.join("images/aa")).expect("aa 记录目录可建");
        std::fs::create_dir_all(state.join("images/bb")).expect("bb 记录目录可建");
        std::fs::create_dir_all(&tmp).expect("临时目录可建");
        let mut aa_record = diskedit_core::record::MAGIC.to_vec();
        aa_record.extend_from_slice(b"-aa-damaged-payload");
        let mut bb_record = diskedit_core::record::MAGIC.to_vec();
        bb_record.extend_from_slice(b"-bb-damaged-payload");
        std::fs::write(state.join("images/aa/record"), aa_record).expect("aa 可写");
        std::fs::write(state.join("images/bb/record"), bb_record).expect("bb 可写");

        let (code, stdout, stderr) = records_list_without_target(&state_home, &tmp);
        assert_eq!(code, 0, "损坏行仍可列出且不是条目读取失败：{stderr}");
        let document: serde_json::Value =
            serde_json::from_str(stdout.trim()).expect("输出一个 JSON 文档");
        assert_eq!(document["complete"], true, "{document}");
        let records = document["records"].as_array().expect("records 数组");
        assert_eq!(records.len(), 2, "两个状态目录都必须被枚举：{document}");
        let paths: Vec<&str> = records
            .iter()
            .map(|record| record["path"].as_str().expect("路径"))
            .collect();
        assert!(
            paths.iter().any(|path| path.ends_with("/images/aa/record")),
            "{paths:?}"
        );
        assert!(
            paths.iter().any(|path| path.ends_with("/images/bb/record")),
            "{paths:?}"
        );
        assert!(records.iter().all(|record| record["state"] == "damaged"));
        assert!(document["root"].is_null(), "扫描报告沿用 root=None");
        assert_eq!(
            document["scanned"],
            serde_json::Value::String(state.to_string_lossy().into_owned()),
            "{document}"
        );
    }

    #[test]
    fn records_list_without_a_target_completes_for_an_empty_state_root() {
        let base = fixture("global-empty");
        let state_home = base.join("xdg");
        let state = state_home.join("diskedit");
        std::fs::create_dir_all(&state).expect("状态根可建");
        let tmp = base.join("tmp");
        std::fs::create_dir_all(&tmp).expect("临时目录可建");

        let (code, stdout, stderr) = records_list_without_target(&state_home, &tmp);
        assert_eq!(code, 0, "已知空状态根是一次完整枚举：{stderr}");
        let document: serde_json::Value =
            serde_json::from_str(stdout.trim()).expect("输出一个 JSON 文档");
        assert_eq!(document["complete"], true, "{document}");
        assert_eq!(document["records"], serde_json::json!([]), "{document}");
        assert!(document["root"].is_null(), "{document}");
        assert_eq!(
            document["scanned"],
            serde_json::Value::String(state.to_string_lossy().into_owned()),
            "{document}"
        );
    }

    #[test]
    fn records_list_without_a_target_keeps_partial_report_and_exit_for_bad_entry() {
        let base = fixture("global-bad-entry");
        let state_home = base.join("xdg");
        let state = state_home.join("diskedit");
        let key = state.join("images/aa");
        let tmp = base.join("tmp");
        std::fs::create_dir_all(&key).expect("记录目录可建");
        std::fs::create_dir_all(&tmp).expect("临时目录可建");
        let elsewhere = base.join("elsewhere");
        std::fs::write(&elsewhere, b"payload").expect("链接目标可写");
        std::os::unix::fs::symlink(&elsewhere, key.join("record")).expect("链接可建");

        let (code, stdout, stderr) = records_list_without_target(&state_home, &tmp);
        assert_eq!(code, 4, "非普通恢复文件是环境读取失败：{stderr}");
        let document: serde_json::Value =
            serde_json::from_str(stdout.trim()).expect("输出部分 JSON 报告");
        assert_eq!(document["complete"], false, "{document}");
        assert_eq!(document["records"].as_array().expect("数组").len(), 1);
        assert_eq!(document["records"][0]["state"], "not_a_recovery_file");
        assert!(document["error"].is_string(), "{document}");
    }

    #[test]
    fn records_list_without_a_target_refuses_a_missing_state_tree() {
        let base = fixture("global-missing");
        let state_home = base.join("xdg");
        let tmp = base.join("tmp");
        std::fs::create_dir_all(&state_home).expect("XDG 目录可建");
        std::fs::create_dir_all(&tmp).expect("临时目录可建");

        let (code, stdout, stderr) = records_list_without_target(&state_home, &tmp);
        assert_eq!(code, 3, "状态根未建立时不能声称完成枚举：{stderr}");
        assert!(stdout.is_empty(), "失败前不得输出伪造的完整报告：{stdout}");
        assert!(
            stderr.contains("does not exist or is not a directory"),
            "{stderr}"
        );
    }

    #[test]
    fn records_list_without_target_or_state_root_does_not_report_success() {
        let output = crate::support::process::diskedit("record-site")
            .args(["records", "list"])
            .env_remove("XDG_STATE_HOME")
            .env_remove("HOME")
            .env("DISKEDIT_EVIDENCE", "0")
            .output()
            .expect("运行无状态根的 records list");
        let code = output.status.code().unwrap_or(-1);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(code, 3, "没有可枚举状态根必须按拒绝退出：{stderr}");
        assert!(stderr.contains("no state directory"), "{stderr}");
    }

    #[test]
    fn records_list_for_a_target_without_a_state_root_reports_the_real_cause() {
        let base = fixture("list-no-state-root");
        let image = base.join("image.img");
        std::fs::create_dir_all(&base).expect("用例目录可建");
        std::fs::write(&image, [0u8; 4096]).expect("镜像可写");
        let output = crate::support::process::diskedit("record-site")
            .args(["records", "list"])
            .arg(&image)
            .env_remove("XDG_STATE_HOME")
            .env_remove("HOME")
            .env("TMPDIR", base.join("tmp"))
            .env("DISKEDIT_EVIDENCE", "0")
            .output()
            .expect("运行无状态根的目标记录列表");
        let code = output.status.code().unwrap_or(-1);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(code, 3, "没有状态目录按记录不可用拒绝：{stderr}");
        assert!(stderr.contains("no state directory"), "{stderr}");
        assert!(!stderr.contains("no stable identity"), "{stderr}");
        assert!(!stderr.contains("--alias"), "{stderr}");
    }

    /// 跑一次 `records list --root`，返回退出码、标准输出与标准错误。
    fn list_root(root: &std::path::Path) -> (i32, String, String) {
        let output = crate::support::process::diskedit("record-site")
            .args(["records", "list", "--root"])
            .arg(root)
            .output()
            .expect("命令可运行");
        (
            output.status.code().unwrap_or(-1),
            String::from_utf8_lossy(&output.stdout).into_owned(),
            String::from_utf8_lossy(&output.stderr).into_owned(),
        )
    }

    #[test]
    fn scanning_reports_a_linked_record_as_not_a_recovery_file() {
        let directory = fixture("scan-link");
        let key = directory.join("images").join("aa");
        std::fs::create_dir_all(&key).expect("目录可建");
        let target = directory.join("elsewhere");
        std::fs::write(&target, b"payload").expect("目标可写");
        std::os::unix::fs::symlink(&target, key.join("record")).expect("链接可建");
        let (code, stdout, stderr) = list_root(&directory);
        assert_eq!(code, 4, "链接不能被报告成完整扫描：{stderr}");
        assert!(stderr.contains("is not a recovery file"), "{stderr}");
        let document: serde_json::Value =
            serde_json::from_str(stdout.trim()).expect("部分扫描仍输出一个 JSON 文档");
        assert_eq!(document["complete"], false, "{document}");
        assert!(
            document["error"]
                .as_str()
                .is_some_and(|error| error.contains("not a regular recovery file")),
            "{document}"
        );
        assert_eq!(document["records"][0]["state"], "not_a_recovery_file");
        assert!(document["records"][0]["id"].is_null());
        assert!(document["records"][0]["bytes"].is_null());
    }

    #[test]
    fn scanning_root_reports_a_regular_record_as_complete_json() {
        let directory = fixture("scan-complete");
        let key = directory.join("images").join("aa");
        std::fs::create_dir_all(&key).expect("目录可建");
        std::fs::write(key.join("record"), b"payload").expect("记录可写");

        let (code, stdout, stderr) = list_root(&directory);
        assert_eq!(code, 0, "完整遍历且条目可读才成功：{stderr}");
        assert!(stderr.is_empty(), "成功扫描不应报告遍历错误：{stderr}");
        let document: serde_json::Value =
            serde_json::from_str(stdout.trim()).expect("完整扫描输出一个 JSON 文档");
        assert_eq!(document["complete"], true, "{document}");
        assert_eq!(document["records"].as_array().expect("数组").len(), 1);
        assert!(document.get("error").is_none(), "{document}");
    }

    #[test]
    fn scanning_reports_a_regular_record() {
        let directory = fixture("scan-regular");
        let key = directory.join("images").join("aa");
        std::fs::create_dir_all(&key).expect("目录可建");
        std::fs::write(key.join("record"), b"payload").expect("记录可写");
        let (code, _stdout, stderr) = list_root(&directory);
        assert_eq!(code, 0, "普通记录必须能列出：{stderr}");
    }

    #[test]
    fn a_parent_swapped_for_a_link_is_refused_by_every_operation() {
        let platform = host();
        let base = fixture("swap");
        let real = base.join("real");
        let other = base.join("other");
        std::fs::create_dir_all(&real).expect("记录目录可建");
        std::fs::create_dir_all(&other).expect("替身目录可建");
        std::fs::write(real.join("record"), b"original").expect("原记录可写");
        std::fs::write(other.join("record"), b"decoy").expect("替身记录可写");

        // 检查之后、动作之前，父目录被换成指向别处的链接。
        std::fs::rename(&real, base.join("moved")).expect("移走真目录");
        #[cfg(unix)]
        std::os::unix::fs::symlink(&other, &real).expect("父目录换成链接");

        let through_link = real.join("record");
        assert_eq!(
            platform.read_record(&through_link).expect("读记录"),
            RecordEntry::NotARecoveryFile,
            "父目录是链接时不能读记录"
        );
        assert!(
            platform.write_record(&through_link, b"evil").is_err(),
            "父目录是链接时不能写记录"
        );
        assert!(
            platform.remove_record(&through_link).is_err(),
            "父目录是链接时不能删记录"
        );
        assert!(
            platform
                .rename_record(&through_link, &base.join("renamed"))
                .is_err(),
            "父目录是链接时不能改名记录"
        );
        assert_eq!(
            std::fs::read(other.join("record")).expect("替身记录可读"),
            b"decoy",
            "被拒绝的动作不能改动链接目标"
        );
        assert_eq!(
            std::fs::read(base.join("moved").join("record")).expect("原记录可读"),
            b"original",
            "被拒绝的动作不能改动原记录"
        );
    }

    #[test]
    fn write_remove_and_rename_stay_inside_the_record_directory() {
        let platform = host();
        let directory = fixture("mutate");
        let first = directory.join("record");
        let second = directory.join("record.1.abandoned");

        platform.write_record(&first, b"one").expect("写记录");
        platform.rename_record(&first, &second).expect("改名记录");
        assert_eq!(
            platform.read_record(&second).expect("读记录"),
            RecordEntry::Contents(b"one".to_vec())
        );
        assert_eq!(
            platform.read_record(&first).expect("读记录"),
            RecordEntry::Absent
        );

        platform.remove_record(&second).expect("删记录");
        assert_eq!(
            platform.read_record(&second).expect("读记录"),
            RecordEntry::Absent
        );
        let leftovers: Vec<String> = crate::support::top_level_entries(&directory)
            .iter()
            .filter_map(|path| {
                path.file_name()
                    .map(|name| name.to_string_lossy().into_owned())
            })
            .collect();
        assert!(leftovers.is_empty(), "不应留下临时文件：{leftovers:?}");
    }
}
