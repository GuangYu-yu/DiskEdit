//! 文件系统只读尺寸探针的输出解析。
//!
//! 判定层的阶段续跑与执行层的写后回读共用这些函数：同一份 `dumpe2fs`、
//! `ntfsinfo`、`btrfs` 与 `xfs_growfs -n` 输出不能在两层得到不同尺寸。

/// ext 探针的块数与块大小。
pub(crate) fn ext_geometry(stdout: &str) -> Option<(u64, u64)> {
    let mut count = None;
    let mut size = None;
    for line in stdout.lines() {
        if let Some(rest) = line.strip_prefix("Block count:") {
            count = rest.split_whitespace().next().and_then(|t| t.parse().ok());
        } else if let Some(rest) = line.strip_prefix("Block size:") {
            size = rest.split_whitespace().next().and_then(|t| t.parse().ok());
        }
    }
    count.zip(size)
}

/// XFS 探针 `data` 行的块大小与块数。
pub(crate) fn xfs_geometry(text: &str) -> Option<(u64, u64)> {
    text.lines().find_map(|line| {
        let mut tokens = line.split_whitespace();
        if tokens.next()? != "data" {
            return None;
        }
        let mut blocks = None;
        let mut block_size = None;
        for token in tokens {
            if let Some(value) = token.strip_prefix("blocks=") {
                blocks = value.trim_end_matches(',').parse().ok();
            }
            if let Some(value) = token.strip_prefix("bsize=") {
                block_size = value.trim_end_matches(',').parse().ok();
            }
        }
        Some((blocks?, block_size?))
    })
}

/// 只接受行首的 `name` 加空白再加十进制数，避免命中 btrfs 备份/设备同名字段。
pub(crate) fn leading_field(text: &str, name: &str) -> Option<u64> {
    text.lines().find_map(|line| {
        let rest = line.strip_prefix(name)?;
        let first = rest.chars().next()?;
        if !first.is_ascii_whitespace() {
            return None;
        }
        rest.split_whitespace().next()?.parse().ok()
    })
}

/// NTFS 卷信息的 `Current volume size`。
pub(crate) fn ntfs_current_size(text: &str) -> Option<u64> {
    text.lines().find_map(|line| {
        let rest = line.trim().strip_prefix("Current volume size:")?;
        rest.split_whitespace().next()?.parse().ok()
    })
}

/// NTFS 卷信息的 `Cluster size`。
pub(crate) fn ntfs_cluster_size(text: &str) -> Option<u64> {
    text.lines().find_map(|line| {
        let (name, rest) = line.trim().split_once(':')?;
        if name.trim() != "Cluster size" {
            return None;
        }
        rest.split_whitespace().next()?.parse().ok()
    })
}
