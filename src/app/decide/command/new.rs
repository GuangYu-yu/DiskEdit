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
            regions: describe_regions(snapshot),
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
    let stamp = match write_snapshot(snapshot, snapshot.stamp) {
        Ok(stamp) => stamp,
        Err(refusal) => return Decision::Refuse(refusal),
    };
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

fn write_snapshot(
    snapshot: &NewSnapshot,
    digest: [u8; 32],
) -> Result<diskedit_core::table::TableSnapshot, Refusal> {
    let regions = crate::app::observe::new::new_stamp_regions(
        snapshot.target.bytes,
        snapshot.target.sector_size(),
        &snapshot.table,
        &snapshot.captured,
    )
    .map_err(|error| Refusal::GeometryUnknown {
        why: error.to_string(),
    })?;
    Ok(diskedit_core::table::TableSnapshot::from_digest(
        digest, regions,
    ))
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
                if !snapshot.signature_sites.contains(&sheet.region.start()) {
                    continue;
                }
                if sheet.bytes.iter().all(|&byte| byte == 0)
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
                } else {
                    // 清零长度取自同一份已读回字节，且上面已与计划区间逐字节核对。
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

fn describe_regions(snapshot: &NewSnapshot) -> String {
    let mut parts = Vec::new();
    for captured in &snapshot.captured {
        parts.push(format!(
            "{} [{}, {})",
            captured.label,
            captured.region.start(),
            captured.region.end()
        ));
    }
    parts.join(", ")
}

fn record_path(snapshot: &NewSnapshot) -> String {
    snapshot
        .record
        .file
        .as_ref()
        .map(|path| path.display().to_string())
        .unwrap_or_else(|| "(record path unresolved)".to_owned())
}
