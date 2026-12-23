//! 报告层：判定报告的文本与 JSON 渲染，以及进程退出码。
//!
//! [`render`] 负责 `Report` 中进入统一结论出口的 records、resize、add 等报告；
//! layout 由 CLI 按 `--json` 渲染，show 与 `Report::Check` 也有专门分支。
//! `check --json` 的结构化诊断由 `cli::check` 直接调用 [`json::check`] 生成。
//! 退出码由 [`exit`] 映射。

pub mod exit;
pub mod json;
pub mod text;

use super::decide::report_value::Report;

/// 渲染后的输出。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Rendered {
    Json(String),
    Text(String),
}

/// `layout` 报告的顶层字段；JSON 键与 TEXT 行名都取自这里。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LayoutField {
    Label,
    Damaged,
    SectorSize,
    SizeBytes,
    DiskGuid,
    LastPart,
    Partitions,
    CoexistingIssues,
}

impl LayoutField {
    /// 报告包含的全部顶层字段。
    pub const ALL: [Self; 8] = [
        Self::Label,
        Self::Damaged,
        Self::SectorSize,
        Self::SizeBytes,
        Self::DiskGuid,
        Self::LastPart,
        Self::Partitions,
        Self::CoexistingIssues,
    ];

    /// JSON 对象里的键。
    pub const fn name(self) -> &'static str {
        match self {
            Self::Label => "label",
            Self::Damaged => "damaged",
            Self::SectorSize => "sector_size",
            Self::SizeBytes => "size_bytes",
            Self::DiskGuid => "disk_guid",
            Self::LastPart => "last_part",
            Self::Partitions => "partitions",
            Self::CoexistingIssues => "coexisting_issues",
        }
    }

    /// TEXT 里的行前缀；分区数组以 `partition ` 起行，并存问题无项时省略该前缀行。
    pub const fn text_prefix(self) -> &'static str {
        match self {
            Self::Label => "label:",
            Self::Damaged => "damaged:",
            Self::SectorSize => "sector_size:",
            Self::SizeBytes => "size_bytes:",
            Self::DiskGuid => "disk_guid:",
            Self::LastPart => "last_part:",
            Self::Partitions => "partition ",
            Self::CoexistingIssues => "coexisting_issues:",
        }
    }
}

/// 渲染统一结论出口中的报告；layout/show/check 由 CLI 的专门分支处理。
pub fn render(report: &Report) -> Option<Rendered> {
    match report {
        Report::Layout(_) | Report::Show(_) => None,
        Report::Records(records) => Some(Rendered::Json(json::records(records))),
        Report::Resize(resize) => Some(Rendered::Text(text::resize(resize))),
        Report::Add(preview) => Some(Rendered::Text(text::add_preview(preview))),
        Report::Check(_) => None,
    }
}
