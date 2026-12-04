//! `release` 的判定：放弃回滚，只产出外部状态计划，不写目标字节。
//!
//! 闸门与 `undo` 共用。放弃之前还要过四道准入：目标身份与记录声明的
//! 身份一致、布局归属可确认、记录状态允许放弃、记录可完整解码。能确认是外来
//! 布局的记录仍可显式释放；头部或载荷前缀读不出来时归属无从证明，拒绝动它。

use diskedit_core::record::{RecoveryExpectation, RecoveryPlan};

use crate::app::observe::{Command, RecoverMode, RecoverSnapshot, Request};
use crate::app::recovery::{ReleaseBlock, admit_release};

use super::super::plan::step::{Step, StepKind};
use super::super::{Decision, Plan, Refusal};
use super::undo::{gates, record_path};

/// 判定 `release` 的一次调用。
pub fn decide(snapshot: &RecoverSnapshot, request: &Request) -> Decision {
    let Command::Release { discard_replay } = request.command() else {
        return Decision::Refuse(Refusal::RecoveryRefused {
            why: "release reached with a different command".to_owned(),
        });
    };
    let discard_replay = *discard_replay;
    let identity = match gates(snapshot, "release") {
        Ok(identity) => identity,
        Err(refusal) => return Decision::Refuse(refusal),
    };
    // 只有确认没有记录时，放弃才是成功空操作。
    let path = record_path(snapshot);
    let Some(bytes) = snapshot.record.bytes.as_deref() else {
        return match snapshot.record.unavailable.as_deref() {
            Some(_) => Decision::Refuse(Refusal::RecordUnreadable { path }),
            None => Decision::Unchanged {
                note: format!(
                    "no recovery record on {} — nothing to release",
                    snapshot.target.display
                ),
            },
        };
    };
    let plan = diskedit_core::record::recover(
        bytes,
        RecoveryExpectation::new(identity, snapshot.target.bytes),
    );
    release(plan, discard_replay, identity, &path)
}

/// 放弃回滚：只建外部状态计划，目标字节不变。
fn release(
    plan: RecoveryPlan,
    discard_replay: bool,
    identity: diskedit_core::fingerprint::Fingerprint,
    path: &str,
) -> Decision {
    match admit_release(plan, discard_replay) {
        Ok(()) => external_release(identity, RecoverMode::Release { discard_replay }),
        Err(block) => Decision::Refuse(refusal(block, path)),
    }
}

/// 共享准入类别到判定层拒绝变体的映射。
fn refusal(block: ReleaseBlock, path: &str) -> Refusal {
    let why = block.describe(path);
    match block {
        ReleaseBlock::DifferentTarget(_) => Refusal::RecordForeign { why },
        ReleaseBlock::Empty | ReleaseBlock::Damaged(_) => Refusal::RecordDamaged { why },
        ReleaseBlock::ReplayableRanges(_) | ReleaseBlock::UnknownReplayableRanges => {
            Refusal::RecoveryRefused { why }
        }
    }
}

fn external_release(
    identity: diskedit_core::fingerprint::Fingerprint,
    mode: RecoverMode,
) -> Decision {
    let step = Step::new(StepKind::RecoverRecords { mode }, Vec::new());
    let strong = match super::super::write_identity(identity) {
        Ok(strong) => strong,
        Err(refusal) => return Decision::Refuse(refusal),
    };
    match Plan::external(vec![step], strong) {
        Ok(plan) => Decision::Execute {
            plan,
            note: "released the recovery record without touching the target".to_owned(),
        },
        Err(refusal) => Decision::Refuse(refusal),
    }
}

#[cfg(test)]
mod tests {
    use diskedit_core::fingerprint::Fingerprint;
    use diskedit_core::record::{Frame, FrameKind, Preimage, RecordBody, encode};

    use super::*;
    use crate::app::decide::MIB;
    use crate::app::observe::TargetFacts;
    use crate::app::observe::records::RecordState;
    use crate::platform::{Occupancy, TargetKind};

    const TARGET: Fingerprint = Fingerprint::strong([0x42; 32]);

    fn snapshot(bytes: Option<Vec<u8>>, occupancy: Occupancy) -> RecoverSnapshot {
        RecoverSnapshot {
            target: TargetFacts {
                display: "disk.img".to_owned(),
                path: "disk.img".into(),
                bytes: MIB,
                kind: TargetKind::File,
                sector_size: 512,
                identity: Some(TARGET),
            },
            record: RecordState {
                directory: Some("state/images/x".into()),
                directory_exists: true,
                file: Some("state/images/x/record".into()),
                bytes,
                unavailable: None,
            },
            occupancy,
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
                    after: Vec::new(),
                }]
            },
        }
    }

    #[test]
    fn releasing_a_replayable_record_needs_discard() {
        let frames = [
            frame(0, FrameKind::Intent, false, false, &[]),
            frame(1, FrameKind::Preimage, true, false, &[0xAA; 4]),
        ];
        let bytes = encode(&body(MIB), &frames).unwrap();
        let refused = decide(
            &snapshot(Some(bytes.clone()), Occupancy::Idle),
            &request(Command::Release {
                discard_replay: false,
            }),
        );
        assert!(matches!(
            refused,
            Decision::Refuse(Refusal::RecoveryRefused { .. })
        ));

        let allowed = decide(
            &snapshot(Some(bytes), Occupancy::Idle),
            &request(Command::Release {
                discard_replay: true,
            }),
        );
        match allowed {
            Decision::Execute { .. } => {}
            other
            @ (Decision::Report { .. } | Decision::Unchanged { .. } | Decision::Refuse(_)) => {
                panic!("expected a release plan, got {other:?}")
            }
        }
    }

    #[test]
    fn releasing_a_record_for_another_target_is_refused() {
        // 记录自证属于别的载体：放弃也不能把它当作本目标的记录清掉。
        let other = RecordBody {
            target: Fingerprint::strong([0x99; 32]),
            length_generation: 0,
            plan_digest: [0x22; 32],
        };
        let frames = [frame(0, FrameKind::Intent, false, false, &[])];
        let bytes = encode(&other, &frames).unwrap();
        let decision = decide(
            &snapshot(Some(bytes), Occupancy::Idle),
            &request(Command::Release {
                discard_replay: true,
            }),
        );
        match decision {
            Decision::Refuse(Refusal::RecordForeign { why }) => {
                assert!(why.contains("different target"), "{why}");
            }
            other @ (Decision::Report { .. }
            | Decision::Execute { .. }
            | Decision::Unchanged { .. }
            | Decision::Refuse(_)) => {
                panic!("expected a refusal for a foreign target, got {other:?}")
            }
        }
    }
}
