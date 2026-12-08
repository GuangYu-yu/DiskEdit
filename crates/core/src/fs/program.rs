//! 外部程序身份。
//!
//! 这里只记录"要做这件事需要哪个程序"，不记录可执行名、路径、参数拼装或调用
//! 方式。程序表按执行顺序摆放，是档案表的一部分，不是第二份能力清单；平台实现
//! 负责把身份映射到具体可执行文件。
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
/// 新增程序只在 [`declare_programs!`] 的调用处加一行；枚举变体、`Program` 常量、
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
            | Self::Mkswap => Determinism::Nondeterministic,
            Self::E2fsck
            | Self::Resize2fs
            | Self::Dumpe2fs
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
}
