//! 文件系统只读尺寸探针的输出解析。
//!
//! 判定层的阶段续跑与执行层的写后回读共用这些函数：同一份 `dumpe2fs`、
//! `ntfsinfo`、`btrfs` 与 `xfs_growfs -n` 输出不能在两层得到不同尺寸。

pub(crate) use diskedit_core::fs::geometry::{
    ext_geometry, leading_field, ntfs_cluster_size, ntfs_current_size, xfs_geometry,
};
