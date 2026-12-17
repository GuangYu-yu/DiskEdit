//! swap 区域的签名识别与重建参数。

use crate::app::execute::ExecError;

use std::path::Path;

use diskedit_core::fs::{ContentKind, SWAP_REBUILD_STEP, label_problem, path_operand};

use super::resize::run_checked;
use crate::app::decide::{ConfirmedPlan, StepKind};
use crate::platform::{Platform, TargetIo};

/// 换区重建之前从旧首部读出的身份。
///
/// swap 内容可弃，但 UUID 与卷标可能被 fstab/resume 引用：重建必须保住它们，
/// 读不出来时在动表之前停止，而不是悄悄换成随机值。
#[derive(Debug, PartialEq, Eq)]
pub(super) struct SwapIdentity {
    pub(super) uuid: Option<String>,
    pub(super) label: Option<String>,
}

/// 写表之前复核旧 swap 首部可读，避免"表已改、重建身份丢了"。
pub(crate) fn preflight_swap(
    platform: &dyn Platform,
    target: &Path,
    plan: &ConfirmedPlan,
) -> Result<(), ExecError> {
    let Some(index) = super::super::at_most_one_step(plan, "swap rebuild", |kind| {
        matches!(kind, StepKind::RebuildSwap { .. })
    })
    .map_err(|(error, _)| error)?
    else {
        return Ok(());
    };
    let step = &plan.steps()[index];
    let StepKind::RebuildSwap { start_bytes, .. } = &step.kind else {
        unreachable!("按 RebuildSwap 选出");
    };
    let identity = read_swap_identity(platform, target, *start_bytes)?;
    validate_identity(&identity)
}

/// 旧首部里的卷标必须能在新 swap 区上原样保留；不合法标签在动表前拒绝。
fn validate_identity(identity: &SwapIdentity) -> Result<(), ExecError> {
    if let Some(label) = &identity.label
        && let Some(why) = label_problem(ContentKind::Swap, label)
    {
        return Err(ExecError::InvalidPlan(format!(
            "the old swap label cannot be preserved safely: {why}"
        )));
    }
    Ok(())
}

/// 旧 swap 首部的 UUID 与卷标：`info` 区固定偏移，与页大小无关
/// （内核 `union swap_header`：sws_uuid @1036、sws_volume @1052）。
pub(super) fn read_swap_identity<P: TargetIo + ?Sized>(
    platform: &P,
    target: &Path,
    start_bytes: u64,
) -> Result<SwapIdentity, ExecError> {
    const UUID_OFFSET: u64 = 1036;
    const FIELD: usize = 16;
    let uuid_at = start_bytes
        .checked_add(UUID_OFFSET)
        .ok_or_else(|| ExecError::InvalidPlan("the swap header offset overflows".to_owned()))?;
    let handle = platform
        .open_target_read_only(target)
        .map_err(ExecError::from)?;
    let mut fields = [0u8; FIELD * 2];
    let read = handle
        .read_at(uuid_at, &mut fields)
        .map_err(ExecError::from)?;
    if read != fields.len() {
        return Err(ExecError::Io(
            "the old swap header could not be read in full; the partition was not reformatted"
                .to_owned(),
        ));
    }
    parse_swap_identity(&fields)
}

/// 首部 32 字节 → 身份：UUID 全零即未设置；卷标截到首个 NUL，空串即没有。
pub(super) fn parse_swap_identity(fields: &[u8; 32]) -> Result<SwapIdentity, ExecError> {
    const FIELD: usize = 16;
    let uuid = &fields[..FIELD];
    let uuid = uuid.iter().any(|byte| *byte != 0).then(|| {
        let hex: String = uuid.iter().map(|byte| format!("{byte:02x}")).collect();
        format!(
            "{}-{}-{}-{}-{}",
            &hex[0..8],
            &hex[8..12],
            &hex[12..16],
            &hex[16..20],
            &hex[20..32]
        )
    });
    let label = &fields[FIELD..];
    let label = &label[..label.iter().position(|byte| *byte == 0).unwrap_or(FIELD)];
    let label = if label.is_empty() {
        None
    } else {
        Some(
            std::str::from_utf8(label)
                .map_err(|_| {
                    ExecError::Io(
                        "the old swap volume label is not valid UTF-8; a rebuild would rewrite it \
                         as different bytes"
                            .to_owned(),
                    )
                })?
                .to_owned(),
        )
    };
    Ok(SwapIdentity { uuid, label })
}

/// 换区重建工具的前半段参数；设备由调用方追加。
pub(super) fn swap_invocation(identity: &SwapIdentity) -> Vec<String> {
    let mut args = Vec::new();
    if let Some(uuid) = &identity.uuid {
        args.push("-U".to_owned());
        args.push(uuid.clone());
    }
    if let Some(label) = &identity.label {
        args.push("-L".to_owned());
        args.push(label.clone());
    }
    args
}

