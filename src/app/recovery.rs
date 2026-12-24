//! 恢复记录的共享判据与阶段意图标签。
//!
//! 判定层在生成 `release` 计划与受限的内容阶段续跑时使用它，执行层在持锁重读
//! 记录后也必须重跑同一准入判据。这里只做纯记录分类，不接触目标、文件系统或
//! 平台；两层因此不会各持一份记录规则或意图标签。

use diskedit_core::record::{
    Disposition, Frame, FrameKind, ManualReason, RecoveryClass, recovery_class,
};

/// 离线文件系统改写写入意图帧的固定标签。
pub(crate) const FS_INTENT: &[u8] = b"filesystem";
/// LVM PV 元数据改写写入意图帧的固定标签。
pub(crate) const LVM_INTENT: &[u8] = b"lvm-pv";
/// 在线文件系统意图的固定前缀；完整意图还绑定目标、尺寸与挂载路径。
pub(crate) const ONLINE_FS_INTENT_PREFIX: &str = "online-filesystem-resize\n";

/// 阶段请求摘要附件的域名前缀。
///
/// 附件直接编码在 intent 字节里，不改变记录帧布局。不带绑定附件的意图只有裸标签
/// 或在线文本，解析不到固定的后缀结构，因此不能跨阶段自动续跑。
const STAGE_BINDING_PREFIX: &[u8] = b"stage-request-digest-v1:";
/// 摘要字节数。
const STAGE_DIGEST_BYTES: usize = 32;
/// LVM 步骤的 `old_bytes` 观察值；其他阶段为 0，不参与其步骤重建。
const STAGE_OLD_BYTES: usize = 8;
/// 附件载荷：阶段摘要 + 原完整计划摘要 + old_bytes + 4 字节大端载荷长度。
const STAGE_PAYLOAD_BYTES: usize = STAGE_DIGEST_BYTES * 2 + STAGE_OLD_BYTES;
const STAGE_SUFFIX_BYTES: usize = STAGE_PAYLOAD_BYTES + 4;

/// 意图帧里的阶段授权附件。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct StageBinding {
    /// 原始内容步骤的完整请求摘要（含 old_bytes、regions 与全部参数）。
    pub digest: [u8; 32],
    /// 建立该意图时所属完整计划的请求摘要，必须与记录体一致。
    pub original: [u8; 32],
    /// LVM 原始步骤的旧 PV/分区字节数；其他步骤为 0。
    pub old_bytes: u64,
}

/// 给不可逆阶段标签追加当前步骤子序列的请求摘要。
///
/// `base` 是不含阶段附件的原始意图；在线方向判断和剩余阶段匹配读取它，后缀只
/// 新增授权事实。长度前缀让在线意图这类变长文本也能无歧义地拆出附件。
#[doc(hidden)]
pub fn bind_stage_intent(base: &[u8], stage_digest: [u8; 32]) -> Vec<u8> {
    bind_stage_intent_parts(base, stage_digest, stage_digest, 0)
}

/// 同上，并保存原完整计划摘要与 LVM 旧字节观察值。
#[doc(hidden)]
pub fn bind_stage_intent_parts(
    base: &[u8],
    stage_digest: [u8; 32],
    original_digest: [u8; 32],
    old_bytes: u64,
) -> Vec<u8> {
    let mut out = Vec::with_capacity(base.len() + STAGE_BINDING_PREFIX.len() + STAGE_SUFFIX_BYTES);
    out.extend_from_slice(base);
    out.extend_from_slice(STAGE_BINDING_PREFIX);
    out.extend_from_slice(&stage_digest);
    out.extend_from_slice(&original_digest);
    out.extend_from_slice(&old_bytes.to_be_bytes());
    out.extend_from_slice(&(STAGE_PAYLOAD_BYTES as u32).to_be_bytes());
    out
}

