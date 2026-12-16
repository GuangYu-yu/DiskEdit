//! 文件系统档案表：识别种类、内容类别、能力矩阵与程序序列。

pub mod attrs;
pub mod catalog;
pub mod geometry;
pub mod profile;
pub mod program;

pub use attrs::{UuidSupport, label_problem, label_program, uuid_program, uuid_support};
pub use catalog::{
    Arg, ArgSpec, LOSETUP_STEP, LVM_LV_EXTEND, LVM_LV_REPORT, LVM_PV_REPORT, LVM_PV_RESIZE,
    LVM_VG_REPORT, LabelParse, LabelReadback, MOUNT_STEP, MinSizeParse, MountNeed, MoveRepair,
    OnlineGrow, ProbeTarget, Profile, PropertyArg, PropertyTemplate, SWAP_REBUILD_STEP,
    ShrinkFloor, ShrinkPrecondition, SizeParse, SizeReadback, Step, Support, UMOUNT_STEP,
    UuidParse, UuidRead, UuidWrite, Verb, lvm_observation_programs, mkfs_invocation, online_grow,
    online_shrink, profile,
};
pub use geometry::{
    ext_geometry, leading_field, ntfs_cluster_size, ntfs_current_size, probe_geometry, xfs_geometry,
};
pub use profile::{ContentKind, FsKind, MkfsKind};
pub use program::{Access, Determinism, LvmArgumentError, LvmPositional, Program, ProgramKind};
