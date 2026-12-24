// 本仓库唯一允许 `unsafe` 的边界：平台层直接对接 FFI（libc / Windows API）。
// 其余层（`app`、纯核）一律由根 crate 的 `#![deny(unsafe_code)]` 禁掉裸 unsafe。
#![allow(unsafe_code)]

//! 宿主端口：上层只通过本模块的中立接口触碰操作系统。
//!
//! 平台选择与具体系统调用只出现在本层；`app` 与纯核不引用任何平台名。
//! 端口只暴露事实与动作：句柄、扇区大小、身份、占用、外部程序与记录根目录。

//! 目录约定：`mod.rs` 只放中立端口与平台选择；每个平台一个子树，系统调用、
//! 虚拟文件系统路径与具体可执行名只出现在对应子树内。新增宿主只加子树并把
//! 它接进 [`host`]，不改上层。

pub mod execution;
pub mod probe;
pub mod state_root;
#[cfg(test)]
pub(crate) mod testing;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub mod unix;

/// 非 Unix 宿主取不到页大小时的回退值：所有支持架构共有的 4 KiB。
///
/// 与使用它的回退函数同受一个 `cfg`：只在非 Unix 目标编译，Unix 目标下不留死常量。
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
const FALLBACK_PAGE_SIZE: u64 = 4096;

/// 非 Unix 宿主的页大小回退。
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub(crate) fn page_size() -> u64 {
    FALLBACK_PAGE_SIZE
}

/// Unix 宿主的页大小查询。
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) fn page_size() -> u64 {
    unix::page_size()
}

use std::fmt;
use std::path::{Path, PathBuf};

use diskedit_core::fingerprint::Fingerprint;
use diskedit_core::fs::{FsKind, Program};
use diskedit_core::geometry::SectorSize;
use diskedit_core::write::{DiskLength, WriteError, WriteRequest, validate_batch};

#[cfg(target_os = "linux")]
pub use linux::LinuxPlatform;
#[cfg(target_os = "macos")]
pub use macos::MacOsPlatform;
#[cfg(target_os = "windows")]
pub use windows::WindowsPlatform;

/// 当前宿主的端口实现。平台选择只在这里发生。
#[cfg(target_os = "linux")]
pub fn host() -> LinuxPlatform {
    LinuxPlatform
}
#[cfg(target_os = "macos")]
pub fn host() -> MacOsPlatform {
    MacOsPlatform
}

#[cfg(target_os = "windows")]
pub fn host() -> WindowsPlatform {
    WindowsPlatform
}

/// 没有专属子树的其他宿主。
#[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
pub fn host() -> UnsupportedPlatform {
    UnsupportedPlatform
}

/// 尚未接入的宿主：每个端口都显式返回 [`PlatformError::NotSupported`]，
/// 不返回空事实、不假装成功。接入某个能力时在对应平台子树里实现它。
pub struct UnsupportedPlatform;