/// 重建 swap：先读旧首部再调工具，UUID 与卷标原样带回。
///
/// 读不出旧身份就停在这里，不调用工具，也不生成新的随机身份——fstab 与 resume
/// 可能正引用旧 UUID。
pub(super) fn rebuild(
    platform: &dyn Platform,
    target: &Path,
    start_bytes: u64,
    device: &Path,
) -> Result<(), (ExecError, bool)> {
    let identity =
        read_swap_identity(platform, target, start_bytes).map_err(|error| (error, false))?;
    validate_identity(&identity).map_err(|error| (error, false))?;
    let mut args = swap_invocation(&identity);
    args.push(
        path_operand(device).map_err(|error| (ExecError::InvalidPlan(error.to_string()), false))?,
    );
    run_checked(platform, SWAP_REBUILD_STEP.program, &args)?;
    let after = read_swap_identity(platform, target, start_bytes).map_err(|error| (error, true))?;
    let uuid_matches = identity
        .uuid
        .as_deref()
        .is_none_or(|want| after.uuid.as_deref() == Some(want));
    if !uuid_matches || after.label != identity.label {
        return Err((
            ExecError::Postcondition(format!(
                "the rebuilt swap identity does not match the preserved identity: expected \
                 uuid={:?} label={:?}, read back uuid={:?} label={:?}",
                identity.uuid, identity.label, after.uuid, after.label
            )),
            true,
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn swap_rebuild_keeps_the_old_uuid_and_label() {
        let mut fields = [0u8; 32];
        for (at, byte) in fields.iter_mut().take(16).enumerate() {
            *byte = u8::try_from(at).expect("下标可表示");
        }
        fields[16..21].copy_from_slice(b"SWAPL");
        let identity = parse_swap_identity(&fields).expect("首部可解析");
        assert_eq!(
            identity.uuid.as_deref(),
            Some("00010203-0405-0607-0809-0a0b0c0d0e0f")
        );
        assert_eq!(identity.label.as_deref(), Some("SWAPL"));
        assert_eq!(
            swap_invocation(&identity),
            vec![
                "-U".to_owned(),
                "00010203-0405-0607-0809-0a0b0c0d0e0f".to_owned(),
                "-L".to_owned(),
                "SWAPL".to_owned()
            ]
        );
        // 全零首部：没有 UUID 也没有卷标，重建会生成新的，不传任何标志。
        let blank = parse_swap_identity(&[0u8; 32]).expect("全零首部可解析");
        assert_eq!(
            blank,
            SwapIdentity {
                uuid: None,
                label: None
            }
        );
        assert!(swap_invocation(&blank).is_empty());
    }

    #[test]
    fn a_non_utf8_swap_label_is_refused_instead_of_being_rewritten() {
        let mut fields = [0u8; 32];
        fields[16] = 0xff;
        assert!(parse_swap_identity(&fields).is_err());
    }

    #[test]
    fn an_old_swap_label_that_cannot_round_trip_is_refused() {
        let identity = SwapIdentity {
            uuid: None,
            label: Some(" SWAP".to_owned()),
        };
        assert!(matches!(
            validate_identity(&identity),
            Err(ExecError::InvalidPlan(_))
        ));
    }

    #[test]
    fn a_rebuilt_swap_whose_identity_did_not_land_is_a_post_write_error() {
        use super::super::testing::tool_run;
        use crate::platform::ToolOutcome;
        use crate::platform::testing::FakePlatform;

        let mut bytes = vec![0u8; 4096];
        bytes[1036..1052].copy_from_slice(&[0x11; 16]);
        bytes[1052..1056].copy_from_slice(b"SWAP");
        let platform = FakePlatform {
            target: Some(std::sync::Arc::new(std::sync::Mutex::new(bytes))),
            path_kind: crate::platform::TargetKind::File,
            replies: std::sync::Mutex::new(vec![tool_run(ToolOutcome::Succeeded, "")].into()),
            ..FakePlatform::default()
        };
        let target = platform.target.clone().expect("测试目标");
        *platform.tool_effect.lock().unwrap() = Some(Box::new(move |_, _| {
            let mut bytes = target.lock().unwrap();
            bytes[1036..1056].fill(0);
        }));
        let result = rebuild(&platform, Path::new("memory"), 0, Path::new("/dev/sda"));
        assert!(
            matches!(result, Err((ExecError::Postcondition(_), true))),
            "the rebuilt swap must prove its old UUID/label landed: {result:?}"
        );
    }
}
