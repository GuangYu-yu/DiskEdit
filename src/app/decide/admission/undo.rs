//! `undo` 的判定：把纯恢复器的结论落到一条回滚命令决策上。
//!
//! 判定只读快照，不碰目标字节，也不取锁。它负责三件事：按身份等级拒绝不合格的
//! 目标；产出一条外部状态或写目标计划；把记录分成"可回滚""只能回放表区"
//! "只能放弃"三类，其余一律拒绝并保留原记录。只有确认记录需要回写时，占用才
//! 作为回写的附加条件参与判定。真正的锁内复核与写入由执行层完成。
//! `replay` 复用这里的回滚通路（形态只放宽数据区步骤的拒绝），`release`
//! 复用这里的闸门。

use diskedit_core::fingerprint::Fingerprint;
use diskedit_core::record::{
    Disposition, Frame, RecoveryClass, RecoveryExpectation, recover, recovery_class,
};
use diskedit_core::region::Region;

use crate::app::observe::{
    Command, PartitionUsageFacts, Probe, RecoverMode, RecoverSnapshot, Request,
};
use crate::platform::Occupancy;

use super::super::plan::step::{Step, StepKind};
use super::super::{Decision, OccupancyScope, OccupancySnapshot, Plan, RecordBinding, Refusal};
use super::usage::{UsageBlock, admit_partition_usage, admit_whole_occupancy};

/// 表前进原像缺少写后字节时的共享拒绝文案：判定层与执行层锁内兜底引用同一常量。
pub const TABLE_PREIMAGE_WITHOUT_POSTIMAGE: &str = "the record holds a table preimage without the bytes this tool wrote there; the table write cannot be completed";

/// 持有已记录搬移游标但尚无表原像的记录对 `undo`/`replay` 的共享拒绝文案：
/// 唯一行动是按原命令续跑，由游标核对已写前缀后接着搬移。
pub const RELOCATION_CURSOR_RESUME_GUIDANCE: &str = "the record holds an unfinished move cursor and no table preimage; rerun the same command to \
     finish it — rerunning verifies the already-written prefix against the recorded cursor and \
     continues from it";

/// 判定 `undo` 的一次调用。
pub fn decide(snapshot: &RecoverSnapshot, request: &Request) -> Decision {
    let Command::Undo = request.command() else {
        return Decision::Refuse(Refusal::RecoveryRefused {
            why: "undo reached with a different command".to_owned(),
        });
    };
    rollback_entry(snapshot, RecoverMode::Undo, "undo")
}

/// 三个恢复入口共用的闸门：分区节点与身份等级。
/// 成功时返回可用于计划绑定的 Strong 身份。
///
/// 占用不在锁前判：`release` 只归档记录、`undo` 对已提交记录也只删文件，两者
/// 都不写目标字节。写回滚的占用复核发生在 [`rollback`] 确认记录需要回写之后。
pub(crate) fn gates(snapshot: &RecoverSnapshot, command: &str) -> Result<Fingerprint, Refusal> {
    if snapshot.is_partition_node {
        return Err(Refusal::PartitionNodeTarget {
            command: command.to_owned(),
            target: snapshot.target.display.clone(),
        });
    }
    let Some(identity) = snapshot.target.identity else {
        return Err(Refusal::IdentityUnprovable {
            why: "the target gives no comparable identity".to_owned(),
        });
    };
    super::super::write_identity(identity).map(|strong| strong.inner())
}

/// 读记录字节并走回滚分类；缺记录按拒绝报告。
/// `replay` 与 `undo` 共用这条通路：形态只放宽数据区步骤的拒绝、并改变缺记录文案。
pub(crate) fn rollback_entry(
    snapshot: &RecoverSnapshot,
    mode: RecoverMode,
    command: &'static str,
) -> Decision {
    let identity = match gates(snapshot, command) {
        Ok(identity) => identity,
        Err(refusal) => return Decision::Refuse(refusal),
    };
    let path = record_path(snapshot);
    if snapshot
        .record
        .bytes
        .as_deref()
        .is_some_and(<[u8]>::is_empty)
    {
        return Decision::Refuse(Refusal::RecordDamaged {
            why: crate::app::recovery::ReleaseBlock::Empty.describe(&path),
        });
    }
    let Some(bytes) = snapshot.record.bytes.as_deref() else {
        // 记录位置已知而读取失败时不能当成"没有记录"：只有确认不存在才继续。
        return match snapshot.record.unavailable.as_deref() {
            Some(why) => Decision::Refuse(Refusal::RecordUnreadable {
                path,
                why: why.to_owned(),
            }),
            None => Decision::Refuse(Refusal::RecoveryRefused {
                why: format!(
                    "no recovery record on {} — nothing to {command}",
                    snapshot.target.display
                ),
            }),
        };
    };
    let plan = recover(
        bytes,
        RecoveryExpectation::new(identity, snapshot.target.bytes),
    );
    rollback(
        plan,
        bytes,
        mode,
        identity,
        RecoveryUsage {
            occupancy: &snapshot.occupancy,
            partitions: &snapshot.partition_usage,
            path: &path,
            target_bytes: snapshot.target.bytes,
            command,
        },
    )
}