/// 为尚未接入的宿主生成显式"不支持"实现。
macro_rules! unsupported_platform {
    ($ty:ty, $os:literal) => {
        impl $crate::platform::RecordStore for $ty {
            fn state_root(&self) -> Option<std::path::PathBuf> {
                None
            }

            fn is_directory(&self, _path: &std::path::Path) -> bool {
                false
            }

            fn list_record_entries(
                &self,
                _root: &std::path::Path,
                _name: &str,
            ) -> $crate::platform::PlatformResult<$crate::platform::RecordListing> {
                Err($crate::platform::PlatformError::not_supported(concat!(
                    $os,
                    " has no record-directory backend in this build"
                )))
            }

            fn read_record(
                &self,
                _path: &std::path::Path,
            ) -> $crate::platform::PlatformResult<$crate::platform::RecordEntry> {
                Err($crate::platform::PlatformError::not_supported(concat!(
                    $os,
                    " has no record-reading backend in this build"
                )))
            }

            fn write_record(
                &self,
                _path: &std::path::Path,
                _bytes: &[u8],
            ) -> $crate::platform::PlatformResult<()> {
                Err($crate::platform::PlatformError::not_supported(concat!(
                    $os,
                    " has no record-writing backend in this build"
                )))
            }

            fn create_record(
                &self,
                _path: &std::path::Path,
                _bytes: &[u8],
            ) -> $crate::platform::PlatformResult<()> {
                Err($crate::platform::PlatformError::not_supported(concat!(
                    $os,
                    " has no record-creation backend in this build"
                )))
            }

            fn remove_record(
                &self,
                _path: &std::path::Path,
            ) -> $crate::platform::PlatformResult<()> {
                Err($crate::platform::PlatformError::not_supported(concat!(
                    $os,
                    " has no record-removal backend in this build"
                )))
            }

            fn rename_record(
                &self,
                _from: &std::path::Path,
                _to: &std::path::Path,
            ) -> $crate::platform::PlatformResult<()> {
                Err($crate::platform::PlatformError::not_supported(concat!(
                    $os,
                    " has no record-rename backend in this build"
                )))
            }

            fn lock_state(
                &self,
                _path: &std::path::Path,
            ) -> $crate::platform::PlatformResult<Box<dyn $crate::platform::StateLock>> {
                Err($crate::platform::PlatformError::not_supported(concat!(
                    $os,
                    " has no state-lock backend in this build"
                )))
            }
        }

        impl crate::platform::ToolRunner for $ty {
            fn check_arguments(
                &self,
                _program: diskedit_core::fs::Program,
            ) -> &'static [&'static str] {
                &[]
            }

            fn run(
                &self,
                _program: diskedit_core::fs::Program,
                _args: &[String],
                _deadline: std::time::Duration,
            ) -> $crate::platform::Launched<$crate::platform::ToolRun> {
                $crate::platform::Launched::Unstarted(
                    $crate::platform::PlatformError::not_supported(concat!(
                        $os,
                        " has no external-tool backend"
                    )),
                )
            }

            fn tool_available(&self, _program: diskedit_core::fs::Program) -> bool {
                false
            }

            fn tool_name(&self, _program: diskedit_core::fs::Program) -> &'static str {
                "unavailable"
            }

            fn entropy(&self, _len: usize) -> $crate::platform::PlatformResult<Vec<u8>> {
                Err($crate::platform::PlatformError::not_supported(concat!(
                    $os,
                    " has no entropy backend in this build"
                )))
            }
        }

        impl $crate::platform::TargetIo for $ty {
            fn open_target(
                &self,
                _path: &std::path::Path,
            ) -> $crate::platform::PlatformResult<Box<dyn $crate::platform::TargetHandle>> {
                Err($crate::platform::PlatformError::not_supported(concat!(
                    $os,
                    " has no target-opening backend in this build"
                )))
            }

            fn open_target_read_only(
                &self,
                _path: &std::path::Path,
            ) -> $crate::platform::PlatformResult<Box<dyn $crate::platform::TargetHandle>> {
                Err($crate::platform::PlatformError::not_supported(concat!(
                    $os,
                    " has no target-opening backend in this build"
                )))
            }

            fn open_target_direct(
                &self,
                _path: &std::path::Path,
            ) -> $crate::platform::PlatformResult<Box<dyn $crate::platform::TargetHandle>> {
                Err($crate::platform::PlatformError::not_supported(
                    "this platform has no direct-I/O target backend",
                ))
            }

            fn path_kind(&self, _path: &std::path::Path) -> $crate::platform::TargetKind {
                $crate::platform::TargetKind::Other
            }

            fn partition_node_probe(
                &self,
                _path: &std::path::Path,
            ) -> $crate::platform::PlatformResult<bool> {
                Err($crate::platform::PlatformError::not_supported(concat!(
                    $os,
                    " has no partition-node topology backend in this build"
                )))
            }

            fn identity(
                &self,
                _path: &std::path::Path,
            ) -> $crate::platform::PlatformResult<diskedit_core::fingerprint::Fingerprint> {
                Err($crate::platform::PlatformError::not_supported(concat!(
                    $os,
                    " has no target identity backend in this build"
                )))
            }

            fn compare_devices(
                &self,
                _target: &std::path::Path,
                _reported: &std::path::Path,
            ) -> $crate::platform::DeviceMatch {
                $crate::platform::DeviceMatch::Unknown(
                    "this host cannot compare device identities".to_owned(),
                )
            }
        }

        impl $crate::platform::OccupancyProbe for $ty {
            fn occupancy(
                &self,
                _path: &std::path::Path,
            ) -> $crate::platform::PlatformResult<$crate::platform::Occupancy> {
                Err($crate::platform::PlatformError::not_supported(concat!(
                    $os,
                    " has no occupancy backend in this build"
                )))
            }

            fn occupancy_attached_to(
                &self,
                _path: &std::path::Path,
                _handle: &dyn $crate::platform::TargetHandle,
                _request: $crate::platform::OccupancyRequest,
            ) -> $crate::platform::PlatformResult<$crate::platform::Occupancy> {
                Err($crate::platform::PlatformError::not_supported(concat!(
                    $os,
                    " has no occupancy backend in this build"
                )))
            }

            fn minimum_content_bytes(
                &self,
                _path: &std::path::Path,
            ) -> $crate::platform::PlatformResult<Option<u64>> {
                Err($crate::platform::PlatformError::not_supported(concat!(
                    $os,
                    " has no minimum-content-size probe in this build"
                )))
            }

            fn content_occupancy_at(
                &self,
                _path: &std::path::Path,
                _offset: u64,
            ) -> $crate::platform::PlatformResult<$crate::platform::Occupancy> {
                Err($crate::platform::PlatformError::not_supported(concat!(
                    $os,
                    " has no content-occupancy backend in this build"
                )))
            }

            fn partition_occupancy(
                &self,
                _disk: &std::path::Path,
                _number: u32,
            ) -> $crate::platform::PlatformResult<$crate::platform::Occupancy> {
                Err($crate::platform::PlatformError::not_supported(concat!(
                    $os,
                    " has no partition-occupancy backend in this build"
                )))
            }
        }

        impl $crate::platform::MountControl for $ty {
            fn filesystem_ready(&self, _path: &std::path::Path) -> bool {
                false
            }

            fn mount_facts(
                &self,
                _path: &std::path::Path,
            ) -> $crate::platform::PlatformResult<$crate::platform::MountFacts> {
                Err($crate::platform::PlatformError::not_supported(
                    "this host does not resolve mount points",
                ))
            }

            fn device_mount_point(
                &self,
                _device: &std::path::Path,
            ) -> $crate::platform::PlatformResult<Option<std::path::PathBuf>> {
                Err($crate::platform::PlatformError::not_supported(
                    "this host does not resolve a device's mount point",
                ))
            }

            fn verify_online_mount_device(
                &self,
                _facts: &$crate::platform::MountedFacts,
                _disk_rdev: Option<u64>,
            ) -> $crate::platform::PlatformResult<()> {
                Err($crate::platform::PlatformError::not_supported(
                    "this host cannot verify an online mount device",
                ))
            }

            fn partition_mount(
                &self,
                _disk: &std::path::Path,
                _partition: u32,
            ) -> $crate::platform::PlatformResult<$crate::platform::PartitionMount> {
                Err($crate::platform::PlatformError::not_supported(
                    "this host does not resolve partition mounts",
                ))
            }

            fn swap_active(
                &self,
                _disk: &std::path::Path,
                _partition: u32,
            ) -> $crate::platform::PlatformResult<bool> {
                Err($crate::platform::PlatformError::not_supported(
                    "this host does not report active swap",
                ))
            }

            fn resize_partition_live(
                &self,
                _disk: &std::path::Path,
                _partition: u32,
                _start_bytes: u64,
                _len_bytes: u64,
                _expected: diskedit_core::fingerprint::Fingerprint,
            ) -> $crate::platform::PlatformResult<()> {
                Err($crate::platform::PlatformError::not_supported(
                    "this host cannot resize a partition in the kernel view",
                ))
            }

            fn kernel_partition(
                &self,
                _disk: &std::path::Path,
                _partition: u32,
            ) -> $crate::platform::PlatformResult<Option<(u64, u64)>> {
                Err($crate::platform::PlatformError::not_supported(concat!(
                    $os,
                    " has no kernel partition-geometry backend in this build"
                )))
            }

            fn kernel_partitions(
                &self,
                _disk: &std::path::Path,
            ) -> $crate::platform::PlatformResult<Vec<u32>> {
                Err($crate::platform::PlatformError::not_supported(concat!(
                    $os,
                    " has no kernel partition-enumeration backend in this build"
                )))
            }

            fn bind_loop(
                &self,
                _path: &std::path::Path,
                _offset: u64,
                _len: u64,
            ) -> $crate::platform::Launched<$crate::platform::LoopBindOutcome> {
                $crate::platform::Launched::Unstarted(
                    $crate::platform::PlatformError::not_supported(concat!(
                        $os,
                        " has no loop devices"
                    )),
                )
            }

            fn release_loop(
                &self,
                _binding: $crate::platform::LoopBinding,
            ) -> $crate::platform::PlatformResult<()> {
                Err($crate::platform::PlatformError::not_supported(concat!(
                    $os,
                    " has no loop devices to detach"
                )))
            }

            fn verify_loop_binding(
                &self,
                _binding: &$crate::platform::LoopBinding,
                _target: &std::path::Path,
                _expected_target: diskedit_core::fingerprint::Fingerprint,
                _offset: u64,
                _len: u64,
            ) -> $crate::platform::PlatformResult<()> {
                Err($crate::platform::PlatformError::not_supported(concat!(
                    $os,
                    " cannot verify loop backing identity and range in this build"
                )))
            }

            fn open_verified_partition(
                &self,
                _disk: &std::path::Path,
                _expected_disk_rdev: Option<u64>,
                _partition: u32,
                _start: u64,
                _len: u64,
            ) -> $crate::platform::PlatformResult<std::path::PathBuf> {
                Err($crate::platform::PlatformError::not_supported(concat!(
                    $os,
                    " cannot verify a partition node's identity and geometry in this build"
                )))
            }

            fn partition_device(
                &self,
                _disk: &std::path::Path,
                _number: u32,
            ) -> $crate::platform::PlatformResult<std::path::PathBuf> {
                Err($crate::platform::PlatformError::not_supported(concat!(
                    $os,
                    " has no partition-device backend in this build"
                )))
            }
        }

        impl $crate::platform::HostEnvironment for $ty {
            fn carrier(
                &self,
            ) -> $crate::platform::PlatformResult<Option<Box<dyn $crate::platform::Carrier>>> {
                Ok(None)
            }

            fn create_directory_all(
                &self,
                _path: &std::path::Path,
            ) -> $crate::platform::PlatformResult<()> {
                Err($crate::platform::PlatformError::not_supported(concat!(
                    $os,
                    " has no directory backend in this build"
                )))
            }

            fn remove_directory(
                &self,
                _path: &std::path::Path,
            ) -> $crate::platform::PlatformResult<()> {
                Err($crate::platform::PlatformError::not_supported(concat!(
                    $os,
                    " has no directory backend in this build"
                )))
            }

            fn remove_directory_tree(
                &self,
                _path: &std::path::Path,
            ) -> $crate::platform::PlatformResult<()> {
                Err($crate::platform::PlatformError::not_supported(concat!(
                    $os,
                    " has no directory-tree backend in this build"
                )))
            }

            fn temporary_directory(
                &self,
                _tag: &str,
            ) -> $crate::platform::PlatformResult<std::path::PathBuf> {
                Err($crate::platform::PlatformError::not_supported(concat!(
                    $os,
                    " has no temporary-directory backend in this build"
                )))
            }
        }

        impl $crate::platform::PlatformRole for $ty {}

        impl $crate::platform::Platform for $ty {
            // accepted-residual: D-4 — 未接入宿主显式返回不支持，不继承空闲默认体。
        }
    };
}

