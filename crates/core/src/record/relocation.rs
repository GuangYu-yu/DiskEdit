//! 搬移意图携带的几何快照。
//!
//! 意图帧的第一个字段保存这份编码：数据步的源、长度、目标与块大小决定进度帧的
//! 游标含义，重算计划时必须沿用同一组值才能与记录对上。

use super::{Frame, FrameKind};

const RELOCATION_SPEC_MAGIC: &[u8] = b"diskedit-relocate-v1";
const RELOCATION_VALUES: usize = 6;

/// 搬移或复制作业的几何快照，保存在意图帧中。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RelocationSpec {
    pub resumable: bool,
    pub source_lba: u64,
    pub sectors: u64,
    pub dest_lba: u64,
    pub chunk: u64,
    pub sector_size: u64,
    pub disk_len: u64,
}

/// 搬移几何在执行前必须满足的条件。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RelocationGeometryError {
    ZeroSectorSize,
    SectorSizeMismatch { recorded: u64, current: u64 },
    ZeroSectors,
    InvalidChunk,
    RangeOverflow,
    RangeOutsideDisk,
    DiskLengthMismatch { recorded: u64, current: u64 },
}

impl std::fmt::Display for RelocationGeometryError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ZeroSectorSize => f.write_str("sector size is zero"),
            Self::SectorSizeMismatch { recorded, current } => write!(
                f,
                "recorded sector size {recorded} does not match the table sector size {current}"
            ),
            Self::ZeroSectors => f.write_str("the relocation range is empty"),
            Self::InvalidChunk => {
                f.write_str("chunk size must be a nonzero multiple of the sector size")
            }
            Self::RangeOverflow => f.write_str("a relocation range overflows u64"),
            Self::RangeOutsideDisk => f.write_str("a relocation range ends outside the disk"),
            Self::DiskLengthMismatch { recorded, current } => write!(
                f,
                "recorded disk length {recorded} does not match the current length {current}"
            ),
        }
    }
}

impl std::error::Error for RelocationGeometryError {}

impl RelocationSpec {
    /// 执行前的语义校验；`decode` 本身只负责格式，允许占位几何通过。
    pub fn checked_geometry(
        &self,
        current_sector_size: u64,
        current_disk_len: u64,
    ) -> Result<(), RelocationGeometryError> {
        if self.sector_size == 0 || current_sector_size == 0 {
            return Err(RelocationGeometryError::ZeroSectorSize);
        }
        if self.sector_size != current_sector_size {
            return Err(RelocationGeometryError::SectorSizeMismatch {
                recorded: self.sector_size,
                current: current_sector_size,
            });
        }
        if self.disk_len != current_disk_len {
            return Err(RelocationGeometryError::DiskLengthMismatch {
                recorded: self.disk_len,
                current: current_disk_len,
            });
        }
        if self.sectors == 0 {
            return Err(RelocationGeometryError::ZeroSectors);
        }
        if self.chunk == 0 || !self.chunk.is_multiple_of(self.sector_size) {
            return Err(RelocationGeometryError::InvalidChunk);
        }
        for lba in [self.source_lba, self.dest_lba] {
            let end = lba
                .checked_add(self.sectors)
                .and_then(|end| end.checked_mul(self.sector_size))
                .ok_or(RelocationGeometryError::RangeOverflow)?;
            if end > current_disk_len {
                return Err(RelocationGeometryError::RangeOutsideDisk);
            }
        }
        Ok(())
    }

    pub fn encode(self) -> Vec<u8> {
        let mut out = Vec::with_capacity(
            RELOCATION_SPEC_MAGIC.len() + 1 + RELOCATION_VALUES * size_of::<u64>(),
        );
        out.extend_from_slice(RELOCATION_SPEC_MAGIC);
        out.push(u8::from(self.resumable));
        for value in [
            self.source_lba,
            self.sectors,
            self.dest_lba,
            self.chunk,
            self.sector_size,
            self.disk_len,
        ] {
            out.extend_from_slice(&value.to_le_bytes());
        }
        out
    }

    pub fn decode(bytes: &[u8]) -> Option<Self> {
        let rest = bytes.strip_prefix(RELOCATION_SPEC_MAGIC)?;
        let (&flags, values) = rest.split_first()?;
        if flags > 1 || values.len() != RELOCATION_VALUES * size_of::<u64>() {
            return None;
        }
        let mut decoded = [0u64; RELOCATION_VALUES];
        for (slot, raw) in decoded.iter_mut().zip(values.as_chunks::<8>().0) {
            *slot = u64::from_le_bytes(*raw);
        }
        Some(Self {
            resumable: flags == 1,
            source_lba: decoded[0],
            sectors: decoded[1],
            dest_lba: decoded[2],
            chunk: decoded[3],
            sector_size: decoded[4],
            disk_len: decoded[5],
        })
    }
}

/// 未终结的可续跑搬移意图所保存的块大小；其他记录不提供可继承值。
///
/// 这是"记录能否从最后一个完整帧续跑"的唯一判据：终态帧之后无论还有什么字节都不
/// 续跑（残尾可能掩盖一个已提交事务），首帧不是可续跑搬移意图的记录也不续跑。
/// [`torn_tail_is_resumable`] 是它的布尔形态，恢复器、判定层与展示层都从这里取结论。
pub fn resumable_relocation_chunk(frames: &[Frame]) -> Option<u64> {
    if frames.last().is_some_and(|frame| frame.kind.is_terminal()) {
        return None;
    }
    let first = frames.first()?;
    if first.kind != FrameKind::Intent {
        return None;
    }
    let spec = RelocationSpec::decode(&first.intent)?;
    spec.resumable.then_some(spec.chunk)
}

