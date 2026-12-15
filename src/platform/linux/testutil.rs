//! 平台单元测试共用的临时根。
//!
//! 各子模块的测试都要一个只属于本次运行的目录；这里只提供这一件事，
//! 不引入任何被产品代码看到的形状。

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

static NEXT_ROOT: AtomicU64 = AtomicU64::new(0);

/// 建立一个本次运行独占的临时目录；同名旧目录不属于当前测试，绝不删除。
pub(super) fn temporary_root(tag: &str) -> PathBuf {
    let sequence = NEXT_ROOT.fetch_add(1, Ordering::Relaxed);
    let root =
        std::env::temp_dir().join(format!("diskedit-{tag}-{}-{sequence}", std::process::id()));
    std::fs::create_dir(&root).expect("临时根可建立");
    root
}
