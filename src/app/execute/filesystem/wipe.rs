//! 残留签名的擦除：按分区几何算出擦除区间并经唯一写通道清零。

use super::{ERASE_COUNT, ERASE_RADIUS, ERASE_WINDOW_BYTES, SIGNATURE_SITE_BYTES, WIPE_CHUNK};
use crate::app::execute::{ExecError, WriteChannel};

use diskedit_core::region::Region;

/// 经唯一写通道把擦除区间的字节清零并落盘。
pub(super) fn wipe(channel: &mut WriteChannel<'_>, ranges: &[(u64, u64)]) -> Result<(), ExecError> {
    let zeros = vec![0u8; WIPE_CHUNK];
    for &(offset, len) in ranges {
        let mut at = 0;
        while at < len {
            let take = (len - at).min(WIPE_CHUNK as u64);
            let take_usize = usize::try_from(take).map_err(|_| {
                ExecError::InvalidPlan("an erase chunk does not fit this platform".to_owned())
            })?;
            let region = Region::sized(offset + at, take).map_err(|_| {
                ExecError::InvalidPlan("an erase range does not fit the partition".to_owned())
            })?;
            channel.write(region, &zeros[..take_usize])?;
            at += take;
        }
        channel.finish()?;
    }
    Ok(())
}

/// 建卷前要擦掉的残留签名区间；起点与长度按扇区对齐，末点保护分区末尾。
pub(super) fn erase_ranges(part_len: u64, sector_size: u64) -> Result<Vec<(u64, u64)>, String> {
    if part_len == 0 {
        return Err("the partition holds no bytes to format".to_owned());
    }
    let unit = sector_size.max(1);
    let count = ERASE_COUNT.min(part_len / ERASE_RADIUS);
    let site = ceil_to_unit(SIGNATURE_SITE_BYTES, unit).min(part_len);
    let mut ranges = Vec::new();
    for index in 0..count {
        let offset = floor_to_unit(part_len.saturating_mul(index) / count, unit);
        let len = site.min(part_len - offset);
        if len > 0 {
            ranges.push((offset, len));
        }
    }
    let window = ceil_to_unit(ERASE_WINDOW_BYTES, unit);
    let tail_start = floor_to_unit(part_len.saturating_sub(window), unit);
    let tail_len = part_len - tail_start;
    if !ranges
        .iter()
        .any(|&(offset, len)| offset == tail_start && len == tail_len)
    {
        ranges.push((tail_start, tail_len));
    }
    Ok(ranges)
}

pub(super) fn floor_to_unit(value: u64, unit: u64) -> u64 {
    value / unit * unit
}

pub(super) fn ceil_to_unit(value: u64, unit: u64) -> u64 {
    value.div_ceil(unit).saturating_mul(unit)
}

#[cfg(test)]
mod tests {
    use super::super::SIGNATURE_SITE_BYTES;
    use super::*;

    #[test]
    fn erase_ranges_protect_both_ends() {
        let ranges = erase_ranges(64 << 20, 512).expect("区间");
        assert_eq!(ranges.first().map(|range| range.0), Some(0));
        assert_eq!(ranges.last().map(|range| range.0 + range.1), Some(64 << 20));
        for &(offset, len) in &ranges {
            assert_eq!(offset % 512, 0);
            assert!(offset + len <= 64 << 20);
        }
    }

    #[test]
    fn erase_window_never_exceeds_the_partition() {
        let ranges = erase_ranges(4096, 512).expect("区间");
        assert_eq!(ranges, vec![(0, 4096)]);
        assert!(erase_ranges(0, 512).is_err());
    }

    #[test]
    fn units_round_as_expected() {
        assert_eq!(floor_to_unit(4097, 512), 4096);
        assert_eq!(ceil_to_unit(4097, 512), 4608);
        assert_eq!(SIGNATURE_SITE_BYTES % 1024, 0);
    }
}