/// 拆出阶段意图的基础标签与附件。
///
/// 只接受长度、前缀和长度字段都严格自洽的后缀；不带附件的基础标签返回 `None`，
/// 调用方按“记录缺少阶段绑定”拒绝自动续跑，而不是把前缀匹配当成授权。
pub(crate) fn split_stage_intent(intent: &[u8]) -> Option<(&[u8], StageBinding)> {
    let suffix_at = intent.len().checked_sub(STAGE_SUFFIX_BYTES)?;
    let prefix_at = suffix_at.checked_sub(STAGE_BINDING_PREFIX.len())?;
    if &intent[prefix_at..suffix_at] != STAGE_BINDING_PREFIX {
        return None;
    }
    let digest_at = suffix_at;
    let original_at = digest_at + STAGE_DIGEST_BYTES;
    let old_at = original_at + STAGE_DIGEST_BYTES;
    let len_at = old_at + STAGE_OLD_BYTES;
    let declared = u32::from_be_bytes(intent[len_at..].try_into().ok()?);
    if declared != STAGE_PAYLOAD_BYTES as u32 {
        return None;
    }
    let mut digest = [0u8; STAGE_DIGEST_BYTES];
    digest.copy_from_slice(&intent[digest_at..original_at]);
    let mut original = [0u8; STAGE_DIGEST_BYTES];
    original.copy_from_slice(&intent[original_at..old_at]);
    let old_bytes = u64::from_be_bytes(intent[old_at..len_at].try_into().ok()?);
    Some((
        &intent[..prefix_at],
        StageBinding {
            digest,
            original,
            old_bytes,
        },
    ))
}

/// 记录中的阶段摘要；附件缺失或结构不合法时返回 `None`。
pub(crate) fn recorded_stage_digest(intent: Option<&[u8]>) -> Option<[u8; 32]> {
    split_stage_intent(intent?).map(|(_, binding)| binding.digest)
}

/// 记录中保存的 LVM 旧字节观察值；附件缺失时返回 `None`。
pub(crate) fn recorded_stage_old_bytes(intent: Option<&[u8]>) -> Option<u64> {
    split_stage_intent(intent?).map(|(_, binding)| binding.old_bytes)
}

/// 记录中保存的原完整计划摘要；附件缺失时返回 `None`。
pub(crate) fn recorded_stage_original(intent: Option<&[u8]>) -> Option<[u8; 32]> {
    split_stage_intent(intent?).map(|(_, binding)| binding.original)
}

/// 跨阶段 `resize` 意图绑定的帧前缀。
const RESIZE_STAGE_BINDING_PREFIX: &[u8] = b"resize-stage-binding-v1:";

/// 首次判定时持久化的 `resize` 阶段意图绑定。
///
/// 记录表提交后仍保留它，直到内容阶段完成并核验：同一 `argv` 重跑必须继续朝这里
/// 绑定的绝对目标收尾，不能按已经变大的当前分区尺寸重新解释相对尺寸。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ResizeStageBinding {
    /// 原始请求原意的规范摘要（相对/绝对尺寸、旗标与所选分区）。
    pub request: [u8; 32],
    /// 首次完整计划的请求摘要；必须与记录体 `plan_digest` 一致。
    pub operation: [u8; 32],
    pub partition: u32,
    pub sector_size: u64,
    pub start_lba: u64,
    pub old_end_lba: u64,
    pub old_bytes: u64,
    pub target_end_lba: u64,
    pub target_bytes: u64,
    pub grow: bool,
}

/// 绑定载荷的固定字节数：两个摘要、分区号、六个 u64、方向位。
const RESIZE_BINDING_BYTES: usize = 32 * 2 + 4 + 8 * 6 + 1;

