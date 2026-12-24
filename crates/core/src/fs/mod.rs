//! 文件系统档案表：识别种类、内容类别、能力矩阵与程序序列。

pub mod attrs;
pub mod catalog;
pub mod geometry;
pub mod profile;
pub mod program;

pub use attrs::{FsLabel, LabelChannel, UuidSupport, label_program, uuid_program, uuid_support};
pub use catalog::{
    Arg, ArgSpec, CONTENT_TYPE_READ, CheckExitClass, CheckExitContract, CheckGrammar, CheckRules,
    ExpandError, LOSETUP_STEP, LVM_LV_EXTEND, LVM_LV_REPORT, LVM_PV_REPORT, LVM_PV_RESIZE,
    LVM_VG_REPORT, LabelParse, LabelReadback, MOUNT_STEP, MinSizeParse, MountNeed, MoveRepair,
    OnlineGrow, OperandError, ProbeTarget, Profile, PropertyArg, PropertyTemplate,
    SWAP_REBUILD_STEP, ShrinkFloor, ShrinkPrecondition, SizeParse, SizeReadback, Step, Support,
    TypeReadback, UMOUNT_STEP, UuidParse, UuidRead, UuidWrite, Verb, check_rules,
    filesystem_resize_programs, label_programs, literal_operand, lvm_grow_chain_programs,
    lvm_observation_programs, lvm_shrink_programs, mkfs_invocation, mkfs_programs,
    online_filesystem_programs, online_grow, online_shrink, path_operand, profile,
    swap_rebuild_programs, target_operand, uuid_programs,
};
pub use geometry::{
    ext_geometry, leading_field, ntfs_cluster_size, ntfs_current_size, probe_geometry, xfs_geometry,
};
pub use profile::{ContentKind, FsKind, MkfsKind, filesystem_from_type_token};
pub use program::{Access, Determinism, LvmArgumentError, LvmPositional, Program, ProgramKind};
