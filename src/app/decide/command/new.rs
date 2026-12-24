//! `new` 的判定：容量、覆盖门、保护 MBR 三态与完整表写入计划。
//!
//! 这里只做纯计算：字节从哪里来（观察层）、写到哪（步骤区间）、什么情况下
//! 不写（拒绝成因）。磁盘 GUID 已由观察层从宿主随机源取好。

use diskedit_core::table::create::{self, Lba0Layout, TableProbe};

use crate::app::observe::new::NewSnapshot;
use crate::app::observe::table::TableView;
use crate::app::observe::{Command, Request, TableFormat};

use super::super::plan::step::{Step, StepKind, TableSegment, sectors_floor};
use super::super::{
    Decision, GeometryExpectation, OccupancyScope, OccupancySnapshot, Plan, PriorAdmission,
    Refusal, WriteContext, admit_prior_plan, prior_admission,
};

/// 判定 `new`。
pub fn decide(snapshot: &NewSnapshot, request: &Request) -> Decision {
    let Command::New {
        table, overwrite, ..
    } = request.command()
    else {
        return Decision::Refuse(Refusal::ArgumentOutOfRange {
            what: "new decision reached with a different command".to_owned(),
        });
    };
    let format = *table;
    let overwrite = *overwrite;
    if snapshot.is_partition_node {
        return Decision::Refuse(Refusal::PartitionNodeTarget {
            command: "new".to_owned(),
            target: snapshot.target.display.clone(),
        });
    }
    let Some(identity) = snapshot.target.identity else {
        return Decision::Refuse(Refusal::IdentityUnprovable {
            why: "the target gives no comparable identity".to_owned(),
        });
    };

    // 只有本命令自己的未收尾建表记录可以续跑；其他记录先收尾，不能被新表覆盖。
    // 续跑沿用记录里的写段与摘要，`overwrite` 只影响首次执行的覆盖门，不参与绑定。
    let resume = match prior_admission(&snapshot.prior, || record_path(snapshot)) {
        PriorAdmission::Fresh => false,
        PriorAdmission::Resume(prior) if prior.create_intent => true,
        PriorAdmission::Resume(_) => {
            return Decision::Refuse(Refusal::RecordConflict {
                path: record_path(snapshot),
            });
        }
        PriorAdmission::Refused(refusal) => return Decision::Refuse(refusal),
    };

    let capacity = match format {
        TableFormat::Gpt => create::Format::Gpt,
        TableFormat::Mbr => create::Format::Mbr,
    };
    if let Err(error) = create::check_capacity(
        capacity,
        snapshot.target.bytes,
        snapshot.target.sector_size(),
    ) {
        return Decision::Refuse(Refusal::TargetTooSmall {
            why: error.describe(),
        });
    }

    if snapshot.table.divergence_blocker().is_some()
        && let Some(refusal) = crate::app::decide::admission::table::admit_table_write(
            &snapshot.table,
            &snapshot.partition_usage,
        )
    {
        return Decision::Refuse(refusal);
    }
    let recognized = matches!(
        snapshot.table,
        TableView::Gpt { .. } | TableView::Mbr { .. } | TableView::Damaged { .. }
    );
    let blank = create::regions_blank(
        &snapshot
            .captured
            .iter()
            .map(|region| (region.region, region.bytes.clone()))
            .collect::<Vec<_>>(),
    );
    let probe = TableProbe::classify(recognized, blank);
    if !resume && probe != TableProbe::Empty && !overwrite {
        return Decision::Refuse(Refusal::TableOccupied {
            probe: probe.as_str().to_owned(),
            regions: describe_regions(snapshot, format),
        });
    }

    // 占用闸：目标本身在用（镜像：绑定了它的 loop 在用）即拒绝。
    if let Some(refusal) = crate::app::decide::admission::usage::admit_whole_occupancy(
        "creating a table",
        &snapshot.occupancy,
    )
    .map(crate::app::decide::admission::usage::UsageBlock::into_refusal)
    {
        return Decision::Refuse(refusal);
    }
    // 目标是整块盘时，盘上任一分区在用同样拒绝：新表会覆盖这些表项。
    // 分区表/内核枚举不完整时整组为 Unknown，绝不能当成“没有分区”。
    let partition_usage = match crate::app::decide::admission::usage::admit_partition_usage_set(
        &snapshot.partition_usage,
    ) {
        Ok(partitions) => partitions,
        Err(block) => return Decision::Refuse(block.into_refusal()),
    };

    let total_lba = match sectors_floor(snapshot.target.bytes, snapshot.target.sector_size()) {
        Some(total_lba) => total_lba,
        None => {
            return Decision::Refuse(Refusal::GeometryUnknown {
                why: "the logical sector size is zero".to_owned(),
            });
        }
    };
    let segments = if resume {
        let Some(recorded) = snapshot.resume_segments.as_ref() else {
            return Decision::Refuse(Refusal::RecordUnreadable {
                path: record_path(snapshot),
                why: "the pending create-table record has no complete postimage".to_owned(),
            });
        };
        recorded
            .iter()
            .map(|region| TableSegment {
                region: region.region,
                bytes: region.bytes.clone(),
            })
            .collect()
    } else {
        match build_segments(snapshot, format, total_lba) {
            Ok(segments) => segments,
            Err(refusal) => return Decision::Refuse(refusal),
        }
    };
    let regions = segments.iter().map(|segment| segment.region).collect();
    let step = Step::new(
        StepKind::WriteTable {
            format,
            intent: crate::app::decide::TableWriteIntent::Create,
            segment_size: snapshot.target.sector_size(),
            stamp: snapshot.stamp,
            segments,
        },
        regions,
    );
    let strong = match super::super::write_identity(identity) {
        Ok(strong) => strong,
        Err(refusal) => return Decision::Refuse(refusal),
    };
    let stamp = snapshot.pre_write_table_stamp();
    let context = WriteContext::new(
        stamp,
        OccupancySnapshot {
            scope: OccupancyScope::Target,
            occupancy: snapshot.occupancy.clone(),
            partition: None,
            extra_partitions: partition_usage.to_vec(),
        },
        GeometryExpectation::NewTable(snapshot.target.sector_size()),
    );
    match Plan::write(vec![step], strong, context) {
        Ok(mut plan) => {
            if resume {
                match admit_prior_plan(
                    &snapshot.prior,
                    plan.request_digest(),
                    Some(identity),
                    || record_path(snapshot),
                ) {
                    Ok(resumed) => {
                        if resumed {
                            let Some(bytes) = snapshot.record.bytes.as_deref() else {
                                return Decision::Refuse(Refusal::RecordConflict {
                                    path: record_path(snapshot),
                                });
                            };
                            plan.mark_resumed_scene(bytes);
                        }
                    }
                    Err(refusal) => return Decision::Refuse(refusal),
                }
            }
            Decision::Execute {
                plan,
                note: format!(
                    "created {} table (verify with: diskedit layout {})",
                    match format {
                        TableFormat::Gpt => "gpt",
                        TableFormat::Mbr => "mbr",
                    },
                    snapshot.target.display
                ),
            }
        }
        Err(refusal) => Decision::Refuse(refusal),
    }
}

