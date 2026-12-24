//! 外部程序身份。
//!
//! 这里记录"要做这件事需要哪个程序"，以及 LVM 位置参数的类别与安全校验；
//! 不记录可执行名、受信路径、通用参数拼装或调用方式。程序表按执行顺序摆放，
//! 是档案表的一部分，不是第二份能力清单；平台负责把身份映射到具体可执行文件。
//!
//! [`Program`] 是不透明句柄：外部只能从 core 的档案或 [`Program::from_kind`]
//! 取得身份，无法直接构造。身份的种类由公开的 [`ProgramKind`] 表达，供平台做
//! "身份到可执行名"的翻译与测试核对。

/// 程序对目标的访问方式。
///
/// 由程序身份唯一决定，调用点不能自行声明：写类工具无论带什么旗标都按写类处理，
/// 只读探针不会因为被放进写链就获得写权限。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Access {
    /// 只读：不改变目标字节，也不改变内核视图。
    ReadOnly,
    /// 写目标字节。
    WritesTarget,
    /// 改变目标之外的状态（内核分区视图、loop 绑定、挂载）。
    WritesExternalState,
}

/// LVM 命令在 `--` 之后的位置参数类别。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LvmPositional {
    /// 只读 `pvs` 参数或报表设备字段使用的路径：绝对路径或以 `dev/` 开头的设备路径。
    Device,
    /// 写类工具（`pvresize`/`lvextend`）位置参数或报表 `lv_path` 使用的绝对设备路径。
    AbsoluteDevice,
    /// 不含选项前缀、控制字符与路径分隔符的 VG/LV 名称。
    Volume,
}

/// LVM 参数模板与运行时值的分隔、目标缺失或位置值不安全。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LvmArgumentError {
    /// 缺少 `--`，无法区分静态选项与外部提供的目标。
    MissingSeparator,
    /// `--` 后没有显式目标。
    MissingTarget,
    /// 该程序没有登记 LVM 位置参数类别。
    NotLvm,
    /// 卷名不安全。
    UnsafeVolume(String),
    /// 设备路径不安全。
    InvalidDevice(String),
}

impl std::fmt::Display for LvmArgumentError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::MissingSeparator => {
                f.write_str("refusing to run LVM without an end-of-options separator")
            }
            Self::MissingTarget => f.write_str("refusing to run LVM without its explicit target"),
            Self::NotLvm => f.write_str("program has no LVM positional-argument description"),
            Self::UnsafeVolume(value) => write!(
                f,
                "LVM report field volume argument is not a safe volume name: {value:?} — refusing to pass it to the tool"
            ),
            Self::InvalidDevice(value) => write!(
                f,
                "LVM device argument is not a valid device path for its role (expected an absolute device path under the device directory or a dev/-prefixed report device per role): {value:?} — refusing to pass it to the tool"
            ),
        }
    }
}

impl std::error::Error for LvmArgumentError {}

/// 同一程序以相同参数重跑是否必然得到相同字节。
///
/// 建卷与重建 swap 会写入当前时间、随机 UUID 等，重跑得到不同字节；检查、扩缩与
/// 打标签只由输入决定。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Determinism {
    /// 输出只由输入决定。
    Deterministic,
    /// 输出含时间、随机源等不可复现成分。
    Nondeterministic,
}

/// 程序身份声明表：一行一个身份，由这一张表派生种类枚举、句柄常量、全集与计数。
///
/// 新增程序只在 `declare_programs!` 的调用处加一行；枚举变体、`Program` 常量、
/// `ALL` 与 `COUNT` 都从这一行生成，不允许在别处另抄一份。
macro_rules! declare_programs {
    ($($name:ident),+ $(,)?) => {
        /// 外部程序身份的种类。
        ///
        /// 只是身份标签，不携带可执行名与参数；平台按它做名称翻译，测试按它核对。
        #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
        pub enum ProgramKind {
            $($name),+
        }

        impl ProgramKind {
            /// 身份种类总数；由声明表的行数算出，不写字面数量。
            pub const COUNT: usize = declare_programs!(@count $($name),+);
        }

        #[allow(non_upper_case_globals)]
        impl Program {
            $(pub(crate) const $name: Self = Self(ProgramKind::$name);)+

            /// 全部程序，用于名称唯一性检查与可执行名核对。
            pub const ALL: [Program; ProgramKind::COUNT] = [
                $(Self::$name),+
            ];

            /// 程序身份已登记齐全；计数由全集表的行数算出。
            pub const COUNT: usize = ProgramKind::COUNT;
        }
    };
    (@count $($name:ident),+) => {
        declare_programs!(@count_step 0usize, $($name),+)
    };
    (@count_step $n:expr,) => { $n };
    (@count_step $n:expr, $_:ident $(, $rest:ident)*) => {
        declare_programs!(@count_step $n + 1, $($rest),*)
    };
}

