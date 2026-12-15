//! 扩展分区链：从首 EBR 出发逐级读取逻辑分区。
//!
//! 每个 EBR 的四个槽都可以描述逻辑分区；唯一的非零长度扩展槽指向下一级 EBR，
//! 其余非空槽描述本级逻辑分区。数据项起点相对当前 EBR，链接起点相对扩展分区首 EBR。
//! 读取由调用方提供的闭包完成，因此本模块仍是纯函数。

use super::super::TableError;
use super::primary::{MBR_ENTRY_BASE, MBR_ENTRY_BYTES, MBR_SIGNATURE_OFFSET, MbrEntry};

/// 扩展链允许的最大 EBR 数。
pub const MAX_LOGICAL: usize = 128;

/// 一个 EBR 扇区至少要有到签名末端（510 + 2 字节）的长度。
const MBR_SECTOR_BYTES: usize = MBR_SIGNATURE_OFFSET + 2;

/// 一个逻辑分区。盘上的起点是相对当前 EBR 的 32 位偏移，解析后只在这里保存
/// 已经加上 EBR 基准的绝对 64 位 LBA；不要把它塞回主 MBR 的 32 位记录类型。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ExtendedLogical {
    pub boot: u8,
    pub part_type: u8,
    pub start_lba: u64,
    pub size_lba: u32,
}

/// 扩展链解析结果。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExtendedChain {
    /// 按 EBR 顺序发现的逻辑分区；编号从 5 开始。
    pub logical: Vec<ExtendedLogical>,
    /// 按访问顺序排列的全部 EBR 绝对 LBA。
    pub ebr_lbas: Vec<u64>,
}