/// 旧追加格式的残尾能否从最后一个完整帧续跑；
/// [`resumable_relocation_chunk`] 的布尔形态。
pub fn torn_tail_is_resumable(frames: &[Frame]) -> bool {
    resumable_relocation_chunk(frames).is_some()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::record::FrameKind;

    /// 可续跑搬移记录的首帧意图。
    fn intent(resumable: bool) -> Frame {
        Frame {
            seq: 0,
            kind: FrameKind::Intent,
            completed: false,
            irreversible: false,
            intent: RelocationSpec {
                resumable,
                source_lba: 2048,
                sectors: 1024,
                dest_lba: 8192,
                chunk: 64 * 512,
                sector_size: 512,
                disk_len: 1 << 20,
            }
            .encode(),
            regions: Vec::new(),
        }
    }

    fn frame(seq: u32, kind: FrameKind) -> Frame {
        Frame {
            seq,
            kind,
            completed: true,
            irreversible: true,
            intent: vec![0xAB; 24],
            regions: Vec::new(),
        }
    }

    #[test]
    fn a_record_that_does_not_begin_with_an_intent_frame_is_not_resumable() {
        // 判据要求首帧是意图帧：即使首帧载荷与可续跑搬移意图相同，首帧不是 Intent
        // 也不续跑——恢复器、判定层与展示层取到的是同一结论。
        let mut leading = intent(true);
        leading.kind = FrameKind::Progress;
        let frames = vec![leading, frame(1, FrameKind::Progress)];
        assert!(!torn_tail_is_resumable(&frames));
        assert_eq!(resumable_relocation_chunk(&frames), None);
    }

    #[test]
    fn a_torn_tail_on_a_resumable_relocation_record_is_resumable() {
        // 首帧是可续跑搬移意图、末帧不是终态帧：残尾可以从最后一帧续跑。
        let frames = vec![intent(true), frame(1, FrameKind::Progress)];
        assert!(torn_tail_is_resumable(&frames));
        assert_eq!(resumable_relocation_chunk(&frames), Some(64 * 512));
    }

    #[test]
    fn a_tail_after_a_terminal_frame_is_not_resumable() {
        // 终态帧之后的残尾可能掩盖一个已提交事务：不能按前缀续跑。
        for terminal in [FrameKind::Committed, FrameKind::Aborted] {
            let frames = vec![intent(true), frame(1, terminal)];
            assert!(
                !torn_tail_is_resumable(&frames),
                "{terminal:?} 之后的残尾必须交人工"
            );
            assert_eq!(resumable_relocation_chunk(&frames), None);
        }
    }

    #[test]
    fn geometry_validation_rejects_zero_unaligned_overflow_and_outside_ranges() {
        let valid = RelocationSpec {
            resumable: true,
            source_lba: 2,
            sectors: 4,
            dest_lba: 8,
            chunk: 1024,
            sector_size: 512,
            disk_len: 16 * 512,
        };
        assert_eq!(valid.checked_geometry(512, 16 * 512), Ok(()));
        assert_eq!(
            valid.checked_geometry(512, 15 * 512),
            Err(RelocationGeometryError::DiskLengthMismatch {
                recorded: 16 * 512,
                current: 15 * 512
            })
        );
        let mut zero_chunk = valid;
        zero_chunk.chunk = 0;
        assert_eq!(
            zero_chunk.checked_geometry(512, 16 * 512),
            Err(RelocationGeometryError::InvalidChunk)
        );
        let mut partial_chunk = valid;
        partial_chunk.chunk = 513;
        assert_eq!(
            partial_chunk.checked_geometry(512, 16 * 512),
            Err(RelocationGeometryError::InvalidChunk)
        );
        let mut outside = valid;
        outside.dest_lba = 13;
        assert_eq!(
            outside.checked_geometry(512, 16 * 512),
            Err(RelocationGeometryError::RangeOutsideDisk)
        );
        let mut overflow = valid;
        overflow.source_lba = u64::MAX;
        assert_eq!(
            overflow.checked_geometry(512, 16 * 512),
            Err(RelocationGeometryError::RangeOverflow)
        );
        let mut zero_sector = valid;
        zero_sector.sector_size = 0;
        assert_eq!(
            zero_sector.checked_geometry(0, 16 * 512),
            Err(RelocationGeometryError::ZeroSectorSize)
        );
        // 格式解码不替记录读取或展示路径做磁盘几何裁决。
        let mut decoded = valid;
        decoded.disk_len = 0;
        assert_eq!(RelocationSpec::decode(&decoded.encode()), Some(decoded));
    }

    #[test]
    fn a_tail_on_a_record_that_is_not_a_resumable_relocation_is_not_resumable() {
        // 非搬移记录，以及不可续跑的搬移记录：重做不幂等，残尾整条交人工。
        let plain = vec![frame(0, FrameKind::Intent), frame(1, FrameKind::Progress)];
        assert!(!torn_tail_is_resumable(&plain));
        let one_shot = vec![intent(false), frame(1, FrameKind::Progress)];
        assert!(!torn_tail_is_resumable(&one_shot));
        assert!(!torn_tail_is_resumable(&[]), "没有帧就没有可续跑的记录");
    }
}
