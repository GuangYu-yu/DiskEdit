//! 表区摘要：按实际表结构覆盖元数据，用于写前“字节未变”核对。
//!
//! 摘要是 SHA-256，编码带域分隔、段数与每段长度前缀，使段边界参与摘要；同输入
//! 同输出，不同切分得到不同摘要。

use sha2::{Digest, Sha256};

use crate::record::Preimage;
use crate::region::Region;

/// 一次观察确定的表区取样范围及其摘要。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TableSnapshot {
    digest: [u8; 32],
    regions: Vec<Region>,
}

impl TableSnapshot {
    /// 从按 `regions` 顺序读出的字节计算摘要。区间不得重叠，也不得在调用方
    /// 合并相邻区间后仍保留不同边界；执行端会按同一顺序重读并参与摘要。
    pub fn from_parts(regions: Vec<Region>, parts: &[&[u8]]) -> Self {
        assert_eq!(regions.len(), parts.len());
        Self::from_digest(table_stamp(parts), regions)
    }

    /// 观察层已算出摘要时，保留该摘要及其区间供执行端复核。
    pub fn from_digest(digest: [u8; 32], regions: Vec<Region>) -> Self {
        Self { digest, regions }
    }

    pub fn digest(&self) -> [u8; 32] {
        self.digest
    }

    /// 按摘要计算顺序排列的实际取样区间。
    pub fn regions(&self) -> &[Region] {
        &self.regions
    }
}

/// 用记录里的写前原像字节替换摘要窗口中被原像覆盖的部分，其余字节保持当前盘面。
///
/// 观察层在写前计算计划摘要与执行端在写前闸复核共用这一份区间映射：只有与原像
/// 重叠的窗口切片被 `preimage.data` 替换，窗口其余字节保留原样。
pub fn reconstruct_stamp_parts(
    regions: &[Region],
    current: &[Vec<u8>],
    preimages: &[Preimage],
) -> Vec<Vec<u8>> {
    let mut restored = current.to_vec();
    for (window, bytes) in regions.iter().zip(restored.iter_mut()) {
        for preimage in preimages {
            let Ok(region) = Region::sized(preimage.offset, preimage.len) else {
                continue;
            };
            if window.end() <= region.start() || region.end() <= window.start() {
                continue;
            }
            let start = window.start().max(region.start());
            let end = window.end().min(region.end());
            let Ok(from) = usize::try_from(start - window.start()) else {
                continue;
            };
            let Ok(to) = usize::try_from(end - window.start()) else {
                continue;
            };
            let Some(source) = usize::try_from(start - region.start()).ok() else {
                continue;
            };
            let Some(source_end) = source.checked_add(to - from) else {
                continue;
            };
            if to > bytes.len() || source_end > preimage.data.len() {
                continue;
            }
            bytes[from..to].copy_from_slice(&preimage.data[source..source_end]);
        }
    }
    restored
}

/// 计算多段字节的 SHA-256 摘要；段边界参与编码（不同切分得到不同结果）。
///
/// 编码为域分隔串、段数的小端 `u64`、随后每段的长度小端 `u64` 与原始字节。
pub fn table_stamp(parts: &[&[u8]]) -> [u8; 32] {
    const DOMAIN: &[u8] = b"diskedit.table_stamp.v1\0";
    let mut hasher = Sha256::new();
    hasher.update(DOMAIN);
    hasher.update((parts.len() as u64).to_le_bytes());
    for part in parts {
        hasher.update((part.len() as u64).to_le_bytes());
        hasher.update(part);
    }
    hasher.finalize().into()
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
    fn digest_is_sha256_over_the_segmented_encoding() {
        // SHA-256("diskedit.table_stamp.v1\0" || 2u64 LE || 3u64 LE || "abc" || 3u64 LE || "def")
        assert_eq!(
            table_stamp(&[b"abc", b"def"]),
            [
                0x0a, 0xb6, 0x7e, 0x1d, 0x85, 0x30, 0xbe, 0xdf, 0xb2, 0x64, 0x0d, 0x07, 0xda, 0xcb,
                0x40, 0x7e, 0x29, 0xe8, 0x75, 0xfa, 0x4b, 0xcb, 0x83, 0x7f, 0x07, 0x78, 0x5d, 0x3f,
                0xd3, 0xd7, 0x6a, 0x77,
            ]
        );
    }

    #[test]
    fn long_inputs_are_stable_and_sensitive_to_a_single_byte() {
        let mut long = vec![0u8; 1 << 20];
        let baseline = table_stamp(&[&long]);
        assert_eq!(baseline, table_stamp(&[&long]));
        for index in [0usize, (1 << 19), long.len() - 1] {
            long[index] ^= 0x01;
            assert_ne!(
                baseline,
                table_stamp(&[&long]),
                "字节 {index} 变化应改变摘要"
            );
            long[index] ^= 0x01;
        }
        assert_ne!(table_stamp(&[b"ab", b"c"]), table_stamp(&[b"a", b"bc"]));
    }
}
