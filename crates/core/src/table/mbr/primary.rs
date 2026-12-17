//! MBR 主表：LBA0 前 512 字节内的四条分区记录与 0x55AA 签名。

use super::super::TableError;

/// MBR 分区记录固定的字节数。
pub const MBR_ENTRY_BYTES: usize = 16;
/// 主分区记录在 LBA0 内的起始偏移。
pub const MBR_ENTRY_BASE: usize = 446;
/// 引导签名所在偏移。
pub const MBR_SIGNATURE_OFFSET: usize = 510;

/// 扩展分区类型。
pub const TYPE_EXTENDED: u8 = 0x05;
/// 扩展分区类型（LBA 寻址）。
pub const TYPE_EXTENDED_LBA: u8 = 0x0F;
/// 扩展分区类型（Linux）。
pub const TYPE_EXTENDED_LINUX: u8 = 0x85;
/// GPT 保护分区类型。
pub const TYPE_PROTECTIVE: u8 = 0xEE;

/// 一条 MBR 分区记录。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MbrEntry {
    pub boot: u8,
    pub part_type: u8,
    pub start_lba: u32,
    pub size_lba: u32,
}

impl MbrEntry {
    /// 仅 `0x05`、`0x0F`、`0x85` 是受支持的扩展容器类型；其它类型字节按不透明
    /// 主记录处理，实现不维护更广的类型表，也不声称识别其容器语义。
    pub fn is_extended(self) -> bool {
        matches!(
            self.part_type,
            TYPE_EXTENDED | TYPE_EXTENDED_LBA | TYPE_EXTENDED_LINUX
        )
    }

    /// 槽位为空的唯一判据：类型字节为零。
    ///
    /// 盘上未使用槽位的其余字段（boot、LBA、长度）按规范不参与解释，不能拿来判断
    /// "是否已用"；否则一个残留 LBA 的空槽会在不同调用点得到不同结论。
    pub fn is_empty(self) -> bool {
        self.part_type == 0
    }

    /// 落位与最终重叠闸需要避开的 LBA 闭区间。
    ///
    /// `total_lba` 是容器的 512 字节扇区总数；`None` 表示调用方无法给出上界。
    /// 类型 0 的非零、末端可计算跨末残留不构成 [`validate_entries`] 的越界损伤，但其
    /// `[start, end)` 与容器相交的部分仍参与重叠校验和避让；这类残留中 `start >= total_lba`
    /// 的完全盘外项没有区间。在用记录的越界不能在这里被静默放行，调用方必须
    /// 先用 [`validate_entries`] 拒绝。零长度及加法溢出的空槽也没有可避让区间。
    pub fn occupied_range(self, total_lba: Option<u64>) -> Option<(u64, u64)> {
        self.checked_range(total_lba)
            .ok()
            .flatten()
            .map(|(start, end)| (start, end - 1))
    }

    /// 非空记录的 LBA 闭区间，供末端与损伤核对使用。
    ///
    /// 空槽残留不进入这个视图，尤其不能用它的声明末端压低可用末端或制造损伤。
    /// 在用记录越界时返回 `None`；调用方仍须通过 [`validate_entries`] 取得并
    /// 报告严格的几何错误。
    pub fn live_range(self, total_lba: Option<u64>) -> Option<(u64, u64)> {
        if self.is_empty() {
            return None;
        }
        self.checked_range(total_lba)
            .ok()
            .flatten()
            .map(|(start, end)| (start, end - 1))
    }

    /// 不考虑容器上界的声明区间，返回半开 `[start, end)`。
    fn declared_range(self) -> Result<Option<(u64, u64)>, MbrRangeError> {
        if self.is_empty() && self.size_lba == 0 {
            return Ok(None);
        }
        if !self.is_empty() && self.start_lba == 0 {
            return Err(MbrRangeError::Invalid);
        }
        let start = u64::from(self.start_lba);
        let size = u64::from(self.size_lba);
        let Some(end) = start.checked_add(size) else {
            if self.is_empty() {
                return Ok(None);
            }
            return Err(MbrRangeError::Invalid);
        };
        if size == 0 {
            return Err(MbrRangeError::Invalid);
        }
        Ok(Some((start, end)))
    }

    /// 单条记录的落位几何判定，返回半开 `[start, end)`；[`validate_entries`]
    /// 与 [`Self::occupied_range`] 共用这一份规则。非零且末端可计算的跨末空槽只保留
    /// 盘内前缀，其中完全盘外者没有可比较区间；零长度及溢出空槽也没有区间。
    /// 在用记录越界仍是严格错误。
    fn checked_range(self, total_lba: Option<u64>) -> Result<Option<(u64, u64)>, MbrRangeError> {
        let Some((start, end)) = self.declared_range()? else {
            return Ok(None);
        };
        if let Some(total) = total_lba
            && end > total
        {
            if self.is_empty() {
                return if start >= total {
                    Ok(None)
                } else {
                    Ok(Some((start, total)))
                };
            }
            return Err(MbrRangeError::BeyondContainer {
                end_lba: end,
                total_lba: total,
            });
        }
        Ok(Some((start, end)))
    }
}

