//! 只读报告的值：判定层产出，报告层渲染。
//!
//! 这些结构只含事实与已算好的结论，不含 argv、路径格式化或系统调用；JSON 字段名
//! 由报告层决定。

use std::path::PathBuf;

use diskedit_core::fs::{ContentKind, Program};
use diskedit_core::table::LbaExtent;

use crate::app::observe::table::CoexistingTableIssue;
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
    /// 主视图之外同时观察到的另一表族损伤或读故障；主视图分区列表仍保留。
    pub coexisting_issues: Vec<CoexistingTableIssue>,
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

impl AddPreview {
    pub fn new(partition: u32, extent: LbaExtent, sector_size: u64) -> Self {
        Self {
            partition,
            extent,
            sector_size,
        }
    }

    pub const fn start_lba(&self) -> u64 {
        self.extent.start()
    }

    pub const fn end_lba(&self) -> u64 {
        self.extent.end()
    }

    /// 预览区间包含的扇区数；`LbaExtent` 保证首末顺序。
    pub const fn sectors(&self) -> u64 {
        self.extent.sectors()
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
        /// 是否为带已记录游标、尚无表原像的可续跑搬移记录（`release` 无 waiver 不放行）。
        cursor_resumable: bool,
    },
}

/// `records` 的列表视图。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RecordsReport {
    pub root: Option<PathBuf>,
    pub records: Vec<RecordEntry>,
    pub scanned: Option<PathBuf>,
    pub complete: bool,
    /// 条目读取失败的首要原因；目录遍历不完整本身不填写它。
    pub error: Option<String>,
}

/// 一条记录在列表中的结构状态。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RecordEntryState {
    /// 字节可读且记录结构可完整解码。
    Valid,
    /// 字节可读，但记录结构损坏或无法解码。
    Damaged,
    /// 记录使用其它格式标识，或记录声明的目标与当前目标不符。
    Foreign,
    /// 目录项存在，但内容读不出来或读取时已消失。
    Unreadable,
    /// 路径上不是普通记录文件。
    NotRecoveryFile,
}

impl RecordEntryState {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Valid => "valid",
            Self::Damaged => "damaged",
            Self::Foreign => "foreign",
            Self::Unreadable => "unreadable",
            Self::NotRecoveryFile => "not_a_recovery_file",
        }
    }

    /// 不是可正常消费的有效记录；具体原因由 `state` 区分。
    pub const fn damaged(self) -> bool {
        !matches!(self, Self::Valid)
    }
}

/// 一条记录的摘要。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RecordEntry {
    /// 字节可读时为记录字节的 SHA-256 前缀；读取失败时为 `None`。
    pub id: Option<String>,
    pub path: PathBuf,
    /// 成功读取的字节数；读取失败时为 `None`，不把未知伪装成 0。
    pub bytes: Option<u64>,
    pub state: RecordEntryState,
    /// 非有效记录为 true；损坏、外来、不可读与非普通文件由 `state` 细分。
    pub damaged: bool,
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
#[derive(Clone, Debug)]
pub enum CheckTarget {
    /// 整盘块设备上的第 N 个分区，执行前解析为分区设备节点。
    PartitionDevice {
        disk: PathBuf,
        /// 快照时整盘的稳定身份；必须与执行时打开的整盘一致。
        disk_identity: Option<diskedit_core::fingerprint::Fingerprint>,
        number: u32,
        /// 快照表中该分区的字节起点与长度；执行时内核分区几何必须一致。
        start: u64,
        len: u64,
    },
    /// 镜像内的一段：执行前绑定为临时块设备。
    ImageRegion {
        path: PathBuf,
        /// 快照时镜像文件的稳定身份；绑定后必须与 loop 承载对象一致。
        identity: Option<diskedit_core::fingerprint::Fingerprint>,
        offset: u64,
        len: u64,
    },
}

fn same_snapshot_identity(
    left: Option<diskedit_core::fingerprint::Fingerprint>,
    right: Option<diskedit_core::fingerprint::Fingerprint>,
) -> bool {
    match (left, right) {
        (None, None) => true,
        (Some(left), Some(right)) => {
            left.strength() == right.strength()
                && left.is_declared() == right.is_declared()
                && left.bytes() == right.bytes()
        }
        _ => false,
    }
}

impl PartialEq for CheckTarget {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (
                Self::PartitionDevice {
                    disk: left_disk,
                    disk_identity: left_identity,
                    number: left_number,
                    start: left_start,
                    len: left_len,
                },
                Self::PartitionDevice {
                    disk: right_disk,
                    disk_identity: right_identity,
                    number: right_number,
                    start: right_start,
                    len: right_len,
                },
            ) => {
                left_disk == right_disk
                    && same_snapshot_identity(*left_identity, *right_identity)
                    && left_number == right_number
                    && left_start == right_start
                    && left_len == right_len
            }
            (
                Self::ImageRegion {
                    path: left_path,
                    identity: left_identity,
                    offset: left_offset,
                    len: left_len,
                },
                Self::ImageRegion {
                    path: right_path,
                    identity: right_identity,
                    offset: right_offset,
                    len: right_len,
                },
            ) => {
                left_path == right_path
                    && same_snapshot_identity(*left_identity, *right_identity)
                    && left_offset == right_offset
                    && left_len == right_len
            }
            _ => false,
        }
    }
}

impl Eq for CheckTarget {}

/// 把一份只读判定包装成 `Report` 决策。
pub fn decision(report: Report, steps: Vec<Step>) -> super::Decision {
    super::Decision::Report {
        plan: super::Plan::read_only(steps),
        report,
    }
}