/// 档案表引用的外部程序身份。
///
/// 字段私有：外部不能直接构造，只能从 core 的档案步骤或 [`Program::from_kind`]
/// 取得。这样"按内容种类选哪个程序"的能力事实只有 core 一处能形成。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Program(ProgramKind);

declare_programs! {
    E2fsck,
    Resize2fs,
    Dumpe2fs,
    Mke2fs,
    Tune2fs,
    Ntfsresize,
    Ntfsfix,
    Ntfslabel,
    FsckF2fs,
    ResizeF2fs,
    XfsGrowfs,
    XfsRepair,
    XfsAdmin,
    Btrfs,
    Btrfstune,
    Fatresize,
    Fatlabel,
    FsckVfat,
    Exfatlabel,
    FsckExfat,
    Mkswap,
    Swaplabel,
    Pvs,
    Lvs,
    Vgs,
    Pvresize,
    Lvextend,
    MkfsVfat,
    MkfsExfat,
    MkfsNtfs,
    MkfsXfs,
    MkfsBtrfs,
    MkfsF2fs,
    Mount,
    Umount,
    Losetup,
    Sfdisk,
    Partx,
    Blkid,
}

impl LvmPositional {
    /// 外部报告字段或命令位置值是否符合这一类参数的语法。
    pub fn value_is_valid(self, value: &str) -> bool {
        match self {
            Self::Device => valid_device(value),
            Self::AbsoluteDevice => valid_absolute_device(value),
            Self::Volume => valid_identifier(value),
        }
    }
}

impl Program {
    /// 身份种类。
    pub const fn kind(self) -> ProgramKind {
        self.0
    }

    /// 由身份种类构造句柄。外部测试与平台翻译用它取得具体身份。
    pub const fn from_kind(kind: ProgramKind) -> Self {
        Self(kind)
    }

    /// 该程序对目标的访问方式。
    pub const fn access(self) -> Access {
        self.0.access()
    }

    /// 该程序的退出码是否表示达成预期。
    pub const fn exit_is_clean(self, code: i32) -> bool {
        self.0.exit_is_clean(code)
    }

    /// 同参重跑是否必然得到相同字节。
    pub const fn determinism(self) -> Determinism {
        self.0.determinism()
    }

    /// LVM 程序在 `--` 之后接收绝对设备路径、只读设备参数还是卷名；其他程序返回 `None`。
    pub const fn lvm_positional(self) -> Option<LvmPositional> {
        match self.0 {
            ProgramKind::Pvs => Some(LvmPositional::Device),
            ProgramKind::Pvresize | ProgramKind::Lvextend => Some(LvmPositional::AbsoluteDevice),
            ProgramKind::Lvs | ProgramKind::Vgs => Some(LvmPositional::Volume),
            ProgramKind::E2fsck
            | ProgramKind::Resize2fs
            | ProgramKind::Dumpe2fs
            | ProgramKind::Mke2fs
            | ProgramKind::Tune2fs
            | ProgramKind::Ntfsresize
            | ProgramKind::Ntfsfix
            | ProgramKind::Ntfslabel
            | ProgramKind::FsckF2fs
            | ProgramKind::ResizeF2fs
            | ProgramKind::XfsGrowfs
            | ProgramKind::XfsRepair
            | ProgramKind::XfsAdmin
            | ProgramKind::Btrfs
            | ProgramKind::Btrfstune
            | ProgramKind::Fatresize
            | ProgramKind::Fatlabel
            | ProgramKind::FsckVfat
            | ProgramKind::Exfatlabel
            | ProgramKind::FsckExfat
            | ProgramKind::Mkswap
            | ProgramKind::Swaplabel
            | ProgramKind::MkfsVfat
            | ProgramKind::MkfsExfat
            | ProgramKind::MkfsNtfs
            | ProgramKind::MkfsXfs
            | ProgramKind::MkfsBtrfs
            | ProgramKind::MkfsF2fs
            | ProgramKind::Mount
            | ProgramKind::Umount
            | ProgramKind::Losetup
            | ProgramKind::Sfdisk
            | ProgramKind::Partx
            | ProgramKind::Blkid => None,
        }
    }