/// 单条在用记录的几何错误；调用方补上槽位号后转成 [`TableError`]。
enum MbrRangeError {
    Invalid,
    BeyondContainer { end_lba: u64, total_lba: u64 },
}

/// 解析出的主 MBR。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Mbr {
    pub entries: [MbrEntry; 4],
}

impl Mbr {
    pub fn extended(&self) -> Option<MbrEntry> {
        self.entries
            .iter()
            .copied()
            .find(|entry| entry.is_extended())
    }
}

/// 校验四条主记录的区间；类型 0 残留槽与容器相交的非零区间也参与重叠检查。
///
/// `total_lba` 是容器的 512 字节扇区总数；`None` 表示调用方无法给出上界。
/// 非零且末端可计算的跨末空槽只以其盘内前缀参与比较，其中 `start >= total_lba`
/// 者忽略；零长度及溢出空槽也不产生区间。在用记录越界仍返回几何错误。
/// 区间按半开 `[start, end)` 比较，首尾相接不算重叠。
pub fn validate_entries(entries: &[MbrEntry], total_lba: Option<u64>) -> Result<(), TableError> {
    let mut ranges = Vec::new();
    for (index, entry) in entries.iter().copied().enumerate() {
        let (start, end) = match entry.checked_range(total_lba) {
            Ok(Some(range)) => range,
            Ok(None) => continue,
            Err(MbrRangeError::Invalid) => {
                return Err(TableError::MbrInvalidEntry {
                    index: index + 1,
                    start_lba: entry.start_lba,
                    size_lba: entry.size_lba,
                });
            }
            Err(MbrRangeError::BeyondContainer { end_lba, total_lba }) => {
                return Err(TableError::MbrBeyondContainer {
                    index: index + 1,
                    end_lba,
                    total_lba,
                });
            }
        };
        // 无区间的残留已跳过；跨末残留使用上面裁出的盘内前缀。
        ranges.push((index + 1, start, end));
    }
    ranges.sort_unstable_by_key(|&(_, start, end)| (start, end));
    let mut previous: Option<(usize, u64, u64)> = None;
    for (index, start, end) in ranges {
        if let Some((first, _, previous_end)) = previous
            && start < previous_end
        {
            return Err(TableError::MbrOverlappingEntries {
                first,
                second: index,
            });
        }
        if previous.is_none_or(|(_, _, previous_end)| end > previous_end) {
            previous = Some((index, start, end));
        }
    }
    Ok(())
}

/// 解析 LBA0：要求至少 512 字节且带 0x55AA 签名。
pub fn parse(sector: &[u8]) -> Result<Mbr, TableError> {
    if sector.len() < MBR_SIGNATURE_OFFSET + 2 {
        return Err(TableError::BufferTooSmall {
            needed: MBR_SIGNATURE_OFFSET + 2,
            actual: sector.len(),
        });
    }
    if sector[MBR_SIGNATURE_OFFSET] != 0x55 || sector[MBR_SIGNATURE_OFFSET + 1] != 0xAA {
        return Err(TableError::MbrSignatureMissing);
    }
    let mut entries = [MbrEntry::default(); 4];
    for (index, slot) in entries.iter_mut().enumerate() {
        let offset = MBR_ENTRY_BASE + index * MBR_ENTRY_BYTES;
        *slot = parse_entry(&sector[offset..offset + MBR_ENTRY_BYTES]);
    }
    Ok(Mbr { entries })
}

fn parse_entry(raw: &[u8]) -> MbrEntry {
    MbrEntry {
        boot: raw[0],
        part_type: raw[4],
        start_lba: u32::from_le_bytes(raw[8..12].try_into().expect("偏移已校验")),
        size_lba: u32::from_le_bytes(raw[12..16].try_into().expect("偏移已校验")),
    }
}

