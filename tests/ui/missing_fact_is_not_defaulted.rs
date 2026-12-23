// 快照分区占用事实位是 `Probe<Occupancy>`，不是内层值：未知占用不能冒充已探到的占用结论。
use diskedit::app::observe::Probe;
use diskedit::platform::Occupancy;

fn main() {
    let fact: Probe<Occupancy> = Probe::unknown("holders unreadable");
    let _value: Occupancy = fact;
}
