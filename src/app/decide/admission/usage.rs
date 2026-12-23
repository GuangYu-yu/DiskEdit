//! 占用结论的唯一准入判据：只有明确空闲才放行。
//!
//! 整目标占用、分区挂载、活动 swap 与分区设备占用都归到 [`UsageReading`]；
//! 判据产出 [`UsageBlock`]，判定层把它翻成 [`Refusal`]。执行层的写前重验
//! （`preflight::verify_occupancy`）经 [`UsageReading::of`] 用同一分类函数复核
//! 现场占用，不产生新的准入规则。

use std::path::PathBuf;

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
            Occupancy::Used { evidence }
            | Occupancy::Mounted { evidence }
            | Occupancy::UsedByDeviceMapper { evidence } => Self::Occupied(evidence.clone()),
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

/// 占用准入拒绝的类别。
///
/// 判定层与执行层各自把它翻成自己的错误类型；类别本身不携带任何一层的错误码。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum UsageBlock {
    /// 有占用证据。
    Occupied(String),
    /// 多设备 btrfs 成员：内容边界，不是临时占用。
    MultiDeviceMember { what: String, evidence: String },
    /// 读不出。
    Unknown(String),
    /// 分区挂在别的命名空间，本命名空间无法先卸载。
    MountElsewhere {
        number: u32,
        mount_point: PathBuf,
        pid: Option<u32>,
    },
    /// 同一分区有多条挂载记录，无法确定要卸哪一层。
    MountAmbiguous,
}

impl UsageBlock {
    /// 判定层的拒绝变体；文案与类别一一对应。
    pub(crate) fn into_refusal(self) -> Refusal {
        match self {
            Self::Occupied(evidence) => Refusal::Occupied { evidence },
            Self::MultiDeviceMember { what, evidence } => Refusal::ContentUnsupported {
                what,
                why: format!("a multi-device btrfs member cannot be written alone: {evidence}"),
            },
            Self::Unknown(why) => Refusal::OccupancyUnknown { why },
            Self::MountElsewhere {
                number,
                mount_point,
                pid,
            } => Refusal::TableEdit {
                why: format!(
                    "partition {number} is mounted at {} in another mount namespace{} — it cannot be \
                     resized from this one; unmount it there or run inside that namespace",
                    mount_point.display(),
                    match pid {
                        Some(pid) => format!(" (pid {pid})"),
                        None => " (the namespace id could not be determined)".to_owned(),
                    }
                ),
            },
            Self::MountAmbiguous => Refusal::TableEdit {
                why:
                    "the partition has more than one mount record in this namespace — unmount the \
                      stacked layers and retry"
                        .to_owned(),
            },
        }
    }
}

/// 设备是否被明确且仅由 device-mapper 持有。
///
/// 只回答"可走在线 PV 的 DM 例外"，不回答准入：mount、swap、md、其他 holder、
/// 普通 `Used` 与 `Unknown` 都返回 `false`，交回 [`admit_usage`] 按原规则拒绝。
/// 三态的展开因此仍只在本模块发生，且不解析英文 evidence。
pub(crate) fn held_by_device_mapper(occupancy: &Occupancy) -> bool {
    matches!(occupancy, Occupancy::UsedByDeviceMapper { .. })
}

/// `records show` 的现场占用结论：整目标占用与每个分区的使用事实用同一准入判据合成。
///
/// 任一来源为 `Unknown` 时优先给出 `Unknown`；无未知但有任一占用时给出该占用
/// （多设备 btrfs 成员保留专属变体）；只有整目标与全部已枚举分区都明确空闲才是
/// `Idle`，绝不把“分区 1 挂载”或“占用未知”报成 `Idle`。
pub(crate) fn site_occupancy(
    whole: &Occupancy,
    partitions: &Probe<Vec<PartitionUsageFacts>>,
) -> Occupancy {
    let mut found: Option<UsageBlock> = admit_whole_occupancy("the target", whole);
    match partitions {
        Probe::Unknown { why } => {
            if !matches!(found, Some(UsageBlock::Unknown(_))) {
                found = Some(UsageBlock::Unknown(format!(
                    "the target's partition usage is incomplete: {why}"
                )));
            }
        }
        Probe::Known(facts) => {
            for usage in facts {
                let Some(block) = admit_partition_usage(usage) else {
                    continue;
                };
                if matches!(block, UsageBlock::Unknown(_)) {
                    found = Some(block);
                    break;
                }
                if found.is_none() {
                    found = Some(block);
                }
            }
        }
    }
    match found {
        None => Occupancy::Idle,
        Some(block) => usage_block_occupancy(block),
    }
}

