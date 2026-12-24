//! 计划摘要：把目标身份、身份来源、步骤序列与声明区间折叠成 32 字节。
//!
//! 摘要统一走 [`diskedit_core::record::seal`] 的规范编码与 SHA-256：每个字段先写
//! 8 字节小端长度再写内容，身份来源等级与步骤字段都独立编码。摘要用于确认与记录
//! 比对，不是密码学签名。

use diskedit_core::fingerprint::{Fingerprint, Strength};
use diskedit_core::record::seal;

use super::step::{Access, PropertyValue, Step, StepKind, TableWriteIntent};
use crate::app::observe::{ContentProperty, RecoverMode, TableFormat};

/// 计算完整计划摘要，包含执行前的表区取样。
pub fn plan_digest(identity: Option<Fingerprint>, steps: &[Step]) -> [u8; 32] {
    digest_steps(identity, steps, true)
}

/// 计算续跑摘要。
///
/// 表区取样描述计划生成时的盘面，数据搬移会改变其中的窗口；它不属于操作身份，
/// 两次尝试之间盘首/盘尾的外部改动因此不会拦下续跑。
/// 表段字节、步骤参数、表写意图与声明区间全部参与摘要；同一命令重算出的写入计划
/// 只有在这些字段完全相同时才与记录相符。
pub fn request_digest(identity: Option<Fingerprint>, steps: &[Step]) -> [u8; 32] {
    digest_steps(identity, steps, false)
}

/// 单个执行阶段的请求摘要。
///
/// 完整计划首次进入 FS/LVM/在线内容阶段时，执行器从完整步骤序列中取出该步并
/// 调用本函数；表提交后的剩余计划只有同一个步骤，判定层也调用本函数。两处因此
/// 使用完全相同的身份、参数、regions 与编码，不会把整份计划的步骤数混进附件。
pub fn stage_request_digest(identity: Fingerprint, steps: &[Step]) -> [u8; 32] {
    request_digest(Some(identity), steps)
}

fn digest_steps(identity: Option<Fingerprint>, steps: &[Step], include_stamp: bool) -> [u8; 32] {
    seal::digest(seal::PLAN_DOMAIN, |encoder| {
        encode_identity(encoder, identity);
        encoder.u64(steps.len() as u64);
        for step in steps {
            encoder.u8(access_tag(step.access()));
            encode_kind(encoder, &step.kind, include_stamp);
            encoder.u64(step.regions.len() as u64);
            for region in &step.regions {
                encoder.u64(region.start());
                encoder.u64(region.end());
            }
        }
    })
}

/// 身份字段的唯一编码：等级与来源等级都进入摘要。
fn encode_identity(encoder: &mut seal::Encoder, identity: Option<Fingerprint>) {
    match identity {
        Some(identity) => {
            encoder.field(b"identity");
            encoder.field(&identity.bytes());
            encoder.u8(strength_tag(identity));
            encoder.u8(u8::from(identity.is_declared()));
        }
        None => encoder.field(b"no-identity"),
    }
}