/// 恢复回写前的占用现场与记录展示信息。
struct RecoveryUsage<'a> {
    occupancy: &'a Occupancy,
    partitions: &'a Probe<Vec<PartitionUsageFacts>>,
    path: &'a str,
    target_bytes: u64,
    command: &'a str,
}

/// 记录文件路径的展示值；缺文件时退回目标名。
pub(crate) fn record_path(snapshot: &RecoverSnapshot) -> String {
    snapshot
        .record
        .file
        .as_ref()
        .map(|file| file.display().to_string())
        .unwrap_or_else(|| snapshot.target.display.clone())
}

/// 已经提交的记录只清理；有原像的按记录回写。
fn rollback(
    disposition: Disposition,
    bytes: &[u8],
    mode: RecoverMode,
    identity: Fingerprint,
    usage: RecoveryUsage<'_>,
) -> Decision {
    let RecoveryUsage {
        occupancy,
        partitions: partition_usage,
        path,
        target_bytes,
        command,
    } = usage;
    let class = recovery_class(&disposition);
    match disposition {
        Disposition::Absent => Decision::Refuse(Refusal::RecoveryRefused {
            why: format!("no recovery record at {path} — nothing to {command}"),
        }),
        Disposition::Discard { .. } => external_cleanup(
            mode,
            identity,
            RecordBinding::for_record(identity, bytes),
            "the recorded operation had already committed — the recovery record was removed",
        ),
        Disposition::Foreign { magic } => Decision::Refuse(Refusal::RecoveryRefused {
            why: format!(
                "the record at {path} was not written by this implementation (magic {:?}); only `diskedit release` may abandon it",
                String::from_utf8_lossy(&magic)
            ),
        }),
        Disposition::Manual { why } => Decision::Refuse(Refusal::RecoveryRefused {
            why: format!("the record at {path} is not replayable: {why}"),
        }),
        // `Resume` 与 `Restore` 的回写路径相同，都只消费记录里的完整前缀；
        // 分类保留给 `records show` 表达"可续跑"与"只能回滚"的差别。
        Disposition::Restore { frames, .. } | Disposition::Resume { frames, .. } => {
            if class == (RecoveryClass::RelocationResume { has_cursor: true }) {
                return Decision::Refuse(Refusal::RecoveryRefused {
                    why: RELOCATION_CURSOR_RESUME_GUIDANCE.to_owned(),
                });
            }
            if mode == RecoverMode::Undo
                && matches!(
                    class,
                    RecoveryClass::TablePreimages { irreversible: true }
                        | RecoveryClass::NoPreimages { irreversible: true }
                )
            {
                return Decision::Refuse(Refusal::RecoveryRefused {
                    why: "the record holds data-region steps that may already have moved; \
                          use `diskedit replay` to finish the partition table write"
                        .to_owned(),
                });
            }
            let regions = match collect_regions(&frames) {
                Ok(regions) => regions,
                Err(why) => return Decision::Refuse(why),
            };
            if regions.is_empty() {
                // 恢复器只把末帧已提交的记录判成可清理；走到这里说明记录无法
                // 证明目标未被写过。清记录会删掉唯一线索。
                return Decision::Refuse(Refusal::RecoveryRefused {
                    why: "the record holds no restorable preimage; it may describe writes \
                          without an original image — inspect the target, then use `diskedit release` \
                          to abandon the record"
                        .to_owned(),
                });
            }
            // 记录里登记的区间必须仍落在当前目标长度内；越界是几何
            // 漂移，按拒绝处理，不拿旧偏移去写。
            for region in &regions {
                if region.end() > target_bytes {
                    return Decision::Refuse(Refusal::RecoveryRefused {
                        why: format!(
                            "recorded preimage range [{}, {}) lies past the target's current length {} — \
                             the geometry changed after the record was written",
                            region.start(),
                            region.end(),
                            target_bytes
                        ),
                    });
                }
            }
            if mode == RecoverMode::ReplayTableOnly
                && frames
                    .iter()
                    .filter(|frame| frame.is_restorable_preimage())
                    .flat_map(|frame| &frame.regions)
                    .any(|preimage| preimage.postimage().is_none())
            {
                return Decision::Refuse(Refusal::RecoveryRefused {
                    why: TABLE_PREIMAGE_WITHOUT_POSTIMAGE.to_owned(),
                });
            }
            // 回写会替换内核可见的表项：目标整体或任一分区在用、状态未知时保守
            // 拒绝，避免回滚后的表与内核缓存不一致。
            if let Some(refusal) = admit_whole_occupancy("recovering this target", occupancy)
                .map(UsageBlock::into_refusal)
            {
                return Decision::Refuse(refusal);
            }
            let partitions = match partition_usage {
                Probe::Known(partitions) => partitions.clone(),
                Probe::Unknown { why } => {
                    return Decision::Refuse(Refusal::OccupancyUnknown {
                        why: format!(
                            "the target's partitions could not be enumerated: {why}; the current \
                             partition table cannot be read, so no absence of in-use partitions can \
                             be proven; repair or inspect the target read-only first, or, after \
                             confirming that no partition is in use, use `diskedit release \
                             --discard-replay` to abandon the record without restoring the table \
                             (manual recovery remains necessary for the table)"
                        ),
                    });
                }
            };
            if let Some(refusal) = partitions
                .iter()
                .filter_map(admit_partition_usage)
                .next()
                .map(UsageBlock::into_refusal)
            {
                return Decision::Refuse(refusal);
            }
            let step = Step::new(StepKind::RecoverRecords { mode }, regions);
            let strong = match super::super::write_identity(identity) {
                Ok(strong) => strong,
                Err(refusal) => return Decision::Refuse(refusal),
            };
            // 回滚写入的凭据是记录链（帧摘要与前像核对已在写入路径）；占用现场
            // 随恢复计划携带，表摘要与旧几何不由判定层另造。
            match Plan::recover_write_with_occupancy(
                vec![step],
                strong,
                OccupancySnapshot {
                    scope: OccupancyScope::Target,
                    occupancy: occupancy.clone(),
                    partition: None,
                    extra_partitions: partitions,
                },
                RecordBinding::for_record(identity, bytes),
            ) {
                Ok(plan) => Decision::Execute {
                    plan,
                    note: match mode {
                        RecoverMode::ReplayTableOnly => {
                            "replayed the recorded table write forward and removed the recovery record"
                                .to_owned()
                        }
                        RecoverMode::Undo | RecoverMode::Release { .. } => {
                            "rolled back the recorded write and removed the recovery record"
                                .to_owned()
                        }
                    },
                },
                Err(refusal) => Decision::Refuse(refusal),
            }
        }
    }
}

