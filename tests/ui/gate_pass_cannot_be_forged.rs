// 闸凭据只能由 preflight::gate 铸造；字段私有，直接拼装无法通过编译。
use diskedit::app::execute::preflight::GatePass;
use diskedit_core::fingerprint::Fingerprint;

fn main() {
    let _pass = GatePass {
        identity: Fingerprint::strong([0; 32]),
        handle_rdev: None,
        handle_identity: None,
        table_stamp_baseline: None,
        table_preimage: None,
    };
}
