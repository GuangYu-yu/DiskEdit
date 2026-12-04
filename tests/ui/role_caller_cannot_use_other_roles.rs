// 只接收 RecordStore 的调用方不得调用 TargetIo 的打开目标能力。
use diskedit::platform::{RecordStore, TargetHandle};
use std::path::Path;

fn read_only(store: &dyn RecordStore, path: &Path) {
    let _: Option<Vec<u8>> = match store.read_record(path) {
        _ => None,
    };
    let _: Option<Box<dyn TargetHandle>> = store.open_target(path).ok();
}

fn main() {}