fn encode_kind(encoder: &mut seal::Encoder, kind: &StepKind, include_stamp: bool) {
    encoder.u8(kind.tag());
    match kind {
        StepKind::Inspect | StepKind::ListRecords | StepKind::ScanRecords => {}
        StepKind::Check { partition } => encoder.u32(*partition),
        StepKind::VerifyRecord { token } => encoder.field(token.as_bytes()),
        StepKind::WriteTable {
            format,
            intent,
            segment_size,
            stamp,
            segments,
        } => {
            encoder.u8(format_tag(*format));
            encoder.u8(intent_tag(*intent));
            encoder.u64(*segment_size);
            if include_stamp {
                encoder.field(stamp);
            }
            encoder.u64(segments.len() as u64);
            for segment in segments {
                encoder.u64(segment.region.start());
                encoder.u64(segment.region.end());
                encoder.u64(segment.bytes.len() as u64);
                encoder.field(&segment.bytes);
            }
        }
        StepKind::SetProperty {
            partition,
            property,
            value,
            content,
        } => {
            encoder.u32(*partition);
            encoder.u8(property_tag(*property));
            encoder.field(content.as_str().as_bytes());
            match value {
                PropertyValue::Label(label) => {
                    encoder.u8(1);
                    encoder.field(label.text().as_bytes());
                }
                PropertyValue::Text(text) => {
                    encoder.u8(1);
                    encoder.field(text.as_bytes());
                }
                PropertyValue::Generate => encoder.u8(2),
            }
        }
        StepKind::MakeFilesystem {
            partition,
            filesystem,
            label,
        } => {
            encoder.u32(*partition);
            encoder.field(filesystem.as_str().as_bytes());
            match label {
                Some(label) => {
                    encoder.u8(1);
                    encoder.field(label.text().as_bytes());
                }
                None => encoder.u8(0),
            }
        }
        StepKind::GrowFilesystem {
            partition,
            filesystem,
            bytes,
        }
        | StepKind::ShrinkFilesystem {
            partition,
            filesystem,
            bytes,
        } => {
            encoder.u32(*partition);
            encoder.field(filesystem.as_str().as_bytes());
            encoder.u64(*bytes);
        }
        StepKind::CopyPartition {
            source,
            source_lba,
            start_lba,
            sectors,
            chunk,
            ntfs_hidden,
        } => {
            encoder.u32(*source);
            encoder.u64(*source_lba);
            encoder.u64(*start_lba);
            encoder.u64(*sectors);
            encoder.u64(*chunk);
            encoder.u8(u8::from(*ntfs_hidden));
        }
        StepKind::MovePartition {
            partition,
            source_lba,
            offset_sectors,
            chunk,
            ntfs_hidden,
        } => {
            encoder.u32(*partition);
            encoder.u64(*source_lba);
            encoder.field(&offset_sectors.to_le_bytes());
            encoder.u64(*chunk);
            encoder.u8(u8::from(*ntfs_hidden));
        }
        StepKind::RefreshKernelView {
            disk,
            partition,
            start_bytes,
            bytes,
        } => {
            encoder.u32(*partition);
            encoder.u64(*start_bytes);
            encoder.u64(*bytes);
            encoder.field(disk.to_string_lossy().as_bytes());
        }
        StepKind::RecoverRecords { mode } => encoder.u8(recover_tag(*mode)),
        StepKind::GrowFilesystemOnline {
            mount_point,
            device,
            disk,
            partition,
            filesystem,
            bytes,
        }
        | StepKind::ShrinkFilesystemOnline {
            mount_point,
            device,
            disk,
            partition,
            filesystem,
            bytes,
        } => {
            encoder.u32(*partition);
            encoder.field(filesystem.as_str().as_bytes());
            encoder.u64(*bytes);
            encoder.field(disk.to_string_lossy().as_bytes());
            encoder.field(device.to_string_lossy().as_bytes());
            encoder.field(mount_point.to_string_lossy().as_bytes());
        }
        StepKind::LvmPvShrink {
            partition,
            start_bytes,
            bytes,
        }
        | StepKind::RebuildSwap {
            partition,
            start_bytes,
            bytes,
        } => {
            encoder.u32(*partition);
            encoder.u64(*start_bytes);
            encoder.u64(*bytes);
        }
        StepKind::LvmGrowChain {
            partition,
            start_bytes,
            old_bytes,
            new_bytes,
            lv_target,
        } => {
            encoder.u32(*partition);
            encoder.u64(*start_bytes);
            encoder.u64(*old_bytes);
            encoder.u64(*new_bytes);
            match lv_target {
                Some(target) => {
                    encoder.u8(1);
                    encoder.field(target.path.as_bytes());
                    encoder.u64(target.target_bytes);
                }
                None => encoder.u8(0),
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

const fn intent_tag(intent: TableWriteIntent) -> u8 {
    match intent {
        TableWriteIntent::Create => 1,
        TableWriteIntent::Edit => 2,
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
    use diskedit_core::region::Region;

    use super::super::step::{LvGrowTarget, TableSegment};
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
                intent: TableWriteIntent::Edit,
                segment_size: 512,
                stamp: [0; 32],
                segments: Vec::new(),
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
                ntfs_hidden: false,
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
                lv_target: None,
            },
        ];
        let mut tags: Vec<u8> = kinds.iter().map(StepKind::tag).collect();
        let count = tags.len();
        tags.sort_unstable();
        tags.dedup();
        assert_eq!(count, tags.len(), "两个步骤种类共用了同一个类型码");
    }

    #[test]
    fn the_lv_target_size_participates_in_the_request_digest() {
        let identity = Fingerprint::strong([0x21; 32]);
        let step = |target: Option<u64>| {
            vec![Step::new(
                StepKind::LvmGrowChain {
                    partition: 1,
                    start_bytes: 0,
                    old_bytes: 0,
                    new_bytes: 0,
                    lv_target: target.map(|target_bytes| LvGrowTarget {
                        path: "vg0/data".to_owned(),
                        target_bytes,
                    }),
                },
                Vec::new(),
            )]
        };
        let base = request_digest(Some(identity), &step(Some(8 << 20)));
        assert_eq!(base, request_digest(Some(identity), &step(Some(8 << 20))));
        assert_ne!(base, request_digest(Some(identity), &step(Some(12 << 20))));
        assert_ne!(
            request_digest(Some(identity), &step(None)),
            request_digest(Some(identity), &step(Some(0)))
        );
        assert_ne!(
            request_digest(
                Some(identity),
                &[Step::new(
                    StepKind::LvmGrowChain {
                        partition: 1,
                        start_bytes: 0,
                        old_bytes: 0,
                        new_bytes: 0,
                        lv_target: Some(LvGrowTarget {
                            path: "vg0/other".to_owned(),
                            target_bytes: 8 << 20,
                        }),
                    },
                    Vec::new(),
                )]
            ),
            base
        );
    }

    #[test]
    fn non_lvm_step_digest_encoding_is_unchanged() {
        let identity = Fingerprint::strong([0x21; 32]);
        assert_eq!(
            request_digest(Some(identity), &[Step::new(StepKind::Inspect, Vec::new())]),
            [
                229, 155, 183, 178, 27, 217, 248, 198, 252, 74, 40, 248, 208, 138, 224, 190, 4,
                224, 252, 40, 69, 27, 104, 17, 251, 26, 142, 47, 37, 43, 54, 62,
            ]
        );
    }

    #[test]
    fn lvm_grow_chain_digest_uses_one_fixed_option_target_encoding() {
        let identity = Fingerprint::strong([0x21; 32]);
        let expected = |target: Option<(&str, u64)>| {
            seal::digest(seal::PLAN_DOMAIN, |encoder| {
                encoder.field(b"identity");
                encoder.field(&identity.bytes());
                encoder.u8(1);
                encoder.u8(0);
                encoder.u64(1);
                encoder.u8(2);
                encoder.u8(22);
                encoder.u32(1);
                encoder.u64(0);
                encoder.u64(1024);
                encoder.u64(2048);
                match target {
                    Some((path, bytes)) => {
                        encoder.u8(1);
                        encoder.field(path.as_bytes());
                        encoder.u64(bytes);
                    }
                    None => encoder.u8(0),
                }
                encoder.u64(0);
            })
        };
        let step = |target: Option<(&str, u64)>| {
            Step::new(
                StepKind::LvmGrowChain {
                    partition: 1,
                    start_bytes: 0,
                    old_bytes: 1024,
                    new_bytes: 2048,
                    lv_target: target.map(|(path, target_bytes)| LvGrowTarget {
                        path: path.to_owned(),
                        target_bytes,
                    }),
                },
                Vec::new(),
            )
        };
        assert_eq!(
            request_digest(Some(identity), &[step(None)]),
            expected(None)
        );
        assert_eq!(
            request_digest(Some(identity), &[step(Some(("vg0/data", 8 << 20)))]),
            expected(Some(("vg0/data", 8 << 20)))
        );
        assert_ne!(
            request_digest(Some(identity), &[step(None)]),
            request_digest(Some(identity), &[step(Some(("vg0/data", 8 << 20)))])
        );
        assert_ne!(
            request_digest(Some(identity), &[step(Some(("vg0/data", 8 << 20)))]),
            request_digest(Some(identity), &[step(Some(("vg0/data2", 8 << 20)))])
        );
        assert_ne!(
            request_digest(Some(identity), &[step(Some(("vg0/data", 8 << 20)))]),
            request_digest(Some(identity), &[step(Some(("vg0/data", 12 << 20)))])
        );
    }

    #[test]
    fn the_request_digest_binds_steps_and_identity_source() {
        let identity = Fingerprint::strong([0x21; 32]);
        let steps = vec![Step::new(StepKind::Inspect, Vec::new())];
        let same = request_digest(Some(identity), &steps);
        assert_eq!(same, request_digest(Some(identity), &steps));
        let changed = vec![Step::new(StepKind::ScanRecords, Vec::new())];
        assert_ne!(same, request_digest(Some(identity), &changed));
        let declared =
            Fingerprint::from_persisted(identity.bytes(), 0b10).expect("声明来源位已定义");
        assert_ne!(same, request_digest(Some(declared), &steps));
    }

    #[test]
    fn the_request_digest_binds_table_segments_and_capacity() {
        let identity = Fingerprint::strong([0x31; 32]);
        let step = |bytes: &[u8]| {
            Step::new(
                StepKind::WriteTable {
                    format: TableFormat::Gpt,
                    intent: TableWriteIntent::Create,
                    segment_size: 512,
                    stamp: [0; 32],
                    segments: vec![TableSegment {
                        region: Region::sized(0, bytes.len() as u64).expect("区间合法"),
                        bytes: bytes.to_vec(),
                    }],
                },
                vec![Region::sized(0, bytes.len() as u64).expect("区间合法")],
            )
        };
        assert_ne!(
            request_digest(Some(identity), &[step(b"small")]),
            request_digest(Some(identity), &[step(b"larger")]),
            "表段字节不同（例如容量不同）不能共用续跑摘要"
        );
    }

    #[test]
    fn the_plan_digest_binds_the_identity_source() {
        let identity = Fingerprint::strong([0x21; 32]);
        let declared =
            Fingerprint::from_persisted(identity.bytes(), 0b10).expect("声明来源位已定义");
        let steps = vec![Step::new(StepKind::Inspect, Vec::new())];
        assert_ne!(
            plan_digest(Some(identity), &steps),
            plan_digest(Some(declared), &steps),
            "同一串字节但来源不同，计划摘要必须不同"
        );
    }
}