// 以下路径按宿主能力做环境门控，不在默认测试中运行。
// accepted-residual: D-ENV-WSL — WSL 的挂载与路径语义只在真实 WSL 主机上验证。
// accepted-residual: D-ENV-ROOT — 需要 root 与 loop 设备的端到端路径只在具备该能力的主机上验证。
// accepted-residual: D-ENV-QEMU — 载体与 QEMU 的端到端接管只在具备 bundle 的主机上运行。
unsupported_platform!(UnsupportedPlatform, "this host");

// 平台子树必须在宏定义之后声明：子模块里的裸词宏调用依赖定义先于模块展开。
// 这不是格式偏好，而是 `macro_rules!` 的词法作用域规则。
#[cfg(target_os = "linux")]
pub mod linux;
#[cfg(target_os = "macos")]
pub mod macos;
#[cfg(target_os = "windows")]
pub mod windows;

/// 会写目标的宿主家族。
///
/// 运行期的能力判断与生成的命令参考都读它。新增宿主时先在这里加上名字，
/// 再实现端口；端口不自行声明能写。
pub const WRITING_HOSTS: &[&str] = &["Linux"];

/// 当前构建的宿主名，与 [`WRITING_HOSTS`] 同一命名空间。
pub const fn host_display_name() -> &'static str {
    if cfg!(target_os = "linux") {
        "Linux"
    } else if cfg!(target_os = "macos") {
        "macOS"
    } else if cfg!(target_os = "windows") {
        "Windows"
    } else {
        "other"
    }
}

/// 本构建能否写目标字节与恢复记录。
pub fn host_writes() -> bool {
    WRITING_HOSTS.contains(&host_display_name())
}

/// 端口操作失败。
#[derive(Debug)]
pub enum PlatformError {
    /// 目标或系统调用返回的 I/O 错误。
    Io {
        path: String,
        message: String,
        kind: std::io::ErrorKind,
    },
    /// 正式记录名可能已经出现或删除，但目录持久化同步失败，无法确认最终状态。
    RecordStateUncertain { path: String, message: String },
    /// 本平台不提供该能力。
    NotSupported(String),
    /// 无法解释系统返回的数据。
    Parse(String),
    /// 当前对象不适用该操作。
    NotApplicable(String),
}

impl PlatformError {
    /// 以路径与底层错误构造 I/O 失败。
    pub fn io(path: &Path, error: std::io::Error) -> Self {
        Self::io_with_kind(path, error.kind(), error)
    }

    /// 以显式错误类别构造 I/O 失败；用于原始系统调用已把错误码转成文本的边界。
    pub fn io_with_kind(
        path: &Path,
        kind: std::io::ErrorKind,
        error: impl std::fmt::Display,
    ) -> Self {
        Self::Io {
            path: path.display().to_string(),
            message: error.to_string(),
            kind,
        }
    }

    /// 正式记录目录项的变更已经发出，但无法确认其最终状态。
    pub fn record_state_uncertain(path: &Path, error: impl std::fmt::Display) -> Self {
        Self::RecordStateUncertain {
            path: path.display().to_string(),
            message: error.to_string(),
        }
    }

    /// 下游可按 `NotFound`、`PermissionDenied`、`Interrupted` 等类别分流，不必解析文案。
    pub fn kind(&self) -> Option<std::io::ErrorKind> {
        match self {
            Self::Io { kind, .. } => Some(*kind),
            Self::RecordStateUncertain { .. }
            | Self::NotSupported(_)
            | Self::Parse(_)
            | Self::NotApplicable(_) => None,
        }
    }

    /// O_DIRECT 打开被拒绝：按能力缺口报告；其余错误照常按 I/O 失败带上路径。
    pub fn direct_io(path: &Path, error: std::io::Error) -> Self {
        if matches!(
            error.kind(),
            std::io::ErrorKind::InvalidInput | std::io::ErrorKind::Unsupported
        ) {
            return Self::not_supported(format!(
                "opening the target with O_DIRECT was rejected, which the carrier requires: \
                 {error}"
            ));
        }
        Self::io(path, error)
    }

    /// 本平台不提供该能力。
    pub fn not_supported(why: impl Into<String>) -> Self {
        Self::NotSupported(why.into())
    }

    /// 无法解释系统返回的数据。
    pub fn parse(why: impl Into<String>) -> Self {
        Self::Parse(why.into())
    }

    /// 当前对象不适用该操作。
    pub fn not_applicable(why: impl Into<String>) -> Self {
        Self::NotApplicable(why.into())
    }
}

impl fmt::Display for PlatformError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io { path, message, .. } => {
                write!(f, "{path}: {message}")
            }
            Self::RecordStateUncertain { path, message } => {
                write!(
                    f,
                    "{path}: the record directory entry may have changed but its final state is uncertain: {message}"
                )
            }
            Self::NotSupported(why) | Self::Parse(why) | Self::NotApplicable(why) => {
                f.write_str(why)
            }
        }
    }
}

impl std::error::Error for PlatformError {}

/// 端口调用的结果。
pub type PlatformResult<T> = Result<T, PlatformError>;

/// 一次外部进程或虚拟机来宾启动的阶段化结果。
///
/// `Unstarted` 只允许在子进程或来宾尚未建立时构造（程序缺失、能力不支持、
/// 启动前现场核对拒绝、spawn 系统调用失败、来宾槽位占用或来宾 `prepare` 阶段拒绝）。
/// 一旦 spawn 建立子进程或来宾，之后的任何失败——管道初始化、I/O、超时、握手、
/// 摘要核对或退出码非零——都必须放进 `Started`，不得退回 `Unstarted`。
#[derive(Debug)]
pub enum Launched<T> {
    /// 子进程或来宾未建立。
    Unstarted(PlatformError),
    /// 子进程或来宾已建立，载荷承载启动后的全部结果。
    Started(T),
}

impl<T> Launched<T> {
    /// 子进程或来宾未建立。
    pub fn is_unstarted(&self) -> bool {
        matches!(self, Self::Unstarted(_))
    }

    /// 子进程或来宾已建立。
    pub fn is_started(&self) -> bool {
        matches!(self, Self::Started(_))
    }
}

/// 目标在宿主上的存在形态。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TargetKind {
    /// 普通文件（含镜像）。
    File,
    /// 块设备（整盘或单个分区）。
    BlockDevice,
    /// 其他对象：目录、管道、字符设备等。
    Other,
}

/// 单次外部命令的默认时限。
///
/// 外部文件系统工具在正常输入上远低于这个值；超过即按结局不可知终止，避免一个
/// 卡死的子进程把整个命令永久挂起。需要更短时限的调用点显式传入。
pub const TOOL_DEADLINE: std::time::Duration = std::time::Duration::from_secs(600);

impl TargetKind {
    pub const fn is_block_device(self) -> bool {
        matches!(self, Self::BlockDevice)
    }
}

/// 绑定到已打开句柄的占用查询范围。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OccupancyRequest {
    /// 整目标占用。
    Target,
    /// LVM2 PV 收尾可接受的占用：只有 DM 栈持有的 loop 算可放行。
    Lvm,
    /// 目标在指定内容偏移处的多设备 btrfs 成员身份。
    Content { offset: u64 },
}

/// 目标在宿主上的占用结论。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Occupancy {
    /// 没有任何占用者或占用来源。
    Idle,
    /// 已被占用，附带来源说明。
    ///
    /// 这是 swap、md、loop 或无法归入明确 DM 类别的 holder 等普通占用。
    /// 不得通过解析 `evidence` 文案把它升级为 device-mapper。
    Used { evidence: String },
    /// 只被本宿主或其它挂载命名空间里的挂载占用，没有发现其它 holder。
    ///
    /// 常规写入仍按占用拒绝；在线 resize 的选中分区只见这一种占用时，其挂载点
    /// 由在线路径单独核对。
    Mounted { evidence: String },
    /// 已被完整枚举且明确全部属于 device-mapper 的 holder 链占用。
    ///
    /// 只有平台根据结构化 sysfs holder 路径/名称才能构造这一变体；常规写入
    /// 准入与 [`Occupancy::Used`] 一样拒绝，在线 PV 路径可单独识别它。
    UsedByDeviceMapper { evidence: String },
    /// 是多设备 btrfs 的一个成员：设备本身可能未挂载，但单独写入会破坏整个
    /// 文件系统。这是内容的能力边界，不是"临时被使用者占用"——判定层按内容
    /// 不支持拒绝，用户无需也无法先卸载来绕过。
    MultiDeviceBtrfsMember { evidence: String },
    /// 无法判定，附带原因。
    Unknown { why: String },
}