fn build_segments(
    snapshot: &NewSnapshot,
    format: TableFormat,
    total_lba: u64,
) -> Result<Vec<TableSegment>, Refusal> {
    match format {
        TableFormat::Gpt => {
            let content = create::gpt_content(
                snapshot.target.bytes,
                snapshot.target.sector_size(),
                snapshot.disk_guid,
            )
            .map_err(|error| Refusal::GeometryUnknown {
                why: error.to_string(),
            })?;
            let lba0 = lba0_bytes(snapshot);
            let mut replace_ordinary_mbr = false;
            if let Some(lba0) = &lba0 {
                match create::lba0_layout(lba0) {
                    Lba0Layout::Hybrid => {
                        return Err(Refusal::TableDamaged {
                            why: "the existing MBR is a hybrid or foreign layout (protective \
                                  0xEE record with other non-empty slots) and cannot be \
                                  replaced without erasing them"
                                .to_owned(),
                        });
                    }
                    Lba0Layout::OrdinaryMbr => {
                        // 普通 MBR 只有在 --overwrite-data 覆盖门放行且当前表本身是
                        // 未受损的已识别 MBR 时才允许清空旧槽建立 GPT。
                        if !matches!(
                            snapshot.table,
                            TableView::Mbr(ref view) if view.damage.is_none()
                        ) {
                            return Err(Refusal::TableDamaged {
                                why: "the existing MBR is damaged or foreign and cannot be \
                                      replaced safely; inspect the table before creating a new one"
                                    .to_owned(),
                            });
                        }
                        replace_ordinary_mbr = true;
                    }
                    Lba0Layout::ProtectiveOrBlank => {
                        match diskedit_core::policy::gpt::PmbrPlan::derive(
                            lba0,
                            snapshot.target.bytes,
                            snapshot.target.sector_size(),
                        ) {
                            diskedit_core::policy::gpt::PmbrPlan::Refuse(
                                diskedit_core::policy::gpt::PmbrError::Inconsistent,
                            ) => {
                                return Err(Refusal::PmbrInconsistent {
                                    why: "the protective MBR size exceeds both sector-size \
                                          interpretations"
                                        .to_owned(),
                                });
                            }
                            diskedit_core::policy::gpt::PmbrPlan::Refuse(
                                diskedit_core::policy::gpt::PmbrError::NotNormalizable,
                            ) => {
                                return Err(Refusal::TableDamaged {
                                    why: "the protective MBR layout is neither blank nor pure \
                                          protective and cannot be normalized"
                                        .to_owned(),
                                });
                            }
                            diskedit_core::policy::gpt::PmbrPlan::Keep
                            | diskedit_core::policy::gpt::PmbrPlan::Write(_) => {}
                        }
                    }
                }
            }
            let content = match &lba0 {
                Some(lba0) if replace_ordinary_mbr => {
                    content.replacing_existing_mbr(lba0, total_lba)
                }
                Some(lba0) => content.with_protective(lba0, total_lba),
                None => content,
            };
            let mut segments: Vec<TableSegment> = content
                .segments
                .into_iter()
                .map(|segment| TableSegment {
                    region: segment.region,
                    bytes: segment.bytes,
                })
                .collect();
            for sheet in &snapshot.captured {
                // 表区外候选点只在捕获到完整 EFI PART 签名时清 8 字节签名，其余字节保留。
                if !snapshot.signature_sites.contains(&sheet.region.start())
                    || sheet.bytes.as_slice() != &b"EFI PART"[..]
                    || segments
                        .iter()
                        .any(|segment| segment.region.contains_offset(sheet.region.start()))
                {
                    continue;
                }
                segments.push(TableSegment {
                    region: sheet.region,
                    bytes: vec![0u8; sheet.bytes.len()],
                });
            }
            Ok(segments)
        }
        TableFormat::Mbr => {
            let mut segments = Vec::with_capacity(snapshot.captured.len());
            for captured in &snapshot.captured {
                let captured_len =
                    u64::try_from(captured.bytes.len()).map_err(|_| Refusal::GeometryUnknown {
                        why: "captured MBR region length does not fit u64".to_owned(),
                    })?;
                if captured_len != captured.region.len() {
                    return Err(Refusal::GeometryUnknown {
                        why: format!(
                            "captured MBR region [{}, {}) holds {captured_len} bytes",
                            captured.region.start(),
                            captured.region.end()
                        ),
                    });
                }
                let bytes = if captured.region.start() == 0 {
                    create::new_mbr_lba0(&captured.bytes, snapshot.target.sector_size())
                } else if captured.region.len() == 8
                    && snapshot.signature_sites.contains(&captured.region.start())
                {
                    // 候选 8 字节签名站点只在捕获到 EFI PART 签名时清零，其它候选字节不动。
                    if captured.bytes.as_slice() != &b"EFI PART"[..] {
                        continue;
                    }
                    vec![0u8; captured.bytes.len()]
                } else {
                    // LBA1 与末扇区整扇区清零策略保留；长度取自同一份已读回字节。
                    vec![0u8; captured.bytes.len()]
                };
                segments.push(TableSegment {
                    region: captured.region,
                    bytes,
                });
            }
            Ok(segments)
        }
    }
}

