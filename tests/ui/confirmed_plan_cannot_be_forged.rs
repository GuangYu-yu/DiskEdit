// 已确认计划只能由 confirm 产出，字段私有；即使填满可构造字段，直接拼装也无法通过编译。
use diskedit::app::decide::ConfirmedPlan;
use diskedit_core::fingerprint::Fingerprint;

fn base() -> ConfirmedPlan {
    loop {}
}

fn main() {
    let _plan = ConfirmedPlan {
        steps: Vec::new(),
        request: [0; 32],
        record_original: None,
        full_request: [0; 32],
        stage_resume: None,
        identity: Fingerprint::strong([0; 32]),
        context: None,
        // ExecutionShape 对 UI crate 不可命名；其余字段由同类型 base 补齐。
        ..base()
    };
}