/// 规范的保护 MBR SizeInLBA：整盘 LBA 数减一，超出 32 位按饱和写。
pub fn size_in_lba(total_lba: u64) -> u32 {
    total_lba.saturating_sub(1).min(u32::MAX as u64) as u32
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sector_with(entries: &[(u8, u32, u32)]) -> [u8; 512] {
        let mut sector = [0u8; 512];
        for (index, &(part_type, start_lba, size_lba)) in entries.iter().enumerate() {
            let offset = MBR_ENTRY_BASE + index * MBR_ENTRY_BYTES;
            sector[offset + 4] = part_type;
            sector[offset + 8..offset + 12].copy_from_slice(&start_lba.to_le_bytes());
            sector[offset + 12..offset + 16].copy_from_slice(&size_lba.to_le_bytes());
        }
        sector[MBR_SIGNATURE_OFFSET] = 0x55;
        sector[MBR_SIGNATURE_OFFSET + 1] = 0xAA;
        sector
    }

    #[test]
    fn parses_primary_entries() {
        let sector = sector_with(&[(0x83, 2048, 4096), (0x82, 8192, 1024)]);
        let mbr = parse(&sector).expect("应可解析");
        assert_eq!(mbr.entries[0].start_lba, 2048);
        assert_eq!(mbr.entries[1].part_type, 0x82);
    }

    #[test]
    fn rejects_missing_signature_and_short_buffer() {
        let mut sector = sector_with(&[]);
        sector[510] = 0;
        assert_eq!(parse(&sector), Err(TableError::MbrSignatureMissing));
        assert!(matches!(
            parse(&[0u8; 100]),
            Err(TableError::BufferTooSmall { .. })
        ));
    }

    #[test]
    fn detects_extended_entries() {
        let sector = sector_with(&[(0x83, 2048, 100), (0x0F, 4096, 1000)]);
        let mbr = parse(&sector).expect("应可解析");
        assert_eq!(mbr.extended().map(|entry| entry.part_type), Some(0x0F));
    }

    #[test]
    fn geometry_checks_residual_overlap_container_and_adjacency() {
        let mut entries = [MbrEntry::default(); 4];
        entries[0] = MbrEntry {
            part_type: 0x83,
            start_lba: 100,
            size_lba: 20,
            ..MbrEntry::default()
        };
        entries[1] = MbrEntry {
            part_type: 0,
            start_lba: 110,
            size_lba: 5,
            ..MbrEntry::default()
        };
        assert!(matches!(
            validate_entries(&entries, Some(1000)),
            Err(TableError::MbrOverlappingEntries {
                first: 1,
                second: 2
            })
        ));

        entries[1].start_lba = 120;
        assert_eq!(validate_entries(&entries, Some(1000)), Ok(()));
        entries[1].start_lba = 990;
        assert_eq!(validate_entries(&entries, Some(1000)), Ok(()));

        entries[1].part_type = 0x83;
        entries[1].size_lba = 20;
        assert!(matches!(
            validate_entries(&entries, Some(1000)),
            Err(TableError::MbrBeyondContainer { index: 2, .. })
        ));

        entries[1].part_type = 0;
        assert_eq!(validate_entries(&entries, Some(1000)), Ok(()));
    }

    #[test]
    fn crossing_empty_residue_avoids_its_in_container_part_only() {
        let crossing = MbrEntry {
            part_type: 0,
            start_lba: 1000,
            size_lba: 100,
            ..MbrEntry::default()
        };
        assert_eq!(validate_entries(&[crossing], Some(1024)), Ok(()));
        assert_eq!(crossing.occupied_range(Some(1024)), Some((1000, 1023)));
        assert_eq!(crossing.live_range(Some(1024)), None);

        let outside = MbrEntry {
            part_type: 0,
            start_lba: 1024,
            size_lba: 100,
            ..MbrEntry::default()
        };
        assert_eq!(validate_entries(&[outside], Some(1024)), Ok(()));
        assert_eq!(outside.occupied_range(Some(1024)), None);
        assert_eq!(outside.live_range(Some(1024)), None);
    }

    #[test]
    fn crossing_empty_residue_overlaps_live_entries_only_with_its_prefix() {
        let live = MbrEntry {
            part_type: 0x83,
            start_lba: 990,
            size_lba: 5,
            ..MbrEntry::default()
        };
        let crossing = MbrEntry {
            part_type: 0,
            start_lba: 992,
            size_lba: 100,
            ..MbrEntry::default()
        };
        assert!(matches!(
            validate_entries(&[live, crossing], Some(1024)),
            Err(TableError::MbrOverlappingEntries {
                first: 1,
                second: 2
            })
        ));
        assert_eq!(crossing.occupied_range(Some(1024)), Some((992, 1023)));
        assert_eq!(crossing.live_range(Some(1024)), None);

        let adjacent = MbrEntry {
            start_lba: 1000,
            ..crossing
        };
        let live_through_999 = MbrEntry {
            size_lba: 10,
            ..live
        };
        assert_eq!(
            validate_entries(&[live_through_999, adjacent], Some(1024)),
            Ok(()),
            "半开区间在 1000 首尾相接不算重叠"
        );
    }

    #[test]
    fn zero_length_used_entries_are_invalid() {
        let zero = MbrEntry {
            part_type: 0x83,
            ..MbrEntry::default()
        };
        assert!(matches!(
            validate_entries(&[zero], Some(100)),
            Err(TableError::MbrInvalidEntry { index: 1, .. })
        ));
        let empty_residue = MbrEntry {
            part_type: 0,
            start_lba: 50,
            ..MbrEntry::default()
        };
        assert_eq!(validate_entries(&[empty_residue], Some(100)), Ok(()));
        assert_eq!(empty_residue.occupied_range(Some(100)), None);
    }

    #[test]
    fn nonempty_entries_may_not_start_at_lba_zero() {
        let at_zero = MbrEntry {
            part_type: 0x83,
            start_lba: 0,
            size_lba: 100,
            ..MbrEntry::default()
        };
        assert!(matches!(
            validate_entries(&[at_zero], Some(1024)),
            Err(TableError::MbrInvalidEntry { index: 1, .. })
        ));
        assert_eq!(at_zero.live_range(Some(1024)), None);
    }

    #[test]
    fn size_saturates_for_large_disks() {
        assert_eq!(size_in_lba(0), 0);
        assert_eq!(size_in_lba(1), 0);
        assert_eq!(size_in_lba(u64::MAX), u32::MAX);
    }
}
