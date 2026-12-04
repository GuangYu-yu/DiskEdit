//! 平台单元测试共用的临时根。
//!
//! 各子模块的测试都要一个带进程号、可重复清理的目录；这里只提供这一件事，
//! 不引入任何被产品代码看到的形状。

use std::path::PathBuf;

/// 建立一个以 `tag` 与进程号区分的临时目录，先清掉同名残留。
pub(super) fn temporary_root(tag: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!("diskedit-{tag}-{}", std::process::id()));
    drop(std::fs::remove_dir_all(&root));
    std::fs::create_dir_all(&root).expect("临时根可建立");
    root
}