/// 报表里报出的设备与目标设备的关系。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DeviceMatch {
    Same,
    Different,
    /// 无法证明相同：调用方据此拒绝，而不是当作"不同"。
    Unknown(String),
}

/// 外部程序的一次运行结果。
///
/// 结局是三态而不是"退出码或缺失"：被信号终止、等待失败、输出捕获初始化失败与超时
/// 都属于"结局不可知"，不能被折叠成普通失败，也不能让调用方以为目标一个字节都没动。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ToolRun {
    /// 这次运行的结局。
    pub outcome: ToolOutcome,
    pub stdout: String,
    pub stderr: String,
}

/// 外部程序的结局。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ToolOutcome {
    /// 进程正常退出且退出码为零。
    Succeeded,
    /// 进程正常退出但退出码非零。
    Failed(i32),
    /// 进程没有给出可解释的退出码：被信号终止、等待失败、输出捕获初始化失败或超过时限。
    Indeterminate(IndeterminateReason),
}

/// 结局不可知的原因。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum IndeterminateReason {
    /// 超过命令级时限，进程已被终止。
    TimedOut,
    /// 进程被信号终止，没有退出码。
    Signaled,
    /// 收集进程状态失败。
    WaitFailed(String),
    /// 子进程已经启动，但输出捕获管道初始化失败，无法等待它的退出状态。
    OutputCaptureFailed(String),
}

impl fmt::Display for IndeterminateReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TimedOut => f.write_str("the command exceeded its deadline and was killed"),
            Self::Signaled => f.write_str("the command was terminated by a signal"),
            Self::WaitFailed(why) => write!(f, "the command's exit status is unavailable: {why}"),
            Self::OutputCaptureFailed(why) => write!(
                f,
                "the command started but its output capture could not be prepared: {why}"
            ),
        }
    }
}

impl ToolRun {
    /// 进程是否正常退出且退出码为零。
    pub fn succeeded(&self) -> bool {
        matches!(self.outcome, ToolOutcome::Succeeded)
    }

    /// 结局的一句话描述，供错误文案引用。
    pub fn outcome_text(&self) -> String {
        match &self.outcome {
            ToolOutcome::Succeeded => "succeeded".to_owned(),
            ToolOutcome::Failed(code) => format!("exited with code {code}"),
            ToolOutcome::Indeterminate(reason) => reason.to_string(),
        }
    }
}

/// 一次记录目录枚举的事实。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RecordListing {
    /// 已发现的记录路径；枚举中断时保留中断前的部分。
    pub entries: Vec<PathBuf>,
    /// 目录树是否完整遍历；单条记录能否读取不在这里表达。
    pub complete: bool,
    /// 提前停止的目录读取错误；完整遍历为 `None`。
    pub error: Option<String>,
}

impl RecordListing {
    /// 目录树完整遍历后的列表。
    pub fn complete(entries: Vec<PathBuf>) -> Self {
        Self {
            entries,
            complete: true,
            error: None,
        }
    }
}

impl From<Vec<PathBuf>> for RecordListing {
    fn from(entries: Vec<PathBuf>) -> Self {
        Self::complete(entries)
    }
}

/// 记录位置上是什么。
///
/// "没有记录"与"位置上有别的东西"必须分开：后者说明记录目录被动过，调用方要
/// 按不可信现场处理，而不是当作空目录继续。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RecordEntry {
    /// 位置为空，没有记录。
    Absent,
    /// 位置上是普通文件，附字节。
    Contents(Vec<u8>),
    /// 位置上不是普通文件：符号链接、目录、设备、FIFO、Unix socket 等。
    NotARecoveryFile,
}

/// `losetup` 进程已启动后的绑定结局。
#[derive(Debug)]
pub enum LoopBindOutcome {
    /// 退出码为零且报告了合法的 loop 节点。
    Bound(LoopBinding),
    /// 进程以非零退出码结束；仅凭退出码未核验内核 loop 映射是否残留（工具自身清理失败时可能残留）。
    /// 退出码为零但节点缺失或不可核验属于 Indeterminate。
    Failed(PlatformError),
    /// 进程超时、被信号终止或退出状态不可知：内核 loop 映射可能已经建立。
    ///
    /// 字符串保存已捕获的标准错误详情（可为空）。
    Indeterminate(IndeterminateReason, String),
}

/// 临时绑定到目标的块设备视图；只有后端实际建立的绑定才武装析构兜底。
#[derive(Debug)]
pub struct LoopBinding {
    device: PathBuf,
    armed: bool,
}

impl LoopBinding {
    pub fn device(&self) -> &Path {
        &self.device
    }

    /// 测试替身与事实核对使用的绑定描述；不武装析构兜底，销毁时不启动外部进程。
    /// 绑定的 backing 身份与区间仍由 [`MountControl::verify_loop_binding`] 核对。
    pub fn new(device: PathBuf) -> Self {
        Self {
            device,
            armed: false,
        }
    }

    /// 仅供实际建立 loop 映射的后端构造：析构兜底只负责尽力清理。
    #[cfg(target_os = "linux")]
    pub(crate) fn bound(device: PathBuf) -> Self {
        Self {
            device,
            armed: true,
        }
    }

    /// 显式释放前撤下析构兜底，保证一次绑定只解绑一次。
    #[cfg(target_os = "linux")]
    pub(crate) fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for LoopBinding {
    fn drop(&mut self) {
        if self.armed {
            #[cfg(target_os = "linux")]
            drop(linux::mount::detach_loop_device(&self.device));
        }
    }
}

/// 把一次解绑运行结局映射为解绑结论：纯映射，不执行命令也不回读内核状态。
///
/// 只有进程已启动且退出码为零才证明解绑请求已被内核接受（含 autoclear 延迟释放）；
/// 未启动、非零退出与结局不明都不能证明映射已解除。
#[cfg(any(target_os = "linux", test))]
pub(crate) fn detach_outcome(launched: Launched<ToolRun>, node: &Path) -> PlatformResult<()> {
    match launched {
        Launched::Unstarted(error) => Err(error),
        Launched::Started(run) => match run.outcome {
            ToolOutcome::Succeeded => Ok(()),
            ToolOutcome::Failed(code) => Err(PlatformError::not_applicable(format!(
                "loop detach of {} exited with code {code}: {}",
                node.display(),
                run.stderr.trim()
            ))),
            ToolOutcome::Indeterminate(reason) => {
                let detail = run.stderr.trim();
                let suffix = if detail.is_empty() {
                    String::new()
                } else {
                    format!(": {detail}")
                };
                Err(PlatformError::not_applicable(format!(
                    "loop detach of {} was not confirmed: {reason}{suffix}",
                    node.display()
                )))
            }
        },
    }
}

/// 运行时把目标交给虚拟机载体的入口。
///
/// 只有 Linux 提供实现；其余宿主没有载体时返回 `None`，上层照常走本机路径。
#[cfg(target_os = "linux")]
pub fn worker_entry(args: &[std::ffi::OsString]) -> Option<u8> {
    linux::carrier::worker::invoked(args).then(linux::carrier::worker::run)
}

#[cfg(not(target_os = "linux"))]
pub fn worker_entry(_args: &[std::ffi::OsString]) -> Option<u8> {
    None
}

/// 已经证明是挂载点、且挂载源是某块整盘上分区的挂载事实。
///
/// 字段私有，只有 [`MountedFacts::new`] 一个构造入口；在线挂载设备核对
/// （[`MountControl::verify_online_mount_device`]）只接受这个类型，非挂载点、
/// 整盘挂载源、歧义或无法映射到整盘的 [`MountFacts`] 在调用前就必须被拒绝。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MountedFacts {
    mount_point: PathBuf,
    device: PathBuf,
    disk: PathBuf,
    partition: u32,
}

