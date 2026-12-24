//! 文件系统命令共用的准入与收尾：分区节点、表形态、占用、身份与记录。
//!
//! `mkfs` 与 `resize --fs-only` 只差"选哪种内容能力"和"计划哪一步"，其余前置完
//! 全一致；这里只保留那部分一致的事实判断，不产生任何写。

use crate::app::observe::table::TableView;
use crate::app::observe::{FilesystemSnapshot, PartitionFacts, PartitionSelector};
use diskedit_core::fingerprint::Fingerprint;
use diskedit_core::region::Region;

use super::super::plan::model::PartitionGeometry;
use super::super::{
    Decision, GeometryExpectation, OccupancyScope, OccupancySnapshot, Plan, Refusal, Step,
    WriteContext, WriteIdentity,
};

/// 写命令的公共前置：分区节点、表形态、占用。
pub fn admission(snapshot: &FilesystemSnapshot, command: &str) -> Option<Refusal> {
    if snapshot.is_partition_node {
        return Some(Refusal::PartitionNodeTarget {
            command: command.to_owned(),
            target: snapshot.target.display.clone(),
        });
    }
    if matches!(snapshot.view, TableView::None) {
        return Some(Refusal::TableMissing);
    }
    if let Some(refusal) = crate::app::decide::admission::table::admit_table_write(
        &snapshot.view,
        &crate::app::observe::snapshot::Probe::Known(Vec::new()),
    ) {
        return Some(refusal);
    }
    crate::app::decide::admission::usage::admit_usage(
        &snapshot.occupancy,
        snapshot.partition_usage.as_ref(),
    )
    .map(crate::app::decide::admission::usage::UsageBlock::into_refusal)
}

/// 选择器在表里的落点。
pub fn selected(snapshot: &FilesystemSnapshot) -> Result<&PartitionFacts, Refusal> {
    snapshot
        .selected
        .as_ref()
        .ok_or_else(|| match snapshot.selector {
            Some(PartitionSelector::Number(number)) => Refusal::PartitionMissing { number },
            Some(PartitionSelector::Last) => Refusal::TableEdit {
                why: "there is no partition to point the selector at".to_owned(),
            },
            None => Refusal::TableEdit {
                why: "`mkfs` needs a partition: write <TARGET>:N".to_owned(),
            },
        })
}

/// 目标自身证明的稳定身份。
pub fn identity(snapshot: &FilesystemSnapshot) -> Result<Fingerprint, Refusal> {
    snapshot
        .target
        .identity
        .ok_or_else(|| Refusal::IdentityUnprovable {
            why: "the target gives no comparable identity".to_owned(),
        })
}

/// 分区覆盖的字节区间；表项几何越界时给出结构化拒绝，不在判定层 panic。
pub fn region(partition: &PartitionFacts) -> Result<Region, Refusal> {
    if partition.number != 0 && partition.base_bytes == 0 {
        return Err(Refusal::GeometryUnknown {
            why: format!(
                "partition #{} content range starts at byte 0, which is the table area",
                partition.number
            ),
        });
    }
    super::super::region_of_span(partition.base_bytes, partition.bytes)
}

/// 构造带完整现场快照的文件系统写计划。
pub fn write_plan(
    snapshot: &FilesystemSnapshot,
    steps: Vec<Step>,
    identity: impl Into<WriteIdentity>,
    stamp: [u8; 32],
) -> Result<Plan, Refusal> {
    let geometry = geometry_snapshot(snapshot)?;
    let sector_size = snapshot.target.sector_size();
    let geometry = if geometry.is_empty() {
        GeometryExpectation::NotApplicable(sector_size)
    } else {
        GeometryExpectation::Compare(sector_size, geometry)
    };
    Plan::write(
        steps,
        identity,
        WriteContext::new(
            write_snapshot(snapshot, stamp)?,
            occupancy_snapshot(snapshot),
            geometry,
        ),
    )
}