/// 编码阶段意图绑定；字段自洽性在编码前就地核对。
pub(crate) fn encode_resize_stage_binding(binding: &ResizeStageBinding) -> Option<Vec<u8>> {
    let ResizeStageBinding {
        request,
        operation,
        partition,
        sector_size,
        start_lba,
        old_end_lba,
        old_bytes,
        target_end_lba,
        target_bytes,
        grow,
    } = *binding;
    if sector_size == 0 || old_end_lba < start_lba || target_end_lba < start_lba {
        return None;
    }
    let old_sectors = old_end_lba.checked_sub(start_lba)?.checked_add(1)?;
    if old_sectors.checked_mul(sector_size)? != old_bytes {
        return None;
    }
    let target_sectors = target_end_lba.checked_sub(start_lba)?.checked_add(1)?;
    if target_sectors.checked_mul(sector_size)? != target_bytes {
        return None;
    }
    if grow != (target_end_lba > old_end_lba) || target_end_lba == old_end_lba {
        return None;
    }
    let mut out = Vec::with_capacity(RESIZE_STAGE_BINDING_PREFIX.len() + RESIZE_BINDING_BYTES);
    out.extend_from_slice(RESIZE_STAGE_BINDING_PREFIX);
    out.extend_from_slice(&request);
    out.extend_from_slice(&operation);
    out.extend_from_slice(&partition.to_be_bytes());
    out.extend_from_slice(&sector_size.to_be_bytes());
    out.extend_from_slice(&start_lba.to_be_bytes());
    out.extend_from_slice(&old_end_lba.to_be_bytes());
    out.extend_from_slice(&old_bytes.to_be_bytes());
    out.extend_from_slice(&target_end_lba.to_be_bytes());
    out.extend_from_slice(&target_bytes.to_be_bytes());
    out.push(u8::from(grow));
    Some(out)
}

fn decode_resize_stage_binding(payload: &[u8]) -> Option<ResizeStageBinding> {
    let body = payload.strip_prefix(RESIZE_STAGE_BINDING_PREFIX)?;
    if body.len() != RESIZE_BINDING_BYTES {
        return None;
    }
    let mut at = 0usize;
    let take = |at: &mut usize, len: usize| -> Option<&[u8]> {
        let end = at.checked_add(len)?;
        let slice = body.get(*at..end)?;
        *at = end;
        Some(slice)
    };
    let request: [u8; 32] = take(&mut at, 32)?.try_into().ok()?;
    let operation: [u8; 32] = take(&mut at, 32)?.try_into().ok()?;
    let partition = u32::from_be_bytes(take(&mut at, 4)?.try_into().ok()?);
    let u64_field =
        |at: &mut usize| -> Option<u64> { Some(u64::from_be_bytes(take(at, 8)?.try_into().ok()?)) };
    let sector_size = u64_field(&mut at)?;
    let start_lba = u64_field(&mut at)?;
    let old_end_lba = u64_field(&mut at)?;
    let old_bytes = u64_field(&mut at)?;
    let target_end_lba = u64_field(&mut at)?;
    let target_bytes = u64_field(&mut at)?;
    let grow = match take(&mut at, 1)? {
        [0] => false,
        [1] => true,
        _ => return None,
    };
    if sector_size == 0 || old_end_lba < start_lba || target_end_lba < start_lba {
        return None;
    }
    let old_sectors = old_end_lba.checked_sub(start_lba)?.checked_add(1)?;
    if old_sectors.checked_mul(sector_size)? != old_bytes {
        return None;
    }
    let target_sectors = target_end_lba.checked_sub(start_lba)?.checked_add(1)?;
    if target_sectors.checked_mul(sector_size)? != target_bytes {
        return None;
    }
    if grow != (target_end_lba > old_end_lba) || target_end_lba == old_end_lba {
        return None;
    }
    Some(ResizeStageBinding {
        request,
        operation,
        partition,
        sector_size,
        start_lba,
        old_end_lba,
        old_bytes,
        target_end_lba,
        target_bytes,
        grow,
    })
}

