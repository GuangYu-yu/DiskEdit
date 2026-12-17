//! 所有表写命令共用的表几何写前准入。
//!
//! 表视图形态、写格式阻断与 GPT 主备分歧都在这里合成一个拒绝结论；镜像与块设备
//! 走同一入口，不能只在镜像的占用推断分支里拒绝。

use crate::app::observe::snapshot::{PartitionUsageFacts, Probe};
use crate::app::observe::table::TableView;

use super::super::Refusal;

/// 表写前的几何准入；`None` 表示表视图不存在，由调用方按命令语义处理。
///
/// 主备分歧且未采纳副本带未覆盖区间时，镜像的分区占用集通常已经是 `Unknown`：
/// 保持既有的“占用不完整”拒绝；块设备的内核枚举可以是 `Known`，此时给出明确的
/// 分歧拒绝，不把内核枚举当成丢失备份条目的授权。
pub(crate) fn admit_table_write(
    view: &TableView,
    partitions: &Probe<Vec<PartitionUsageFacts>>,
) -> Option<Refusal> {
    match view {
        TableView::None => None,
        TableView::Damaged { why, .. } => Some(Refusal::TableDamaged { why: why.clone() }),
        TableView::Gpt(_) | TableView::Mbr(_) => {
            if let Some(why) = view.divergence_blocker() {
                if let Probe::Unknown { why: unknown } = partitions {
                    return Some(Refusal::OccupancyUnknown {
                        why: format!("the target's partition usage is incomplete: {unknown}"),
                    });
                }
                return Some(Refusal::TableDamaged { why });
            }
            if let Some(why) = view.write_blocker() {
                return Some(Refusal::TableDamaged { why });
            }
            None
        }
    }
}