fn write_snapshot(
    snapshot: &FilesystemSnapshot,
    digest: [u8; 32],
) -> Result<diskedit_core::table::TableSnapshot, Refusal> {
    let regions = crate::app::observe::new::stamp_regions(
        snapshot.target.bytes,
        snapshot.target.sector_size(),
        &snapshot.view,
    )
    .map_err(|error| Refusal::GeometryUnknown {
        why: error.to_string(),
    })?;
    Ok(diskedit_core::table::TableSnapshot::from_digest(
        digest, regions,
    ))
}

/// 处理未收尾记录：同目标、同计划续跑放行，异计划或不可读拒绝。
pub fn finish(
    snapshot: &FilesystemSnapshot,
    plan: Result<Plan, Refusal>,
    note: String,
) -> Decision {
    let mut plan = match plan {
        Ok(plan) => plan,
        Err(refusal) => return Decision::Refuse(refusal),
    };
    if let Some(program) = super::super::plan::step::missing_step_program_with_carrier(
        plan.steps(),
        &snapshot.tools,
        &snapshot.carrier,
    ) {
        return Decision::Refuse(Refusal::ToolMissing { program });
    }
    let resumed = match super::super::admit_prior_plan(
        &snapshot.prior,
        plan.request_digest(),
        snapshot.target.identity,
        || record_path(snapshot),
    ) {
        Ok(resumed) => resumed,
        Err(refusal) => return Decision::Refuse(refusal),
    };
    if resumed {
        let Some(bytes) = snapshot.record.bytes.as_deref() else {
            return Decision::Refuse(Refusal::RecordConflict {
                path: record_path(snapshot),
            });
        };
        plan.mark_resumed_scene(bytes);
    }
    Decision::Execute { plan, note }
}

pub(super) fn record_path(snapshot: &FilesystemSnapshot) -> String {
    snapshot
        .record
        .file
        .as_ref()
        .map(|path| path.display().to_string())
        .unwrap_or_else(|| "(record path unresolved)".to_owned())
}

/// 本次观察得到的占用现场；所选分区的使用事实按 `Device`/`ImageContent` 原样带上。
fn occupancy_snapshot(snapshot: &FilesystemSnapshot) -> OccupancySnapshot {
    let partition = snapshot.partition_usage.as_ref().cloned();
    OccupancySnapshot {
        scope: OccupancyScope::Target,
        occupancy: snapshot.occupancy.clone(),
        partition,
        extra_partitions: Vec::new(),
    }
}

