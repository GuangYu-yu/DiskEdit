// 已确认计划只能由 confirm 产出，字段私有；即使填满全部字段，直接拼装也无法通过编译。
use diskedit::app::decide::ConfirmedPlan;
use diskedit_core::evidence::{Generation, Source};
use diskedit_core::fingerprint::Fingerprint;

fn main() {
    let _plan = ConfirmedPlan {
        steps: Vec::new(),
        digest: [0; 32],
        request_digest: [0; 32],
        identity: Fingerprint::strong([0; 32]),
        identity_source: Source::new("ui"),
        identity_generation: Generation::FIRST,
        occupancy: None,
        stamp: None,
        geometry: Vec::new(),
    };
}