impl MountedFacts {
    /// 由已经完成挂载点/分区/整盘归类的事实建立挂载结论。
    pub fn new(mount_point: PathBuf, device: PathBuf, disk: PathBuf, partition: u32) -> Self {
        Self {
            mount_point,
            device,
            disk,
            partition,
        }
    }

    pub fn mount_point(&self) -> &Path {
        &self.mount_point
    }

    pub fn device(&self) -> &Path {
        &self.device
    }

    pub fn disk(&self) -> &Path {
        &self.disk
    }

    pub fn partition(&self) -> u32 {
        self.partition
    }
}

/// 一个挂载点反查出的挂载事实。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MountFacts {
    /// 路径是挂载点，挂载源是某块整盘上的分区。
    Mounted(MountedFacts),
    /// 路径不是任何挂载点。
    NotMounted,
    /// 挂载源不是分区：整盘、或非块设备的挂载源。
    NotPartition { device: PathBuf },
    /// 同一路径有多条挂载记录，无法确定是哪一条。
    Ambiguous,
    /// 挂载源无法映射到单个整盘。
    Unmapped { why: String },
}

impl MountFacts {
    /// 只有已证明的挂载事实才能进入在线挂载设备核对。
    pub fn mounted(&self) -> Option<&MountedFacts> {
        match self {
            Self::Mounted(facts) => Some(facts),
            Self::NotMounted
            | Self::NotPartition { .. }
            | Self::Ambiguous
            | Self::Unmapped { .. } => None,
        }
    }
}

/// 一个分区在挂载命名空间里的使用情况。
///
/// 占用判定必须取全部可读命名空间：别的命名空间里的挂载同样在用这块分区，只看本
/// 命名空间会把那种占用读成"未挂载"，随后在仍被挂载的盘上写表。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PartitionMount {
    /// 本进程所在的命名空间里挂着，给出唯一挂载点。
    Here { mount_point: PathBuf },
    /// 只在另一个挂载命名空间里挂着；本命名空间既不能用也不能卸。
    Elsewhere {
        mount_point: PathBuf,
        /// 读到记录时所在的进程；取不到命名空间身份时为 `None`。
        pid: Option<u32>,
    },
    /// 任何可读命名空间里都没有挂载。
    NotMounted,
    /// 本命名空间里同一分区有多条挂载记录，无法确定生效层。
    Ambiguous,
}

/// 交给载体的在线扩容请求。载体在来宾里把文件系统撑满所在分区。
#[derive(Clone, Debug)]
pub struct OnlineRequest {
    pub mount_point: PathBuf,
    pub device: PathBuf,
    pub disk: PathBuf,
    pub partition: u32,
    pub filesystem: FsKind,
    /// 分区容量；文件系统应长到这个字节数。
    pub bytes: u64,
    pub sector_size: u64,
    /// 重开整盘路径后必须匹配的计划身份。
    pub planned_identity: Fingerprint,
    /// 计划绑定的目标长度；重开整盘路径后必须保持不变。
    pub known_len: u64,
}

impl PartialEq for OnlineRequest {
    fn eq(&self, other: &Self) -> bool {
        self.mount_point == other.mount_point
            && self.device == other.device
            && self.disk == other.disk
            && self.partition == other.partition
            && self.filesystem == other.filesystem
            && self.bytes == other.bytes
            && self.sector_size == other.sector_size
            && self.planned_identity.source_flags() == other.planned_identity.source_flags()
            && self.planned_identity.bytes() == other.planned_identity.bytes()
            && self.known_len == other.known_len
    }
}

impl Eq for OnlineRequest {}

/// 载体报回的在线扩容结果：来宾回读的文件系统几何。
///
/// ext 必须给出两项具体几何并由宿主核对目标字节数；其他文件系统族在工具成功后
/// 可以只报 `(None, None)`（该家族没有几何回读），给出几何时宿主同样核对。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OnlineReport {
    /// 块数；载体没能读出时为 `None`。
    pub blocks: Option<u64>,
    /// 块大小；载体没能读出时为 `None`。
    pub block_size: Option<u64>,
}

/// 交给载体的整盘离线写入：来宾把各段按绝对偏移写进同一块盘。
///
/// 用于宿主缺块层能力、本机无法安全写表的块设备目标；记录、锁、摘要与退出码都
/// 留在宿主，来宾只落字节并重读分区表。
#[derive(Clone, Debug)]
pub struct DiskWriteRequest {
    disk: PathBuf,
    sector_size: u64,
    writes: Vec<WriteRequest>,
    planned_identity: Fingerprint,
    known_len: u64,
}

impl DiskWriteRequest {
    /// 校验扇区尺寸与整批写入区间，然后建立载体请求。
    pub fn new(
        disk: PathBuf,
        sector_size: u64,
        writes: Vec<WriteRequest>,
        known_len: u64,
        planned_identity: Fingerprint,
    ) -> Result<Self, WriteError> {
        let sector_size = SectorSize::new(sector_size)
            .map_err(|_| WriteError::InvalidSectorSize { sector_size })?;
        if writes.is_empty() {
            return Err(WriteError::EmptyBatch);
        }
        validate_batch(
            &writes,
            DiskLength::Known(known_len),
            Some(sector_size.bytes()),
        )?;
        Ok(Self {
            disk,
            sector_size: sector_size.bytes(),
            writes,
            planned_identity,
            known_len,
        })
    }

    pub fn disk(&self) -> &Path {
        &self.disk
    }

    pub fn sector_size(&self) -> u64 {
        self.sector_size
    }

    pub fn writes(&self) -> &[WriteRequest] {
        &self.writes
    }

    /// 重开路径后必须匹配的计划身份；只供 Linux 载体使用。
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub(in crate::platform) fn planned_identity(&self) -> Fingerprint {
        self.planned_identity
    }

    /// 计划绑定的目标长度；只供 Linux 载体使用。
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub(in crate::platform) fn known_len(&self) -> u64 {
        self.known_len
    }
}

/// 平台角色的共同标记：六个组合角色都继承它，[`Carrier`] 不继承。
///
/// 它让消费侧与结构测试按类型系统识别角色，而不是靠 `Send` 启发或名字排除；
/// 新增非角色 trait 时不会再被误认成角色。
pub trait PlatformRole: Send + Sync {}

/// 虚拟机载体端口：把宿主做不了的在线操作交给来宾。
pub trait Carrier: Send + Sync {
    /// 在来宾里把 `request.device` 上的文件系统撑满分区。
    ///
    /// 返回 [`Launched::Unstarted`] 只表示来宾尚未启动（含目标重开核验、槽位占用、
    /// 参数与扇区核对或 QEMU spawn 失败）；握手、管道、请求下发与结果回读失败一律
    /// 返回 `Launched::Started(Err(..))`。
    fn online_grow(&self, request: &OnlineRequest) -> Launched<PlatformResult<OnlineReport>>;

    /// 在来宾里按绝对偏移写整盘；默认在启动前按"不支持"拒绝。
    fn write_disk(&self, _request: &DiskWriteRequest) -> Launched<PlatformResult<()>> {
        Launched::Unstarted(PlatformError::not_supported(
            "this carrier cannot write a whole disk",
        ))
    }
}

/// 目标的打开方式由具体平台决定，上层只拿到这个按偏移读写的句柄。
pub trait TargetHandle {
    /// 打开时使用的路径。
    fn path(&self) -> &Path;

    /// 打开时读到的字节长度。
    fn len(&self) -> u64;

    /// 目标的宿主形态。
    fn kind(&self) -> TargetKind;

    /// 从已打开的句柄取稳定身份。
    ///
    /// 身份必须由句柄自身（Linux 的 `fstat`、Windows 的文件标识）导出，不允许按
    /// 路径再 `stat` 一次：路径在打开之后可能已指向别的对象。默认实现显式报"不支持"，
    /// 调用方按拒绝处理；不返回空身份、也不静默跳过。
    fn identity(&self) -> PlatformResult<Fingerprint> {
        Err(PlatformError::not_supported(
            "this handle does not expose its identity",
        ))
    }