fn external_cleanup(
    mode: RecoverMode,
    identity: Fingerprint,
    binding: RecordBinding,
    note: &str,
) -> Decision {
    let step = Step::new(StepKind::RecoverRecords { mode }, Vec::new());
    let strong = match super::super::write_identity(identity) {
        Ok(strong) => strong,
        Err(refusal) => return Decision::Refuse(refusal),
    };
    match Plan::recover_external(vec![step], strong, binding) {
        Ok(plan) => Decision::Execute {
            plan,
            note: note.to_owned(),
        },
        Err(refusal) => Decision::Refuse(refusal),
    }
}

/// 从记录帧里取出可回写的表区区间。
///
/// 哪些帧带可回滚原像由 core 的 [`diskedit_core::record::Frame::is_restorable_preimage`]
/// 判定；每段原像的合法性由 [`diskedit_core::record::Preimage::verify`] 判定。
/// 判定层只消费结论，不另写帧类型、标记、长度与摘要比较。
fn collect_regions(frames: &[Frame]) -> Result<Vec<Region>, Refusal> {
    let mut regions = Vec::new();
    for frame in frames.iter().filter(|frame| frame.is_restorable_preimage()) {
        frame
            .verify_regions()
            .map_err(|error| Refusal::RecoveryRefused {
                why: format!("the recorded preimage is not replayable: {error}"),
            })?;
        for preimage in &frame.regions {
            let region = Region::sized(preimage.offset, preimage.len).map_err(|_| {
                Refusal::RecoveryRefused {
                    why: "the recorded preimage region is inverted or out of range".to_owned(),
                }
            })?;
            regions.push(region);
        }
    }
    Ok(regions)
}

