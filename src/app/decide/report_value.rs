//! 只读报告的值：判定层产出，报告层渲染。
//!
//! 这些结构只含事实与已算好的结论，不含 argv、路径格式化或系统调用；JSON 字段名
//! 由报告层决定。

use std::path::PathBuf;

use diskedit_core::fs::{ContentKind, Program};

use crate::platform::Occupancy;

use super::plan::step::Step;

/// 一次只读判定的报告。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Report {
    Layout(LayoutReport),
    Show(RecordSiteReport),
    Records(RecordsReport),
    Check(CheckQuery),
    Resize(ResizePreview),
    Add(AddPreview),
}

/// `resize --dry-run` 的计算预览：只给区间与文件系统动作，不写任何字节。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResizePreview {
    pub partition: u32,
    pub start_lba: u64,
    pub old_end_lba: u64,
    pub new_end_lba: u64,
    pub sector_size: u64,
    /// 文件系统动作；`None` 表示本次只改表（`--no-fs` 或无文件系统）。
    pub filesystem: Option<ContentKind>,
    /// 动作是扩容还是收缩。
    pub grow: bool,
}

/// `layout` 的整盘视图。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LayoutReport {
    pub label: LayoutLabel,
    pub damaged: bool,
    pub sector_size: u64,
    pub size_bytes: u64,
    pub disk_guid: Option<String>,
    pub last_part: Option<u32>,
    pub partitions: Vec<LayoutPartition>,
}

/// 表形态的展示名。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LayoutLabel {
    Gpt,
    Mbr,
    None,
}

impl LayoutLabel {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Gpt => "gpt",
            Self::Mbr => "mbr",
            Self::None => "none",
        }
    }
}

/// 一个分区的展示视图。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LayoutPartition {
    pub number: u32,
    pub first_lba: u64,
    pub last_lba: u64,
    pub size_bytes: u64,
    pub type_text: String,
    pub content: ContentKind,
    pub name: String,
}

/// `records show` 的现场视图。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RecordSiteReport {
    pub evidence: Option<PathBuf>,
    pub record: RecordVerdict,
    pub occupancy: Occupancy,
}

/// `add --dry-run` 的落位预览：只给新分区将落在哪，不写任何字节。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AddPreview {
    pub partition: u32,
    extent: LbaExtent,
    pub sector_size: u64,
}

/// 首末 LBA 已按 `start <= end` 排好的闭区间。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LbaExtent {
    start: u64,
    end: u64,
}

impl LbaExtent {
    /// 由判定层已经校验的首末 LBA 构造；倒置边界在构造期即被拒绝。
    pub fn new(start: u64, end: u64) -> Result<Self, InvertedExtent> {
        if start > end {
            return Err(InvertedExtent { start, end });
        }
        Ok(Self { start, end })
    }

    pub const fn start(self) -> u64 {
        self.start
    }

    pub const fn end(self) -> u64 {
        self.end
    }

    /// 闭区间包含的扇区数。
    pub const fn sectors(self) -> u64 {
        self.end - self.start + 1
    }
}

/// 预览区间的起点大于终点。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InvertedExtent {
    pub start: u64,
    pub end: u64,
}

impl AddPreview {
    pub fn new(
        partition: u32,
        start_lba: u64,
        end_lba: u64,
        sector_size: u64,
    ) -> Result<Self, InvertedExtent> {
        Ok(Self {
            partition,
            extent: LbaExtent::new(start_lba, end_lba)?,
            sector_size,
        })
    }

    pub const fn start_lba(&self) -> u64 {
        self.extent.start()
    }

    pub const fn end_lba(&self) -> u64 {
        self.extent.end()
    }

    /// 预览区间包含的扇区数；区间已在构造期保证不倒置。
    pub const fn sectors(&self) -> u64 {
        self.extent.sectors()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn add_preview_rejects_an_inverted_extent() {
        let error = AddPreview::new(1, 10, 9, 512).expect_err("倒置区间不得构造");
        assert_eq!(error.start, 10);
        assert_eq!(error.end, 9);
        let preview = AddPreview::new(1, 9, 10, 512).expect("顺序区间应成立");
        assert_eq!(preview.sectors(), 2);
    }
}

/// 记录文件的存在与可读性。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RecordVerdict {
    /// 目标给不出记录目录的键，没有可检查的记录位置。
    Unresolved {
        why: String,
    },
    Absent,
    Present {
        bytes: u64,
        decoded: String,
    },
}

/// `records` 的列表视图。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RecordsReport {
    pub root: Option<PathBuf>,
    pub records: Vec<RecordEntry>,
    pub scanned: Option<PathBuf>,
    pub complete: bool,
}

/// 一条记录的摘要。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RecordEntry {
    pub id: String,
    pub path: PathBuf,
    pub bytes: u64,
    pub decoded: String,
}

/// `check` 的执行请求。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CheckQuery {
    pub program: Program,
    pub partition: u32,
    pub content: ContentKind,
    pub target: CheckTarget,
}

/// 检查目标在宿主上的形态。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CheckTarget {
    /// 整盘块设备上的第 N 个分区，执行前解析为分区设备节点。
    PartitionDevice { disk: PathBuf, number: u32 },
    /// 镜像内的一段：执行前绑定为临时块设备。
    ImageRegion {
        path: PathBuf,
        offset: u64,
        len: u64,
    },
}

/// 把一份只读判定包装成 `Report` 决策。
pub fn decision(report: Report, steps: Vec<Step>) -> super::Decision {
    super::Decision::Report {
        plan: super::Plan::read_only(steps),
        report,
    }
}