    /// 校验 LVM 静态选项之后的外部目标，防止选项注入与非设备值进入工具 argv。
    pub fn validate_lvm_arguments(self, args: &[String]) -> Result<(), LvmArgumentError> {
        let Some(kind) = self.lvm_positional() else {
            return Err(LvmArgumentError::NotLvm);
        };
        let separator = args
            .iter()
            .position(|argument| argument == "--")
            .ok_or(LvmArgumentError::MissingSeparator)?;
        let positional = &args[separator + 1..];
        if positional.is_empty() {
            return Err(LvmArgumentError::MissingTarget);
        }
        for value in positional {
            let valid = match kind {
                LvmPositional::Device => valid_device(value),
                LvmPositional::AbsoluteDevice => valid_absolute_device(value),
                LvmPositional::Volume => valid_identifier(value),
            };
            if !valid {
                return Err(match kind {
                    LvmPositional::Device | LvmPositional::AbsoluteDevice => {
                        LvmArgumentError::InvalidDevice(value.clone())
                    }
                    LvmPositional::Volume => LvmArgumentError::UnsafeVolume(value.clone()),
                });
            }
        }
        Ok(())
    }
}

fn valid_identifier(value: &str) -> bool {
    !value.is_empty()
        && !value.starts_with('-')
        && !value.chars().any(|character| {
            character.is_control() || character.is_whitespace() || character == '/'
        })
}

fn valid_device(value: &str) -> bool {
    if value.is_empty()
        || value
            .chars()
            .any(|character| character.is_control() || character.is_whitespace())
    {
        return false;
    }
    let path = std::path::Path::new(value);
    if !path.is_absolute() && !value.starts_with('/') && !value.starts_with("dev/") {
        return false;
    }
    let trimmed = value.strip_prefix('/').unwrap_or(value);
    path.file_name().is_some()
        && !trimmed.is_empty()
        && trimmed
            .split(['/', '\\'])
            .all(|part| !part.is_empty() && part != "." && part != "..")
}

/// 写工具与 `lv_path` 只接受设备目录下的绝对路径，不接受报表省略前导 `/` 的 `dev/` 形态。
fn valid_absolute_device(value: &str) -> bool {
    let Some(rest) = value.strip_prefix('/') else {
        return false;
    };
    if !rest.starts_with("dev/")
        || value.chars().any(|character| {
            character.is_control() || character.is_whitespace() || character == '\\'
        })
    {
        return false;
    }
    let path = std::path::Path::new(value);
    path.is_absolute()
        && path.file_name().is_some()
        && rest
            .split('/')
            .all(|part| !part.is_empty() && part != "." && part != "..")
}

impl ProgramKind {
    /// 该程序对目标的访问方式。写类工具因此无法在不持写令牌的调用点被执行。
    pub const fn access(self) -> Access {
        match self {
            Self::Dumpe2fs | Self::Blkid | Self::Pvs | Self::Lvs | Self::Vgs => Access::ReadOnly,
            Self::Losetup | Self::Sfdisk | Self::Partx | Self::Mount | Self::Umount => {
                Access::WritesExternalState
            }
            Self::E2fsck
            | Self::Resize2fs
            | Self::Mke2fs
            | Self::Tune2fs
            | Self::Ntfsresize
            | Self::Ntfsfix
            | Self::Ntfslabel
            | Self::FsckF2fs
            | Self::ResizeF2fs
            | Self::XfsGrowfs
            | Self::XfsRepair
            | Self::XfsAdmin
            | Self::Btrfs
            | Self::Btrfstune
            | Self::Fatresize
            | Self::Fatlabel
            | Self::FsckVfat
            | Self::Exfatlabel
            | Self::FsckExfat
            | Self::Mkswap
            | Self::Swaplabel
            | Self::Pvresize
            | Self::Lvextend
            | Self::MkfsVfat
            | Self::MkfsExfat
            | Self::MkfsNtfs
            | Self::MkfsXfs
            | Self::MkfsBtrfs
            | Self::MkfsF2fs => Access::WritesTarget,
        }
    }