#[cfg(test)]
mod tests {
    use diskedit_core::fingerprint::Fingerprint;
    use diskedit_core::record::{FrameKind, Preimage, RecordBody, encode};

    use super::*;
    use crate::app::decide::MIB;
    use crate::app::observe::TargetFacts;
    use crate::app::observe::records::RecordState;
    use crate::platform::{Occupancy, PartitionMount, TargetKind};

    const TARGET: Fingerprint = Fingerprint::strong([0x42; 32]);

    fn snapshot(bytes: Option<Vec<u8>>, occupancy: Occupancy) -> RecoverSnapshot {
        RecoverSnapshot {
            target: TargetFacts {
                display: "disk.img".to_owned(),
                path: "disk.img".into(),
                bytes: MIB,
                kind: TargetKind::File,
                geometry: crate::app::observe::GeometryContext::fixed(
                    512,
                    crate::app::observe::SectorSource::ImageDefault,
                )
                .expect("测试扇区应合法"),
                identity: Some(TARGET),
                is_partition_node: Some(false),
            },
            record: RecordState {
                directory: Some("state/images/x".into()),
                directory_exists: true,
                file: Some("state/images/x/record".into()),
                bytes,
                unavailable: None,
            },
            occupancy,
            partition_usage: Probe::Known(Vec::new()),
            is_partition_node: false,
        }
    }

    fn request(command: Command) -> Request {
        Request::new(
            crate::app::observe::TargetSpec::new("disk.img", None),
            command,
        )
        .with_confirmation(true)
    }

    fn body(total_bytes: u64) -> RecordBody {
        RecordBody {
            target: TARGET,
            length_generation: diskedit_core::record::length_generation(total_bytes),
            plan_digest: [0x11; 32],
        }
    }

    fn frame(seq: u32, kind: FrameKind, completed: bool, irreversible: bool, data: &[u8]) -> Frame {
        Frame {
            seq,
            kind,
            completed,
            irreversible,
            intent: Vec::new(),
            regions: if data.is_empty() {
                Vec::new()
            } else {
                vec![Preimage {
                    offset: 512,
                    len: data.len() as u64,
                    digest: diskedit_core::record::seal::content_digest16(data),
                    data: data.to_vec(),
                    after: data.to_vec(),
                }]
            },
        }
    }

    #[test]
    fn a_used_target_is_refused_before_any_recovery() {
        let frames = [
            frame(0, FrameKind::Intent, false, false, &[]),
            frame(1, FrameKind::Preimage, true, false, &[0xAA; 4]),
        ];
        let bytes = encode(&body(MIB), &frames).unwrap();
        let plan = decide(
            &snapshot(
                Some(bytes),
                Occupancy::Used {
                    evidence: "mounted at /mnt".to_owned(),
                },
            ),
            &request(Command::Undo),
        );
        assert!(matches!(plan, Decision::Refuse(Refusal::Occupied { .. })));
    }

    #[test]
    fn an_undecidable_occupancy_is_not_treated_as_idle() {
        let frames = [
            frame(0, FrameKind::Intent, false, false, &[]),
            frame(1, FrameKind::Preimage, true, false, &[0xAA; 4]),
        ];
        let bytes = encode(&body(MIB), &frames).unwrap();
        let plan = decide(
            &snapshot(
                Some(bytes),
                Occupancy::Unknown {
                    why: "holders unreadable".to_owned(),
                },
            ),
            &request(Command::Undo),
        );
        assert!(matches!(
            plan,
            Decision::Refuse(Refusal::OccupancyUnknown { .. })
        ));
    }

    fn restorable_bytes() -> Vec<u8> {
        let frames = [
            frame(0, FrameKind::Intent, false, false, &[]),
            frame(1, FrameKind::Preimage, true, false, &[0xAA; 4]),
        ];
        encode(&body(MIB), &frames).unwrap()
    }

    fn absent_node(mount: Probe<PartitionMount>) -> PartitionUsageFacts {
        PartitionUsageFacts::DeviceNodeAbsent {
            number: 1,
            mount,
            swap_active: Probe::Known(false),
            occupancy: Probe::Known(crate::platform::Occupancy::Idle),
        }
    }

