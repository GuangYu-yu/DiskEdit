//! 占用结论的唯一准入判据：只有明确空闲才放行。
//!
//! 整目标占用、分区挂载、活动 swap 与分区设备占用都归到 [`UsageReading`]；写入口
//! 只消费这份结论，不再各自展开 [`Occupancy`] 的四个分支。

use crate::app::observe::{PartitionUsageFacts, Probe};
use crate::platform::{Occupancy, PartitionMount};

use super::super::Refusal;

/// 一份占用读数对"能否写入"的结论。
///
/// 三态到四类的映射只发生在 [`UsageReading::of`]；所有写入口共用它，避免某一处
/// 把读不出的 `Unknown` 折成空闲。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum UsageReading {
    /// 明确空闲，放行。
    Idle,
    /// 有占用证据。
    Occupied(String),
    /// 多设备 btrfs 成员，不能单独写。
    MultiDeviceMember(String),
    /// 读不出：不能当成空闲。
    Unknown(String),
}

impl UsageReading {
    /// 把整目标占用归到四类之一；四分支匹配只在这一点发生。
    pub(crate) fn of(occupancy: &Occupancy) -> Self {
        match occupancy {
            Occupancy::Idle => Self::Idle,
            Occupancy::Used { evidence } => Self::Occupied(evidence.clone()),
            Occupancy::MultiDeviceBtrfsMember { evidence } => {
                Self::MultiDeviceMember(evidence.clone())
            }
            Occupancy::Unknown { why } => Self::Unknown(why.clone()),
        }
    }

    /// 只有明确空闲才放行。
    pub(crate) fn admits(&self) -> bool {
        matches!(self, Self::Idle)
    }
}

/// 设备是否被某个持有者占用（挂载、swap 或 device-mapper）。
///
/// 只回答"被持有"，不回答准入：在线 PV 路径比较 `Probe` 时用它选择走哪条路径，
/// 未命中就交回 [`admit_usage`]。三态的展开因此仍只在本模块发生。
pub(crate) fn held_by_someone(occupancy: &Occupancy) -> bool {
    matches!(occupancy, Occupancy::Used { .. })
}

/// 整目标占用与分区级使用合在一起的准入。
///
/// 整目标先判；整目标空闲时再看涉及的分区。任一项不是明确空闲都拒绝。
pub(crate) fn admit_usage(
    occupancy: &Occupancy,
    partition: Option<&PartitionUsageFacts>,
) -> Option<Refusal> {
    admit_whole_occupancy("writing this target", occupancy)
        .or_else(|| partition.and_then(admit_partition_usage))
}

/// 整目标占用：`Used`、多设备 btrfs 成员与 `Unknown` 都拒绝。
pub(crate) fn admit_whole_occupancy(what: &str, occupancy: &Occupancy) -> Option<Refusal> {
    match UsageReading::of(occupancy) {
        UsageReading::Idle => None,
        UsageReading::Occupied(evidence) => Some(Refusal::Occupied { evidence }),
        UsageReading::MultiDeviceMember(evidence) => {
            Some(multi_device_member_refusal(what, &evidence))
        }
        UsageReading::Unknown(why) => Some(Refusal::OccupancyUnknown { why }),
    }
}

/// 多设备 btrfs 成员：能力边界，按内容不支持拒绝（退出码 6），不是使用拒绝。
pub(crate) fn multi_device_member_refusal(what: &str, evidence: &str) -> Refusal {
    Refusal::ContentUnsupported {
        what: what.to_owned(),
        why: format!("a multi-device btrfs member cannot be written alone: {evidence}"),
    }
}

/// 分区级使用：`Device` 核挂载、swap、holders 三项，`ImageContent` 只核内容占用。
pub(crate) fn admit_partition_usage(usage: &PartitionUsageFacts) -> Option<Refusal> {
    match usage {
        PartitionUsageFacts::Device {
            number,
            mount,
            swap_active,
            occupancy,
        } => admit_partition_mount(*number, mount, false)
            .or_else(|| admit_partition_swap(*number, swap_active))
            .or_else(|| admit_partition_occupancy(*number, occupancy)),
        PartitionUsageFacts::ImageContent {
            number, occupancy, ..
        } => admit_partition_occupancy(*number, occupancy),
    }
}

