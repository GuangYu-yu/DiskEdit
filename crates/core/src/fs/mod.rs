//! 文件系统档案表：识别种类、内容类别、能力矩阵与程序序列。

pub mod attrs;
pub mod catalog;
pub mod profile;
pub mod program;

pub use attrs::{UuidSupport, label_problem, label_program, uuid_program, uuid_support};
pub use catalog::{
    LabelParse, LabelReadback, MountNeed, OnlineGrow, Profile, ShrinkFloor, Support, Verb,
    online_grow, online_shrink, profile,
};
pub use profile::{ContentKind, FsKind, MkfsKind};
pub use program::{Access, Determinism, Program};
