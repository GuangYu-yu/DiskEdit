//! 普通写命令的续跑准入：摘要与记录体目标身份必须同时相符。

use super::*;
use crate::app::observe::{PriorRecord, PriorState};

fn record(target: Fingerprint, plan_digest: [u8; 32]) -> PriorState {
    PriorState::Present(PriorRecord {
        target,
        plan_digest,
        pending: true,
        intent: None,
        table_preimage: false,
        create_intent: false,
        relocation_chunk: None,
    })
}

#[test]
fn the_same_digest_on_a_different_target_is_refused() {
    let planned = Fingerprint::strong([0x21; 32]);
    let other = Fingerprint::strong([0x22; 32]);
    let digest = [0x5a; 32];
    let refusal = admit_prior_plan(&record(other, digest), digest, Some(planned), || {
        "record".to_owned()
    })
    .expect_err("同摘要但记录绑定另一目标时不得续跑");
    assert!(matches!(refusal, Refusal::RecordConflict { .. }));
}

#[test]
fn the_same_digest_and_target_resumes() {
    let planned = Fingerprint::strong([0x21; 32]);
    let digest = [0x5a; 32];
    admit_prior_plan(&record(planned, digest), digest, Some(planned), || {
        "record".to_owned()
    })
    .expect("同目标同摘要应允许续跑");
}

#[test]
fn an_unprovable_target_cannot_adopt_a_pending_record() {
    let recorded = Fingerprint::declared("lab-disk");
    let digest = [0x5a; 32];
    let refusal = admit_prior_plan(&record(recorded, digest), digest, None, || {
        "record".to_owned()
    })
    .expect_err("当前目标身份缺失时不得接管未收尾记录");
    assert!(matches!(refusal, Refusal::RecordConflict { .. }));
}