    /// 底层描述符；只有把已打开对象直接交给子进程的平台提供。
    ///
    /// 能力口，不提供默认实现：句柄必须显式表态——持有宿主描述符的返回描述符，
    /// 不持有的返回 `None`。静默 `None` 会让"可被载体按继承方式转交"这一能力
    /// 无声消失；调用方取不到描述符时据此拒绝，而不是按路径重开。
    /// 描述符归属句柄自身，调用方不关闭、不另存。
    fn raw_fd(&self) -> Option<i32>;

    /// 已打开块设备的内核设备号（Linux `st_rdev`）；普通文件或不支持的后端为 `None`。
    ///
    /// 这是句柄自身的事实，不按路径重新 `stat`。内容设备绑定用它把 gate 打开的
    /// 整盘与随后核验的 sysfs 整盘节点关联起来。
    fn block_device_number(&self) -> Option<u64> {
        None
    }

    /// 句柄报告的逻辑扇区字节数。
    ///
    /// 块设备来自内核；普通文件没有这一事实时为 `None`，调用方按观察层的几何
    /// 上下文决定镜像格式回退，不能把它当成平台事实，也不能在这里直接猜 512。
    fn sector_size(&self) -> Option<u64>;

    /// 目标是否为空。
    fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// 按偏移读取，返回实际读到的字节数。
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> PlatformResult<usize>;

    /// 按偏移写入，返回实际写入的字节数。
    fn write_at(&mut self, offset: u64, buf: &[u8]) -> PlatformResult<usize>;

    /// 提交目标缓存。
    fn barrier(&mut self) -> PlatformResult<()>;

    /// 让内核重读分区表与块设备尺寸；普通文件无事可做。
    fn refresh_partitions(&mut self) -> PlatformResult<()>;
}

/// 记录目录上的独占锁；销毁时释放。
pub trait StateLock {}

/// 恢复记录与状态锁的存储端口。
pub trait RecordStore: PlatformRole {
    /// 记录根目录；宿主没有可写状态目录时返回 `None`。
    fn state_root(&self) -> Option<PathBuf>;

    /// 路径是否为目录。
    fn is_directory(&self, path: &Path) -> bool;

    /// 递归列出记录目录里指定文件名的条目，不进入符号链接目录。
    ///
    /// 根不存在或不可读时返回错误。这是记录位置的唯一目录入口；不存在通用的
    /// "列目录"端口，记录扫描无法改走跟随链接的路径。
    fn list_record_entries(&self, root: &Path, name: &str) -> PlatformResult<RecordListing>;

    /// 读取记录位置。文件不存在返回 [`RecordEntry::Absent`]，不是普通文件返回
    /// [`RecordEntry::NotARecoveryFile`]；只有真的读不到才是 `Err`。
    fn read_record(&self, path: &Path) -> PlatformResult<RecordEntry>;

    /// 以完整内容替换记录位置：同目录临时名落盘并同步后原子改名，半成品不会以
    /// 正式名出现。
    fn write_record(&self, path: &Path, bytes: &[u8]) -> PlatformResult<()>;

    /// 新建记录位置：目标已存在时以 `AlreadyExists` 失败，不改写已有内容。
    ///
    /// 归档等不能覆盖已有位置的写入走这里，存在性检查与创建由后端一次原子完成。
    fn create_record(&self, path: &Path, bytes: &[u8]) -> PlatformResult<()>;

    /// 删除记录位置；不存在视为成功。目录项是否随之落盘由后端决定：POSIX 后端
    /// 同步父目录，Windows 只保证返回时文件已不可见。
    fn remove_record(&self, path: &Path) -> PlatformResult<()>;

    /// 在同一目录内改名：新名要么完整出现，要么完全不出现；目录项落盘同
    /// [`Self::remove_record`]。
    fn rename_record(&self, from: &Path, to: &Path) -> PlatformResult<()>;

    /// 对状态文件取独占锁；离开作用域即释放。
    fn lock_state(&self, path: &Path) -> PlatformResult<Box<dyn StateLock>>;
}

/// ToolRunner 角色端口。
pub trait ToolRunner: PlatformRole {
    /// 运行一个外部程序。程序身份到可执行名与参数的映射留在本层。
    ///
    /// 返回 [`Launched::Unstarted`] 只表示外部进程没有建立（程序不在受信目录或
    /// spawn 失败）；进程一旦建立，管道、超时、等待失败与非零退出都放在
    /// `Launched::Started` 的 [`ToolRun::outcome`] 里。调用方按外层枚举判断阶段，
    /// 不得按 [`PlatformError`] 变体猜测。
    ///
    /// `deadline` 是运行方的义务，不是调用方的美德：实现必须在超过时限时终止
    /// 子进程并在 `Started` 内返回 [`ToolOutcome::Indeterminate`]，而不是无限等待。
    fn run(
        &self,
        program: Program,
        args: &[String],
        deadline: std::time::Duration,
    ) -> Launched<ToolRun>;

    /// 只读检查类程序必须带上的固定旗标（例如 `e2fsck -f -n`）；其他调用为空。
    fn check_arguments(&self, _program: Program) -> &'static [&'static str];

    /// 仅当 `program` 在宿主上可执行时返回真。
    fn tool_available(&self, program: Program) -> bool;

    /// 程序在宿主上的可执行名，用于提示文案。
    fn tool_name(&self, program: Program) -> &'static str;

    /// 宿主随机字节：新表 GUID、临时名后缀等需要不可预测性的位置。
    fn entropy(&self, len: usize) -> PlatformResult<Vec<u8>>;
}

/// TargetIo 角色端口。
pub trait TargetIo: PlatformRole {
    /// 以读写方式打开目标。
    fn open_target(&self, path: &Path) -> PlatformResult<Box<dyn TargetHandle>>;

    /// 以只读方式打开目标。
    fn open_target_read_only(&self, path: &Path) -> PlatformResult<Box<dyn TargetHandle>>;

    /// 以读写方式打开目标，并要求内核绕开页缓存。
    ///
    /// 载体把这个句柄继承给来宾；来宾的写入与宿主的读取不能靠同一份页缓存粘连，
    /// 否则边界处的字节可能看见旧内容。宿主不需要直接 I/O 的路径不走这里。
    fn open_target_direct(&self, path: &Path) -> PlatformResult<Box<dyn TargetHandle>>;

    /// 目标的宿主形态；只读元数据，不打开文件。
    fn path_kind(&self, path: &Path) -> TargetKind;

    /// 本宿主能否写目标字节与恢复记录。
    ///
    /// 只由 [`WRITING_HOSTS`] 派生；端口不另作声明，注入的测试端口可以覆盖它来
    /// 模拟不同宿主。
    fn supports_writes(&self) -> bool {
        host_writes()
    }

    /// 严格的分区节点探测：非块设备返回 `Ok(false)`，块设备无法由设备号与 sysfs
    /// 确认拓扑时返回 `Err`。每个后端与测试替身都必须显式表态，不能把探测失败
    /// 折叠成 `false`。
    fn partition_node_probe(&self, path: &Path) -> PlatformResult<bool>;

    /// 对已打开句柄做严格分区节点探测。默认复用路径探测；能取得句柄元数据的
    /// 平台应覆盖它，避免打开后路径被替换。
    fn partition_node_probe_handle(&self, handle: &dyn TargetHandle) -> PlatformResult<bool> {
        self.partition_node_probe(handle.path())
    }

    /// 目标的稳定身份；镜像取文件对象，块设备取设备本身。
    fn identity(&self, path: &Path) -> PlatformResult<Fingerprint>;

    /// LVM 报表里报出的设备与目标设备是不是同一段存储。
    ///
    /// 每个宿主必须显式表态；证明不了时返回 [`DeviceMatch::Unknown`]，不能把不确定
    /// 当成不同。
    fn compare_devices(&self, _target: &Path, _reported: &Path) -> DeviceMatch;
}

/// OccupancyProbe 角色端口。
pub trait OccupancyProbe: PlatformRole {
    /// 目标的占用结论。
    fn occupancy(&self, path: &Path) -> PlatformResult<Occupancy>;