    #[test]
    fn an_absent_partition_node_with_known_idle_mount_and_swap_allows_recovery() {
        let mut snapshot = snapshot(Some(restorable_bytes()), Occupancy::Idle);
        snapshot.partition_usage =
            Probe::Known(vec![absent_node(Probe::Known(PartitionMount::NotMounted))]);
        let decision = decide(&snapshot, &request(Command::Undo));
        assert!(
            matches!(decision, Decision::Execute { .. }),
            "节点缺失但 mount/swap 明确空闲时应允许恢复：{decision:?}"
        );
    }

    #[test]
    fn an_absent_partition_node_with_unknown_mount_refuses_recovery() {
        let mut snapshot = snapshot(Some(restorable_bytes()), Occupancy::Idle);
        snapshot.partition_usage = Probe::Known(vec![absent_node(Probe::unknown(
            "mount namespace unreadable",
        ))]);
        let decision = decide(&snapshot, &request(Command::Undo));
        assert!(matches!(
            decision,
            Decision::Refuse(Refusal::OccupancyUnknown { .. })
        ));
    }

    #[test]
    fn an_unreadable_partition_table_names_manual_repair_and_release() {
        let mut snapshot = snapshot(Some(restorable_bytes()), Occupancy::Idle);
        snapshot.partition_usage = Probe::Unknown {
            why: "the partition table could not be read: bad CRC".to_owned(),
        };
        let decision = decide(&snapshot, &request(Command::Undo));
        let Decision::Refuse(Refusal::OccupancyUnknown { why }) = decision else {
            panic!("损坏表必须按占用未知拒绝，实际：{decision:?}");
        };
        assert!(why.contains("release --discard-replay"), "{why}");
        assert!(why.contains("manual recovery"), "{why}");
        assert!(why.contains("without restoring the table"), "{why}");
    }

    #[test]
    fn an_existing_empty_record_is_damaged_not_absent_for_undo_and_replay() {
        for command in [Command::Undo, Command::Replay] {
            let snapshot = snapshot(Some(Vec::new()), Occupancy::Idle);
            let request = request(command.clone());
            let decision = if matches!(command, Command::Undo) {
                decide(&snapshot, &request)
            } else {
                assert!(matches!(command, Command::Replay), "只覆盖 undo/replay");
                super::super::replay::decide(&snapshot, &request)
            };
            let Decision::Refuse(Refusal::RecordDamaged { why }) = decision else {
                panic!("{command:?}: 空文件必须按损坏拒绝，实际 {decision:?}");
            };
            assert!(why.contains("is empty"), "{why}");
            assert!(
                why.contains("remove that empty record file by hand"),
                "{why}"
            );
            assert!(
                !why.contains("only `diskedit release` may abandon"),
                "{why}"
            );
            assert!(!why.contains("nothing to undo"), "{why}");
            assert!(!why.contains("nothing to replay"), "{why}");
        }
    }

    #[test]
    fn a_foreign_record_is_refused_and_never_rolled_back() {
        let mut bytes = encode(
            &body(MIB),
            &[frame(0, FrameKind::Intent, false, false, &[])],
        )
        .unwrap();
        bytes[0] = b'Z';
        let plan = decide(
            &snapshot(Some(bytes), Occupancy::Idle),
            &request(Command::Undo),
        );
        assert!(matches!(
            plan,
            Decision::Refuse(Refusal::RecoveryRefused { .. })
        ));
    }

    #[test]
    fn a_lone_complete_intent_is_refused_instead_of_cleaned_up() {
        // 完整记录里只有普通意图，不能区分"尚未写"与"数据已写、进度未落盘"。
        let bytes = encode(
            &body(MIB),
            &[frame(0, FrameKind::Intent, false, false, &[])],
        )
        .unwrap();
        let decision = decide(
            &snapshot(Some(bytes), Occupancy::Idle),
            &request(Command::Undo),
        );
        let Decision::Refuse(Refusal::RecoveryRefused { why }) = decision else {
            panic!("expected a recovery refusal, got {decision:?}");
        };
        assert!(why.contains("no restorable preimage"), "{why}");
    }