fn usage_block_occupancy(block: UsageBlock) -> Occupancy {
    match block {
        UsageBlock::Occupied(evidence) => Occupancy::Used { evidence },
        UsageBlock::MultiDeviceMember { evidence, .. } => {
            Occupancy::MultiDeviceBtrfsMember { evidence }
        }
        UsageBlock::Unknown(why) => Occupancy::Unknown { why },
        UsageBlock::MountElsewhere {
            number,
            mount_point,
            ..
        } => Occupancy::Used {
            evidence: format!(
                "partition #{number} is mounted at {} in another mount namespace",
                mount_point.display()
            ),
        },
        UsageBlock::MountAmbiguous => Occupancy::Used {
            evidence: "the partition has more than one mount record in this namespace".to_owned(),
        },
    }
}

/// 整目标占用与分区级使用合在一起的准入。
///
/// 整目标先判；整目标空闲时再看涉及的分区。任一项不是明确空闲都拒绝。
pub(crate) fn admit_usage(
    occupancy: &Occupancy,
    partition: Option<&PartitionUsageFacts>,
) -> Option<UsageBlock> {
    admit_whole_occupancy("writing this target", occupancy)
        .or_else(|| partition.and_then(admit_partition_usage))
}

/// 整目标占用：`Used`、多设备 btrfs 成员与 `Unknown` 都拒绝。
pub(crate) fn admit_whole_occupancy(what: &str, occupancy: &Occupancy) -> Option<UsageBlock> {
    match UsageReading::of(occupancy) {
        UsageReading::Idle => None,
        UsageReading::Occupied(evidence) => Some(UsageBlock::Occupied(evidence)),
        UsageReading::MultiDeviceMember(evidence) => Some(UsageBlock::MultiDeviceMember {
            what: what.to_owned(),
            evidence,
        }),
        UsageReading::Unknown(why) => Some(UsageBlock::Unknown(why)),
    }
}

/// 一组分区使用事实的统一准入：枚举不完整时整体拒绝；完整时逐项复用同一判据。
///
/// 成功时返回已通过准入的切片，调用方只能从这个 `Known` 分支构造执行期占用快照，
/// 不能另行把 `Unknown` 转成空列表。
pub(crate) fn admit_partition_usage_set(
    usage: &Probe<Vec<PartitionUsageFacts>>,
) -> Result<&[PartitionUsageFacts], UsageBlock> {
    admit_table_partition_usage_set(usage, None)
}

/// 整表写准入：`except` 只用于在线 resize 的选中分区，该号由在线专项判据处理；
/// 其余号码仍逐项复用普通占用规则。集合本身 Unknown 时不返回空切片。
pub(crate) fn admit_table_partition_usage_set(
    usage: &Probe<Vec<PartitionUsageFacts>>,
    except: Option<u32>,
) -> Result<&[PartitionUsageFacts], UsageBlock> {
    let partitions = match usage {
        Probe::Known(partitions) => partitions,
        Probe::Unknown { why } => {
            return Err(UsageBlock::Unknown(format!(
                "the target's partition usage is incomplete: {why}"
            )));
        }
    };
    for partition in partitions {
        if except == Some(partition.number()) {
            continue;
        }
        if let Some(block) = admit_partition_usage(partition) {
            return Err(block);
        }
    }
    Ok(partitions)
}