    /// LVM2 PV 收尾可接受的占用：DM 栈持有镜像的 loop 不算冲突（pvresize 只改 PV
    /// 元数据，持有它的 dm 栈不解析这部分字节）。默认与 [`Self::occupancy`] 相同。
    fn occupancy_for_lvm(&self, path: &Path) -> PlatformResult<Occupancy> {
        self.occupancy(path)
    }

    /// 对已打开句柄代表的对象重新探测占用，而不是按可替换路径重新打开。
    ///
    /// 每个后端必须显式实现：句柄不能提供对象事实时返回 `Unknown` 或错误，
    /// 不得退回路径探测；`request` 选择整目标、LVM 例外或指定偏移的内容探测。
    fn occupancy_attached_to(
        &self,
        path: &Path,
        handle: &dyn TargetHandle,
        request: OccupancyRequest,
    ) -> PlatformResult<Occupancy>;

    /// 只读探针：内容在只读元数据里声明的可收缩下限（字节）。
    ///
    /// 目前只有 btrfs 实现它（本设备已分配字节数）；`None` 表示元数据里读不出下限，
    /// 调用方按探针失败拒绝，不折成"没有下限"。
    fn minimum_content_bytes(&self, _path: &Path) -> PlatformResult<Option<u64>>;

    /// 只读探针：`path` 从 `offset` 开始处内容的多设备 btrfs 成员身份。
    ///
    /// 供镜像里的分区使用：按字节偏移直接读内容元数据，不建立块设备视图、不受
    /// loop 工具影响。没有默认实现：每个宿主必须显式表态，读不了内容元数据的宿主
    /// 返回 `NotSupported`，调用方据此拒绝，不把"没探过"当成空闲。
    fn content_occupancy_at(&self, path: &Path, offset: u64) -> PlatformResult<Occupancy>;

    /// 整盘上第 N 个分区的设备占用，用于 /dev 分区节点缺失时仍核对 holders 与
    /// 内容成员关系。必须从内核拓扑定位该分区；定位或读取失败返回错误或
    /// `Occupancy::Unknown`，不得返回空闲。
    fn partition_occupancy(&self, disk: &Path, number: u32) -> PlatformResult<Occupancy>;
}

/// MountControl 角色端口。
pub trait MountControl: PlatformRole {
    /// 本宿主能否对目标所在的块设备执行分区表与视图操作（BLKPG/BLKRRPART、挂载）。
    ///
    /// 普通文件经 loop 得到分区视图，不受该能力限制；缺能力的宿主不能假装能做，
    /// 没有可用载体时上层据此按"不支持"拒绝，而不是照常执行再得到内核 `EPERM`。
    fn filesystem_ready(&self, path: &Path) -> bool;

    /// 把一个挂载点反查成挂载事实；本平台不做反查时按"不支持"返回。
    fn mount_facts(&self, path: &Path) -> PlatformResult<MountFacts>;

    /// 从一个设备或文件反查它当前唯一的挂载点。
    ///
    /// 未挂载时返回成功且值为 `None`；同一对象挂在多个不同挂载点或无法读取
    /// 挂载表时返回错误，调用方不得把它当成"未挂载"或任取一个挂载点。
    fn device_mount_point(&self, device: &Path) -> PlatformResult<Option<PathBuf>>;

    /// 核对在线挂载来源、已打开整盘与计划分区仍是同一内核对象。
    ///
    /// 参数是已证明的 [`MountedFacts`]：调用方必须先拒绝非挂载点、非分区挂载源
    /// 等其余 [`MountFacts`] 分支，不能把"未挂载"当成功。Linux 实现中，`None`
    /// 表示句柄没有提供整盘设备号，无法证明时不得放行；不支持核对的宿主显式报
    /// `NotSupported`。
    fn verify_online_mount_device(
        &self,
        facts: &MountedFacts,
        disk_rdev: Option<u64>,
    ) -> PlatformResult<()>;

    /// 整盘上第 N 个分区当前的挂载情况，取全部可读挂载命名空间。
    ///
    /// 不能返回空事实猜测"未挂载"：读不出来就是 `Err`，由调用方按未知处理。
    fn partition_mount(&self, _disk: &Path, _partition: u32) -> PlatformResult<PartitionMount>;

    /// 整盘上第 N 个分区是否是活动 swap 区域。
    fn swap_active(&self, _disk: &Path, _partition: u32) -> PlatformResult<bool>;

    /// 让内核把已存在分区的几何改成给定的起点与长度（`BLKPG_RESIZE_PARTITION`）。
    ///
    /// 用于已挂载分区：整盘重读（`BLKRRPART`）在分区被占用时返回 `EBUSY`，只能按
    /// 分区增量调整。实现必须先在同一独立 fd 上重取身份并与 `expected` 比较，不
    /// 足以证明是计划目标时拒绝。缺能力时返回 `NotSupported`，调用方据此落"表已写、
    /// 视图未同步"。
    fn resize_partition_live(
        &self,
        _disk: &Path,
        _partition: u32,
        _start_bytes: u64,
        _len_bytes: u64,
        _expected: Fingerprint,
    ) -> PlatformResult<()>;

    /// 内核当前看到的分区起点与长度（字节）；完整枚举后没有该号码时为 `None`。
    /// 无法完整枚举或无法读取几何时返回 `Err`，调用方不得把它当成“已同步”。
    fn kernel_partition(&self, disk: &Path, partition: u32) -> PlatformResult<Option<(u64, u64)>>;

    /// 枚举整盘在内核视图中实际存在的直接分区号，保留重复号码供上层拒绝。
    ///
    /// Linux 以 `/proc/partitions` 的注册成员记录和 sysfs `partition` 属性共同
    /// 分类直接子项：在册分区缺少可读属性、proc 表无法完整解析或候选身份异常
    /// 都返回 `Err`；已有 `partition` 属性的零长度及添加中候选仍保留。返回
    /// `Err` 表示无法保证枚举完整，调用方必须按 Unknown 拒绝。宿主事实探测没有
    /// 默认体：不支持的后端显式返回 [`PlatformError::NotSupported`]。
    fn kernel_partitions(&self, disk: &Path) -> PlatformResult<Vec<u32>>;

    /// 把文件的字节区间绑定为块设备视图。
    ///
    /// 外层 [`Launched`] 区分 `losetup` 进程是否建立；内层 [`LoopBindOutcome`] 区分
    /// 绑定成功、明确退出非零与结局不明（内核映射可能已建立）。不支持 loop 的宿主
    /// 在 `Unstarted` 返回 `NotSupported`。
    fn bind_loop(&self, path: &Path, offset: u64, len: u64) -> Launched<LoopBindOutcome>;

    /// 显式解除一次临时 loop 绑定并返回解绑是否已被确认。
    ///
    /// 实现必须先撤下 [`LoopBinding`] 的析构兜底再执行一次解绑，不得留下第二次
    /// 析构解绑；只有解绑工具以退出码零结束才算成功（尊重内核 autoclear 语义），
    /// 未启动、非零退出与结局不明一律返回 `Err`。不支持 loop 的后端显式返回
    /// `NotSupported`，不得用默认成功冒充已解绑。
    fn release_loop(&self, binding: LoopBinding) -> PlatformResult<()>;

    /// 核对 loop 节点仍绑定到给定文件对象与精确字节区间。
    ///
    /// 实现必须读取活动映射（Linux 的 `LOOP_GET_STATUS64`）并核对 loop 节点自身；
    /// 不能只比较 backing 路径。证明不了时返回 `Err`，调用方不得启动内容工具。
    /// 测试后端可注入已知事实；生产不支持的平台必须显式返回 `NotSupported`。
    fn verify_loop_binding(
        &self,
        binding: &LoopBinding,
        target: &Path,
        expected_target: Fingerprint,
        offset: u64,
        len: u64,
    ) -> PlatformResult<()>;

