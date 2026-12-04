//! `resize` 的判定：把分区（与其中的文件系统）扩到或缩到请求的终点。
//!
//! 判定层先按锁前现场算出新终点与方向，再决定是否需要文件系统步骤：
//! 扩容时先写表、后扩文件系统；收缩时先缩文件系统、后写表。
//! 表字节由纯核的编辑判据生成，执行层只消费由此得到的写段。

use diskedit_core::fs::ContentKind;

use crate::app::observe::PriorState;
use crate::app::observe::resize::ResizeSnapshot;
use crate::app::observe::table::TableView;

use super::super::plan::model::PartitionGeometry;
use super::super::plan::step::{StepKind, span_sectors};
use super::super::{Decision, OccupancyScope, OccupancySnapshot, Plan, Refusal};

/// 判定一次 `resize`。
mod filesystem;
mod pv;
mod relocation;
mod table;

pub use filesystem::decide_filesystem;
pub use table::decide;

fn admission(snapshot: &ResizeSnapshot) -> Option<Refusal> {
    if snapshot.is_partition_node {
        return Some(Refusal::PartitionNodeTarget {
            command: "resize".to_owned(),
            target: snapshot.target.display.clone(),
        });
    }
    match &snapshot.view {
        TableView::None => return Some(Refusal::TableMissing),
        TableView::Damaged { why, .. } => {
            return Some(Refusal::TableDamaged { why: why.clone() });
        }
        TableView::Gpt(_) | TableView::Mbr(_) => {}
    }
    super::super::admit_usage(&snapshot.occupancy, snapshot.partition_usage.as_ref())
}

fn finish(snapshot: &ResizeSnapshot, plan: Plan, note: String) -> Decision {
    let geometry = match geometry_snapshot(snapshot, &plan) {
        Ok(geometry) => geometry,
        Err(refusal) => return Decision::Refuse(refusal),
    };
    let plan = plan
        .with_occupancy(occupancy_snapshot(snapshot))
        .with_geometry(geometry);
    match &snapshot.prior {
        PriorState::Absent => {}
        PriorState::Unreadable => {
            return Decision::Refuse(Refusal::RecordUnreadable {
                path: record_path(snapshot),
            });
        }
        PriorState::Present(prior) if prior.pending && prior.plan_digest != plan.digest() => {
            return Decision::Refuse(Refusal::RecordConflict {
                path: record_path(snapshot),
            });
        }
        PriorState::Present(_) => {}
    }
    Decision::Execute { plan, note }
}

fn record_path(snapshot: &ResizeSnapshot) -> String {
    snapshot
        .record
        .file
        .as_ref()
        .map(|path| path.display().to_string())
        .unwrap_or_else(|| "(record path unresolved)".to_owned())
}

/// 本次观察得到的占用现场。
///
/// 整目标占用按目标形态记录；设备形态下所选分区的挂载、swap 与分区设备占用一并
/// 带上，执行层据此逐项重探比对。镜像 PV 的收尾允许 dm 持有的 loop，故用 `TargetLvm`。
fn occupancy_snapshot(snapshot: &ResizeSnapshot) -> OccupancySnapshot {
    let selected = snapshot.selected.as_ref();
    let is_pv = selected.is_some_and(|partition| partition.content == ContentKind::Lvm2Pv);
    let scope = if is_pv && !snapshot.target.kind.is_block_device() {
        OccupancyScope::TargetLvm
    } else {
        OccupancyScope::Target
    };
    let partition = snapshot.partition_usage.as_ref().cloned();
    OccupancySnapshot {
        scope,
        occupancy: snapshot.occupancy.clone(),
        partition,
    }
}

