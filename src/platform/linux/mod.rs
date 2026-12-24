//! Linux 端口实现。
//!
//! 每个角色一个文件：目标是 `target` 的 `TargetIo`，占用是 `occupancy` 的
//! `OccupancyProbe`，挂载与内核视图是 `mount` 的 `MountControl`，外部程序是
//! `tools` 的 `ToolRunner`，记录是 `record` 的 `RecordStore`，宿主环境（目录生命周期
//! 与载体入口）是 `host` 的 `HostEnvironment`。共享的 sysfs 与 `/proc` 解析分别在
//! `blkdev` 与 `procfs` 里，角色文件不互相复制这些原语。
//!
//! 只有本子树出现系统调用、虚拟文件系统路径与具体可执行名；上层看到的是
//! [`crate::platform::Platform`] 与 [`crate::platform::TargetHandle`] 的中立形状。

mod blkdev;
mod host;
pub(super) mod mount;
mod occupancy;
mod procfs;
mod record;
mod target;
mod tools;

#[cfg(test)]
mod testutil;

pub mod carrier;

/// Linux 宿主端口。
#[derive(Debug, Default)]
pub struct LinuxPlatform;

impl crate::platform::PlatformRole for LinuxPlatform {}

impl crate::platform::Platform for LinuxPlatform {}

/// 小写十六进制，用于给临时目录取不冲突的后缀与展示 UUID。
pub(super) fn hex(bytes: &[u8]) -> String {
    let mut text = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        text.push_str(&format!("{byte:02x}"));
    }
    text
}