/// 遍历扩展链，返回逻辑分区与实际读取的 EBR 位置。
///
/// `container` 是扩展分区在盘上的半开区间 `(base, end)`；链中每一级 EBR 与它指向的
/// 下一级都必须落在容器内，越出即按畸形几何拒绝。逻辑区间不得覆盖任何 EBR 或
/// 其他逻辑分区。`read` 必须按绝对 LBA 返回该扇区字节；返回 `Err` 时整个遍历失败。
pub fn walk_extended(
    first_ebr_lba: u64,
    container: (u64, u64),
    mut read: impl FnMut(u64) -> Result<Vec<u8>, TableError>,
) -> Result<ExtendedChain, TableError> {
    let (base, end) = container;
    // LBA0 是主引导记录，不是 EBR；把零值当成"空链"会掩盖上游漏填的起点。
    if first_ebr_lba == 0 {
        return Err(TableError::ExtendedChainStartZero);
    }
    let mut logical = Vec::new();
    let mut logical_ranges = Vec::new();
    let mut current = first_ebr_lba;
    let mut ebr_lbas = Vec::new();
    loop {
        // 每级 EBR 都先确认自己在容器内，再谈签名与记录。
        ensure_in_container(current, base, end)?;
        if ebr_lbas.contains(&current) {
            return Err(TableError::ExtendedChainLoop { lba: current });
        }
        // 上界按访问步数计：没有数据槽的 EBR 只推进链、不产生逻辑分区，只数逻辑
        // 分区会让一条纯链接链逐扇区读到盘尾。
        if ebr_lbas.len() >= MAX_LOGICAL {
            return Err(TableError::ExtendedChainTooLong { max: MAX_LOGICAL });
        }
        ebr_lbas.push(current);
        let sector = read(current)?;
        // 签名在 510..512，缓冲区的下界必须覆盖到签名末端，而不是只够两条记录。
        if sector.len() < MBR_SECTOR_BYTES {
            return Err(TableError::BufferTooSmall {
                needed: MBR_SECTOR_BYTES,
                actual: sector.len(),
            });
        }
        // 每一级 EBR 先验 0x55AA 再推进：链中段坏签名的扇区不是 EBR，按签名缺失
        // 拒绝，不把它当空表继续走（否则会把后续垃圾扇区误读成逻辑分区）。
        if sector[MBR_SIGNATURE_OFFSET] != 0x55 || sector[MBR_SIGNATURE_OFFSET + 1] != 0xAA {
            return Err(TableError::MbrSignatureMissing);
        }
        let entries = parse_entries(&sector);
        for entry in entries {
            if !entry.is_empty() {
                ensure_boot(entry.boot, current)?;
            }
        }
        for entry in entries {
            if entry.is_empty() || entry.is_extended() {
                continue;
            }
            if entry.size_lba == 0 {
                // 有类型却不声明长度：这不是空槽，而是自相矛盾的记录。
                return Err(TableError::ExtendedEntryZeroLength { lba: current });
            }
            let start = current.checked_add(u64::from(entry.start_lba)).ok_or(
                TableError::InvalidGeometry("logical partition start overflow"),
            )?;
            // 逻辑分区的绝对起止同样必须在容器内；否则写路径会拿到越界区间。
            ensure_in_container(start, base, end)?;
            let range_end =
                start
                    .checked_add(u64::from(entry.size_lba))
                    .ok_or(TableError::InvalidGeometry(
                        "logical partition end overflow",
                    ))?;
            let last = range_end - 1;
            ensure_in_container(last, base, end)?;
            let number =
                u32::try_from(logical.len() + 5).expect("extended chain is bounded to 128 entries");
            logical_ranges.push((number, start, range_end));
            logical.push(ExtendedLogical {
                boot: entry.boot,
                part_type: entry.part_type,
                start_lba: start,
                size_lba: entry.size_lba,
            });
        }
        // 与内核一致：零长度扩展记录不是链接；多个非零链接会让下一级链有歧义，
        // 不能只跟随第一个而静默忽略另一条可能存在的链。
        let mut links = entries
            .into_iter()
            .filter(|entry| entry.is_extended() && entry.size_lba != 0);
        let link = links.next();
        if links.next().is_some() {
            return Err(TableError::InvalidGeometry(
                "EBR contains multiple non-zero extended links",
            ));
        }
        let Some(link) = link else {
            break;
        };
        current = first_ebr_lba
            .checked_add(u64::from(link.start_lba))
            .ok_or(TableError::InvalidGeometry("next EBR overflow"))?;
    }
    for index in 0..logical_ranges.len() {
        let (first, first_start, first_end) = logical_ranges[index];
        for &(second, second_start, second_end) in &logical_ranges[index + 1..] {
            if first_start < second_end && second_start < first_end {
                return Err(TableError::ExtendedLogicalOverlap { first, second });
            }
        }
    }
    // 链接目标在解析当前块时就已知；链结束后统一检查，尚未访问的下一 EBR 也在
    // 集合内。EBR 可以位于前一逻辑分区之外，因此每个 EBR 扇区都单独排除。
    for &(number, start, end) in &logical_ranges {
        for &ebr_lba in &ebr_lbas {
            if start <= ebr_lba && ebr_lba < end {
                return Err(TableError::ExtendedEbrOverlap {
                    ebr_lba,
                    logical: number,
                });
            }
        }
    }
    Ok(ExtendedChain { logical, ebr_lbas })
}

fn ensure_in_container(lba: u64, base: u64, end: u64) -> Result<(), TableError> {
    if lba < base || lba >= end {
        return Err(TableError::ExtendedChainOutOfRange { lba, base, end });
    }
    Ok(())
}

fn ensure_boot(boot: u8, lba: u64) -> Result<(), TableError> {
    // MBR 引导指示字节只有 0x00（不可引导）与 0x80（可引导）两种合法取值。
    if boot == 0x00 || boot == 0x80 {
        Ok(())
    } else {
        Err(TableError::ExtendedEntryBoot { lba, boot })
    }
}

