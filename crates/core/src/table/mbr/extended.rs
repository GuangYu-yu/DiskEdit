//! 扩展分区链：从首 EBR 出发逐级读取逻辑分区。
//!
//! 每一级 EBR 的第一条记录指向下一级 EBR（相对当前 EBR），第二条记录是本级逻辑分区
//! （相对当前 EBR 的起点）。读取由调用方提供的闭包完成，因此本模块仍是纯函数。

use super::super::TableError;
use super::primary::{MBR_ENTRY_BASE, MBR_ENTRY_BYTES, MBR_SIGNATURE_OFFSET, MbrEntry};

/// 扩展链允许的最大逻辑分区数。
pub const MAX_LOGICAL: usize = 128;

/// 一个 EBR 扇区至少要有到签名末端（510 + 2 字节）的长度。
const MBR_SECTOR_BYTES: usize = MBR_SIGNATURE_OFFSET + 2;

/// 遍历扩展链，返回逻辑分区（起始 LBA 已换算为绝对地址）。
///
/// `container` 是扩展分区在盘上的半开区间 `(base, end)`；链中每一级 EBR 与它指向的
/// 下一级都必须落在容器内，越出即按畸形几何拒绝。`read` 必须按绝对 LBA 返回该扇区
/// 字节；返回 `Err` 时整个遍历失败。
pub fn walk_extended(
    first_ebr_lba: u64,
    container: (u64, u64),
    mut read: impl FnMut(u64) -> Result<Vec<u8>, TableError>,
) -> Result<Vec<MbrEntry>, TableError> {
    let (base, end) = container;
    // LBA0 是主引导记录，不是 EBR；把零值当成"空链"会掩盖上游漏填的起点。
    if first_ebr_lba == 0 {
        return Err(TableError::ExtendedChainStartZero);
    }
    let mut logical = Vec::new();
    let mut current = first_ebr_lba;
    let mut visited = Vec::new();
    while current != 0 {
        // 每级 EBR 都先确认自己在容器内，再谈签名与记录。
        ensure_in_container(current, base, end)?;
        if visited.contains(&current) {
            return Err(TableError::ExtendedChainLoop { lba: current });
        }
        // 上界按访问步数计：没有数据槽的 EBR 只推进链、不产生逻辑分区，只数逻辑
        // 分区会让一条纯链接链逐扇区读到盘尾。
        if visited.len() >= MAX_LOGICAL {
            return Err(TableError::ExtendedChainTooLong { max: MAX_LOGICAL });
        }
        visited.push(current);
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
        let link = parse_entry(&sector[MBR_ENTRY_BASE..MBR_ENTRY_BASE + MBR_ENTRY_BYTES]);
        let data = parse_entry(
            &sector[MBR_ENTRY_BASE + MBR_ENTRY_BYTES..MBR_ENTRY_BASE + 2 * MBR_ENTRY_BYTES],
        );
        if !link.is_empty() {
            ensure_boot(link.boot, current)?;
        }
        if !data.is_empty() {
            ensure_boot(data.boot, current)?;
            if data.size_lba == 0 {
                // 有类型却不声明长度：这不是空槽，而是自相矛盾的记录。
                return Err(TableError::ExtendedEntryZeroLength { lba: current });
            }
            let start = current.checked_add(u64::from(data.start_lba)).ok_or(
                TableError::InvalidGeometry("logical partition start overflow"),
            )?;
            // 逻辑分区的绝对起止同样必须在容器内；否则写路径会拿到越界区间。
            ensure_in_container(start, base, end)?;
            let last = start.checked_add(u64::from(data.size_lba) - 1).ok_or(
                TableError::InvalidGeometry("logical partition end overflow"),
            )?;
            ensure_in_container(last, base, end)?;
            logical.push(MbrEntry {
                boot: data.boot,
                part_type: data.part_type,
                start_lba: u32::try_from(start).map_err(|_| {
                    TableError::InvalidGeometry("logical partition start exceeds 32 bits")
                })?,
                size_lba: data.size_lba,
            });
        }
        if link.is_extended() {
            current = current
                .checked_add(u64::from(link.start_lba))
                .ok_or(TableError::InvalidGeometry("next EBR overflow"))?;
        } else if link.is_empty() {
            current = 0;
        } else {
            // 链接槽有内容却不是扩展类型：链在这里断了，但它不是链尾。继续走会把
            // 后续扇区当成不存在，按链损坏拒绝而不是替盘面猜一个结束点。
            return Err(TableError::ExtendedLinkNotExtended {
                lba: current,
                part_type: link.part_type,
            });
        }
    }
    Ok(logical)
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

fn parse_entry(raw: &[u8]) -> MbrEntry {
    MbrEntry {
        boot: raw[0],
        part_type: raw[4],
        start_lba: u32::from_le_bytes(raw[8..12].try_into().expect("偏移已校验")),
        size_lba: u32::from_le_bytes(raw[12..16].try_into().expect("偏移已校验")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::table::mbr::primary::MBR_SIGNATURE_OFFSET;

    fn ebr(link: Option<(u8, u32, u32)>, data: Option<(u8, u32, u32)>) -> Vec<u8> {
        let mut sector = vec![0u8; 512];
        let write = |sector: &mut Vec<u8>, slot: usize, entry: (u8, u32, u32)| {
            let offset = MBR_ENTRY_BASE + slot * MBR_ENTRY_BYTES;
            sector[offset + 4] = entry.0;
            sector[offset + 8..offset + 12].copy_from_slice(&entry.1.to_le_bytes());
            sector[offset + 12..offset + 16].copy_from_slice(&entry.2.to_le_bytes());
        };
        if let Some(entry) = link {
            write(&mut sector, 0, entry);
        }
        if let Some(entry) = data {
            write(&mut sector, 1, entry);
        }
        sector[MBR_SIGNATURE_OFFSET] = 0x55;
        sector[MBR_SIGNATURE_OFFSET + 1] = 0xAA;
        sector
    }

    /// 一个足够大的容器，专门让既有用例只关注链本身。
    const WIDE: (u64, u64) = (0, 1 << 40);

    #[test]
    fn walks_a_single_logical_partition() {
        let image = ebr(None, Some((0x83, 63, 100)));
        let read = |lba| {
            assert_eq!(lba, 2048);
            Ok(image.clone())
        };
        let entries = walk_extended(2048, WIDE, read).expect("应可遍历");
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].start_lba, 2048 + 63);
    }

    #[test]
    fn stops_when_link_is_absent() {
        let image = ebr(None, Some((0x83, 1, 10)));
        let entries = walk_extended(100, WIDE, |_| Ok(image.clone())).expect("应可遍历");
        assert_eq!(entries.len(), 1);
    }

    #[test]
    fn rejects_a_mid_chain_sector_without_the_boot_signature() {
        // 首 EBR 正常，链接指向的下一级 EBR 丢了 0x55AA：整条链按签名缺失拒绝。
        let first = ebr(Some((0x0F, 50, 0)), Some((0x83, 1, 10)));
        let mut second = ebr(None, Some((0x83, 1, 10)));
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
        let image = ebr(Some((0x0F, 0, 0)), None);
        let result = walk_extended(50, WIDE, |_| Ok(image.clone()));
        assert_eq!(result, Err(TableError::ExtendedChainLoop { lba: 50 }));
    }

    #[test]
    fn rejects_overlong_chain() {
        let image = ebr(Some((0x0F, 1, 0)), Some((0x83, 0, 8)));
        let result = walk_extended(100, WIDE, |lba| {
            let _ = lba;
            Ok(image.clone())
        });
        assert_eq!(
            result,
            Err(TableError::ExtendedChainTooLong { max: MAX_LOGICAL })
        );
    }

    #[test]
    fn a_chain_of_empty_data_slots_is_bounded_by_the_steps_it_takes() {
        // 数据槽全空、每级只把链推进一个扇区：逻辑分区一个也没有，但步数必须被截住。
        let image = ebr(Some((0x0F, 1, 0)), None);
        assert_eq!(
            walk_extended(1, WIDE, |_| Ok(image.clone())),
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
        let image = ebr(Some((0x0F, 10_000, 0)), None);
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
        let image = ebr(None, Some((0x83, 1, 100)));
        let result = walk_extended(100, (100, 150), |_| Ok(image.clone()));
        assert!(matches!(
            result,
            Err(TableError::ExtendedChainOutOfRange { .. })
        ));
    }

    #[test]
    fn rejects_an_invalid_boot_indicator() {
        let mut image = ebr(None, Some((0x83, 1, 10)));
        image[MBR_ENTRY_BASE + MBR_ENTRY_BYTES] = 0x42;
        assert_eq!(
            walk_extended(100, WIDE, |_| Ok(image.clone())),
            Err(TableError::ExtendedEntryBoot {
                lba: 100,
                boot: 0x42
            })
        );
    }

    #[test]
    fn rejects_a_link_slot_that_is_not_an_extended_partition() {
        // 链接槽有内容但类型是普通数据分区：链在此断掉，不能当成链尾。
        let image = ebr(Some((0x83, 10, 0)), Some((0x83, 1, 10)));
        assert_eq!(
            walk_extended(100, WIDE, |_| Ok(image.clone())),
            Err(TableError::ExtendedLinkNotExtended {
                lba: 100,
                part_type: 0x83
            })
        );
    }

    #[test]
    fn rejects_a_logical_entry_that_declares_no_sectors() {
        let image = ebr(None, Some((0x83, 1, 0)));
        assert_eq!(
            walk_extended(100, WIDE, |_| Ok(image.clone())),
            Err(TableError::ExtendedEntryZeroLength { lba: 100 })
        );
    }

    #[test]
    fn a_type_zero_slot_with_a_leftover_size_is_still_empty() {
        // 空槽判据只看类型字节：残留长度不能让一个空槽变成"已用记录"。
        let mut image = ebr(None, None);
        image[MBR_ENTRY_BASE + MBR_ENTRY_BYTES + 12..MBR_ENTRY_BASE + MBR_ENTRY_BYTES + 16]
            .copy_from_slice(&9u32.to_le_bytes());
        let entries = walk_extended(100, WIDE, |_| Ok(image.clone())).expect("空链应可遍历");
        assert!(entries.is_empty());
    }
}