/// 从记录字节中取出最近一条阶段意图绑定；没有绑定或结构不合法时返回 `None`。
pub(crate) fn recorded_resize_stage_binding(record: Option<&[u8]>) -> Option<ResizeStageBinding> {
    let decoded = diskedit_core::record::decode(record?).ok()?;
    decoded
        .frames
        .iter()
        .rev()
        .filter(|frame| frame.kind == FrameKind::Intent)
        .find_map(|frame| decode_resize_stage_binding(&frame.intent))
}

/// 在线文件系统意图是否是一次扩容；只读取附件之前的基础意图，完整意图由执行器生成。
pub(crate) fn is_online_fs_grow_intent(intent: &[u8]) -> bool {
    let base = split_stage_intent(intent).map_or(intent, |(base, _)| base);
    let Ok(text) = std::str::from_utf8(base) else {
        return false;
    };
    text.strip_prefix(ONLINE_FS_INTENT_PREFIX)
        .is_some_and(|body| {
            body.lines()
                .find_map(|line| line.strip_prefix("direction="))
                == Some("grow")
        })
}

#[cfg(test)]
mod stage_binding_tests {
    use super::*;

    #[test]
    fn stage_binding_round_trips_and_rejects_unbound_or_truncated_intent() {
        let digest = [0x5a; 32];
        let bound = bind_stage_intent(FS_INTENT, digest);
        let (base, binding) = split_stage_intent(&bound).expect("附件应可解析");
        assert_eq!(base, FS_INTENT);
        assert_eq!(binding.digest, digest);
        assert_eq!(binding.original, digest);
        assert_eq!(binding.old_bytes, 0);
        assert_eq!(split_stage_intent(FS_INTENT), None);
        assert_eq!(split_stage_intent(&bound[..bound.len() - 1]), None);
        assert!(is_online_fs_grow_intent(&bind_stage_intent(
            b"online-filesystem-resize\ndirection=grow\n",
            digest
        )));
    }
}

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
    RelocationCursor,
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
            Self::RelocationCursor => format!(
                "the record at {path} holds an unfinished move cursor and no table preimage; \
                 releasing it abandons automatic cursor resume — pass --discard-replay to give \
                 up the cursor, and after giving it up do not rerun the original move from \
                 scratch without inspecting the target first"
            ),
        }
    }
}

