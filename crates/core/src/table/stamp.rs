//! 表区摘要：按实际表结构覆盖元数据，用于写前“字节未变”核对。
//!
//! 摘要不承诺密码学强度，只承诺同输入同输出、任一所覆盖字节变化即不同。四条独立
//! FNV-1a 通道拼成 32 字节，避免单通道在短输入上的碰撞面。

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
}
