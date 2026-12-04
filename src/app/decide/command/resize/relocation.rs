//! 为 `--allow-move` 生成搬迁几何。

use super::beyond_table;

use diskedit_core::table::edit::GptTable;

use super::super::super::plan::step::{
    Displacement, Step, StepKind, lba_bytes, span_bytes, span_sectors,
};
use super::super::super::{DEFAULT_CHUNK, Refusal};

/// 搬移天花板里的盘尾余量：右侧最远占用分区末端到 last usable 的距离；右侧无占用
/// 时余量即 last usable。
///
/// 占用末端不越过 last usable：该核对由 `last_usable()` 完成。
pub(super) fn relocation_tail(used: &[(u64, u64)], old_end: u64, last_usable: u64) -> u64 {
    let Some(max_end) = used
        .iter()
        .map(|&(_, end)| end)
        .filter(|&end| end > old_end)
        .max()
    else {
        return last_usable;
    };
    last_usable - max_end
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

    pub(super) fn step(&self, sector: u64) -> Result<Step, Refusal> {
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
                chunk: DEFAULT_CHUNK,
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
    fn relocation_tail_covers_tail_gap_and_empty_right() {
        // 末端落在 last usable 之内：余量即 last usable 与最远占用末端之差。
        assert_eq!(relocation_tail(&[(2048u64, 4096u64)], 1024, 5000), 904);
        // 右侧无占用：盘尾余量即 last usable。
        assert_eq!(relocation_tail(&[], 1024, 5000), 5000);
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