    /// 打开并严格核对整盘上的目标分区节点。
    ///
    /// 返回值是已经由本端口打开并核验的节点路径。实现须以打开描述符的 `rdev`
    /// 对照内核 sysfs 中该 disk/partition 的设备号、分区号、起点与长度；不能只
    /// 相信由 `/dev` 盘名拼出的路径。`start`/`len` 是授权内容区间的字节几何。
    /// 不支持这些事实的后端显式返回 `NotSupported`，不得静默放行。
    fn open_verified_partition(
        &self,
        disk: &Path,
        expected_disk_rdev: Option<u64>,
        partition: u32,
        start: u64,
        len: u64,
    ) -> PlatformResult<PathBuf>;

    /// 整盘块设备上第 N 个分区的设备节点。
    ///
    /// 只用于观察与路径展示；执行内容写入前必须走
    /// [`Self::open_verified_partition`]，不能把这里的路径当成已核验对象。
    fn partition_device(&self, disk: &Path, number: u32) -> PlatformResult<PathBuf>;
}

/// 宿主环境能力端口。
///
/// 这个角色描述的是**宿主环境**：一组目录生命周期操作（建立、删除空目录、递归删除、
/// 建立带唯一后缀的临时目录），外加一个载体入口。`carrier()` 是其中唯一与载体相关的
/// 能力——本机就能完成操作的宿主返回 `None`，其余方法照常实现；不提供载体的宿主
/// （如 Windows）同样实现这组目录操作。
pub trait HostEnvironment: PlatformRole {
    /// 当前配置的虚拟机载体；未配置或本平台不提供时为 `None`。
    ///
    /// 不提供载体的宿主必须返回 `None`，而不是报不支持：`None` 就是"走本机路径"，
    /// 调用方据此正常继续。目录相关方法不随这里的结果增减。
    fn carrier(&self) -> PlatformResult<Option<Box<dyn Carrier>>>;

    /// 递归建立目录。
    fn create_directory_all(&self, path: &Path) -> PlatformResult<()>;

    /// 删除一个空目录；不存在时视为成功。
    fn remove_directory(&self, path: &Path) -> PlatformResult<()>;

    /// 递归删除一棵目录树；不存在时视为成功。整棵自有临时根的清理走本口，空临时目录
    /// 走 [`Self::remove_directory`]。没有递归删除后端的宿主显式报不支持，不静默降级。
    fn remove_directory_tree(&self, path: &Path) -> PlatformResult<()>;

    /// 建立一个宿主临时目录，名字带 `tag` 且不与其他调用冲突。
    ///
    /// 后置条件：本次新建的目录在平台有属主/组/其他位语义时**已经**是仅属主可访问
    /// （umask 只会在此基础上继续收窄，不会放宽），否则保持平台默认 ACL。实现必须在
    /// 建立时就带上这个模式，调用方拿到路径后直接使用。名字碰撞导致目录已存在时本口
    /// 不改动其现有权限，靠随机后缀避免。
    fn temporary_directory(&self, tag: &str) -> PlatformResult<PathBuf>;
}

/// 完整宿主端口；需要同时驱动多种平台能力的入口使用它，其他调用方按角色收窄。
pub trait Platform:
    RecordStore + ToolRunner + TargetIo + OccupancyProbe + MountControl + HostEnvironment
{
}

// 尽力删除遗留临时目录的两个入口，共享同一约定：
// ① 清理失败不改变本次操作的结果：调用方已经判定主操作成功或失败，目录残留既不回滚
//    也不提升为错误。
// ② 它们处理的是"目录残留"，不是"仍挂载"：目录必须在卸载成功之后才交给这里删除；
//    仍挂载时由调用方保留目录，入口不负责解挂，也不在挂载状态下删挂载点。
// ③ 清理失败不上报；"清理失败可以忽略"这个决定只在这两个入口做一次。需要知道删除
//    结果的调用点仍直接走端口方法。

/// 尽力删除一个空临时目录；经端口 [`HostEnvironment::remove_directory`] 删除。
pub fn remove_empty_directory_best_effort(platform: &dyn HostEnvironment, path: &Path) {
    drop(platform.remove_directory(path));
}

/// 尽力删除一棵临时目录树；经端口 [`HostEnvironment::remove_directory_tree`] 删除，用于整棵
/// 自有临时根的清理。
pub fn remove_tree_best_effort(platform: &dyn HostEnvironment, path: &Path) {
    drop(platform.remove_directory_tree(path));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn disk_write(offset: u64, len: usize) -> WriteRequest {
        WriteRequest::new(offset, vec![0; len]).expect("非空写请求")
    }

    #[test]
    fn disk_write_request_rejects_overlapping_segments() {
        let writes = vec![disk_write(0, 1024), disk_write(512, 512)];
        let error = DiskWriteRequest::new(
            PathBuf::from("disk"),
            512,
            writes,
            8192,
            Fingerprint::strong([0x42; 32]),
        )
        .expect_err("重叠批次必须拒绝");
        assert!(matches!(error, WriteError::Overlap { offset: 512 }));
    }

    #[test]
    fn disk_write_request_rejects_a_segment_past_the_disk_end() {
        let error = DiskWriteRequest::new(
            PathBuf::from("disk"),
            512,
            vec![disk_write(4096, 512)],
            4096,
            Fingerprint::strong([0x42; 32]),
        )
        .expect_err("越过盘末的写入必须拒绝");
        assert!(matches!(error, WriteError::PastEnd { .. }));
    }

    #[test]
    fn disk_write_request_rejects_an_invalid_sector_size() {
        for sector_size in [0, 513] {
            let error = DiskWriteRequest::new(
                PathBuf::from("disk"),
                sector_size,
                vec![disk_write(0, 512)],
                8192,
                Fingerprint::strong([0x42; 32]),
            )
            .expect_err("非法扇区尺寸必须拒绝");
            assert_eq!(
                error,
                WriteError::InvalidSectorSize { sector_size },
                "sector size {sector_size}"
            );
        }
    }

    #[test]
    fn disk_write_request_rejects_an_empty_batch() {
        let error = DiskWriteRequest::new(
            PathBuf::from("disk"),
            512,
            Vec::new(),
            8192,
            Fingerprint::strong([0x42; 32]),
        )
        .expect_err("空批必须拒绝");
        assert_eq!(error, WriteError::EmptyBatch);
    }

    #[test]
    fn detach_outcome_accepts_only_started_exit_zero() {
        let node = Path::new("/fixture/loop-node");
        let succeeded = ToolRun {
            outcome: ToolOutcome::Succeeded,
            stdout: String::new(),
            stderr: String::new(),
        };
        assert!(detach_outcome(Launched::Started(succeeded), node).is_ok());

        for failed in [
            ToolRun {
                outcome: ToolOutcome::Failed(1),
                stdout: String::new(),
                stderr: "busy".to_owned(),
            },
            ToolRun {
                outcome: ToolOutcome::Indeterminate(IndeterminateReason::TimedOut),
                stdout: String::new(),
                stderr: "stalled".to_owned(),
            },
        ] {
            let error = detach_outcome(Launched::Started(failed), node)
                .expect_err("非零退出与结局不明都不能证明已解绑");
            assert!(
                error.to_string().contains("/fixture/loop-node"),
                "解绑失败必须指明节点：{error}"
            );
        }

        let unstarted = PlatformError::not_supported("losetup missing");
        let unstarted_text = unstarted.to_string();
        let error =
            detach_outcome(Launched::Unstarted(unstarted), node).expect_err("未启动不能证明已解绑");
        assert_eq!(error.to_string(), unstarted_text);
    }

    #[test]
    fn public_loop_binding_is_unarmed_and_drop_is_inert() {
        let binding = LoopBinding::new(PathBuf::from("/fixture/unarmed-loop"));
        assert!(!binding.armed, "公开构造器不得武装析构兜底");
        drop(binding);

        #[cfg(target_os = "linux")]
        {
            let mut real_binding = LoopBinding::bound(PathBuf::from("/fixture/armed-loop"));
            assert!(real_binding.armed, "后端构造器必须武装真实绑定");
            real_binding.disarm();
            assert!(!real_binding.armed, "disarm 必须撤下武装位");
            drop(real_binding);
        }
    }
}
