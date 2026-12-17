//! 集成测试共用的最小写前现场。
//!
//! 测试可以按需替换占用或几何，但不能用 `None` 绕过计划构造口。

use diskedit::app::decide::{GeometryExpectation, OccupancyScope, OccupancySnapshot, WriteContext};
use diskedit::platform::Occupancy;
use diskedit_core::region::Region;
use diskedit_core::table::TableSnapshot;

/// 数组摘要用于不经过表前闸的内容阶段；需要表前复核的计划应传入
/// [`snapshot`] 构造的完整快照，使区间与摘要保持一致。
pub trait IntoWriteSnapshot {
    fn into_write_snapshot(self) -> TableSnapshot;
}

impl IntoWriteSnapshot for [u8; 32] {
    fn into_write_snapshot(self) -> TableSnapshot {
        TableSnapshot::from_digest(self, vec![Region::sized(0, 512).expect("表区")])
    }
}

impl IntoWriteSnapshot for TableSnapshot {
    fn into_write_snapshot(self) -> TableSnapshot {
        self
    }
}

pub fn snapshot(bytes: &[u8], regions: &[Region]) -> TableSnapshot {
    let parts = regions
        .iter()
        .map(|region| {
            let start = region.start() as usize;
            let end = region.end() as usize;
            &bytes[start..end]
        })
        .collect::<Vec<_>>();
    TableSnapshot::from_parts(regions.to_vec(), &parts)
}

/// 小于两个 1 MiB 窗口时覆盖整个目标，否则覆盖首尾两个窗口。
pub fn end_windows(total_bytes: u64) -> Vec<Region> {
    const ZONE: u64 = 1 << 20;
    let head_end = ZONE.min(total_bytes);
    let tail_start = total_bytes.saturating_sub(ZONE);
    let mut bounds = vec![(0, head_end)];
    if tail_start > head_end {
        bounds.push((tail_start, total_bytes));
    }
    bounds
        .into_iter()
        .filter_map(|(start, end)| Region::new(start, end).ok())
        .filter(|region| !region.is_empty())
        .collect()
}

pub fn for_stamp(stamp: impl IntoWriteSnapshot) -> WriteContext {
    with_occupancy(stamp, idle_occupancy())
}

pub fn with_occupancy(stamp: impl IntoWriteSnapshot, occupancy: OccupancySnapshot) -> WriteContext {
    WriteContext::new(
        stamp.into_write_snapshot(),
        occupancy,
        GeometryExpectation::NotApplicable(512),
    )
}

pub fn idle_occupancy() -> OccupancySnapshot {
    OccupancySnapshot {
        scope: OccupancyScope::Target,
        occupancy: Occupancy::Idle,
        partition: None,
        extra_partitions: Vec::new(),
    }
}
