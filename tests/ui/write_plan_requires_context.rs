// 写计划不能省略现场快照：第三个参数是必填的 WriteContext。
use diskedit::app::decide::Plan;
use diskedit_core::fingerprint::Fingerprint;

fn main() {
    let identity = Fingerprint::strong([0x11; 32]).try_strong().expect("强身份");
    let _plan = Plan::write(Vec::new(), identity);
}
