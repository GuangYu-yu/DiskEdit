//! 单位换算：二进制尺寸常量与扇区取整。
//!
//! 所有换算都以 `u64` 字节为基准，溢出返回 `None`。
//! 十进制后缀的解析属于命令行层，不在纯核内。

use super::GeometryError;
use super::sector::SectorSize;

/// 字节数不能无损换算成指定单位。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ArithmeticError {
    /// 单位为零，不能作除数。
    ZeroUnit,
    /// 扇区尺寸不在几何允许集合内。
    UnsupportedSectorSize(u64),
    /// 字节数不是单位的整数倍。
    UnalignedBytes { bytes: u64, unit: u64 },
    /// 乘法越过 `u64` 上界。
    Overflow,
}

impl std::fmt::Display for ArithmeticError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ZeroUnit => f.write_str("byte unit is zero"),
            Self::UnsupportedSectorSize(size) => {
                write!(f, "unsupported logical sector size {size}")
            }
            Self::UnalignedBytes { bytes, unit } => {
                write!(f, "{bytes} bytes is not a multiple of {unit}")
            }
            Self::Overflow => f.write_str("byte offset overflows u64"),
        }
    }
}

impl std::error::Error for ArithmeticError {}

impl From<GeometryError> for ArithmeticError {
    fn from(error: GeometryError) -> Self {
        match error {
            GeometryError::ZeroSectorSize | GeometryError::MisalignedPowerOfTwo(0) => {
                Self::ZeroUnit
            }
            GeometryError::UnsupportedSectorSize(size) => Self::UnsupportedSectorSize(size),
            GeometryError::MisalignedPowerOfTwo(_) | GeometryError::Overflow => Self::Overflow,
        }
    }
}

/// 要求 `bytes` 是 `unit` 的整数倍，返回精确单位数；绝不截断余数。
pub fn bytes_to_units_exact(bytes: u64, unit: u64) -> Result<u64, ArithmeticError> {
    if unit == 0 {
        return Err(ArithmeticError::ZeroUnit);
    }
    if !bytes.is_multiple_of(unit) {
        return Err(ArithmeticError::UnalignedBytes { bytes, unit });
    }
    Ok(bytes / unit)
}

/// 字节数精确换算为扇区数。
pub fn bytes_to_sectors_exact(bytes: u64, sector: u64) -> Result<u64, ArithmeticError> {
    bytes_to_units_exact(bytes, sector)
}

/// LBA 换算成字节偏移，并检查乘法溢出。
pub fn lba_byte_offset(lba: u64, sector: u64) -> Result<u64, ArithmeticError> {
    if sector == 0 {
        return Err(ArithmeticError::ZeroUnit);
    }
    lba.checked_mul(sector).ok_or(ArithmeticError::Overflow)
}

pub const KIB: u64 = 1024;
pub const MIB: u64 = KIB * 1024;
pub const GIB: u64 = MIB * 1024;
pub const TIB: u64 = GIB * 1024;
pub const PIB: u64 = TIB * 1024;

/// 覆盖 `bytes` 所需的最少扇区数，向上取整。
pub fn sectors_ceil(bytes: u64, sector: SectorSize) -> Option<u64> {
    let size = sector.bytes();
    let full = bytes / size;
    if bytes.is_multiple_of(size) {
        Some(full)
    } else {
        full.checked_add(1)
    }
}

/// `bytes` 含多少个完整扇区，向下取整。
pub fn sectors_floor(bytes: u64, sector: SectorSize) -> u64 {
    bytes / sector.bytes()
}

/// 扇区数换算为字节数。
pub fn bytes_of_sectors(sectors: u64, sector: SectorSize) -> Option<u64> {
    sectors.checked_mul(sector.bytes())
}

/// 按扇区向下取整的字节数。
pub fn floor_to_sector(bytes: u64, sector: SectorSize) -> u64 {
    bytes - bytes % sector.bytes()
}

/// 按扇区向上取整的字节数。
pub fn ceil_to_sector(bytes: u64, sector: SectorSize) -> Result<u64, GeometryError> {
    let sectors = sectors_ceil(bytes, sector).ok_or(GeometryError::Overflow)?;
    bytes_of_sectors(sectors, sector).ok_or(GeometryError::Overflow)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sector(bytes: u64) -> SectorSize {
        SectorSize::new(bytes).expect("测试扇区应合法")
    }

    #[test]
    fn binary_constants_are_consistent() {
        assert_eq!(MIB / KIB, 1024);
        assert_eq!(GIB / MIB, 1024);
        assert_eq!(TIB / GIB, 1024);
        assert_eq!(PIB / TIB, 1024);
    }

    #[test]
    fn sector_counts_round_up() {
        let s = sector(512);
        assert_eq!(sectors_ceil(0, s), Some(0));
        assert_eq!(sectors_ceil(1, s), Some(1));
        assert_eq!(sectors_ceil(512, s), Some(1));
        assert_eq!(sectors_ceil(513, s), Some(2));
        assert_eq!(sectors_ceil(1023, s), Some(2));
    }

    #[test]
    fn sector_counts_round_down() {
        let s = sector(512);
        assert_eq!(sectors_floor(0, s), 0);
        assert_eq!(sectors_floor(511, s), 0);
        assert_eq!(sectors_floor(512, s), 1);
        assert_eq!(sectors_floor(1023, s), 1);
        assert_eq!(sectors_floor(u64::MAX, s), u64::MAX / 512);
    }

    #[test]
    fn byte_conversions_cover_extremes() {
        let s = sector(4096);
        assert_eq!(bytes_of_sectors(0, s), Some(0));
        assert_eq!(bytes_of_sectors(1, s), Some(4096));
        assert_eq!(bytes_of_sectors(u64::MAX, s), None);
        assert_eq!(ceil_to_sector(0, s), Ok(0));
        assert_eq!(ceil_to_sector(1, s), Ok(4096));
        assert_eq!(ceil_to_sector(u64::MAX, s), Err(GeometryError::Overflow));
    }

    #[test]
    fn floor_handles_unaligned() {
        let s = sector(512);
        assert_eq!(floor_to_sector(0, s), 0);
        assert_eq!(floor_to_sector(511, s), 0);
        assert_eq!(floor_to_sector(512, s), 512);
        assert_eq!(floor_to_sector(1025, s), 1024);
    }

    #[test]
    fn exact_conversions_refuse_remainders_zero_units_and_overflow() {
        assert_eq!(bytes_to_sectors_exact(1024, 512), Ok(2));
        assert_eq!(
            bytes_to_sectors_exact(1023, 512),
            Err(ArithmeticError::UnalignedBytes {
                bytes: 1023,
                unit: 512
            })
        );
        assert_eq!(bytes_to_sectors_exact(0, 512), Ok(0));
        assert_eq!(
            bytes_to_sectors_exact(512, 0),
            Err(ArithmeticError::ZeroUnit)
        );
        assert_eq!(lba_byte_offset(2048, 512), Ok(1 << 20));
        assert_eq!(
            lba_byte_offset(u64::MAX, 512),
            Err(ArithmeticError::Overflow)
        );
        assert_eq!(lba_byte_offset(0, 0), Err(ArithmeticError::ZeroUnit));
    }

    #[test]
    fn cross_unit_sizes_stay_exact() {
        let s = sector(4096);
        assert_eq!(bytes_of_sectors(MIB / 4096, s), Some(MIB));
        assert_eq!(sectors_ceil(GIB, s), Some(GIB / 4096));
    }
}
