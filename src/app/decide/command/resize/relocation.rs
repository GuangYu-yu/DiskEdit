//! 为 `--allow-move` 生成搬迁几何。

use super::beyond_table;

use diskedit_core::table::edit::GptTable;

use super::super::super::Refusal;
use super::super::super::plan::step::{
    Displacement, Step, StepKind, lba_bytes, span_bytes, span_sectors,
};

/// `--allow-move` 扩容时单个分区能到达的最大合法终点。
///
/// 右侧无遮挡时上限就是 `last_usable`，不能把“空隙”和“盘尾余量”当成两份独立
/// 空间相加。存在遮挡时，可扩量是到最近遮挡分区的空隙加上遮挡整体右移后的盘尾
/// 余量：`free + (last_usable - max_end)`，其中 `max_end` 是右侧最远占用末端。
pub(super) fn relocation_grow_ceiling(
    used: &[(u64, u64)],
    old_end: u64,
    last_usable: u64,
) -> Option<u64> {
    if old_end >= last_usable {
        return Some(old_end);
    }
    let blockers: Vec<&(u64, u64)> = used.iter().filter(|(start, _)| *start > old_end).collect();
    if blockers.is_empty() {
        return Some(last_usable);
    }
    let free = blockers
        .iter()
        .map(|(start, _)| start - old_end - 1)
        .min()?;
    let max_end = blockers.iter().map(|(_, end)| *end).max()?;
    let tail = last_usable.checked_sub(max_end)?;
    old_end.checked_add(free)?.checked_add(tail)
}

pub(super) struct Relocation {
    pub(super) index: usize,
    pub(super) number: u32,
    pub(super) old_start: u64,
    pub(super) new_start: u64,
    pub(super) sectors: u64,
    /// 被搬分区的内容是 NTFS：平移后要修正主备引导扇区里的 `HiddenSectors`。
    pub(super) ntfs_hidden: bool,
}

impl Relocation {
    pub(super) fn new_end(&self) -> Option<u64> {
        self.new_start.checked_add(self.sectors.checked_sub(1)?)
    }

    pub(super) fn step(&self, sector: u64, chunk: u64) -> Result<Step, Refusal> {
        // 位移必须能表示为带符号的扇区数；表示不了说明计划本身超出这条路径的
        // 能力，按拒绝处理，不把位移截断成边界值。方向由同一个带符号位移导出。
        let displacement =
            Displacement::between(self.old_start, self.new_start).ok_or_else(|| {
                beyond_table(format!(
                    "the relocation of partition #{} exceeds the addressable displacement",
                    self.number
                ))
            })?;
        let new_end = self.new_end().ok_or_else(|| {
            beyond_table(format!(
                "the relocation target of partition #{} overflows the LBA range",
                self.number
            ))
        })?;
        let start_bytes = lba_bytes(self.new_start, sector).ok_or_else(|| {
            beyond_table(format!(
                "the relocation target of partition #{} overflows the byte range",
                self.number
            ))
        })?;
        let len_bytes = span_bytes(self.new_start, new_end, sector).ok_or_else(|| {
            beyond_table(format!(
                "the relocation length of partition #{} overflows the byte range",
                self.number
            ))
        })?;
        Ok(Step::new(
            StepKind::MovePartition {
                partition: self.number,
                source_lba: self.old_start,
                offset_sectors: displacement.sectors(),
                chunk,
                ntfs_hidden: self.ntfs_hidden,
            },
            vec![super::super::super::region_of_span(start_bytes, len_bytes)?],
        ))
    }
}

/// `old_end` 之后的所有分区整体右移 `delta`，腾出目标终点所需的空间。
///
/// 只搬 `old_end` 右侧的分区（左侧与被扩分区无关），按起点从右到左排列执行序，
/// 右移时先动最右的，避免覆盖尚未搬走的分区。任何一个分区右移后越过
/// `last_usable` 即拒绝——搬不动就没有 `--allow-move` 能兑现的方案。
pub(super) fn plan_relocations(
    table: &GptTable,
    old_end: u64,
    delta: u64,
    last_usable: u64,
) -> Result<Vec<Relocation>, Refusal> {
    let mut planned = Vec::new();
    for (index, entry) in table.entries.iter().enumerate() {
        if entry.partition_type_guid.is_zero() || entry.starting_lba <= old_end {
            continue;
        }
        let sectors = span_sectors(entry.starting_lba, entry.ending_lba).ok_or_else(|| {
            beyond_table(format!(
                "partition #{} has an inverted LBA range",
                index + 1
            ))
        })?;
        let new_start = entry
            .starting_lba
            .checked_add(delta)
            .ok_or_else(|| beyond_table("the relocation target overflows the LBA range"))?;
        let new_end = new_start
            .checked_add(sectors - 1)
            .ok_or_else(|| beyond_table("the relocation target overflows the LBA range"))?;
        if new_end > last_usable {
            return Err(beyond_table(format!(
                "not enough room to relocate partition #{} — no space before last usable LBA {last_usable}",
                index + 1
            )));
        }
        let number = u32::try_from(index + 1)
            .map_err(|_| beyond_table("the partition number does not fit in 32 bits"))?;
        planned.push(Relocation {
            index,
            number,
            old_start: entry.starting_lba,
            new_start,
            sectors,
            ntfs_hidden: false,
        });
    }
    // 右移先动最右侧的，落盘顺序与数据搬运的依赖一致。
    planned.sort_by_key(|relocation| std::cmp::Reverse(relocation.old_start));
    Ok(planned)
}

#[cfg(test)]
mod tests {
    use crate::app::decide::plan::step::{Displacement, StepKind};

    use super::*;

    #[test]
    fn relocation_grow_ceiling_handles_free_right_and_one_blocker() {
        // 右侧无遮挡：终点就是 last usable，不重复累加空隙与盘尾余量。
        assert_eq!(
            relocation_grow_ceiling(&[(100u64, 199u64)], 199, 1000),
            Some(1000)
        );
        assert_eq!(relocation_grow_ceiling(&[], 199, 1000), Some(1000));
        // 一个遮挡：空隙 100 + 右移后盘尾余量 601，终点 199 + 100 + 601 = 900。
        assert_eq!(
            relocation_grow_ceiling(&[(100u64, 199u64), (300, 399)], 199, 1000),
            Some(900)
        );
        // 已到 last usable 或越界起点时没有额外可扩空间。
        assert_eq!(
            relocation_grow_ceiling(&[(100u64, 199u64)], 199, 199),
            Some(199)
        );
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
        let step = right.step(512, 4 << 20).expect("可搬");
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
        assert!(overlap.step(512, 4 << 20).is_ok());
    }
}