    /// 该程序的退出码是否表示达成预期。
    ///
    /// 检查器把"检查并修复"的退出码也算成功：`e2fsck` 的 1、2 表示已修复，
    /// 不能当成失败。其余程序只接受 0。
    pub const fn exit_is_clean(self, code: i32) -> bool {
        match self {
            Self::E2fsck => code >= 0 && code <= 2,
            Self::Resize2fs
            | Self::Dumpe2fs
            | Self::Mke2fs
            | Self::Tune2fs
            | Self::Ntfsresize
            | Self::Ntfsfix
            | Self::Ntfslabel
            | Self::FsckF2fs
            | Self::ResizeF2fs
            | Self::XfsGrowfs
            | Self::XfsRepair
            | Self::XfsAdmin
            | Self::Btrfs
            | Self::Btrfstune
            | Self::Fatresize
            | Self::Fatlabel
            | Self::FsckVfat
            | Self::Exfatlabel
            | Self::FsckExfat
            | Self::Mkswap
            | Self::Swaplabel
            | Self::Pvs
            | Self::Lvs
            | Self::Vgs
            | Self::Pvresize
            | Self::Lvextend
            | Self::MkfsVfat
            | Self::MkfsExfat
            | Self::MkfsNtfs
            | Self::MkfsXfs
            | Self::MkfsBtrfs
            | Self::MkfsF2fs
            | Self::Mount
            | Self::Umount
            | Self::Losetup
            | Self::Sfdisk
            | Self::Partx
            | Self::Blkid => code == 0,
        }
    }