/// 本次观察到的所选分区几何；整目标形态没有可核对的分区表几何。
///
/// 选中了分区却换算出不了一个完整几何，说明判定要核对的凭据取不出来：这不是
/// "无需核对"，而是无法核对，按拒绝处理。
fn geometry_snapshot(snapshot: &FilesystemSnapshot) -> Result<Vec<PartitionGeometry>, Refusal> {
    let Some(partition) = &snapshot.selected else {
        return Ok(Vec::new());
    };
    let sector = snapshot.target.sector_size();
    if sector == 0 {
        return Err(Refusal::GeometryUnknown {
            why: "the target reports no logical sector size".to_owned(),
        });
    }
    let sectors =
        super::super::plan::step::sectors_exact(partition.bytes, sector).map_err(|error| {
            Refusal::GeometryUnknown {
                why: format!("partition {} length: {error}", partition.number),
            }
        })?;
    if sectors == 0 {
        return Err(Refusal::GeometryUnknown {
            why: format!(
                "partition {} is shorter than one {sector}-byte sector",
                partition.number
            ),
        });
    }
    let start_lba =
        super::super::plan::step::sectors_exact(partition.base_bytes, sector).map_err(|error| {
            Refusal::GeometryUnknown {
                why: format!("partition {} start: {error}", partition.number),
            }
        })?;
    Ok(vec![PartitionGeometry {
        number: partition.number,
        start_lba,
        sectors,
    }])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::observe::records::RecordState;
    use crate::app::observe::table::TableView;
    use crate::app::observe::{PartitionSelector, PriorState, TargetFacts};
    use crate::platform::{Occupancy, TargetKind};

    fn snapshot(selected: Option<PartitionFacts>, sector_size: u64) -> FilesystemSnapshot {
        FilesystemSnapshot {
            target: TargetFacts {
                display: "disk.img".to_owned(),
                path: "disk.img".into(),
                bytes: 1 << 20,
                kind: TargetKind::File,
                geometry: if sector_size == 0 {
                    crate::app::observe::geometry::GeometryContext::unchecked(0)
                } else {
                    crate::app::observe::GeometryContext::fixed(
                        sector_size,
                        crate::app::observe::SectorSource::ImageDefault,
                    )
                    .expect("测试扇区应合法")
                },
                identity: None,
                is_partition_node: Some(false),
            },
            view: TableView::None,
            record: RecordState {
                directory: None,
                directory_exists: false,
                file: None,
                bytes: None,
                unavailable: None,
            },
            occupancy: Occupancy::Idle,
            prior: PriorState::Absent,
            is_partition_node: false,
            selector: selected
                .as_ref()
                .map(|partition| PartitionSelector::Number(partition.number)),
            selected,
            tools: Vec::new(),
            partition_usage: None,
            mount: None,
            stamp: [0; 32],
            carrier: crate::app::observe::CarrierStatus::Absent,
        }
    }

    #[test]
    fn a_selected_partition_without_a_sector_size_refuses() {
        let partition = PartitionFacts {
            number: 1,
            base_bytes: 0,
            bytes: 4096,
            content: diskedit_core::fs::ContentKind::Unknown,
        };
        assert!(matches!(
            geometry_snapshot(&snapshot(Some(partition), 0)),
            Err(Refusal::GeometryUnknown { .. })
        ));
    }

    #[test]
    fn a_selected_partition_shorter_than_a_sector_refuses() {
        let partition = PartitionFacts {
            number: 1,
            base_bytes: 0,
            bytes: 100,
            content: diskedit_core::fs::ContentKind::Unknown,
        };
        assert!(matches!(
            geometry_snapshot(&snapshot(Some(partition), 512)),
            Err(Refusal::GeometryUnknown { .. })
        ));
    }

    #[test]
    fn a_zero_length_partition_still_has_no_geometry() {
        let partition = PartitionFacts {
            number: 1,
            base_bytes: 0,
            bytes: 0,
            content: diskedit_core::fs::ContentKind::Unknown,
        };
        assert!(matches!(
            geometry_snapshot(&snapshot(Some(partition), 512)),
            Err(Refusal::GeometryUnknown { .. })
        ));
    }

    #[test]
    fn unaligned_partition_length_or_start_is_not_truncated() {
        for (base_bytes, bytes) in [(0, 1000), (1000, 512)] {
            let partition = PartitionFacts {
                number: 1,
                base_bytes,
                bytes,
                content: diskedit_core::fs::ContentKind::Unknown,
            };
            assert!(matches!(
                geometry_snapshot(&snapshot(Some(partition), 512)),
                Err(Refusal::GeometryUnknown { .. })
            ));
        }
    }

    #[test]
    fn a_selected_partition_yields_its_geometry() {
        let partition = PartitionFacts {
            number: 2,
            base_bytes: 1 << 20,
            bytes: 4096,
            content: diskedit_core::fs::ContentKind::Unknown,
        };
        let geometry = geometry_snapshot(&snapshot(Some(partition), 512)).expect("几何可核对");
        assert_eq!(geometry.len(), 1);
        assert_eq!(geometry[0].number, 2);
        assert_eq!(geometry[0].start_lba, 2048);
        assert_eq!(geometry[0].sectors, 8);
    }

    #[test]
    fn a_target_without_a_selected_partition_has_nothing_to_verify() {
        assert!(
            geometry_snapshot(&snapshot(None, 512))
                .expect("整目标形态")
                .is_empty()
        );
    }
}
