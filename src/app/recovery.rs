//! 恢复记录的共享准入判据。
//!
//! 判定层在生成 `release` 计划时使用它，执行层在持锁重读记录后也必须重跑同一
//! 判据。这里只做纯记录分类，不接触目标、文件系统或平台；两层因此不会各持一份
//! “能不能放弃”的规则。

use diskedit_core::record::{Disposition, Frame, ManualReason};

/// 放弃记录被拒绝的具体类别。
///
/// 类别决定判定层映射到哪种 [`super::decide::Refusal`]；文案由 [`Self::describe`]
/// 统一生成，执行层与判定层看到的原因逐字一致。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ReleaseBlock {
    Empty,
    DifferentTarget(ManualReason),
    Damaged(ManualReason),
    ReplayableRanges(usize),
    UnknownReplayableRanges,
}

impl ReleaseBlock {
    /// 带记录路径的完整拒绝原因。
    pub(crate) fn describe(&self, path: &str) -> String {
        match self {
            Self::Empty => format!(
                "the record at {path} is empty — its layout and target cannot be read; if it is \
                 a leftover, remove that empty record file by hand after inspection"
            ),
            Self::DifferentTarget(reason) => {
                format!("the record at {path} belongs to a different target: {reason}")
            }
            Self::Damaged(reason) => format!(
                "the record at {path} cannot be read as this implementation's layout: {reason}. \
                 If the structure is damaged, remove that record file by hand after inspection"
            ),
            Self::ReplayableRanges(count) => format!(
                "the record still holds {count} replayable range(s); pass \
                 --discard-replay to give them up"
            ),
            Self::UnknownReplayableRanges => format!(
                "the record at {path} is not fully readable, so the ranges it could \
                 still replay are unknown; pass --discard-replay to give them up"
            ),
        }
    }
}

/// 释放的四道准入：目标身份、布局归属、记录状态与可解码性。
pub(crate) fn admit_release(
    disposition: Disposition,
    discard_replay: bool,
) -> Result<(), ReleaseBlock> {
    match disposition {
        // 记录文件为空：既没有可读的标识，也没有可读的目标身份。
        Disposition::Absent => Err(ReleaseBlock::Empty),
        Disposition::Discard { .. } | Disposition::Foreign { .. } => Ok(()),
        Disposition::Restore { frames, .. } | Disposition::Resume { frames, .. } => {
            let replayable = replayable_ranges(&frames);
            if replayable > 0 && !discard_replay {
                return Err(ReleaseBlock::ReplayableRanges(replayable));
            }
            Ok(())
        }
        Disposition::Manual { why } => match why {
            ManualReason::DifferentTarget => Err(ReleaseBlock::DifferentTarget(why)),
            ManualReason::HeaderCrc
            | ManualReason::ShortHeader { .. }
            | ManualReason::ShortBody { .. }
            | ManualReason::MalformedLength { .. }
            | ManualReason::PayloadTooLarge(_)
            | ManualReason::BodyCrc => Err(ReleaseBlock::Damaged(why)),
            // 0 帧记录：布局、身份与代次都已核对，但记录里没有意图帧也没有
            // 原像，放弃它不会丢任何操作证据，无需显式 waiver。undo/replay
            // 仍按同一 Manual 结论拒绝——无可回放内容，见 undo 的回滚通路。
            ManualReason::NoIntentFrame => Ok(()),
            // 载荷前缀可读、目标身份已核对；能回放的区间数无从枚举。
            ManualReason::PayloadCrc
            | ManualReason::ShortPayload { .. }
            | ManualReason::Frames(_)
            | ManualReason::GenerationMismatch => {
                if discard_replay {
                    Ok(())
                } else {
                    Err(ReleaseBlock::UnknownReplayableRanges)
                }
            }
        },
    }
}

/// 记录里携带原像的区间数；只统计放弃会真丢掉的可回放区间。
///
/// 与判定层、执行层共用 core 的同一条"可回滚原像"判据：不可逆帧的区间不参与
/// 回滚，也就不算放弃会丢掉的区间。
fn replayable_ranges(frames: &[Frame]) -> usize {
    frames
        .iter()
        .filter(|frame| frame.is_restorable_preimage())
        .flat_map(|frame| &frame.regions)
        .filter(|preimage| !preimage.data.is_empty())
        .count()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_frameless_record_needs_no_waiver_to_release() {
        // 0 帧记录不含操作证据：无 --discard-replay 也放行（基线契约）。
        let disposition = Disposition::Manual {
            why: ManualReason::NoIntentFrame,
        };
        assert_eq!(admit_release(disposition, false), Ok(()));
    }

    #[test]
    fn unreadable_frames_still_need_a_waiver_to_release() {
        // 帧前缀不自洽仍是"可回放区间未知"：不给 waiver 不放行，别的 Manual
        // 形态不得借 0 帧的通道漏过。
        let disposition = Disposition::Manual {
            why: ManualReason::Frames("frame at offset 64 has a bad CRC".to_owned()),
        };
        assert_eq!(
            admit_release(disposition.clone(), false),
            Err(ReleaseBlock::UnknownReplayableRanges)
        );
        assert_eq!(admit_release(disposition, true), Ok(()));
    }
}
