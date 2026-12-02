//! 版本字符串：CI 通过 `DISKEDIT_VERSION` 注入发布版本，本地构建回落到清单中的占位值。

/// 编译期写入二进制的版本。
pub const VERSION: &str = env!("DISKEDIT_VERSION");