    /// 同参重跑是否必然得到相同字节。
    pub const fn determinism(self) -> Determinism {
        match self {
            Self::Mke2fs
            | Self::MkfsVfat
            | Self::MkfsExfat
            | Self::MkfsNtfs
            | Self::MkfsXfs
            | Self::MkfsBtrfs
            | Self::MkfsF2fs
            | Self::Mkswap
            // 这些工具的身份写入口含随机生成形式（tune2fs -U random、xfs_admin -U generate、
            // btrfstune -u、ntfslabel --new-serial），同参重跑不保证得到相同字节。
            | Self::Tune2fs
            | Self::XfsAdmin
            | Self::Btrfstune
            | Self::Ntfslabel => Determinism::Nondeterministic,
            Self::E2fsck
            | Self::Resize2fs
            | Self::Dumpe2fs
            | Self::Ntfsresize
            | Self::Ntfsfix
            | Self::FsckF2fs
            | Self::ResizeF2fs
            | Self::XfsGrowfs
            | Self::XfsRepair
            | Self::Btrfs
            | Self::Fatresize
            | Self::Fatlabel
            | Self::FsckVfat
            | Self::Exfatlabel
            | Self::FsckExfat
            | Self::Swaplabel
            | Self::Pvs
            | Self::Lvs
            | Self::Vgs
            | Self::Pvresize
            | Self::Lvextend
            | Self::Mount
            | Self::Umount
            | Self::Losetup
            | Self::Sfdisk
            | Self::Partx
            | Self::Blkid => Determinism::Deterministic,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_program_identity_is_registered() {
        assert_eq!(Program::ALL.len(), Program::COUNT);
    }

    #[test]
    fn lvm_positional_kind_and_argument_validation_follow_program_identity() {
        assert_eq!(Program::Pvs.lvm_positional(), Some(LvmPositional::Device));
        for program in [Program::Pvresize, Program::Lvextend] {
            assert_eq!(
                program.lvm_positional(),
                Some(LvmPositional::AbsoluteDevice)
            );
        }
        for program in [Program::Lvs, Program::Vgs] {
            assert_eq!(program.lvm_positional(), Some(LvmPositional::Volume));
        }
        assert_eq!(Program::Mkswap.lvm_positional(), None);

        let valid = vec!["--".to_owned(), "/dev/sda3".to_owned()];
        Program::Pvresize
            .validate_lvm_arguments(&valid)
            .expect("设备路径应通过");
        let injected = vec!["--".to_owned(), "--setphysicalvolumesize".to_owned()];
        assert!(matches!(
            Program::Pvresize.validate_lvm_arguments(&injected),
            Err(LvmArgumentError::InvalidDevice(_))
        ));
        assert_eq!(
            Program::Lvs.validate_lvm_arguments(&["vg".to_owned()]),
            Err(LvmArgumentError::MissingSeparator)
        );
        assert_eq!(
            Program::Lvs.validate_lvm_arguments(&["--".to_owned()]),
            Err(LvmArgumentError::MissingTarget)
        );
        for bad in [
            "dev/../etc/passwd",
            "/dev/../etc/passwd",
            "/dev/sda 3",
            "dev/sda3/",
            "relative/image",
            "/dev//sda3",
        ] {
            assert!(
                Program::Pvresize
                    .validate_lvm_arguments(&["--".to_owned(), bad.to_owned()])
                    .is_err(),
                "{bad:?} must be refused as a device path"
            );
        }
        assert!(
            Program::Pvresize
                .validate_lvm_arguments(&["--".to_owned(), "dev/vg0/root".to_owned()])
                .is_err()
        );
        assert!(
            Program::Pvs
                .validate_lvm_arguments(&["--".to_owned(), "dev/vg0/root".to_owned()])
                .is_ok()
        );
        assert_eq!(
            Program::Mkswap.validate_lvm_arguments(&valid),
            Err(LvmArgumentError::NotLvm)
        );
    }

    #[test]
    fn every_program_declares_an_access_and_a_determinism() {
        // 注册表的每一行都必须落在两类里：访问方式决定是否需要写令牌，
        // 确定性决定重跑能否被当作同一结果的来源。
        for program in Program::ALL {
            let access = program.access();
            let determinism = program.determinism();
            assert!(
                matches!(
                    access,
                    Access::ReadOnly | Access::WritesTarget | Access::WritesExternalState
                ),
                "{program:?} 没有访问方式"
            );
            assert!(
                matches!(
                    determinism,
                    Determinism::Deterministic | Determinism::Nondeterministic
                ),
                "{program:?} 没有确定性分类"
            );
        }
        // 只读探针不写目标；建卷与重建 swap 含不可复现成分。
        assert_eq!(Program::Dumpe2fs.access(), Access::ReadOnly);
        assert_eq!(Program::Resize2fs.access(), Access::WritesTarget);
        assert_eq!(Program::Mount.access(), Access::WritesExternalState);
        assert_eq!(Program::Mke2fs.determinism(), Determinism::Nondeterministic);
        assert_eq!(Program::Resize2fs.determinism(), Determinism::Deterministic);
    }

    #[test]
    fn programs_that_can_generate_random_identities_are_not_deterministic() {
        for program in [
            Program::Tune2fs,
            Program::XfsAdmin,
            Program::Btrfstune,
            Program::Ntfslabel,
        ] {
            assert_eq!(
                program.determinism(),
                Determinism::Nondeterministic,
                "{program:?} has invocations that generate a random identity"
            );
        }
    }

    #[test]
    fn lvm_write_tools_refuse_dev_prefixed_positional_targets() {
        for program in [Program::Pvresize, Program::Lvextend] {
            for value in ["dev/vg0/root", "dev/sda3", "vg0/root", "data"] {
                let args = vec!["--".to_owned(), value.to_owned()];
                assert!(
                    program.validate_lvm_arguments(&args).is_err(),
                    "{program:?} must refuse non-absolute positional target {value:?}"
                );
            }
            for value in [
                "/dev/vg0/root",
                "/dev/sda3",
                "/dev//vg0/root",
                "/dev/",
                "/dev/../etc/passwd",
                "/dev/vg0/./root",
            ] {
                let args = vec!["--".to_owned(), value.to_owned()];
                let expected_ok = matches!(value, "/dev/vg0/root" | "/dev/sda3");
                assert_eq!(
                    program.validate_lvm_arguments(&args).is_ok(),
                    expected_ok,
                    "{program:?} positional {value:?} admission mismatch"
                );
            }
        }
        assert!(
            Program::Pvs
                .validate_lvm_arguments(&["--".to_owned(), "dev/sda3".to_owned()])
                .is_ok(),
            "read-only pvs keeps dev/-prefixed report device form"
        );
    }
}
