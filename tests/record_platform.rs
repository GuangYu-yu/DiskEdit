//! 记录位置的宿主分类：普通文件（含硬链接）是可读记录，socket/符号链接不是。

// AF_UNIX 套接字与符号链接只有 unix 有；本档在其它平台为空。
#![cfg(unix)]

use std::os::unix::net::UnixListener;
use std::path::Path;

use diskedit::platform::host;
use diskedit::platform::{RecordEntry, RecordStore};

fn scratch(name: &str) -> std::path::PathBuf {
    let base = Path::new("target/fixtures/record-platform").join(name);
    drop(std::fs::remove_dir_all(&base));
    std::fs::create_dir_all(&base).expect("用例目录可建");
    base
}

#[test]
fn a_hard_link_is_read_as_the_same_record() {
    let base = scratch("hardlink");
    let record = base.join("record");
    std::fs::write(&record, b"record-bytes").expect("记录可写");
    let link = base.join("link");
    std::fs::hard_link(&record, &link).expect("硬链接可建");

    assert_eq!(
        host().read_record(&record).expect("记录可读"),
        RecordEntry::Contents(b"record-bytes".to_vec())
    );
    assert_eq!(
        host().read_record(&link).expect("硬链接可读"),
        RecordEntry::Contents(b"record-bytes".to_vec()),
        "硬链接与记录共享 inode，必须按同一份字节认定"
    );
}

#[test]
fn a_socket_is_not_a_recovery_file() {
    let base = scratch("socket");
    let path = base.join("record");
    let _socket = UnixListener::bind(&path).expect("socket 可绑定");
    assert_eq!(
        host().read_record(&path).expect("socket 可分类"),
        RecordEntry::NotARecoveryFile
    );
}

#[test]
fn an_absent_entry_is_reported_as_absent() {
    let base = scratch("absent");
    assert_eq!(
        host()
            .read_record(&base.join("record"))
            .expect("缺席可分类"),
        RecordEntry::Absent
    );
}

#[test]
fn a_symlink_is_not_followed_as_a_record() {
    let base = scratch("symlink");
    let real = base.join("real");
    std::fs::write(&real, b"record-bytes").expect("记录可写");
    let link = base.join("record");
    std::os::unix::fs::symlink(&real, &link).expect("符号链接可建");
    assert_eq!(
        host().read_record(&link).expect("符号链接可分类"),
        RecordEntry::NotARecoveryFile,
        "记录位置不跟随符号链接"
    );
}