fn parse_entries(sector: &[u8]) -> [MbrEntry; 4] {
    let mut entries = [MbrEntry::default(); 4];
    for (slot, entry) in entries.iter_mut().enumerate() {
        let offset = MBR_ENTRY_BASE + slot * MBR_ENTRY_BYTES;
        let raw = &sector[offset..offset + MBR_ENTRY_BYTES];
        *entry = MbrEntry {
            boot: raw[0],
            part_type: raw[4],
            start_lba: u32::from_le_bytes(raw[8..12].try_into().expect("偏移已校验")),
            size_lba: u32::from_le_bytes(raw[12..16].try_into().expect("偏移已校验")),
        };
    }
    entries
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ebr(entries: &[Option<(u8, u32, u32)>; 4]) -> Vec<u8> {
        let mut sector = vec![0u8; 512];
        for (slot, entry) in entries.iter().enumerate() {
            let Some((part_type, start, size)) = entry else {
                continue;
            };
            let offset = MBR_ENTRY_BASE + slot * MBR_ENTRY_BYTES;
            sector[offset + 4] = *part_type;
            sector[offset + 8..offset + 12].copy_from_slice(&start.to_le_bytes());
            sector[offset + 12..offset + 16].copy_from_slice(&size.to_le_bytes());
        }
        sector[MBR_SIGNATURE_OFFSET] = 0x55;
        sector[MBR_SIGNATURE_OFFSET + 1] = 0xAA;
        sector
    }

    fn standard_ebr(link: Option<(u8, u32, u32)>, data: Option<(u8, u32, u32)>) -> Vec<u8> {
        ebr(&[data, link, None, None])
    }

    /// 一个足够大的容器，专门让既有用例只关注链本身。
    const WIDE: (u64, u64) = (0, 1 << 40);

    #[test]
    fn walks_a_single_logical_partition() {
        let image = standard_ebr(None, Some((0x83, 63, 100)));
        let read = |lba| {
            assert_eq!(lba, 2048);
            Ok(image.clone())
        };
        let chain = walk_extended(2048, WIDE, read).expect("应可遍历");
        assert_eq!(chain.logical.len(), 1);
        assert_eq!(chain.logical[0].start_lba, 2048 + 63);
        assert_eq!(chain.ebr_lbas, [2048]);
    }

    #[test]
    fn logical_start_keeps_the_absolute_u64_lba() {
        // 相对偏移仍只有 32 位，但 base 与偏移之和可以超过 2^32；这里不做截断。
        let base = 100;
        let relative = 0xffff_fffa;
        let image = standard_ebr(None, Some((0x83, relative, 5)));
        let container_end = base + u64::from(u32::MAX);
        let chain = walk_extended(base, (base, container_end), |lba| {
            assert_eq!(lba, base);
            Ok(image.clone())
        })
        .expect("高绝对 LBA 的合法逻辑项不应被拒绝");
        assert_eq!(chain.logical.len(), 1);
        assert_eq!(chain.logical[0].start_lba, (1u64 << 32) + 94);
        assert_eq!(chain.logical[0].size_lba, 5);
    }

    #[test]
    fn stops_when_link_is_absent() {
        let image = standard_ebr(None, Some((0x83, 1, 10)));
        let chain = walk_extended(100, WIDE, |_| Ok(image.clone())).expect("应可遍历");
        assert_eq!(chain.logical.len(), 1);
    }

    #[test]
    fn follows_links_relative_to_the_first_ebr() {
        let first = standard_ebr(Some((0x0F, 100, 100)), Some((0x83, 63, 10)));
        let second = standard_ebr(Some((0x0F, 200, 100)), Some((0x83, 63, 10)));
        let third = standard_ebr(None, Some((0x83, 63, 10)));
        let chain = walk_extended(100, (100, 1000), |lba| match lba {
            100 => Ok(first.clone()),
            200 => Ok(second.clone()),
            300 => Ok(third.clone()),
            other => panic!("unexpected EBR read at {other}"),
        })
        .expect("first-relative links should resolve");
        assert_eq!(chain.ebr_lbas, [100, 200, 300]);
        assert_eq!(
            chain
                .logical
                .iter()
                .map(|entry| entry.start_lba)
                .collect::<Vec<_>>(),
            [163, 263, 363]
        );
    }

    #[test]
    fn accepts_data_in_all_four_slots_and_dr_dos_link_in_slot_zero() {
        let dr_dos = ebr(&[
            Some((0x0F, 100, 100)),
            Some((0x83, 63, 10)),
            Some((0x83, 80, 5)),
            Some((0x83, 90, 5)),
        ]);
        let second = ebr(&[Some((0x83, 20, 5)), None, None, None]);
        let chain = walk_extended(100, (100, 400), |lba| match lba {
            100 => Ok(dr_dos.clone()),
            200 => Ok(second.clone()),
            other => panic!("unexpected EBR read at {other}"),
        })
        .expect("all non-extended slots are logical partitions");
        assert_eq!(chain.logical.len(), 4);
        assert_eq!(chain.ebr_lbas, [100, 200]);
        assert_eq!(chain.logical[0].start_lba, 163);
        assert_eq!(chain.logical[1].start_lba, 180);
        assert_eq!(chain.logical[2].start_lba, 190);
        assert_eq!(chain.logical[3].start_lba, 220);
    }

    #[test]
    fn skips_a_zero_length_extended_slot_and_follows_the_real_link() {
        let first = ebr(&[
            Some((0x0F, 0, 0)),
            Some((0x0F, 100, 100)),
            Some((0x83, 20, 5)),
            None,
        ]);
        let second = ebr(&[Some((0x83, 20, 5)), None, None, None]);
        let chain = walk_extended(100, (100, 400), |lba| match lba {
            100 => Ok(first.clone()),
            200 => Ok(second.clone()),
            other => panic!("unexpected EBR read at {other}"),
        })
        .expect("zero-length extended records are not links");
        assert_eq!(chain.ebr_lbas, [100, 200]);
        assert_eq!(chain.logical.len(), 2);
    }

    #[test]
    fn zero_length_extended_links_end_the_chain_without_following_start_zero() {
        let image = ebr(&[Some((0x0F, 0, 0)), None, None, None]);
        let chain = walk_extended(100, WIDE, |_| Ok(image.clone()))
            .expect("a zero-length link is an absent link");
        assert_eq!(chain.ebr_lbas, [100]);
        assert!(chain.logical.is_empty());
    }

    #[test]
    fn rejects_multiple_nonzero_extended_links() {
        let image = ebr(&[Some((0x0F, 100, 100)), Some((0x85, 200, 100)), None, None]);
        assert_eq!(
            walk_extended(100, WIDE, |_| Ok(image.clone())),
            Err(TableError::InvalidGeometry(
                "EBR contains multiple non-zero extended links"
            ))
        );
    }

    #[test]
    fn rejects_a_mid_chain_sector_without_the_boot_signature() {
        // 首 EBR 正常，链接指向的下一级 EBR 丢了 0x55AA：整条链按签名缺失拒绝。
        let first = standard_ebr(Some((0x0F, 50, 1)), Some((0x83, 1, 10)));
        let mut second = standard_ebr(None, Some((0x83, 1, 10)));
        second[MBR_SIGNATURE_OFFSET] = 0;
        let result = walk_extended(100, WIDE, |lba| {
            if lba == 100 {
                Ok(first.clone())
            } else {
                Ok(second.clone())
            }
        });
        assert_eq!(result, Err(TableError::MbrSignatureMissing));
    }

    #[test]
    fn detects_loops() {
        let image = standard_ebr(Some((0x0F, 0, 1)), None);
        let result = walk_extended(50, WIDE, |_| Ok(image.clone()));
        assert_eq!(result, Err(TableError::ExtendedChainLoop { lba: 50 }));
    }

    #[test]
    fn rejects_overlong_chain() {
        let result = walk_extended(100, WIDE, |lba| {
            let next = u32::try_from(lba - 100 + 1).expect("测试偏移可表示");
            Ok(standard_ebr(Some((0x0F, next, 1)), Some((0x83, 0, 8))))
        });
        assert_eq!(
            result,
            Err(TableError::ExtendedChainTooLong { max: MAX_LOGICAL })
        );
    }

    #[test]
    fn a_chain_of_empty_data_slots_is_bounded_by_the_steps_it_takes() {
        // 数据槽全空、每级只把链推进一个扇区：逻辑分区一个也没有，但步数必须被截住。
        assert_eq!(
            walk_extended(1, WIDE, |lba| {
                let next = u32::try_from(lba).expect("测试偏移可表示");
                Ok(standard_ebr(Some((0x0F, next, 1)), None))
            }),
            Err(TableError::ExtendedChainTooLong { max: MAX_LOGICAL })
        );
    }

    #[test]
    fn rejects_a_zero_start() {
        assert_eq!(
            walk_extended(0, WIDE, |_| Ok(vec![0u8; 512])),
            Err(TableError::ExtendedChainStartZero)
        );
    }

    #[test]
    fn rejects_sectors_shorter_than_the_signature() {
        // 478 够放两条记录，但不够索引 510/511 的签名；下界必须是 512。
        for len in [478usize, 511] {
            let result = walk_extended(100, WIDE, move |_| Ok(vec![0u8; len]));
            assert_eq!(
                result,
                Err(TableError::BufferTooSmall {
                    needed: 512,
                    actual: len
                }),
                "len {len}"
            );
        }
    }

    #[test]
    fn rejects_a_link_that_leaves_the_container() {
        let image = standard_ebr(Some((0x0F, 10_000, 1)), None);
        // 容器只覆盖 [100, 200)：下一级 EBR 落到 10100 明显越界。
        let result = walk_extended(100, (100, 200), |_| Ok(image.clone()));
        assert_eq!(
            result,
            Err(TableError::ExtendedChainOutOfRange {
                lba: 10_100,
                base: 100,
                end: 200
            })
        );
    }

    #[test]
    fn rejects_a_logical_partition_that_leaves_the_container() {
        let image = standard_ebr(None, Some((0x83, 1, 100)));
        let result = walk_extended(100, (100, 150), |_| Ok(image.clone()));
        assert!(matches!(
            result,
            Err(TableError::ExtendedChainOutOfRange { .. })
        ));
    }

    #[test]
    fn rejects_an_invalid_boot_indicator() {
        let mut image = standard_ebr(None, Some((0x83, 1, 10)));
        image[MBR_ENTRY_BASE] = 0x42;
        assert_eq!(
            walk_extended(100, WIDE, |_| Ok(image.clone())),
            Err(TableError::ExtendedEntryBoot {
                lba: 100,
                boot: 0x42
            })
        );
    }

    #[test]
    fn rejects_a_logical_entry_that_declares_no_sectors() {
        let image = standard_ebr(None, Some((0x83, 1, 0)));
        assert_eq!(
            walk_extended(100, WIDE, |_| Ok(image.clone())),
            Err(TableError::ExtendedEntryZeroLength { lba: 100 })
        );
    }

    #[test]
    fn rejects_a_logical_range_covering_its_current_ebr() {
        let image = standard_ebr(None, Some((0x83, 0, 100)));
        assert_eq!(
            walk_extended(100, WIDE, |_| Ok(image.clone())),
            Err(TableError::ExtendedEbrOverlap {
                ebr_lba: 100,
                logical: 5
            })
        );
    }

    #[test]
    fn rejects_overlapping_logical_ranges() {
        let first = standard_ebr(Some((0x0F, 100, 100)), Some((0x83, 150, 100)));
        let second = standard_ebr(None, Some((0x83, 60, 10)));
        let result = walk_extended(100, WIDE, |lba| {
            if lba == 100 {
                Ok(first.clone())
            } else {
                Ok(second.clone())
            }
        });
        assert_eq!(
            result,
            Err(TableError::ExtendedLogicalOverlap {
                first: 5,
                second: 6
            })
        );
    }

    #[test]
    fn rejects_a_logical_range_covering_the_next_unvisited_ebr() {
        let first = standard_ebr(Some((0x0F, 100, 100)), Some((0x83, 50, 100)));
        let second = standard_ebr(None, Some((0x83, 63, 10)));
        let result = walk_extended(100, WIDE, |lba| {
            if lba == 100 {
                Ok(first.clone())
            } else {
                Ok(second.clone())
            }
        });
        assert_eq!(
            result,
            Err(TableError::ExtendedEbrOverlap {
                ebr_lba: 200,
                logical: 5
            })
        );
    }

    #[test]
    fn accepts_ebrs_and_logical_ranges_that_do_not_overlap() {
        let first = standard_ebr(Some((0x0F, 200, 100)), Some((0x83, 63, 100)));
        let second = standard_ebr(None, Some((0x83, 63, 10)));
        let chain = walk_extended(100, (100, 1000), |lba| {
            if lba == 100 {
                Ok(first.clone())
            } else {
                Ok(second.clone())
            }
        })
        .expect("EBR 与两个逻辑区间应互不重叠");
        assert_eq!(chain.logical.len(), 2);
        assert_eq!(chain.logical[0].start_lba, 163);
        assert_eq!(chain.logical[1].start_lba, 363);
    }

    #[test]
    fn a_type_zero_slot_with_a_leftover_size_is_still_empty() {
        // 空槽判据只看类型字节：残留长度不能让一个空槽变成"已用记录"。
        let mut image = standard_ebr(None, None);
        image[MBR_ENTRY_BASE + MBR_ENTRY_BYTES + 12..MBR_ENTRY_BASE + MBR_ENTRY_BYTES + 16]
            .copy_from_slice(&9u32.to_le_bytes());
        let chain = walk_extended(100, WIDE, |_| Ok(image.clone())).expect("空链应可遍历");
        assert!(chain.logical.is_empty());
    }
}