fn lba0_bytes(snapshot: &NewSnapshot) -> Option<Vec<u8>> {
    snapshot
        .captured
        .iter()
        .find(|region| region.region.start() == 0)
        .map(|region| region.bytes.clone())
}

fn describe_regions(snapshot: &NewSnapshot, format: TableFormat) -> String {
    let mut parts = Vec::new();
    for captured in &snapshot.captured {
        parts.push(format!(
            "{} [{}, {})",
            captured.label,
            captured.region.start(),
            captured.region.end()
        ));
    }
    let targets = match sectors_floor(snapshot.target.bytes, snapshot.target.sector_size()) {
        Some(total_lba) => match build_segments(snapshot, format, total_lba) {
            Ok(segments) if !segments.is_empty() => segments
                .iter()
                .map(|segment| format!("[{}, {})", segment.region.start(), segment.region.end()))
                .collect::<Vec<_>>()
                .join(", "),
            Ok(_) => "none".to_owned(),
            Err(_) => "table regions (segment plan unavailable)".to_owned(),
        },
        None => "table regions (sector size zero)".to_owned(),
    };
    format!(
        "captured intervals (inspected, not all overwritten): {}. Regions that would be overwritten: {targets}",
        parts.join(", ")
    )
}

fn record_path(snapshot: &NewSnapshot) -> String {
    snapshot
        .record
        .file
        .as_ref()
        .map(|path| path.display().to_string())
        .unwrap_or_else(|| "(record path unresolved)".to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::observe::new::CapturedRegion;
    use crate::app::observe::records::RecordState;
    use crate::app::observe::{
        GeometryContext, PriorState, Probe, SectorSource, TargetFacts, TargetSpec,
    };
    use crate::platform::{Occupancy, TargetKind};
    use diskedit_core::fingerprint::Fingerprint;
    use diskedit_core::region::Region;
    use diskedit_core::table::Guid;
    use std::path::PathBuf;

    const TOTAL: u64 = 16 * 1024 * 1024;
    const SECTOR: u64 = 512;

    fn base_image() -> Vec<u8> {
        let mut image = vec![0u8; TOTAL as usize];
        let pmbr = create::protective_mbr_image(&[0u8; 512], TOTAL / SECTOR);
        image[..512].copy_from_slice(&pmbr);
        image[10] = 0x90;
        image[32768..32776].copy_from_slice(b"PART-DAT");
        image[16711680..16711688].copy_from_slice(b"DATA-END");
        image[65536..65544].copy_from_slice(b"EFI PART");
        image[16744448..16744456].copy_from_slice(b"EFI PART");
        image
    }

    fn request(table: TableFormat, overwrite: bool) -> Request {
        Request::new(
            TargetSpec::new(PathBuf::from("memory"), None),
            Command::New { table, overwrite },
        )
        .with_sector_size(Some(SECTOR))
    }

    fn snapshot(image: &[u8], base_regions: &[(Region, &'static str)]) -> NewSnapshot {
        let signature_sites = create::signature_sites(TOTAL, SECTOR);
        let mut captured: Vec<CapturedRegion> = base_regions
            .iter()
            .map(|(region, label)| {
                let start = region.start() as usize;
                let end = region.end() as usize;
                CapturedRegion {
                    label,
                    region: *region,
                    bytes: image[start..end].to_vec(),
                }
            })
            .collect();
        for offset in &signature_sites {
            if base_regions
                .iter()
                .any(|(region, _)| region.contains_offset(*offset))
            {
                continue;
            }
            assert!(offset + 8 <= TOTAL);
            let start = *offset as usize;
            captured.push(CapturedRegion {
                label: "candidate GPT signature site",
                region: Region::sized(*offset, 8).expect("候选签名区间合法"),
                bytes: image[start..start + 8].to_vec(),
            });
        }
        captured.sort_by_key(|region| region.region.start());
        NewSnapshot {
            target: TargetFacts {
                display: "memory".to_owned(),
                path: PathBuf::from("memory"),
                bytes: TOTAL,
                kind: TargetKind::File,
                geometry: GeometryContext::fixed(SECTOR, SectorSource::ImageDefault)
                    .expect("512 是合法扇区"),
                identity: Some(Fingerprint::strong([0x42; 32])),
                is_partition_node: Some(false),
            },
            occupancy: Occupancy::Idle,
            partition_usage: Probe::Known(Vec::new()),
            record: RecordState {
                directory: None,
                directory_exists: false,
                file: None,
                bytes: None,
                unavailable: None,
            },
            prior: PriorState::Absent,
            table: TableView::None,
            is_partition_node: false,
            captured,
            stamp: [0; 32],
            pre_write_stamp: diskedit_core::table::TableSnapshot::from_digest([0; 32], Vec::new()),
            resume_segments: None,
            signature_sites,
            disk_guid: Guid([0x5A; 16]),
        }
    }

    fn apply_write_table(decision: Decision, image: &mut [u8]) {
        let Decision::Execute { plan, .. } = decision else {
            panic!("应生成执行计划，实际：{decision:?}");
        };
        let write_steps: Vec<&[TableSegment]> = plan
            .steps()
            .iter()
            .filter_map(|step| {
                if let StepKind::WriteTable { segments, .. } = &step.kind {
                    Some(segments.as_slice())
                } else {
                    None
                }
            })
            .collect();
        assert_eq!(write_steps.len(), 1, "建表计划应恰有一个 WriteTable 步骤");
        for segment in write_steps[0] {
            let start = usize::try_from(segment.region.start()).expect("起点可表示");
            let len = usize::try_from(segment.region.len()).expect("长度可表示");
            assert_eq!(len, segment.bytes.len(), "写段字节数须与区间长度一致");
            image[start..start + len].copy_from_slice(&segment.bytes);
        }
    }

    #[test]
    fn gpt_creation_clears_only_captured_efi_part_signatures_outside_table_regions() {
        let image = base_image();
        let layout = create::gpt_layout(TOTAL, SECTOR).expect("GPT 布局合法");
        let layout_regions = layout.regions();
        let labels = [
            "protective MBR",
            "primary GPT header",
            "primary entry array",
            "backup entry array",
            "backup GPT header",
        ];
        let base: Vec<(Region, &str)> = layout_regions.into_iter().zip(labels).collect();
        let snapshot = snapshot(&image, &base);

        let mut actual = image.clone();
        apply_write_table(
            decide(&snapshot, &request(TableFormat::Gpt, true)),
            &mut actual,
        );

        let content = create::gpt_content(TOTAL, SECTOR, Guid([0x5A; 16])).expect("GPT 内容可构造");
        assert_eq!(content.segments.len(), 4);
        assert!(create::protective_mbr_content(&image[..512], TOTAL / SECTOR).is_none());
        let mut expected = image.clone();
        for segment in &content.segments {
            let start = segment.region.start() as usize;
            let end = segment.region.end() as usize;
            expected[start..end].copy_from_slice(&segment.bytes);
        }
        for offset in create::signature_sites(TOTAL, SECTOR) {
            let inside_new_table = layout_regions
                .iter()
                .any(|region| region.contains_offset(offset));
            if inside_new_table {
                continue;
            }
            let at = offset as usize;
            if image[at..at + 8] == b"EFI PART"[..] {
                expected[at..at + 8].fill(0);
            }
        }
        assert_eq!(
            &actual[32768..32776],
            b"PART-DAT",
            "非签名候选点字节不得被清零"
        );
        assert_eq!(&actual[16711680..16711688], b"DATA-END");
        assert_eq!(
            &actual[65536..65544],
            &[0u8; 8],
            "候选 EFI PART 签名必须清零"
        );
        assert_eq!(
            actual, expected,
            "全镜像逐字节只应改动新表段与真实 EFI PART 签名"
        );
    }

    #[test]
    fn mbr_creation_clears_only_captured_signatures_and_keeps_full_sector_clears() {
        let mut image = base_image();
        image[512..1024].fill(0xA5);
        image[(TOTAL - SECTOR) as usize..].fill(0x5A);
        let lba1 = Region::sized(SECTOR, SECTOR).expect("LBA1 区间");
        let last = Region::sized(TOTAL - SECTOR, SECTOR).expect("末扇区区间");
        let lba0 = Region::sized(0, SECTOR).expect("LBA0 区间");
        let base = [
            (lba0, "the MBR sector"),
            (lba1, "the GPT header sector this msdos table zeros"),
            (last, "the last sector this msdos table zeros"),
        ];
        let snapshot = snapshot(&image, &base);

        let mut actual = image.clone();
        apply_write_table(
            decide(&snapshot, &request(TableFormat::Mbr, true)),
            &mut actual,
        );

        let mut expected = image.clone();
        expected[446..510].fill(0);
        expected[510..512].copy_from_slice(&[0x55, 0xAA]);
        expected[512..1024].fill(0);
        expected[(TOTAL - SECTOR) as usize..].fill(0);
        for offset in create::signature_sites(TOTAL, SECTOR) {
            if base
                .iter()
                .any(|(region, _)| region.contains_offset(offset))
            {
                continue;
            }
            let at = offset as usize;
            if image[at..at + 8] == b"EFI PART"[..] {
                expected[at..at + 8].fill(0);
            }
        }
        assert_eq!(actual[10], 0x90, "LBA0 引导代码须由 new_mbr_lba0 保留");
        assert_eq!(
            &actual[32768..32776],
            b"PART-DAT",
            "非签名候选点字节不得被清零"
        );
        assert_eq!(&actual[16711680..16711688], b"DATA-END");
        assert_eq!(
            &actual[65536..65544],
            &[0u8; 8],
            "候选 EFI PART 签名必须清零"
        );
        assert_eq!(actual, expected, "LBA1/末扇区整扇区清零保留且只清真实签名");
    }

    #[test]
    fn overwrite_refusal_still_discloses_captured_candidate_intervals_for_both_formats() {
        let mut image = base_image();
        image[512..1024].fill(0xA5);
        image[(TOTAL - SECTOR) as usize..].fill(0x5A);
        let layout = create::gpt_layout(TOTAL, SECTOR).expect("GPT 布局合法");
        let layout_regions = layout.regions();
        let labels = [
            "protective MBR",
            "primary GPT header",
            "primary entry array",
            "backup entry array",
            "backup GPT header",
        ];
        let gpt_base: Vec<(Region, &str)> = layout_regions.into_iter().zip(labels).collect();
        let mbr_base = vec![
            (
                Region::sized(0, SECTOR).expect("LBA0 区间"),
                "the MBR sector",
            ),
            (
                Region::sized(SECTOR, SECTOR).expect("LBA1 区间"),
                "the GPT header sector this msdos table zeros",
            ),
            (
                Region::sized(TOTAL - SECTOR, SECTOR).expect("末扇区区间"),
                "the last sector this msdos table zeros",
            ),
        ];
        for (format, base) in [(TableFormat::Gpt, gpt_base), (TableFormat::Mbr, mbr_base)] {
            let snapshot = snapshot(&image, &base);
            let decision = decide(&snapshot, &request(format, false));
            assert!(
                matches!(decision, Decision::Refuse(Refusal::TableOccupied { .. })),
                "overwrite=false 且表区非空时仍须 TableOccupied 拒绝，实际：{decision:?}"
            );
            if let Decision::Refuse(refusal) = &decision {
                let rendered = refusal.describe();
                assert!(rendered.contains("would be overwritten"), "{rendered}");
                assert!(rendered.contains("[32768, 32776)"), "{rendered}");
                if let Refusal::TableOccupied { regions, .. } = refusal {
                    assert!(regions.contains("[32768, 32776)"), "{regions}");
                }
            }
        }
    }
}
