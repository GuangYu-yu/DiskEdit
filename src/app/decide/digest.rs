//! 计划摘要：把目标指纹与步骤序列折叠成 32 字节。
//!
//! 摘要是确认与记录使用的比对值，不是密码学签名；四条独立的 FNV-1a 通道
//! 足以发现计划内容被改动。

use diskedit_core::fingerprint::{Fingerprint, Strength};

use super::step::{Access, PropertyValue, Step, StepKind};
use crate::app::observe::{ContentProperty, RecoverMode, TableFormat};

/// FNV-1a 64 位的偏移基值；计划摘要与区域摘要都从同一个种子开始。
pub(crate) const FNV_OFFSET_BASIS: u64 = 0xcbf2_9ce4_8422_2325;

/// FNV-1a 64 位的乘法素数；计划摘要与区域摘要共用同一条通道。
pub(crate) const FNV_PRIME: u64 = 0x0000_0100_0000_01b3;

/// 计算摘要。
pub fn plan_digest(identity: Option<Fingerprint>, steps: &[Step]) -> [u8; 32] {
    let mut lanes = [Lane::new(FNV_OFFSET_BASIS); 4];
    match identity {
        Some(identity) => {
            push_bytes(&mut lanes, b"identity");
            push_bytes(&mut lanes, &identity.bytes());
            push_bytes(&mut lanes, &[strength_tag(identity)]);
        }
        None => push_bytes(&mut lanes, b"no-identity"),
    }
    for step in steps {
        push_bytes(&mut lanes, &[access_tag(step.access())]);
        let mut encoded = Vec::new();
        encode_kind(&mut encoded, &step.kind);
        push_bytes(&mut lanes, &encoded);
        push_bytes(&mut lanes, &(step.regions.len() as u64).to_le_bytes());
        for region in &step.regions {
            push_bytes(&mut lanes, &region.start().to_le_bytes());
            push_bytes(&mut lanes, &region.end().to_le_bytes());
        }
    }
    let mut out = [0u8; 32];
    let (chunks, _) = out.as_chunks_mut::<8>();
    for (slot, lane) in chunks.iter_mut().zip(lanes) {
        slot.copy_from_slice(&lane.finish().to_le_bytes());
    }
    out
}

/// 请求摘要：只绑定"新建哪张表、是否覆盖、块大小与目标身份"，不含随机 GUID。
///
/// 记录的续跑判定用它：同一请求重跑得到同一摘要，因此可以从中断处继续；
/// 而完整计划摘要仍绑定实际写出的每个字节。
pub fn request_digest(
    identity: Option<Fingerprint>,
    format: TableFormat,
    overwrite: bool,
    sector_size: u64,
) -> [u8; 32] {
    let mut lanes = [Lane::new(FNV_OFFSET_BASIS); 4];
    match identity {
        Some(identity) => {
            push_bytes(&mut lanes, b"identity");
            push_bytes(&mut lanes, &identity.bytes());
            push_bytes(&mut lanes, &[strength_tag(identity)]);
        }
        None => push_bytes(&mut lanes, b"no-identity"),
    }
    push_bytes(&mut lanes, b"new-table");
    push_bytes(&mut lanes, &[format_tag(format), u8::from(overwrite)]);
    push_bytes(&mut lanes, &sector_size.to_le_bytes());
    let mut out = [0u8; 32];
    let (chunks, _) = out.as_chunks_mut::<8>();
    for (slot, lane) in chunks.iter_mut().zip(lanes) {
        slot.copy_from_slice(&lane.finish().to_le_bytes());
    }
    out
}

#[derive(Clone, Copy)]
struct Lane(u64);

impl Lane {
    const fn new(seed: u64) -> Self {
        Self(seed)
    }

    fn feed(&mut self, byte: u8) {
        self.0 ^= u64::from(byte);
        self.0 = self.0.wrapping_mul(FNV_PRIME);
    }

    const fn finish(self) -> u64 {
        self.0
    }
}

fn push_bytes(lanes: &mut [Lane; 4], bytes: &[u8]) {
    for (index, lane) in lanes.iter_mut().enumerate() {
        // 每条通道加入通道号，避免不同通道对同一输入产生相同序列。
        lane.feed(index as u8);
        lane.feed(0x7c);
        for byte in bytes {
            lane.feed(*byte);
        }
    }
}