/// 释放准入：目标身份、布局归属、记录状态、可解码性与未完结游标 waiver。
pub(crate) fn admit_release(
    disposition: Disposition,
    discard_replay: bool,
) -> Result<(), ReleaseBlock> {
    let class = recovery_class(&disposition);
    match disposition {
        // 记录文件为空：既没有可读的标识，也没有可读的目标身份。
        Disposition::Absent => Err(ReleaseBlock::Empty),
        Disposition::Discard { .. } | Disposition::Foreign { .. } => Ok(()),
        Disposition::Restore { frames, .. } | Disposition::Resume { frames, .. } => {
            if matches!(class, RecoveryClass::RelocationResume { has_cursor: true })
                && !discard_replay
            {
                return Err(ReleaseBlock::RelocationCursor);
            }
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
            // 载荷固定部分可读、目标身份已核对；能回放的区间数无从枚举。
            ManualReason::PayloadCrc
            | ManualReason::ShortPayload { .. }
            | ManualReason::TrailingBytes { .. }
            | ManualReason::OverlappingPreimages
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
        .map(|frame| frame.regions.len())
        .sum()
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

    #[test]
    fn a_non_current_magic_record_is_foreign_and_released_without_waiver() {
        use diskedit_core::fingerprint::Fingerprint;
        use diskedit_core::record::{
            RecordBody, RecoveryExpectation, encode, length_generation, recover,
        };
        let target = Fingerprint::strong([0x42; 32]);
        let body = RecordBody {
            target,
            length_generation: length_generation(1 << 20),
            plan_digest: [0x11; 32],
        };
        let mut bytes = encode(&body, &[]).expect("记录可编码");
        bytes[..4].copy_from_slice(b"ZZZZ");
        let disposition = recover(&bytes, RecoveryExpectation::new(target, 1 << 20));
        assert!(matches!(disposition, Disposition::Foreign { magic } if magic == *b"ZZZZ"));
        assert_eq!(admit_release(disposition, false), Ok(()));
    }

    #[test]
    fn short_payload_needs_a_waiver_for_release() {
        let why = ManualReason::ShortPayload {
            declared: 100,
            actual: 80,
        };
        assert_eq!(
            admit_release(Disposition::Manual { why: why.clone() }, false),
            Err(ReleaseBlock::UnknownReplayableRanges)
        );
        assert_eq!(admit_release(Disposition::Manual { why }, true), Ok(()));
    }

    #[test]
    fn trailing_bytes_beyond_declared_length_need_a_waiver_for_release() {
        assert_eq!(
            admit_release(
                Disposition::Manual {
                    why: ManualReason::TrailingBytes {
                        declared: 100,
                        actual: 120,
                    },
                },
                false,
            ),
            Err(ReleaseBlock::UnknownReplayableRanges)
        );
        assert_eq!(
            admit_release(
                Disposition::Manual {
                    why: ManualReason::TrailingBytes {
                        declared: 100,
                        actual: 120,
                    },
                },
                true,
            ),
            Ok(())
        );
    }

    #[test]
    fn release_needs_a_waiver_to_give_up_a_recorded_relocation_cursor() {
        use diskedit_core::fingerprint::Fingerprint;
        use diskedit_core::record::{
            Frame, Preimage, RecordBody, RecoveryExpectation, RelocationSpec, encode,
            length_generation, recover,
        };
        let total = 1u64 << 20;
        let target = Fingerprint::strong([0x42; 32]);
        let body = RecordBody {
            target,
            length_generation: length_generation(total),
            plan_digest: [0x11; 32],
        };
        let intent = Frame {
            seq: 0,
            kind: FrameKind::Intent,
            completed: false,
            irreversible: false,
            intent: RelocationSpec {
                resumable: true,
                source_lba: 2048,
                sectors: 1024,
                dest_lba: 8192,
                chunk: 64 * 512,
                sector_size: 512,
                disk_len: total,
            }
            .encode(),
            regions: Vec::new(),
        };
        let mut progress = Frame {
            seq: 1,
            kind: FrameKind::Progress,
            completed: true,
            irreversible: true,
            intent: 1u64.to_le_bytes().to_vec(),
            regions: Vec::new(),
        };
        progress.intent.extend_from_slice(&[0xAB; 16]);

        let only_intent = encode(&body, std::slice::from_ref(&intent)).expect("编码应成立");
        let disposition = recover(&only_intent, RecoveryExpectation::new(target, total));
        assert_eq!(
            admit_release(disposition, false),
            Ok(()),
            "no cursor progress recorded yet: release stays waiver-free"
        );

        let bytes = encode(&body, &[intent.clone(), progress.clone()]).expect("编码应成立");
        let disposition = recover(&bytes, RecoveryExpectation::new(target, total));
        assert!(
            admit_release(disposition.clone(), false).is_err(),
            "a recorded relocation cursor must not be abandoned without --discard-replay"
        );
        assert_eq!(admit_release(disposition, true), Ok(()));

        let table = Frame {
            seq: 2,
            kind: FrameKind::Preimage,
            completed: true,
            irreversible: false,
            intent: Vec::new(),
            regions: vec![Preimage {
                offset: 512,
                len: 4,
                digest: diskedit_core::record::seal::content_digest16(&[1, 2, 3, 4]),
                data: vec![1, 2, 3, 4],
                after: vec![5, 6, 7, 8],
            }],
        };
        let table_bytes = encode(&body, &[intent, progress, table]).expect("编码应成立");
        let disposition = recover(&table_bytes, RecoveryExpectation::new(target, total));
        assert_eq!(
            admit_release(disposition, false),
            Err(ReleaseBlock::ReplayableRanges(1)),
            "table preimages keep the replayable-range waiver rule"
        );
    }
}
