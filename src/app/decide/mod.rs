//! 判定层：把请求与事实快照变成只读报告、可执行计划或一条拒绝。
//!
//! 判定只做纯计算，不读盘、不运行外部程序。计划在这里成形并被摘要绑定，
//! 执行层只接受已确认的计划值。
//!
//! 模块按归属分三组：[`command`] 负责具体命令的规划，[`plan`] 持有计划、步骤、
//! 身份与摘要值，[`admission`] 负责恢复、回放、释放与只读检查的准入。报告值
//! 单独放在 [`report_value`]，避免与 `app::report` 的渲染层同名。

pub mod admission;
pub mod command;
pub mod plan;
pub mod report_value;

pub use admission::check;
pub use admission::release;
pub use admission::replay;
pub use admission::undo;
pub use command::edit;
pub use command::filesystem;
pub use command::layout;
pub use command::mkfs;
pub use command::new;
pub use command::repair;
pub use command::resize;
pub use plan::Plan;
pub use plan::confirmed::{ConfirmedPlan, confirm};
pub use plan::identity::{DeclaredIdentity, WriteIdentity};
pub use plan::records;
pub use plan::refusal::Refusal;
pub use plan::step;
pub use plan::step::{Access, PropertyValue, Step, StepKind};
pub use report_value::Report;

use diskedit_core::fingerprint::Fingerprint;
use diskedit_core::region::{Region, RegionError};

use crate::app::observe::{PartitionUsageFacts, Probe};
use crate::platform::{Occupancy, PartitionMount};

/// 1 MiB 的字节数。
pub(crate) const MIB: u64 = 1024 * 1024;

/// 由字节起点与长度构造区间。
///
/// 判定层只消费观察层给出的表项几何；越界的表项在这里转成结构化拒绝，而不是
/// panic。这是判定层唯一的区间构造入口，所有调用点共用同一份映射。
pub(crate) fn region_of_span(start: u64, len: u64) -> Result<Region, Refusal> {
    Region::sized(start, len).map_err(|error| match error {
        RegionError::Overflow { .. } => Refusal::GeometryUnknown {
            why: "the region end overflows the byte offset".to_owned(),
        },
        RegionError::Inverted { .. } => Refusal::GeometryUnknown {
            why: "the region start exceeds its end".to_owned(),
        },
    })
}

/// 未给出 `--chunk` 时搬移/复制内容的块大小。
pub(crate) const DEFAULT_CHUNK: u64 = 4 << 20;

/// 把观测指纹收窄成可构造写计划的身份。
///
/// 设备事实指纹收窄成 [`WriteIdentity::Attested`]；观测路径已核对为"块设备且无事实
/// 身份、给了别名"的声明名包装成 [`WriteIdentity::Declared`]；不可用等级与读不出的
/// 身份在这里拒绝，类型上构造不出写计划。
pub(crate) fn write_identity(identity: Fingerprint) -> Result<WriteIdentity, Refusal> {
    if let Some(attested) = identity.try_strong() {
        return Ok(WriteIdentity::Attested(attested));
    }
    if let Some(declared) = DeclaredIdentity::from_declared(identity) {
        return Ok(WriteIdentity::Declared(declared));
    }
    Err(Refusal::IdentityUnprovable {
        why: "target identity is insufficient for the plan".to_owned(),
    })
}

/// 计划期读到的一次占用现场。
///
/// `scope` 说明占用结论是按哪个对象探测的；`occupancy` 是当时的结论，其中
/// [`Occupancy::Unknown`] 表示读不出，不是空闲。涉及单个分区时另记该分区的使用
/// 事实（设备形态带挂载与 swap，镜像形态只带内容），未涉及单个分区时为 `None`。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OccupancySnapshot {
    pub scope: OccupancyScope,
    pub occupancy: Occupancy,
    pub partition: Option<PartitionUsageFacts>,
}

/// 计划期占用结论的探测对象。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OccupancyScope {
    /// 目标本身（整盘或镜像）。
    Target,
    /// 目标本身，按 LVM 收尾的占用判定：DM 栈持有的 loop 不算占用。
    TargetLvm,
    /// 目标本身优先；其结论为空闲时取该分区的设备节点（PV 的分区级持有者）。
    TargetThenPartition { number: u32 },
}

/// 占用三态的统一准入：只有确定空闲放行。
///
/// 整目标 `Used` 与 `Unknown`、分区挂载/swap/holders 的 `Used` 与 `Unknown` 都拒绝；
/// 只有 `Idle`/`Known(NotMounted|false|Idle)` 才继续。所有写入口都走这里，不各写一份。
pub(crate) fn admit_usage(
    occupancy: &Occupancy,
    partition: Option<&PartitionUsageFacts>,
) -> Option<Refusal> {
    admit_whole_occupancy(occupancy).or_else(|| partition.and_then(admit_partition_usage))
}

/// 整目标占用：`Used`、多设备 btrfs 成员与 `Unknown` 都拒绝。
pub(crate) fn admit_whole_occupancy(occupancy: &Occupancy) -> Option<Refusal> {
    match occupancy {
        Occupancy::Idle => None,
        Occupancy::Used { evidence } => Some(Refusal::Occupied {
            evidence: evidence.clone(),
        }),
        Occupancy::MultiDeviceBtrfsMember { evidence } => {
            Some(multi_device_member_refusal("writing this target", evidence))
        }
        Occupancy::Unknown { why } => Some(Refusal::OccupancyUnknown { why: why.clone() }),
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

/// 分区设备占用：`Unknown`、`Used`、以及内层 `Unknown` 都拒绝。
pub(crate) fn admit_partition_occupancy(
    number: u32,
    occupancy: &Probe<Occupancy>,
) -> Option<Refusal> {
    match occupancy {
        Probe::Unknown { why } => Some(Refusal::OccupancyUnknown {
            why: format!("partition #{number} usage is unknown: {why}"),
        }),
        Probe::Known(Occupancy::Idle) => None,
        Probe::Known(Occupancy::Used { evidence }) => Some(Refusal::Occupied {
            evidence: evidence.clone(),
        }),
        Probe::Known(Occupancy::MultiDeviceBtrfsMember { evidence }) => {
            Some(multi_device_member_refusal("writing this target", evidence))
        }
        Probe::Known(Occupancy::Unknown { why }) => {
            Some(Refusal::OccupancyUnknown { why: why.clone() })
        }
    }
}

/// 一次判定的结果。
#[derive(Clone, Debug)]
pub enum Decision {
    /// 只读命令的报告与审计计划。
    Report { plan: Plan, report: Report },
    /// 会改变目标或外部状态的计划，执行前需确认。
    Execute {
        plan: Plan,
        /// 成功后的唯一一句人读摘要。
        note: String,
    },
    /// 请求已经是目标状态，无需写入。
    Unchanged { note: String },
    /// 拒绝，并带上固定成因。
    Refuse(Refusal),
}