/// 本次观察得到的受影响分区几何：所选分区，以及计划要搬移/复制的内容源。
///
/// 执行层重读分区表后逐个核对起点与长度；任一不符说明表已被外部改动，写表会让
/// 计划里的新几何覆盖掉别人的改动，因此拒绝。选中的分区或计划声明的数据区间
/// 换不出一个完整几何时，核对凭据不存在，按拒绝处理而不是跳过核对。
fn geometry_snapshot(
    snapshot: &ResizeSnapshot,
    plan: &Plan,
) -> Result<Vec<PartitionGeometry>, Refusal> {
    let sector = snapshot.target.sector_size;
    if sector == 0 {
        return Err(Refusal::GeometryUnknown {
            why: "the target reports no logical sector size".to_owned(),
        });
    }
    let mut out = Vec::new();
    if let Some(selected) = &snapshot.selected {
        let sectors = span_sectors(selected.first_lba, selected.last_lba).ok_or_else(|| {
            Refusal::GeometryUnknown {
                why: format!("partition {} has an inverted LBA span", selected.number),
            }
        })?;
        out.push(PartitionGeometry {
            number: selected.number,
            start_lba: selected.first_lba,
            sectors,
        });
    }
    for step in plan.steps() {
        let geometry = match &step.kind {
            StepKind::MovePartition {
                partition,
                source_lba,
                ..
            } => Some((
                *partition,
                *source_lba,
                step.regions.first().map(|region| region.len() / sector),
            )),
            StepKind::CopyPartition {
                source,
                source_lba,
                sectors,
                ..
            } => Some((*source, *source_lba, Some(*sectors))),
            // 数据步之外的动作不登记几何：其余步骤声明的是表与元数据区间。
            StepKind::Inspect
            | StepKind::Check { .. }
            | StepKind::ListRecords
            | StepKind::VerifyRecord { .. }
            | StepKind::ScanRecords
            | StepKind::WriteTable { .. }
            | StepKind::AddPartition { .. }
            | StepKind::DeletePartition { .. }
            | StepKind::ResizePartition { .. }
            | StepKind::SetProperty { .. }
            | StepKind::MakeFilesystem { .. }
            | StepKind::GrowFilesystem { .. }
            | StepKind::ShrinkFilesystem { .. }
            | StepKind::RebuildSwap { .. }
            | StepKind::GrowFilesystemOnline { .. }
            | StepKind::ShrinkFilesystemOnline { .. }
            | StepKind::LvmPvShrink { .. }
            | StepKind::LvmGrowChain { .. }
            | StepKind::RefreshKernelView { .. }
            | StepKind::RecoverRecords { .. } => None,
        };
        let Some((number, start_lba, sectors)) = geometry else {
            continue;
        };
        let Some(sectors) = sectors.filter(|sectors| *sectors > 0) else {
            return Err(Refusal::GeometryUnknown {
                why: format!("the planned data step for partition {number} carries no sector span"),
            });
        };
        out.push(PartitionGeometry {
            number,
            start_lba,
            sectors,
        });
    }
    out.sort_by_key(|geometry| geometry.number);
    out.dedup();
    Ok(out)
}

fn unusable(snapshot: &ResizeSnapshot) -> Refusal {
    match &snapshot.view {
        TableView::None => Refusal::TableMissing,
        TableView::Damaged { why, .. } => Refusal::TableDamaged { why: why.clone() },
        TableView::Gpt(_) | TableView::Mbr(_) => Refusal::TableEdit {
            why: "the table bytes could not be read back for editing".to_owned(),
        },
    }
}

fn refuse_selector() -> Refusal {
    Refusal::TableEdit {
        why: "there is no partition to point the selector at".to_owned(),
    }
}

fn refuse(why: &str) -> Decision {
    Decision::Refuse(Refusal::TableEdit {
        why: why.to_owned(),
    })
}

/// 尺寸请求越出表可以表达的区间：拒绝写表，退出码 3（不是用法错误）。
fn beyond_table(why: impl Into<String>) -> Refusal {
    Refusal::TableEdit { why: why.into() }
}

/// 一个被 `--allow-move` 右移的 GPT 分区：条目下标与新旧起点，长度不变。
#[cfg(test)]
mod tests {
    use super::super::super::MIB;
    use super::super::super::plan::step::Displacement;
    use super::relocation::*;
    use super::table::*;
    use super::*;
    use crate::app::lvm::LvmError;
    use crate::app::observe::resize::LvmFacts;
    use diskedit_core::table::edit::{self, GptTable};
    use diskedit_core::table::{GptHeader, Guid};

    #[test]
    fn an_mbr_table_too_short_for_entries_is_not_an_empty_table() {
        // 短于一个扇区的 MBR 解析不出任何分区记录：占用区间是"不知道"，不是
        // "没有占用"。按空集继续会让扩容把已有分区当成空白区域。
        assert!(
            matches!(
                mbr_resizable(&[0u8; 64], 1024),
                Err(Refusal::TableDamaged { .. })
            ),
            "解析不出分区记录的 MBR 必须拒绝，不能按无占用继续"
        );
    }

    #[test]
    fn mbr_used_range_past_last_usable_is_table_damaged() {
        // 占用末端 4096 越过 last usable 3000：表自身矛盾，按表损坏拒绝。
        let table = Resizable::Mbr {
            lba0: Vec::new(),
            total_lba: 3001,
            used: vec![(2048u64, 4096u64)],
        };
        assert!(matches!(
            table.last_usable(),
            Err(Refusal::TableDamaged { .. })
        ));
    }