fn encode_kind(out: &mut Vec<u8>, kind: &StepKind) {
    match kind {
        StepKind::Inspect => out.push(kind.tag()),
        StepKind::Check { partition } => {
            out.push(kind.tag());
            out.extend_from_slice(&partition.to_le_bytes());
        }
        StepKind::ListRecords => out.push(kind.tag()),
        StepKind::VerifyRecord { token } => {
            out.push(kind.tag());
            out.extend_from_slice(token.as_bytes());
        }
        StepKind::ScanRecords => out.push(kind.tag()),
        StepKind::WriteTable {
            format,
            segment_size,
            stamp,
            segments,
        } => {
            out.push(kind.tag());
            out.push(format_tag(*format));
            out.extend_from_slice(&segment_size.to_le_bytes());
            out.extend_from_slice(stamp);
            out.extend_from_slice(&(segments.len() as u64).to_le_bytes());
            for segment in segments {
                out.extend_from_slice(&segment.region.start().to_le_bytes());
                out.extend_from_slice(&segment.region.end().to_le_bytes());
                out.extend_from_slice(&(segment.bytes.len() as u64).to_le_bytes());
                out.extend_from_slice(&segment.bytes);
            }
        }
        StepKind::AddPartition {
            format,
            start_lba,
            sectors,
            type_guid,
            name,
            part_number,
            unique,
        } => {
            out.push(kind.tag());
            out.push(format_tag(*format));
            out.extend_from_slice(&start_lba.to_le_bytes());
            out.extend_from_slice(&sectors.to_le_bytes());
            out.extend_from_slice(&type_guid.0);
            out.extend_from_slice(name.as_bytes());
            match part_number {
                Some(number) => {
                    out.push(1);
                    out.extend_from_slice(&number.to_le_bytes());
                }
                None => out.push(0),
            }
            match unique {
                Some(guid) => {
                    out.push(1);
                    out.extend_from_slice(&guid.0);
                }
                None => out.push(0),
            }
        }
        StepKind::DeletePartition { format, partition } => {
            out.push(kind.tag());
            out.push(format_tag(*format));
            out.extend_from_slice(&partition.to_le_bytes());
        }
        StepKind::ResizePartition {
            format,
            partition,
            start_lba,
            sectors,
        } => {
            out.push(kind.tag());
            out.push(format_tag(*format));
            out.extend_from_slice(&partition.to_le_bytes());
            out.extend_from_slice(&start_lba.to_le_bytes());
            out.extend_from_slice(&sectors.to_le_bytes());
        }
        StepKind::SetProperty {
            partition,
            property,
            value,
            content,
        } => {
            out.push(kind.tag());
            out.extend_from_slice(&partition.to_le_bytes());
            out.push(property_tag(*property));
            out.extend_from_slice(content.as_str().as_bytes());
            match value {
                PropertyValue::Text(text) => {
                    out.push(1);
                    out.extend_from_slice(text.as_bytes());
                }
                PropertyValue::Generate => out.push(2),
            }
        }
        StepKind::MakeFilesystem {
            partition,
            filesystem,
            label,
        } => {
            out.push(kind.tag());
            out.extend_from_slice(&partition.to_le_bytes());
            out.extend_from_slice(filesystem.as_str().as_bytes());
            match label {
                Some(text) => {
                    out.push(1);
                    out.extend_from_slice(text.as_bytes());
                }
                None => out.push(0),
            }
        }
        StepKind::GrowFilesystem {
            partition,
            filesystem,
            bytes,
        } => {
            out.push(kind.tag());
            out.extend_from_slice(&partition.to_le_bytes());
            out.extend_from_slice(filesystem.as_str().as_bytes());
            out.extend_from_slice(&bytes.to_le_bytes());
        }
        StepKind::ShrinkFilesystem {
            partition,
            filesystem,
            bytes,
        } => {
            out.push(kind.tag());
            out.extend_from_slice(&partition.to_le_bytes());
            out.extend_from_slice(filesystem.as_str().as_bytes());
            out.extend_from_slice(&bytes.to_le_bytes());
        }
        StepKind::CopyPartition {
            source,
            source_lba,
            start_lba,
            sectors,
            chunk,
        } => {
            out.push(kind.tag());
            out.extend_from_slice(&source.to_le_bytes());
            out.extend_from_slice(&source_lba.to_le_bytes());
            out.extend_from_slice(&start_lba.to_le_bytes());
            out.extend_from_slice(&sectors.to_le_bytes());
            out.extend_from_slice(&chunk.to_le_bytes());
        }
        StepKind::MovePartition {
            partition,
            source_lba,
            offset_sectors,
            chunk,
            ntfs_hidden,
        } => {
            out.push(kind.tag());
            out.extend_from_slice(&partition.to_le_bytes());
            out.extend_from_slice(&source_lba.to_le_bytes());
            out.extend_from_slice(&offset_sectors.to_le_bytes());
            out.extend_from_slice(&chunk.to_le_bytes());
            out.push(u8::from(*ntfs_hidden));
        }
        StepKind::RefreshKernelView {
            disk,
            partition,
            start_bytes,
            bytes,
        } => {
            out.push(kind.tag());
            out.extend_from_slice(&partition.to_le_bytes());
            out.extend_from_slice(&start_bytes.to_le_bytes());
            out.extend_from_slice(&bytes.to_le_bytes());
            out.extend_from_slice(disk.to_string_lossy().as_bytes());
            out.push(0);
        }
        StepKind::RecoverRecords { mode } => {
            out.push(kind.tag());
            out.push(recover_tag(*mode));
        }
        StepKind::GrowFilesystemOnline {
            mount_point,
            device,
            disk,
            partition,
            filesystem,
            bytes,
        } => {
            out.push(kind.tag());
            out.extend_from_slice(&partition.to_le_bytes());
            out.extend_from_slice(filesystem.as_str().as_bytes());
            out.push(0);
            out.extend_from_slice(&bytes.to_le_bytes());
            for path in [disk, device, mount_point] {
                out.extend_from_slice(path.to_string_lossy().as_bytes());
                out.push(0);
            }
        }
        StepKind::ShrinkFilesystemOnline {
            mount_point,
            device,
            disk,
            partition,
            filesystem,
            bytes,
        } => {
            out.push(kind.tag());
            out.extend_from_slice(&partition.to_le_bytes());
            out.extend_from_slice(filesystem.as_str().as_bytes());
            out.push(0);
            out.extend_from_slice(&bytes.to_le_bytes());
            for path in [disk, device, mount_point] {
                out.extend_from_slice(path.to_string_lossy().as_bytes());
                out.push(0);
            }
        }
        StepKind::LvmPvShrink {
            partition,
            start_bytes,
            bytes,
        } => {
            out.push(kind.tag());
            out.extend_from_slice(&partition.to_le_bytes());
            out.extend_from_slice(&start_bytes.to_le_bytes());
            out.extend_from_slice(&bytes.to_le_bytes());
        }
        StepKind::RebuildSwap {
            partition,
            start_bytes,
            bytes,
        } => {
            out.push(kind.tag());
            out.extend_from_slice(&partition.to_le_bytes());
            out.extend_from_slice(&start_bytes.to_le_bytes());
            out.extend_from_slice(&bytes.to_le_bytes());
        }
        StepKind::LvmGrowChain {
            partition,
            start_bytes,
            old_bytes,
            new_bytes,
            grow_lv,
            lv,
        } => {
            out.push(kind.tag());
            out.extend_from_slice(&partition.to_le_bytes());
            out.extend_from_slice(&start_bytes.to_le_bytes());
            out.extend_from_slice(&old_bytes.to_le_bytes());
            out.extend_from_slice(&new_bytes.to_le_bytes());
            out.push(u8::from(*grow_lv));
            match lv {
                Some(text) => {
                    out.push(1);
                    out.extend_from_slice(text.as_bytes());
                }
                None => out.push(0),
            }
        }
    }
}