/// 分区级使用：节点存在时核挂载、swap 与设备占用；节点缺失时挂载、swap 与
/// 按内核拓扑探测的占用都必须明确空闲；镜像只核内容占用。
pub(crate) fn admit_partition_usage(usage: &PartitionUsageFacts) -> Option<UsageBlock> {
    match usage {
        PartitionUsageFacts::Device {
            number,
            mount,
            swap_active,
            occupancy,
        }
        | PartitionUsageFacts::DeviceNodeAbsent {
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
) -> Option<UsageBlock> {
    match mount {
        Probe::Unknown { why } => Some(UsageBlock::Unknown(format!(
            "partition #{number} mount state is unknown: {why}"
        ))),
        Probe::Known(PartitionMount::NotMounted) => None,
        Probe::Known(PartitionMount::Here { .. }) if allow_here => None,
        Probe::Known(PartitionMount::Here { mount_point }) => Some(UsageBlock::Occupied(format!(
            "partition #{number} is mounted at {}",
            mount_point.display()
        ))),
        Probe::Known(PartitionMount::Elsewhere { mount_point, pid }) => {
            Some(UsageBlock::MountElsewhere {
                number,
                mount_point: mount_point.clone(),
                pid: *pid,
            })
        }
        Probe::Known(PartitionMount::Ambiguous) => Some(UsageBlock::MountAmbiguous),
    }
}

/// 分区活动 swap：`Unknown` 与活动 swap 都拒绝。
pub(crate) fn admit_partition_swap(number: u32, swap_active: &Probe<bool>) -> Option<UsageBlock> {
    match swap_active {
        Probe::Unknown { why } => Some(UsageBlock::Unknown(format!(
            "partition #{number} swap state is unknown: {why}"
        ))),
        Probe::Known(true) => Some(UsageBlock::Occupied(format!(
            "partition #{number} is active swap"
        ))),
        Probe::Known(false) => None,
    }
}

/// 在线 resize 选中分区的设备占用：只允许明确空闲或仅由挂载占用（其挂载点由在线
/// 路径另行核对），其它 holder、多设备成员与未知都交回普通判据拒绝。
pub(crate) fn admit_online_partition_occupancy(
    number: u32,
    occupancy: &Probe<Occupancy>,
    allow_device_mapper: bool,
) -> Option<UsageBlock> {
    match occupancy {
        Probe::Known(Occupancy::Idle | Occupancy::Mounted { .. }) => None,
        Probe::Known(Occupancy::UsedByDeviceMapper { .. }) if allow_device_mapper => None,
        Probe::Unknown { .. } | Probe::Known(_) => admit_partition_occupancy(number, occupancy),
    }
}

/// 分区设备占用：外层 `Unknown` 与内层四类结论一并由 [`UsageReading`] 判定。
pub(crate) fn admit_partition_occupancy(
    number: u32,
    occupancy: &Probe<Occupancy>,
) -> Option<UsageBlock> {
    match occupancy {
        Probe::Unknown { why } => Some(UsageBlock::Unknown(format!(
            "partition #{number} usage is unknown: {why}"
        ))),
        Probe::Known(occupancy) => match UsageReading::of(occupancy) {
            UsageReading::Idle => None,
            UsageReading::Occupied(evidence) => Some(UsageBlock::Occupied(evidence)),
            UsageReading::MultiDeviceMember(evidence) => Some(UsageBlock::MultiDeviceMember {
                what: "writing this target".to_owned(),
                evidence,
            }),
            UsageReading::Unknown(why) => Some(UsageBlock::Unknown(why)),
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
            Some(UsageBlock::Occupied(_))
        ));
        assert!(matches!(
            admit_whole_occupancy("writing this target", &member()),
            Some(UsageBlock::MultiDeviceMember { .. })
        ));
        assert!(matches!(
            admit_whole_occupancy("writing this target", &unknown()),
            Some(UsageBlock::Unknown(_))
        ));
    }

    #[test]
    fn a_partition_reading_is_judged_by_the_same_criterion() {
        let partition_is = |occupancy| admit_partition_occupancy(1, &Probe::Known(occupancy));
        assert_eq!(partition_is(Occupancy::Idle), None);
        assert!(matches!(
            partition_is(used()),
            Some(UsageBlock::Occupied(_))
        ));
        assert!(matches!(
            partition_is(member()),
            Some(UsageBlock::MultiDeviceMember { .. })
        ));
        assert!(matches!(
            partition_is(unknown()),
            Some(UsageBlock::Unknown(_))
        ));
    }

    fn absent_node(mount: Probe<PartitionMount>, swap_active: Probe<bool>) -> PartitionUsageFacts {
        PartitionUsageFacts::DeviceNodeAbsent {
            number: 1,
            mount,
            swap_active,
            occupancy: Probe::Known(Occupancy::Idle),
        }
    }

    #[test]
    fn an_absent_device_node_still_requires_known_idle_mount_and_swap() {
        assert_eq!(
            admit_partition_usage(&absent_node(
                Probe::Known(PartitionMount::NotMounted),
                Probe::Known(false),
            )),
            None
        );
        let unknown_mount = absent_node(
            Probe::unknown("mount namespace unreadable"),
            Probe::Known(false),
        );
        assert!(matches!(
            admit_partition_usage(&unknown_mount),
            Some(UsageBlock::Unknown(_))
        ));
        let unknown_swap = absent_node(
            Probe::Known(PartitionMount::NotMounted),
            Probe::unknown("swap table unreadable"),
        );
        assert!(matches!(
            admit_partition_usage(&unknown_swap),
            Some(UsageBlock::Unknown(_))
        ));
        let mounted = absent_node(
            Probe::Known(PartitionMount::Here {
                mount_point: PathBuf::from("/mnt"),
            }),
            Probe::Known(false),
        );
        assert!(matches!(
            admit_partition_usage(&mounted),
            Some(UsageBlock::Occupied(_))
        ));
        let swap = absent_node(Probe::Known(PartitionMount::NotMounted), Probe::Known(true));
        assert!(matches!(
            admit_partition_usage(&swap),
            Some(UsageBlock::Occupied(_))
        ));
        let mut held = absent_node(
            Probe::Known(PartitionMount::NotMounted),
            Probe::Known(false),
        );
        if let PartitionUsageFacts::DeviceNodeAbsent { occupancy, .. } = &mut held {
            *occupancy = Probe::Known(Occupancy::Used {
                evidence: "held by dm-0".to_owned(),
            });
        }
        assert!(matches!(
            admit_partition_usage(&held),
            Some(UsageBlock::Occupied(_))
        ));
        let mut unknown = absent_node(
            Probe::Known(PartitionMount::NotMounted),
            Probe::Known(false),
        );
        if let PartitionUsageFacts::DeviceNodeAbsent { occupancy, .. } = &mut unknown {
            *occupancy = Probe::unknown("holders unreadable");
        }
        assert!(matches!(
            admit_partition_usage(&unknown),
            Some(UsageBlock::Unknown(_))
        ));
    }

    #[test]
    fn site_occupancy_never_reports_idle_for_used_or_unknown_partitions() {
        assert_eq!(
            site_occupancy(&Occupancy::Idle, &Probe::Known(Vec::new())),
            Occupancy::Idle
        );
        let mounted = PartitionUsageFacts::Device {
            number: 1,
            mount: Probe::Known(PartitionMount::Here {
                mount_point: PathBuf::from("/mnt/data"),
            }),
            swap_active: Probe::Known(false),
            occupancy: Probe::Known(Occupancy::Idle),
        };
        let used = site_occupancy(&Occupancy::Idle, &Probe::Known(vec![mounted]));
        assert!(
            matches!(used, Occupancy::Used { ref evidence } if evidence.contains("mounted")),
            "分区挂载必须合成 Used：{used:?}"
        );

        let unknown_partition = PartitionUsageFacts::Device {
            number: 2,
            mount: Probe::unknown("mountinfo unreadable"),
            swap_active: Probe::Known(false),
            occupancy: Probe::Known(Occupancy::Idle),
        };
        let unknown = site_occupancy(&Occupancy::Idle, &Probe::Known(vec![unknown_partition]));
        assert!(
            matches!(unknown, Occupancy::Unknown { .. }),
            "分区事实 Unknown 必须合成 Unknown：{unknown:?}"
        );
        let unknown_set = site_occupancy(
            &Occupancy::Idle,
            &Probe::unknown("kernel partitions unenumerable"),
        );
        assert!(matches!(unknown_set, Occupancy::Unknown { .. }));
    }

    #[test]
    fn a_usage_block_carries_the_refusal_category() {
        assert!(matches!(
            UsageBlock::Occupied("mounted".to_owned()).into_refusal(),
            Refusal::Occupied { .. }
        ));
        assert!(matches!(
            UsageBlock::MultiDeviceMember {
                what: "writing this target".to_owned(),
                evidence: "member".to_owned(),
            }
            .into_refusal(),
            Refusal::ContentUnsupported { .. }
        ));
        assert!(matches!(
            UsageBlock::Unknown("holders unreadable".to_owned()).into_refusal(),
            Refusal::OccupancyUnknown { .. }
        ));
        assert!(matches!(
            UsageBlock::MountElsewhere {
                number: 1,
                mount_point: PathBuf::from("/mnt"),
                pid: Some(7),
            }
            .into_refusal(),
            Refusal::TableEdit { .. }
        ));
        assert!(matches!(
            UsageBlock::MountAmbiguous.into_refusal(),
            Refusal::TableEdit { .. }
        ));
    }
}
