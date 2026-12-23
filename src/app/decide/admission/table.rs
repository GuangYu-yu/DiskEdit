//! 所有表写命令共用的表几何写前准入。
//!
//! 表视图形态、写格式阻断与 GPT 主备分歧都在这里合成一个拒绝结论；镜像与块设备
//! 走同一入口，不能只在镜像的占用推断分支里拒绝。

use crate::app::observe::snapshot::{PartitionUsageFacts, Probe};
use crate::app::observe::table::TableView;

use super::super::Refusal;

/// 表写前的统一准入；`None` 表示表视图不存在，由调用方按命令语义处理。
///
/// 表结构、步长、分歧与保护 MBR 之外的表阻断文案只来自 `TableView::write_blocker`。
/// 未采纳副本可能隐藏表外分区（`divergence_blocker`）且分区占用集为 `Unknown` 时，
/// 单独归为占用不完整的 `OccupancyUnknown`；分区占用已枚举时同样由 `write_blocker`
/// 给出 `TableDamaged` 拒绝，不维护第二套表结构判据。
pub(crate) fn admit_table_write(
    view: &TableView,
    partitions: &Probe<Vec<PartitionUsageFacts>>,
) -> Option<Refusal> {
    match view {
        TableView::None => None,
        TableView::Damaged { why, .. } => Some(Refusal::TableDamaged { why: why.clone() }),
        TableView::Gpt(_) | TableView::Mbr(_) => {
            if view.divergence_blocker().is_some()
                && let Probe::Unknown { why: unknown } = partitions
            {
                return Some(Refusal::OccupancyUnknown {
                    why: format!("the target's partition usage is incomplete: {unknown}"),
                });
            }
            view.write_blocker()
                .map(|why| Refusal::TableDamaged { why })
        }
    }
}
