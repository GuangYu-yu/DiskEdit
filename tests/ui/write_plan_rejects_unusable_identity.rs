// 不可用身份不足以构造写计划：类型上拿不到可写身份，编译必须失败。
use diskedit::app::decide::Plan;
use diskedit_core::fingerprint::Fingerprint;

fn main() {
    let _plan = Plan::write(Vec::new(), Fingerprint::unusable([0x11; 32]), [0; 32]);
}
