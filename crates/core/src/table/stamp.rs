//! 表区摘要：把两端元数据窗口折叠成 32 字节，用于写前"字节未变"核对。
//!
//! 摘要不承诺密码学强度，只承诺同输入同输出、任一字节不同即不同。四条独立
//! FNV-1a 通道拼成 32 字节，避免单通道在短输入上的碰撞面。

use crate::region::Region;

/// 两端各取样的元数据窗口。
///
/// 主/备 GPT 头与条目数组都在介质两端：首窗口覆盖保护 MBR、主头、主条目数组
/// 与常见的起始对齐空隙，尾窗口覆盖备份条目数组与备份头。窗口完整读取，而不是
/// 只挑首/次/末三个扇区——条目数组中段漂移同样必须被看见。
const STAMP_ZONE_BYTES: u64 = 1 << 20;

/// 写前摘要取样的区间：介质首尾两个元数据窗口，去重后按起点升序。
///
/// 观察层与执行层都必须用同一组取样点，否则"写前摘要"无法复核。
pub fn stamp_regions(total_bytes: u64, sector_size: u64) -> Vec<Region> {
    if total_bytes == 0 || sector_size == 0 {
        return Vec::new();
    }
    let head_end = STAMP_ZONE_BYTES.min(total_bytes);
    let tail_start = total_bytes.saturating_sub(STAMP_ZONE_BYTES);
    let mut bounds = vec![(0, head_end)];
    if tail_start > head_end {
        bounds.push((tail_start, total_bytes));
    }
    bounds
        .into_iter()
        .filter_map(|(start, end)| Region::sized(start, end - start).ok())
        .collect()
}

/// 计算多段字节的摘要；段与段的边界参与折叠（不同切分得到不同结果）。
pub fn table_stamp(parts: &[&[u8]]) -> [u8; 32] {
    const PRIME: u64 = 0x0000_0100_0000_01b3;
    const BASIS: u64 = 0xcbf2_9ce4_8422_2325;
    let mut out = [0u8; 32];
    for lane in 0u64..4 {
        let mut hash = BASIS ^ lane.wrapping_mul(0x9e37_79b9_7f4a_7c15);
        for (index, part) in parts.iter().enumerate() {
            hash ^= index as u64;
            hash = hash.wrapping_mul(PRIME);
            for &byte in *part {
                hash ^= u64::from(byte);
                hash = hash.wrapping_mul(PRIME);
            }
        }
        let at = lane as usize * 8;
        out[at..at + 8].copy_from_slice(&hash.to_le_bytes());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identical_inputs_agree_and_any_change_differs() {
        let a = table_stamp(&[b"abc", b"def"]);
        assert_eq!(a, table_stamp(&[b"abc", b"def"]));
        assert_ne!(a, table_stamp(&[b"abd", b"def"]));
        assert_ne!(a, table_stamp(&[b"abcdef", b""]));
    }

    #[test]
    fn empty_input_is_stable() {
        assert_eq!(table_stamp(&[]), table_stamp(&[]));
    }

    #[test]
    fn the_metadata_windows_cover_both_ends_and_the_whole_entry_array() {
        const SECTOR: u64 = 512;
        let total = 64 << 20;
        let regions = stamp_regions(total, SECTOR);
        let covered = |offset: u64| {
            regions
                .iter()
                .any(|region| offset >= region.start() && offset < region.end())
        };
        // 主 GPT 条目数组中段（远在第 3 个扇区之后）与备份数组中段都必须被覆盖。
        assert!(covered(8 * SECTOR), "主条目数组中段必须参与摘要");
        assert!(covered(64 * SECTOR), "主条目数组末端必须参与摘要");
        assert!(covered(total - 8 * SECTOR), "备份条目数组中段必须参与摘要");
        assert!(!covered(32 << 20), "两端窗口之外的数据区不进入摘要");
    }

    #[test]
    fn a_target_shorter_than_two_windows_is_read_once() {
        let regions = stamp_regions(4096, 512);
        assert_eq!(regions.len(), 1);
        assert_eq!((regions[0].start(), regions[0].end()), (0, 4096));
    }
}