    #[test]
    fn a_frameless_record_is_refused_instead_of_cleaned_up() {
        // 有 body、无帧的记录没有任何可回放内容：undo/replay 拒绝并保留记录，
        // 不清理；`release` 对同一形态直接放行，见 release 的准入。
        let bytes = encode(&body(MIB), &[]).unwrap();
        let decision = decide(
            &snapshot(Some(bytes), Occupancy::Idle),
            &request(Command::Undo),
        );
        let Decision::Refuse(Refusal::RecoveryRefused { why }) = decision else {
            panic!("expected a recovery refusal, got {decision:?}");
        };
        assert!(why.contains("no intent frame"), "{why}");
    }

    #[test]
    fn a_record_cut_inside_a_frame_is_refused_for_manual_inspection() {
        // 截断可能掩盖已经发生的目标写：不能自动清理，交给人工判断。
        let frames = [
            frame(0, FrameKind::Intent, false, false, &[]),
            frame(1, FrameKind::Preimage, true, false, &[0xAA; 4]),
        ];
        let mut bytes = encode(&body(MIB), &frames).unwrap();
        bytes.truncate(bytes.len() - 1);
        let decision = decide(
            &snapshot(Some(bytes), Occupancy::Idle),
            &request(Command::Undo),
        );
        assert!(
            matches!(decision, Decision::Refuse(Refusal::RecoveryRefused { .. })),
            "截断记录必须交人工：{decision:?}"
        );
    }

    #[test]
    fn undo_refuses_an_irreversible_step_that_did_not_complete() {
        let frames = [frame(0, FrameKind::Intent, false, true, &[])];
        let bytes = encode(&body(MIB), &frames).unwrap();
        let decision = decide(
            &snapshot(Some(bytes), Occupancy::Idle),
            &request(Command::Undo),
        );
        assert!(matches!(
            decision,
            Decision::Refuse(Refusal::RecoveryRefused { .. })
        ));
    }

    #[test]
    fn data_region_steps_block_the_default_and_allow_table_only() {
        let frames = [
            frame(0, FrameKind::Intent, false, false, &[]),
            frame(1, FrameKind::Preimage, true, false, &[0xAA; 4]),
            frame(2, FrameKind::Progress, true, true, &[]),
        ];
        let bytes = encode(&body(MIB), &frames).unwrap();
        let blocked = decide(
            &snapshot(Some(bytes.clone()), Occupancy::Idle),
            &request(Command::Undo),
        );
        assert!(matches!(
            blocked,
            Decision::Refuse(Refusal::RecoveryRefused { .. })
        ));

        let table_only = super::super::replay::decide(
            &snapshot(Some(bytes), Occupancy::Idle),
            &request(Command::Replay),
        );
        match table_only {
            Decision::Execute { plan, .. } => {
                assert!(plan.writes_target());
                assert_eq!(
                    plan.steps()[0].regions,
                    vec![Region::sized(512, 4).unwrap()]
                );
            }
            other
            @ (Decision::Report { .. } | Decision::Unchanged { .. } | Decision::Refuse(_)) => {
                panic!("expected a table-only rollback plan, got {other:?}")
            }
        }
    }

    #[test]
    fn a_recorded_range_past_the_target_is_refused() {
        let frames = [
            frame(0, FrameKind::Intent, false, false, &[]),
            frame(1, FrameKind::Preimage, true, false, &[0xAA; 4]),
        ];
        let bytes = encode(&body(512), &frames).unwrap();
        let mut snapshot = snapshot(Some(bytes), Occupancy::Idle);
        snapshot.target.bytes = 512; // the recorded range [512, 516) is now past the end
        let decision = decide(&snapshot, &request(Command::Undo));
        assert!(matches!(
            decision,
            Decision::Refuse(Refusal::RecoveryRefused { .. })
        ));
    }

    #[test]
    fn a_preimage_whose_digest_disagrees_with_its_bytes_is_refused() {
        // 解码端先核对原像摘要：摘要不符的记录按不可回放拒绝，坏原像不能进入执行层。
        let mut preimage = frame(1, FrameKind::Preimage, true, false, &[0xAA; 4]);
        preimage.regions[0].digest = [0x00; 16];
        let error = collect_regions(&[preimage]).expect_err("摘要不符必须拒绝");
        let Refusal::RecoveryRefused { why } = error else {
            panic!("expected a recovery refusal, got {error:?}");
        };
        assert!(why.contains("digest does not match"), "{why}");
    }

