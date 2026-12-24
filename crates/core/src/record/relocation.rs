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
/// 末帧为终态帧的记录已终结，不提供块大小。未终结记录按顺序在非不可逆的意图帧
/// （与搬移会话匹配意图的判据一致）中找第一条可解码的 [`RelocationSpec`]，前置的
/// 阶段绑定等非搬移意图帧不会屏蔽后续搬移意图；仅 `spec.resumable` 为真时继承块大小。
/// 重跑判定从这里继承块大小，使重算计划的搬移摘要与记录一致。
pub fn resumable_relocation_chunk(frames: &[Frame]) -> Option<u64> {
    if frames.last().is_some_and(|frame| frame.kind.is_terminal()) {
        return None;
    }
    frames
        .iter()
        .filter(|frame| frame.kind == FrameKind::Intent && !frame.irreversible)
        .find_map(|frame| RelocationSpec::decode(&frame.intent))
        .and_then(|spec| spec.resumable.then_some(spec.chunk))
}

/// 搬移游标进度帧 `intent` 的字节数：u64 小端块游标加 16 字节已写前缀摘要。
pub const RELOCATION_CURSOR_BYTES: usize = 8 + 16;

/// 编码搬移游标进度帧的 `intent` 载荷。
pub fn encode_relocation_cursor(cursor: u64, digest: [u8; 16]) -> Vec<u8> {
    let mut out = Vec::with_capacity(RELOCATION_CURSOR_BYTES);
    out.extend_from_slice(&cursor.to_le_bytes());
    out.extend_from_slice(&digest);
    out
}

/// 解码搬移游标进度帧的 `intent` 载荷；长度不是 [`RELOCATION_CURSOR_BYTES`] 时返回 `None`。
pub fn decode_relocation_cursor(intent: &[u8]) -> Option<(u64, [u8; 16])> {
    if intent.len() != RELOCATION_CURSOR_BYTES {
        return None;
    }
    let cursor = u64::from_le_bytes(intent[..8].try_into().ok()?);
    let digest = intent[8..].try_into().ok()?;
    Some((cursor, digest))
}

/// 帧序列里最近一条合法游标进度帧的游标与前缀摘要；没有游标时返回 `None`。
///
/// 搬移会话接手记录与恢复分类共用这一读取判据：只从 `Progress` 帧里倒序找第一个
/// 长度合法的游标载荷。
pub fn last_relocation_cursor(frames: &[Frame]) -> Option<(u64, [u8; 16])> {
    frames.iter().rev().find_map(|frame| {
        if frame.kind == FrameKind::Progress {
            decode_relocation_cursor(&frame.intent)
        } else {
            None
        }
    })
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
    fn relocation_spec_bytes_on_non_intent_frames_expose_no_chunk() {
        let mut leading = intent(true);
        leading.kind = FrameKind::Progress;
        let frames = vec![leading, frame(1, FrameKind::Progress)];
        assert_eq!(resumable_relocation_chunk(&frames), None);
    }

    #[test]
    fn an_unfinished_resumable_relocation_record_exposes_its_chunk() {
        let frames = vec![intent(true), frame(1, FrameKind::Progress)];
        assert_eq!(resumable_relocation_chunk(&frames), Some(64 * 512));
    }

    #[test]
    fn a_terminal_frame_closes_chunk_inheritance() {
        for terminal in [FrameKind::Committed, FrameKind::Aborted] {
            let frames = vec![intent(true), frame(1, terminal)];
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
    fn a_relocation_intent_after_binding_frames_exposes_its_chunk() {
        let mut binding_intent = intent(true);
        binding_intent.irreversible = false;
        binding_intent.intent = b"filesystemstage-request-digest-v1:".to_vec();
        binding_intent.intent.extend_from_slice(&[7u8; 72]);

        let mut binding_progress = binding_intent.clone();
        binding_progress.kind = FrameKind::Progress;

        let mut irreversible_spec = intent(true);
        irreversible_spec.irreversible = true;
        let mut irreversible_geometry =
            RelocationSpec::decode(&irreversible_spec.intent).expect("relocation spec");
        irreversible_geometry.chunk = 32 * 512;
        irreversible_spec.intent = irreversible_geometry.encode();

        for leading in [binding_intent.clone(), binding_progress.clone()] {
            let mut move_intent = intent(true);
            move_intent.seq = 2;
            let mut geometry =
                RelocationSpec::decode(&move_intent.intent).expect("relocation spec");
            geometry.chunk = 128 * 512;
            move_intent.intent = geometry.encode();
            let frames = vec![
                leading,
                irreversible_spec.clone(),
                move_intent,
                frame(3, FrameKind::Progress),
            ];
            assert_eq!(resumable_relocation_chunk(&frames), Some(128 * 512));
        }

        let non_relocation = vec![
            binding_intent,
            binding_progress,
            frame(2, FrameKind::Progress),
        ];
        assert_eq!(resumable_relocation_chunk(&non_relocation), None);
    }

    #[test]
    fn non_resumable_intents_and_empty_records_expose_no_chunk() {
        let plain = vec![frame(0, FrameKind::Intent), frame(1, FrameKind::Progress)];
        assert_eq!(resumable_relocation_chunk(&plain), None);
        let one_shot = vec![intent(false), frame(1, FrameKind::Progress)];
        assert_eq!(resumable_relocation_chunk(&one_shot), None);
        assert_eq!(resumable_relocation_chunk(&[]), None);
    }

    #[test]
    fn cursor_codec_round_trips_and_rejects_wrong_lengths() {
        let encoded = encode_relocation_cursor(7, [0x5A; 16]);
        assert_eq!(encoded.len(), RELOCATION_CURSOR_BYTES);
        assert_eq!(decode_relocation_cursor(&encoded), Some((7, [0x5A; 16])));
        for bad in [&encoded[..RELOCATION_CURSOR_BYTES - 1], &[][..]] {
            assert_eq!(decode_relocation_cursor(bad), None);
        }
        let mut too_long = encoded.clone();
        too_long.push(0);
        assert_eq!(decode_relocation_cursor(&too_long), None);
    }

    #[test]
    fn last_relocation_cursor_reads_progress_frames_only() {
        let mut intent_with_24_bytes = intent(true);
        intent_with_24_bytes.intent = encode_relocation_cursor(99, [0x99; 16]);
        let mut first = frame(1, FrameKind::Progress);
        first.intent = encode_relocation_cursor(1, [0x11; 16]);
        let mut wrong_len = frame(2, FrameKind::Progress);
        wrong_len.intent = 2u64.to_le_bytes().to_vec();
        let mut second = frame(3, FrameKind::Progress);
        second.intent = encode_relocation_cursor(2, [0x22; 16]);
        let frames = [intent_with_24_bytes, first, second, wrong_len];
        assert_eq!(
            last_relocation_cursor(&frames),
            Some((2, [0x22; 16])),
            "倒序跳过非 24 字节进度帧，且不读意图帧"
        );
        assert_eq!(last_relocation_cursor(&frames[..1]), None);
    }
}
