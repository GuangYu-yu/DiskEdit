//! Unix 宿主共享的系统细节。
//!
//! 受信目录、子进程环境、loop 设备名与页大小都是 POSIX 宿主假设，只允许出现
//! 在这个子树；中立的写入区间判据仍留在 `platform::execution`。

pub mod process;

/// 宿主内存页大小；`sysconf` 失败时回退到所有支持架构共有的 4096。
pub fn page_size() -> u64 {
    // SAFETY: sysconf 只读进程/系统常量，无失败写回。
    let value = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
    if value > 0 { value as u64 } else { 4096 }
}