/// 分区挂载：`Unknown` 拒绝；`Elsewhere`/`Ambiguous` 拒绝；`Here` 仅在线路径允许。
pub(crate) fn admit_partition_mount(
    number: u32,
    mount: &Probe<PartitionMount>,
    allow_here: bool,
) -> Option<Refusal> {
    match mount {
        Probe::Unknown { why } => Some(Refusal::OccupancyUnknown {
            why: format!("partition #{number} mount state is unknown: {why}"),
        }),
        Probe::Known(PartitionMount::NotMounted) => None,
        Probe::Known(PartitionMount::Here { .. }) if allow_here => None,
        Probe::Known(PartitionMount::Here { mount_point }) => Some(Refusal::Occupied {
            evidence: format!(
                "partition #{number} is mounted at {}",
                mount_point.display()
            ),
        }),
        Probe::Known(PartitionMount::Elsewhere { mount_point, pid }) => Some(Refusal::TableEdit {
            why: format!(
                "partition {number} is mounted at {} in another mount namespace{} — it cannot be \
                 resized from this one; unmount it there or run inside that namespace",
                mount_point.display(),
                match pid {
                    Some(pid) => format!(" (pid {pid})"),
                    None => " (the namespace id could not be determined)".to_owned(),
                }
            ),
        }),
        Probe::Known(PartitionMount::Ambiguous) => Some(Refusal::TableEdit {
            why: "the partition has more than one mount record in this namespace — unmount the \
                  stacked layers and retry"
                .to_owned(),
        }),
    }
}

/// 分区活动 swap：`Unknown` 与活动 swap 都拒绝。
pub(crate) fn admit_partition_swap(number: u32, swap_active: &Probe<bool>) -> Option<Refusal> {
    match swap_active {
        Probe::Unknown { why } => Some(Refusal::OccupancyUnknown {
            why: format!("partition #{number} swap state is unknown: {why}"),
        }),
        Probe::Known(true) => Some(Refusal::Occupied {
            evidence: format!("partition #{number} is active swap"),
        }),
        Probe::Known(false) => None,
    }
}

/// 分区设备占用：外层 `Unknown` 与内层四类结论一并由 [`UsageReading`] 判定。
pub(crate) fn admit_partition_occupancy(
    number: u32,
    occupancy: &Probe<Occupancy>,
) -> Option<Refusal> {
    match occupancy {
        Probe::Unknown { why } => Some(Refusal::OccupancyUnknown {
            why: format!("partition #{number} usage is unknown: {why}"),
        }),
        Probe::Known(occupancy) => match UsageReading::of(occupancy) {
            UsageReading::Idle => None,
            UsageReading::Occupied(evidence) => Some(Refusal::Occupied { evidence }),
            UsageReading::MultiDeviceMember(evidence) => Some(multi_device_member_refusal(
                "writing this target",
                &evidence,
            )),
            UsageReading::Unknown(why) => Some(Refusal::OccupancyUnknown { why }),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn used() -> Occupancy {
        Occupancy::Used {
            evidence: "mounted from a loop device".to_owned(),
        }
    }

    fn member() -> Occupancy {
        Occupancy::MultiDeviceBtrfsMember {
            evidence: "member of a 2-device btrfs filesystem".to_owned(),
        }
    }

    fn unknown() -> Occupancy {
        Occupancy::Unknown {
            why: "holders unreadable".to_owned(),
        }
    }

    #[test]
    fn only_an_explicit_idle_reading_is_admitted() {
        assert_eq!(
            admit_whole_occupancy("writing this target", &Occupancy::Idle),
            None
        );
        assert!(matches!(
            admit_whole_occupancy("writing this target", &used()),
            Some(Refusal::Occupied { .. })
        ));
        assert!(matches!(
            admit_whole_occupancy("writing this target", &member()),
            Some(Refusal::ContentUnsupported { .. })
        ));
        assert!(matches!(
            admit_whole_occupancy("writing this target", &unknown()),
            Some(Refusal::OccupancyUnknown { .. })
        ));
    }

    #[test]
    fn a_partition_reading_is_judged_by_the_same_criterion() {
        let partition_is = |occupancy| admit_partition_occupancy(1, &Probe::Known(occupancy));
        assert_eq!(partition_is(Occupancy::Idle), None);
        assert!(matches!(
            partition_is(used()),
            Some(Refusal::Occupied { .. })
        ));
        assert!(matches!(
            partition_is(member()),
            Some(Refusal::ContentUnsupported { .. })
        ));
        assert!(matches!(
            partition_is(unknown()),
            Some(Refusal::OccupancyUnknown { .. })
        ));
    }
}