const fn recover_tag(mode: RecoverMode) -> u8 {
    match mode {
        RecoverMode::Undo => 1,
        RecoverMode::ReplayTableOnly => 2,
        RecoverMode::Release {
            discard_replay: false,
        } => 3,
        RecoverMode::Release {
            discard_replay: true,
        } => 4,
    }
}

fn property_tag(property: ContentProperty) -> u8 {
    match property {
        ContentProperty::Label => 1,
        ContentProperty::Uuid => 2,
    }
}

const fn access_tag(access: Access) -> u8 {
    match access {
        Access::ReadOnly => 1,
        Access::WritesTarget => 2,
        Access::WritesExternalState => 3,
    }
}

const fn format_tag(format: TableFormat) -> u8 {
    match format {
        TableFormat::Gpt => 1,
        TableFormat::Mbr => 2,
    }
}

const fn strength_tag(identity: Fingerprint) -> u8 {
    match identity.strength() {
        Strength::Strong => 1,
        Strength::Unusable => 2,
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use diskedit_core::fs::{ContentKind, FsKind, MkfsKind};
    use diskedit_core::table::Guid;

    use super::*;

    /// 每个变体一份代表；类型码必须两两不同，否则两份不同的计划会得到同一摘要。
    #[test]
    fn every_step_kind_has_its_own_tag() {
        let path = PathBuf::from("disk");
        let kinds = vec![
            StepKind::Inspect,
            StepKind::Check { partition: 1 },
            StepKind::ListRecords,
            StepKind::VerifyRecord {
                token: "0123".to_owned(),
            },
            StepKind::ScanRecords,
            StepKind::WriteTable {
                format: TableFormat::Gpt,
                segment_size: 512,
                stamp: [0; 32],
                segments: Vec::new(),
            },
            StepKind::AddPartition {
                format: TableFormat::Mbr,
                start_lba: 0,
                sectors: 1,
                type_guid: Guid([0; 16]),
                name: "p".to_owned(),
                part_number: None,
                unique: None,
            },
            StepKind::DeletePartition {
                format: TableFormat::Gpt,
                partition: 1,
            },
            StepKind::ResizePartition {
                format: TableFormat::Gpt,
                partition: 1,
                start_lba: 0,
                sectors: 1,
            },
            StepKind::SetProperty {
                partition: 1,
                property: ContentProperty::Label,
                value: PropertyValue::Text("p".to_owned()),
                content: ContentKind::Unknown,
            },
            StepKind::MakeFilesystem {
                partition: 1,
                filesystem: MkfsKind::Ext4,
                label: None,
            },
            StepKind::GrowFilesystem {
                partition: 1,
                filesystem: FsKind::Ext,
                bytes: 0,
            },
            StepKind::ShrinkFilesystem {
                partition: 1,
                filesystem: FsKind::Ext,
                bytes: 0,
            },
            StepKind::CopyPartition {
                source: 1,
                source_lba: 0,
                start_lba: 0,
                sectors: 1,
                chunk: 1,
            },
            StepKind::MovePartition {
                partition: 1,
                source_lba: 0,
                offset_sectors: 1,
                chunk: 1,
                ntfs_hidden: false,
            },
            StepKind::RefreshKernelView {
                disk: path.clone(),
                partition: 1,
                start_bytes: 0,
                bytes: 0,
            },
            StepKind::RecoverRecords {
                mode: RecoverMode::Undo,
            },
            StepKind::GrowFilesystemOnline {
                mount_point: path.clone(),
                device: path.clone(),
                disk: path.clone(),
                partition: 1,
                filesystem: FsKind::Ext,
                bytes: 0,
            },
            StepKind::ShrinkFilesystemOnline {
                mount_point: path.clone(),
                device: path.clone(),
                disk: path.clone(),
                partition: 1,
                filesystem: FsKind::Btrfs,
                bytes: 0,
            },
            StepKind::LvmPvShrink {
                partition: 1,
                start_bytes: 0,
                bytes: 0,
            },
            StepKind::RebuildSwap {
                partition: 1,
                start_bytes: 0,
                bytes: 0,
            },
            StepKind::LvmGrowChain {
                partition: 1,
                start_bytes: 0,
                old_bytes: 0,
                new_bytes: 0,
                grow_lv: false,
                lv: None,
            },
        ];
        let mut tags: Vec<u8> = kinds.iter().map(StepKind::tag).collect();
        let count = tags.len();
        tags.sort_unstable();
        tags.dedup();
        assert_eq!(count, tags.len(), "两个步骤种类共用了同一个类型码");
    }
}
