// 终态结果不提供可外部调用的便捷构造器，只能由执行尝试产出。
use diskedit::app::execute::Outcome;

fn main() {
    let _a = Outcome::completed();
    let _b = Outcome::unwritten(diskedit::app::execute::FailureKind::Refused, "no");
    let _c = Outcome::needs_recovery("no");
    let _d = Outcome::recovery_absent("gone");
}
