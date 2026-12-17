// 不可用身份不足以构造写计划：类型上拿不到可写身份，编译必须失败。
use diskedit::app::decide::{
    GeometryExpectation, OccupancyScope, OccupancySnapshot, Plan, WriteContext,
};
use diskedit::platform::Occupancy;
use diskedit_core::fingerprint::Fingerprint;
use diskedit_core::region::Region;
use diskedit_core::table::TableSnapshot;

fn main() {
    let snapshot = TableSnapshot::from_digest([0; 32], vec![Region::sized(0, 512).expect("表区")]);
    let context = WriteContext::new(
        snapshot,
        OccupancySnapshot {
            scope: OccupancyScope::Target,
            occupancy: Occupancy::Idle,
            partition: None,
            extra_partitions: Vec::new(),
        },
        GeometryExpectation::NotApplicable(512),
    );
    let _plan = Plan::write(Vec::new(), Fingerprint::unusable([0x11; 32]), context);
}