    #[test]
    fn replay_refuses_table_preimages_missing_postimage_while_undo_rolls_back() {
        let preimage = Frame {
            seq: 1,
            kind: FrameKind::Preimage,
            completed: true,
            irreversible: false,
            intent: Vec::new(),
            regions: vec![Preimage {
                offset: 512,
                len: 4,
                digest: diskedit_core::record::seal::content_digest16(&[0xAA; 4]),
                data: vec![0xAA; 4],
                after: Vec::new(),
            }],
        };
        let bytes = encode(
            &body(MIB),
            &[frame(0, FrameKind::Intent, false, false, &[]), preimage],
        )
        .unwrap();
        let snap = snapshot(Some(bytes), Occupancy::Idle);
        let replay = super::super::replay::decide(&snap, &request(Command::Replay));
        assert!(
            matches!(replay, Decision::Refuse(Refusal::RecoveryRefused { .. })),
            "replay with an empty postimage must be refused at admission, got {replay:?}"
        );
        let undo = decide(&snap, &request(Command::Undo));
        assert!(
            matches!(undo, Decision::Execute { .. }),
            "undo writes the original bytes and does not need a postimage: {undo:?}"
        );
    }

    fn cursor_relocation_bytes(include_table_preimage: bool) -> Vec<u8> {
        let spec = diskedit_core::record::RelocationSpec {
            resumable: true,
            source_lba: 2048,
            sectors: 1024,
            dest_lba: 8192,
            chunk: 64 * 512,
            sector_size: 512,
            disk_len: MIB,
        };
        let mut intent = frame(0, FrameKind::Intent, false, false, &[]);
        intent.intent = spec.encode();
        let mut progress = frame(1, FrameKind::Progress, true, true, &[]);
        progress.intent = 1u64.to_le_bytes().to_vec();
        progress.intent.extend_from_slice(&[0xAB; 16]);
        let mut frames = vec![intent, progress];
        if include_table_preimage {
            let mut table = frame(2, FrameKind::Preimage, true, false, &[0xAA; 4]);
            table.regions[0].after = vec![0xBB; 4];
            frames.push(table);
        }
        encode(&body(MIB), &frames).unwrap()
    }

    #[test]
    fn cursor_relocation_without_table_preimages_is_refused_with_rerun_guidance() {
        let snap = snapshot(Some(cursor_relocation_bytes(false)), Occupancy::Idle);
        let undo = decide(&snap, &request(Command::Undo));
        let Decision::Refuse(Refusal::RecoveryRefused { why }) = undo else {
            panic!("undo on a cursor relocation record must refuse, got {undo:?}");
        };
        assert!(why.contains("rerun the same command"), "{why}");
        assert!(!why.contains("diskedit replay"), "{why}");
        assert!(!why.contains("release"), "{why}");
        assert!(!why.contains("abandon"), "{why}");

        let replay = super::super::replay::decide(&snap, &request(Command::Replay));
        let Decision::Refuse(Refusal::RecoveryRefused { why }) = replay else {
            panic!("replay on a cursor relocation record must refuse, got {replay:?}");
        };
        assert!(why.contains("rerun the same command"), "{why}");
        assert!(!why.contains("release"), "{why}");
        assert!(!why.contains("abandon"), "{why}");
    }

    #[test]
    fn relocation_with_table_preimages_still_allows_table_replay() {
        let snap = snapshot(Some(cursor_relocation_bytes(true)), Occupancy::Idle);
        let replay = super::super::replay::decide(&snap, &request(Command::Replay));
        assert!(
            matches!(replay, Decision::Execute { .. }),
            "a record with table preimages must keep table replay admission: {replay:?}"
        );
    }

    #[test]
    fn existing_empty_record_never_enters_undo_execution() {
        let empty = decide(
            &snapshot(Some(Vec::new()), Occupancy::Idle),
            &request(Command::Undo),
        );
        assert!(
            matches!(empty, Decision::Refuse(_)),
            "空记录不能回放出目标字节或进入执行：{empty:?}"
        );
        let missing = decide(&snapshot(None, Occupancy::Idle), &request(Command::Undo));
        let reason_of = |d: &Decision| match d {
            Decision::Refuse(r) => Some(r.describe()),
            Decision::Report { .. } | Decision::Execute { .. } | Decision::Unchanged { .. } => None,
        };
        assert!(
            reason_of(&empty).is_some() && reason_of(&empty) != reason_of(&missing),
            "现存空文件与确认无记录文件不得落入同一无记录提示分支"
        );
    }
}
