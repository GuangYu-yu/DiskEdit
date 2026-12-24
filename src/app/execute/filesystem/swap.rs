//! swap 区域的签名识别与重建参数。

use crate::app::execute::ExecError;
use crate::app::execute::attempt::ExecutionAttempt;

use std::path::Path;

use diskedit_core::fs::{SWAP_REBUILD_STEP, path_operand};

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
    })?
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

/// 旧首部里的卷标必须能在新 swap 区上原样保留；无法原样保留的标签在动表前拒绝。
pub(super) fn validate_identity(identity: &SwapIdentity) -> Result<(), ExecError> {
    if let Some(label) = &identity.label
        && let Some(why) = swap_label_preserve_problem(label)
    {
        return Err(ExecError::InvalidPlan(format!(
            "the old swap label cannot be preserved safely: {why}"
        )));
    }
    Ok(())
}

/// 旧盘裸卷标经 `mkswap -L` 原样保留的判据：`-L` 是必填参数选项，getopt 把紧随其后的
/// 参数收作选项值（即使以 `-` 开头），也不把 `none` 当特殊拼写。`mkswap` 用 `xstrncpy`
/// 向 `volume_name[16]` 至多复制 15 字节并补 NUL，超过 15 字节会被截断故拒绝；NUL 与
/// 控制字符不能安全放进 argv 故拒绝。`&str` 类型与首部解码保证有效 UTF-8。
fn swap_label_preserve_problem(label: &str) -> Option<String> {
    if label.len() > 15 {
        return Some(format!(
            "swap label exceeds the 15-byte volume_name field (got {} bytes)",
            label.len()
        ));
    }
    if label.chars().any(char::is_control) {
        return Some("label contains a NUL or control character".to_owned());
    }
    None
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

/// 重建 swap：按调用方绑定的写前身份（不可逆证据帧或首次写前单次读数）带回 UUID 与卷标。
///
/// 不在这里重读可能已被上一次 mkswap 擦花的旧盘头来推导身份；工具成功后从目标
/// 读回写后身份并与绑定身份核对。
pub(super) fn rebuild(
    platform: &dyn Platform,
    target: &Path,
    start_bytes: u64,
    device: &Path,
    identity: &SwapIdentity,
    attempt: &mut ExecutionAttempt,
) -> Result<(), ExecError> {
    validate_identity(identity)?;
    let mut args = swap_invocation(identity);
    args.push(path_operand(device).map_err(|error| ExecError::InvalidPlan(error.to_string()))?);
    run_checked(platform, SWAP_REBUILD_STEP.program, &args, attempt)?;
    let after = read_swap_identity(platform, target, start_bytes)?;
    if !identity_matches(identity, &after) {
        return Err(ExecError::Postcondition(format!(
            "the rebuilt swap identity does not match the preserved identity: expected \
             uuid={:?} label={:?}, read back uuid={:?} label={:?}",
            identity.uuid, identity.label, after.uuid, after.label
        )));
    }
    Ok(())
}

/// 写后身份是否满足绑定计划身份（UUID 计划非空时必须逐字相等；计划无 UUID 时 mkswap
/// 自行生成非零 UUID，仅核对卷标）。
pub(super) fn identity_matches(want: &SwapIdentity, after: &SwapIdentity) -> bool {
    let uuid_matches = want
        .uuid
        .as_deref()
        .is_none_or(|want| after.uuid.as_deref() == Some(want));
    uuid_matches && after.label == want.label
}

/// swap 绑定身份的不可逆证据帧标签；载荷见 [`encode_identity_evidence`]。
pub(super) const SWAP_IDENTITY_EVIDENCE_TAG: &[u8] = b"swap-identity-v1:";

/// 把绑定身份编码成不可逆证据帧载荷（含标签）：两个独立 Option 标签 + 长度前缀。
pub(super) fn encode_identity_evidence(identity: &SwapIdentity) -> Vec<u8> {
    let label_bytes = identity.label.as_ref().map_or(0, String::len);
    let mut out = Vec::with_capacity(SWAP_IDENTITY_EVIDENCE_TAG.len() + 16 + label_bytes);
    out.extend_from_slice(SWAP_IDENTITY_EVIDENCE_TAG);
    push_optional_field(&mut out, identity.uuid.as_deref());
    push_optional_field(&mut out, identity.label.as_deref());
    out
}

fn push_optional_field(out: &mut Vec<u8>, value: Option<&str>) {
    match value {
        None => out.push(0),
        Some(text) => {
            debug_assert!(text.len() < u32::MAX as usize);
            out.push(1);
            out.extend_from_slice(&(text.len() as u32).to_le_bytes());
            out.extend_from_slice(text.as_bytes());
        }
    }
}

/// 解码去掉标签后的证据载荷；拒绝截断、尾随字节、非 36 字符连字符十六进制 UUID 或
/// 不安全卷标；合法大小写十六进制统一归一为小写规范形式（与首部读出的字节序小写一致）。
pub(super) fn decode_identity_evidence(payload: &[u8]) -> Result<SwapIdentity, ExecError> {
    fn read_field(cursor: &mut &[u8]) -> Result<Option<String>, ExecError> {
        let malformed =
            || ExecError::Record("the recorded swap identity evidence is malformed".to_owned());
        let (tag, rest) = cursor.split_first().ok_or_else(malformed)?;
        *cursor = rest;
        match *tag {
            0 => Ok(None),
            1 => {
                let len_bytes = cursor.get(..4).ok_or_else(malformed)?;
                let len =
                    u32::from_le_bytes(len_bytes.try_into().map_err(|_| malformed())?) as usize;
                let rest = cursor.get(4..).ok_or_else(malformed)?;
                let bytes = rest.get(..len).ok_or_else(malformed)?;
                let text = std::str::from_utf8(bytes)
                    .map_err(|_| malformed())?
                    .to_owned();
                *cursor = &rest[len..];
                Ok(Some(text))
            }
            _ => Err(malformed()),
        }
    }

    let mut cursor = payload;
    let uuid = read_field(&mut cursor)?;
    let label = read_field(&mut cursor)?;
    if !cursor.is_empty() {
        return Err(ExecError::Record(
            "the recorded swap identity evidence has trailing bytes".to_owned(),
        ));
    }
    let uuid = match &uuid {
        Some(uuid_text) => {
            let hyphenated = uuid_text.len() == 36
                && uuid_text
                    .match_indices('-')
                    .map(|(index, _)| index)
                    .eq([8, 13, 18, 23])
                && uuid_text
                    .bytes()
                    .all(|byte| byte.is_ascii_hexdigit() || byte == b'-');
            if !hyphenated {
                return Err(ExecError::Record(
                    "the recorded swap UUID is not a 36-character hyphenated hex UUID".to_owned(),
                ));
            }
            Some(uuid_text.to_ascii_lowercase())
        }
        None => None,
    };
    let identity = SwapIdentity { uuid, label };
    validate_identity(&identity)?;
    Ok(identity)
}

/// 只读检查当前分区在 swap 页候选偏移处是否仍带内核 swap 魔数（`SWAPSPACE2`）。
/// 候选页与偏移来自类型探针的单一来源；I/O 失败按错误传播，不折成 false。
pub(super) fn signature_present<P: TargetIo + ?Sized>(
    platform: &P,
    target: &Path,
    start_bytes: u64,
) -> Result<bool, ExecError> {
    let handle = platform
        .open_target_read_only(target)
        .map_err(ExecError::from)?;
    let mut magic = [0u8; crate::platform::probe::SWAP_MAGIC.len()];
    for offset in crate::platform::probe::swap_magic_offsets() {
        let at = start_bytes.checked_add(offset).ok_or_else(|| {
            ExecError::InvalidPlan("the swap signature offset overflows".to_owned())
        })?;
        let read = handle.read_at(at, &mut magic).map_err(ExecError::from)?;
        if read == magic.len() && magic == *crate::platform::probe::SWAP_MAGIC {
            return Ok(true);
        }
    }
    Ok(false)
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

    fn swap_preflight_plan(total: u64) -> crate::app::decide::ConfirmedPlan {
        use crate::app::decide::{
            GeometryExpectation, OccupancyScope, OccupancySnapshot, Plan, Step, WriteContext,
            confirm,
        };
        use crate::platform::Occupancy;
        use diskedit_core::region::Region;

        let region = Region::sized(0, total).expect("swap region");
        let step = Step::new(
            StepKind::RebuildSwap {
                partition: 1,
                start_bytes: 0,
                bytes: total,
            },
            vec![region],
        );
        let stamp_region = Region::sized(0, 512).expect("stamp region");
        let target_bytes = vec![0u8; total as usize];
        let stamp = diskedit_core::table::TableSnapshot::from_parts(
            vec![stamp_region],
            &[&target_bytes[..512]],
        );
        let context = WriteContext::new(
            stamp,
            OccupancySnapshot {
                scope: OccupancyScope::Target,
                occupancy: Occupancy::Idle,
                partition: None,
                extra_partitions: Vec::new(),
            },
            GeometryExpectation::NotApplicable(512),
        );
        let identity = crate::platform::testing::IDENTITY;
        let plan = Plan::write(
            vec![step],
            identity.try_strong().expect("strong identity"),
            context,
        )
        .expect("swap plan");
        confirm(
            plan,
            true,
            &diskedit_core::evidence::Observation::known(
                identity,
                diskedit_core::evidence::Source::new("test"),
            ),
        )
        .expect("confirmed swap plan")
    }

    fn preflight_with_header_label(label: &str) -> Result<(), ExecError> {
        use crate::platform::testing::FakePlatform;

        let mut bytes = vec![0u8; 4096];
        let label_bytes = label.as_bytes();
        assert!(label_bytes.len() < 16, "fixture label fits before NUL");
        bytes[1052..1052 + label_bytes.len()].copy_from_slice(label_bytes);
        let platform =
            FakePlatform::with_target(bytes).with_occupancy(crate::platform::Occupancy::Idle);
        preflight_swap(&platform, Path::new("memory"), &swap_preflight_plan(4096))
    }

    #[test]
    fn old_swap_labels_that_mkswap_can_reapply_are_accepted() {
        for label in ["none", "NONE", "<none>", "-SWAP", " SWAP", "SWAP "] {
            assert!(
                preflight_with_header_label(label).is_ok(),
                "mkswap -L can reapply existing label {label:?} verbatim, so preflight must accept it: {:?}",
                preflight_with_header_label(label)
            );
        }
        let max_fifteen = "x".repeat(15);
        assert!(preflight_with_header_label(&max_fifteen).is_ok());
    }

    #[test]
    fn unpreservable_old_swap_labels_are_still_refused() {
        for label in [
            "x".repeat(16),
            "SW\nAP".to_owned(),
            "SW\tAP".to_owned(),
            "A\0B".to_owned(),
        ] {
            let identity = SwapIdentity {
                uuid: None,
                label: Some(label.clone()),
            };
            assert!(
                matches!(validate_identity(&identity), Err(ExecError::InvalidPlan(_))),
                "label {label:?} cannot be preserved verbatim and must be refused"
            );
        }
        let mut non_utf8 = [0u8; 32];
        non_utf8[16] = 0xFF;
        assert!(parse_swap_identity(&non_utf8).is_err());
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
        let identity = read_swap_identity(&platform, Path::new("memory"), 0).expect("读初始身份");
        let target = platform.target.clone().expect("测试目标");
        *platform.tool_effect.lock().unwrap() = Some(Box::new(move |_, _| {
            let mut bytes = target.lock().unwrap();
            bytes[1036..1056].fill(0);
        }));
        let mut attempt = ExecutionAttempt::for_test();
        let result = rebuild(
            &platform,
            Path::new("memory"),
            0,
            Path::new("/dev/sda"),
            &identity,
            &mut attempt,
        );
        assert!(
            matches!(result, Err(ExecError::Postcondition(_))),
            "the rebuilt swap must prove its old UUID/label landed: {result:?}"
        );
        assert_eq!(
            attempt.exposure(),
            crate::app::execute::attempt::Exposure::WriteIssued,
            "工具已启动过后失败必须按可能已写归档"
        );
    }

    #[test]
    fn swap_identity_evidence_round_trips_and_rejects_malformed_payloads() {
        for (uuid, label) in [
            (
                Some("deadbeef-cafe-4bab-8def-0123456789ab".to_owned()),
                Some("SWAP".to_owned()),
            ),
            (None, None),
            (
                Some("deadbeef-cafe-4bab-8def-0123456789ab".to_owned()),
                None,
            ),
            (None, Some("swap2".to_owned())),
        ] {
            let identity = SwapIdentity { uuid, label };
            validate_identity(&identity).unwrap();
            let encoded = encode_identity_evidence(&identity);
            let payload = encoded
                .strip_prefix(SWAP_IDENTITY_EVIDENCE_TAG)
                .expect("编码带标签");
            let decoded = decode_identity_evidence(payload).expect("往返解码成功");
            assert_eq!(decoded.uuid, identity.uuid);
            assert_eq!(decoded.label, identity.label);
        }

        let good = encode_identity_evidence(&SwapIdentity {
            uuid: Some("11111111-2222-4333-8444-555555555555".to_owned()),
            label: Some("SWAP".to_owned()),
        });
        let payload = &good[SWAP_IDENTITY_EVIDENCE_TAG.len()..];
        for cut in 0..payload.len() {
            assert!(
                decode_identity_evidence(&payload[..cut]).is_err(),
                "截断 {cut} 必须拒绝"
            );
        }
        let mut trailing = payload.to_vec();
        trailing.push(0);
        assert!(decode_identity_evidence(&trailing).is_err());
        // 非十六进制字符的 UUID 必须拒绝；大写十六进制归一为小写
        let bad_uuid = encode_identity_evidence(&SwapIdentity {
            uuid: Some("11111111-2222-4333-8444-55555555555G".to_owned()),
            label: None,
        });
        assert!(decode_identity_evidence(&bad_uuid[SWAP_IDENTITY_EVIDENCE_TAG.len()..]).is_err());
        let upper_uuid = encode_identity_evidence(&SwapIdentity {
            uuid: Some("DEADBEEF-CAFE-4BAB-8DEF-0123456789AB".to_owned()),
            label: None,
        });
        assert_eq!(
            decode_identity_evidence(&upper_uuid[SWAP_IDENTITY_EVIDENCE_TAG.len()..])
                .expect("大写十六进制 UUID 可解码")
                .uuid
                .as_deref(),
            Some("deadbeef-cafe-4bab-8def-0123456789ab")
        );
    }

    #[test]
    fn rebuild_uses_bound_identity_even_when_header_was_wiped_between_runs() {
        use super::super::testing::tool_run;
        use crate::platform::ToolOutcome;
        use crate::platform::testing::FakePlatform;

        // 两轮之间盘头已被上一次工具擦成全零：rebuild 仍从绑定身份取 -U/-L。
        let wiped = vec![0u8; 4096];
        let identity = SwapIdentity {
            uuid: Some("11111111-2222-4333-8444-555555555555".to_owned()),
            label: Some("SWAP".to_owned()),
        };
        let target = std::sync::Arc::new(std::sync::Mutex::new(wiped));
        let platform = FakePlatform {
            target: Some(std::sync::Arc::clone(&target)),
            path_kind: crate::platform::TargetKind::File,
            replies: std::sync::Mutex::new(vec![tool_run(ToolOutcome::Succeeded, "")].into()),
            ..FakePlatform::default()
        };
        let written = std::sync::Arc::clone(&target);
        *platform.tool_effect.lock().unwrap() = Some(Box::new(move |_, args| {
            // 模拟 mkswap 按收到的 -U/-L 参数重写首部字段。
            let mut bytes = written.lock().unwrap();
            bytes[1036..1068].fill(0);
            if let Some(at) = args.iter().position(|arg| arg == "-U") {
                let uuid = &args[at + 1];
                let hex: String = uuid.chars().filter(|c| *c != '-').collect();
                for i in 0..16 {
                    bytes[1036 + i] = u8::from_str_radix(&hex[2 * i..2 * i + 2], 16).unwrap();
                }
            }
            if let Some(at) = args.iter().position(|arg| arg == "-L") {
                let label = args[at + 1].as_bytes();
                bytes[1052..1052 + label.len()].copy_from_slice(label);
            }
        }));

        let mut attempt = ExecutionAttempt::for_test();
        rebuild(
            &platform,
            Path::new("memory"),
            0,
            Path::new("/dev/sda"),
            &identity,
            &mut attempt,
        )
        .expect("绑定身份重跑后写后核对通过");

        let calls = platform.calls();
        assert_eq!(calls.len(), 1);
        assert!(calls[0].1.contains(&"-U".to_owned()), "{calls:?}");
        assert!(
            calls[0].1.contains(&identity.uuid.clone().unwrap()),
            "必须把绑定身份的原 UUID 传给 mkswap：{calls:?}"
        );
        assert!(calls[0].1.contains(&"-L".to_owned()));
        assert!(calls[0].1.contains(&"SWAP".to_owned()));
    }
}