    #[test]
    fn gpt_entry_past_last_usable_is_table_damaged() {
        let mut type_bytes = [0u8; 16];
        type_bytes[0] = 0x0c;
        let entry = edit::new_entry(2048, 4096, Guid(type_bytes), Guid::ZERO, "");
        let table = Resizable::Gpt(GptTable {
            header: GptHeader {
                revision: 0x0001_0000,
                primary_lba: 1,
                backup_lba: 3000,
                first_usable_lba: 34,
                last_usable_lba: 3000,
                disk_guid: Guid::ZERO,
                partition_entry_lba: 2,
                number_of_partition_entries: 128,
                size_of_partition_entry: 128,
                header_size: 92,
                entry_array_crc32: 0,
            },
            entries: vec![entry],
            sector_size: 512,
            total_bytes: 3001 * 512,
        });
        assert!(matches!(
            table.last_usable(),
            Err(Refusal::TableDamaged { .. })
        ));
    }

    #[test]
    fn relocation_tail_covers_tail_gap_and_empty_right() {
        // 末端落在 last usable 之内：余量即 last usable 与最远占用末端之差。
        assert_eq!(relocation_tail(&[(2048u64, 4096u64)], 1024, 5000), 904);
        // 右侧无占用：盘尾余量即 last usable。
        assert_eq!(relocation_tail(&[], 1024, 5000), 5000);
    }

    #[test]
    fn free_right_gap_covers_adjacent_boundary_empty_table_and_reversed_end() {
        // 右侧分区起点紧接选中末端：空隙为 0。
        assert_eq!(free_right(&[(1025u64, 2048u64)], 1024, 5000), 0);
        // 选中末端不早于 last usable：右侧没有可表达的空隙，返回 0。
        assert_eq!(free_right(&[], 5000, 3000), 0);
        // 右侧无占用：空隙即 last usable 与选中末端之差。
        assert_eq!(free_right(&[], 1024, 5000), 3976);
    }

    fn lvm_facts(allocated_end: Result<u64, LvmError>) -> LvmFacts {
        LvmFacts {
            selection: None,
            allocated_end,
        }
    }

    #[test]
    fn shrinking_a_pv_requires_a_proven_extent_end() {
        use super::pv::proven::ExtentEnd;
        // 读不到已分配末端：没有见证可构造，缩 PV 的步骤也就造不出来。
        let unreadable = lvm_facts(Err(LvmError::Failed("pvs did not report".to_owned())));
        assert!(
            ExtentEnd::prove(&unreadable).is_err(),
            "没有末端证明时不得缩 PV"
        );
        // 读到了，但末端越过新长度：拒绝。
        let proven = ExtentEnd::prove(&lvm_facts(Ok(4096))).expect("有证明");
        assert!(proven.fits_within(2048).is_err(), "末端越过新长度必须拒绝");
        // 末端正好落在新长度内：允许。
        let proven = ExtentEnd::prove(&lvm_facts(Ok(4096))).expect("有证明");
        assert!(proven.fits_within(8192).is_ok());
    }

    #[test]
    fn an_alignment_unit_that_is_not_a_whole_sector_is_refused() {
        assert!(align_down(1000, Some(MIB), 512).is_ok());
        assert!(
            align_down(1000, Some(1000), 512).is_err(),
            "不整倍的对齐单位不能悄悄降级"
        );
        assert!(align_down(1000, Some(MIB), 0).is_err(), "零扇区必须拒绝");
    }

    #[test]
    fn a_relocation_carries_its_signed_displacement() {
        let right = Relocation {
            index: 0,
            number: 2,
            old_start: 100,
            new_start: 300,
            sectors: 50,
            ntfs_hidden: false,
        };
        let step = right.step(512).expect("可搬");
        let StepKind::MovePartition {
            offset_sectors,
            source_lba,
            ..
        } = step.kind
        else {
            panic!("搬移步骤");
        };
        assert_eq!(offset_sectors, 200);
        assert_eq!(source_lba, 100);

        // 位移量小于长度：自重叠，方向仍由带符号位移给出。
        let overlap = Relocation {
            index: 0,
            number: 2,
            old_start: 100,
            new_start: 120,
            sectors: 50,
            ntfs_hidden: false,
        };
        assert!(
            Displacement::between(overlap.old_start, overlap.new_start)
                .expect("可表示")
                .overlaps(overlap.sectors)
        );
        assert!(overlap.step(512).is_ok());
    }
}
