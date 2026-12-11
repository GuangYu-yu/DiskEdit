//! `records` 的判定：列出、校验、扫描记录与呈现记录现场。
//!
//! 记录字节由纯核解码；本模块只决定"有哪些记录、某条是否可信"，不碰目录内容以外
//! 的任何宿主状态。

use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

use crate::app::observe::snapshot::{RecordSiteSnapshot, RecordSnapshot};

use super::super::report_value::{
    self as report, RecordEntry, RecordSiteReport, RecordVerdict, RecordsReport, Report,
};
use super::super::{Decision, Refusal};
use super::step::{Step, StepKind};

/// 列出目标的记录。
pub fn list(snapshot: Option<&RecordSnapshot>, root: Option<PathBuf>) -> Decision {
    let mut records = Vec::new();
    if let Some(snapshot) = snapshot {
        if snapshot.record.directory.is_none() {
            return Decision::Refuse(Refusal::RecordDirectoryUnresolved {
                target: snapshot.target.display.clone(),
            });
        }
        match (&snapshot.record.bytes, &snapshot.record.unavailable) {
            (Some(bytes), _) => {
                let Some(path) = &snapshot.record.file else {
                    return Decision::Refuse(Refusal::RecordDirectoryUnresolved {
                        target: snapshot.target.display.clone(),
                    });
                };
                records.push(entry(path, bytes));
            }
            // 记录位置存在但读不出字节：如实拒绝，不能把"读不到"折成空列表。
            (None, Some(_)) => {
                let path =
                    snapshot.record.file.clone().unwrap_or_else(|| {
                        snapshot.record.directory.clone().expect("目录已判非空")
                    });
                return Decision::Refuse(Refusal::RecordUnreadable {
                    path: path.display().to_string(),
                });
            }
            // 没有记录：空列表是如实答案。
            (None, None) => {}
        }
    }
    let report = RecordsReport {
        root,
        records,
        scanned: None,
        complete: true,
    };
    report::decision(
        Report::Records(report),
        vec![Step::new(StepKind::ListRecords, Vec::new())],
    )
}

/// 校验一条记录。
pub fn verify(snapshot: &RecordSnapshot, token: &str) -> Decision {
    let Some(bytes) = &snapshot.record.bytes else {
        // "读不到"与"没有这条记录"是两个结论：读不到要保留现场人工检查，
        // 不存在才按未找到拒绝。
        return match &snapshot.record.unavailable {
            Some(_) => {
                let path = snapshot.record.file.clone().unwrap_or_else(|| {
                    snapshot
                        .record
                        .directory
                        .clone()
                        .expect("记录目录未解析时字节必然缺席")
                });
                Decision::Refuse(Refusal::RecordUnreadable {
                    path: path.display().to_string(),
                })
            }
            None => Decision::Refuse(Refusal::RecordNotFound {
                token: token.to_owned(),
            }),
        };
    };
    let id = record_id(bytes);
    if id != token {
        return Decision::Refuse(Refusal::RecordNotFound {
            token: token.to_owned(),
        });
    }
    let Some(path) = snapshot.record.file.clone() else {
        return Decision::Refuse(Refusal::RecordNotFound {
            token: token.to_owned(),
        });
    };
    let report = RecordsReport {
        root: snapshot.record.directory.clone(),
        records: vec![entry(&path, bytes)],
        scanned: None,
        complete: true,
    };
    report::decision(
        Report::Records(report),
        vec![Step::new(
            StepKind::VerifyRecord {
                token: token.to_owned(),
            },
            Vec::new(),
        )],
    )
}

/// 扫描一个目录树下的记录文件；字节由命令层读好传入。
pub fn scan_with(root: &Path, records: &[(PathBuf, Vec<u8>)]) -> Decision {
    let records: Vec<RecordEntry> = records
        .iter()
        .map(|(path, bytes)| entry(path, bytes))
        .collect();
    let report = RecordsReport {
        root: None,
        records,
        scanned: Some(root.to_path_buf()),
        complete: true,
    };
    report::decision(
        Report::Records(report),
        vec![Step::new(StepKind::ScanRecords, Vec::new())],
    )
}

/// 呈现 `records show` 的现场：记录状态与占用来源。
pub fn show(snapshot: &RecordSiteSnapshot) -> Decision {
    let Some(directory) = &snapshot.record.directory else {
        // 目标给不出记录目录的键：没有可检查的记录位置，读侧如实报告而不是拒绝。
        let report = RecordSiteReport {
            evidence: None,
            record: RecordVerdict::Unresolved {
                why: snapshot
                    .record
                    .unavailable
                    .clone()
                    .unwrap_or_else(|| "the target exposes no stable identity".to_owned()),
            },
            occupancy: snapshot.occupancy.clone(),
        };
        return report::decision(
            Report::Show(report),
            vec![Step::new(StepKind::Inspect, Vec::new())],
        );
    };
    if !snapshot.record.directory_exists {
        return Decision::Refuse(Refusal::RecordStoreMissing {
            path: directory.display().to_string(),
        });
    }
    let record = match (&snapshot.record.bytes, &snapshot.record.unavailable) {
        (Some(bytes), _) => {
            let (prefix, resumable) = match decode_for_display(bytes) {
                Ok(decoded) => decoded,
                Err(error) => {
                    return Decision::Refuse(Refusal::RecordDamaged {
                        why: damage(&error),
                    });
                }
            };
            // 记录里写着它属于哪个目标：能自行证明身份的目标必须与之相符，否则记录是
            // 别的工作留下的证据，不能被当作本目标的现状。身份认定走 `matches`：
            // 任一方不可用等级、或来源域不同，都不成立。
            if let Some(identity) = snapshot.target.identity
                && !prefix.body.target.matches(identity)
            {
                return Decision::Refuse(Refusal::RecordForeign {
                    why: "identity: the record belongs to a different target — it must not be \
                          cleaned up or replayed for this target"
                        .to_owned(),
                });
            }
            RecordVerdict::Present {
                bytes: bytes.len() as u64,
                decoded: decode_summary(&prefix.body, resumable),
                resumable,
            }
        }
        (None, Some(_)) => {
            let path = snapshot
                .record
                .file
                .clone()
                .unwrap_or_else(|| directory.clone());
            return Decision::Refuse(Refusal::RecordUnreadable {
                path: path.display().to_string(),
            });
        }
        (None, None) => RecordVerdict::Absent,
    };
    let report = RecordSiteReport {
        evidence: snapshot.record.file.clone(),
        record,
        occupancy: snapshot.occupancy.clone(),
    };
    report::decision(
        Report::Show(report),
        vec![Step::new(StepKind::Inspect, Vec::new())],
    )
}

fn decode_summary(body: &diskedit_core::record::RecordBody, resumable: bool) -> String {
    let digest = format!("request digest {}", hex(&body.plan_digest));
    if resumable {
        format!(
            "{digest}; the appended tail is torn, and this record resumes from its last \
             complete frame"
        )
    } else {
        digest
    }
}

/// 展示层的解码：完整记录、可续跑的残尾，或损坏。
///
/// 残尾能否续跑不由展示层另立判据：恢复器（`record::recover`）与判定层
/// （`observe::new::prior_from_decoded`）都用 `record::tail_is_resumable`
/// 判同一件事，这里沿用同一判据，避免同一份残尾在两个层里得出相反结论。
fn decode_for_display(
    bytes: &[u8],
) -> Result<(diskedit_core::record::DecodedPrefix, bool), diskedit_core::record::RecordError> {
    use diskedit_core::record::{RecordError, decode_prefix, tail_is_resumable};
    let decoded = decode_prefix(bytes)?;
    if decoded.trailing == 0 {
        return Ok((decoded, false));
    }
    if tail_is_resumable(&decoded.frames) {
        return Ok((decoded, true));
    }
    Err(RecordError::IncompleteTail)
}

/// 把解码失败归类成四组结构结论：载荷截断、帧尾截断、校验不符、格式不认。
fn damage(error: &diskedit_core::record::RecordError) -> String {
    use diskedit_core::record::RecordError;
    match error {
        RecordError::TooShort { .. } => {
            "structure: the record is shorter than its declared length — keep the file for manual \
             inspection"
                .to_owned()
        }
        RecordError::IncompletePrefix => {
            "structure: the record is shorter than its declared payload prefix — keep the file \
             for manual inspection"
        }
        .to_owned(),
        RecordError::IncompleteTail => {
            "structure: the record has trailing bytes that are not covered by the payload CRC, and \
             this record cannot resume from its last complete frame — keep the file for manual \
             inspection"
                .to_owned()
        }
        RecordError::HeaderCrcMismatch
        | RecordError::PayloadCrcMismatch
        | RecordError::BodyCrcMismatch
        | RecordError::FrameCrcMismatch { .. }
        | RecordError::RegionDigestMismatch => {
            "structure: the record's CRC does not match — keep the file for manual inspection"
                .to_owned()
        }
        RecordError::ForeignFormat { .. }
        | RecordError::PayloadTooLarge(_)
        | RecordError::FrameSequence { .. }
        | RecordError::UnknownFrameKind(_)
        | RecordError::ReservedFrameFlags(_)
        | RecordError::FramesAfterTerminal
        | RecordError::IntentTooLong
        | RecordError::TooManyRegions
        | RecordError::PreimageLengthMismatch
        | RecordError::PostimageLengthMismatch
        | RecordError::PreimageTooLarge
        | RecordError::RegionGeometry { .. } => {
            "structure: the record's magic is not recognized or its payload does not match the \
             layout this build reads — keep the file; `diskedit release` archives it as \
             `record.<N>.abandoned` when the layout can be attributed to this build (pass \
             `--discard-replay` when the recorded ranges cannot be enumerated) and refuses \
             otherwise, and nothing may write to this target until then"
                .to_owned()
        }
    }
}

/// 一条记录的稳定标识：记录字节的 SHA-256 前 16 字节。
pub fn record_id(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut text = String::with_capacity(32);
    for byte in &digest[..16] {
        text.push_str(&format!("{byte:02x}"));
    }
    text
}

fn entry(path: &Path, bytes: &[u8]) -> RecordEntry {
    let decoded = match decode_for_display(bytes) {
        Ok((prefix, resumable)) => decode_summary(&prefix.body, resumable),
        Err(error) => format!("record is unreadable: {error:?}"),
    };
    RecordEntry {
        id: record_id(bytes),
        path: path.to_path_buf(),
        bytes: bytes.len() as u64,
        decoded,
    }
}

fn hex(bytes: &[u8]) -> String {
    let mut text = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        text.push_str(&format!("{byte:02x}"));
    }
    text
}

#[cfg(test)]
mod tests {
    use diskedit_core::fingerprint::Fingerprint;
    use diskedit_core::record::{
        Disposition, Frame, FrameKind, RecordBody, RecordError, RecoveryExpectation,
        RelocationSpec, encode, encode_frame, length_generation, recover,
    };

    use super::{decode_for_display, record_id};

    /// 目标总字节数：记录里的长度代次与恢复期期望用同一个值。
    const TOTAL_BYTES: u64 = 1 << 20;
    /// 记录载荷里的目标身份。
    const TARGET: Fingerprint = Fingerprint::strong([0x42; 32]);

    fn intent(intent: Vec<u8>) -> Frame {
        Frame {
            seq: 0,
            kind: FrameKind::Intent,
            completed: false,
            irreversible: false,
            intent,
            regions: Vec::new(),
        }
    }

    /// 可续跑搬移记录的首帧意图。
    fn relocation_intent() -> Frame {
        intent(
            RelocationSpec {
                resumable: true,
                source_lba: 2048,
                sectors: 4096,
                dest_lba: 8192,
                chunk: 64,
                sector_size: 512,
                disk_len: TOTAL_BYTES,
            }
            .encode(),
        )
    }

    fn progress(seq: u32) -> Frame {
        Frame {
            seq,
            kind: FrameKind::Progress,
            completed: true,
            irreversible: true,
            intent: vec![0xAB; 24],
            regions: Vec::new(),
        }
    }

    fn committed(seq: u32) -> Frame {
        Frame {
            seq,
            kind: FrameKind::Committed,
            completed: true,
            irreversible: false,
            intent: Vec::new(),
            regions: Vec::new(),
        }
    }

    /// 一份记录前缀；残尾由调用方追加。
    fn prefix(frames: &[Frame]) -> Vec<u8> {
        let body = RecordBody {
            target: TARGET,
            length_generation: length_generation(TOTAL_BYTES),
            plan_digest: [0x11; 32],
        };
        encode(&body, frames).expect("编码应成立")
    }

    /// 写到一半的追加帧：与残尾在字节上不可区分。
    fn torn_tail() -> Vec<u8> {
        let mut bytes = encode_frame(&progress(9)).expect("编码应成立");
        bytes.truncate(bytes.len() - 1);
        bytes
    }

    fn recover_of(bytes: &[u8]) -> Disposition {
        recover(bytes, RecoveryExpectation::new(TARGET, TOTAL_BYTES))
    }

    #[test]
    fn a_resumable_relocation_tail_is_rerun_not_manual() {
        // `records show` 的展示分支：可续跑搬移残尾提示"重跑原命令"，恢复层同样
        // 从最后一个完整帧续跑。
        let mut bytes = prefix(&[relocation_intent(), progress(1)]);
        bytes.extend_from_slice(&torn_tail());
        let (decoded, resumable) = decode_for_display(&bytes).expect("可续跑残尾应可展示");
        assert!(resumable, "可续跑搬移残尾必须提示重跑");
        assert_eq!(decoded.frames.len(), 2, "只看到最后一个完整帧");
        assert!(
            matches!(recover_of(&bytes), Disposition::Resume { .. }),
            "展示层与恢复层必须同判"
        );
    }

    #[test]
    fn a_tail_after_a_terminal_frame_is_manual_in_both_layers() {
        // 终态帧 + 残尾：残尾可能掩盖一个已提交事务，展示层不得提示"重跑原命令"。
        let mut bytes = prefix(&[relocation_intent(), committed(1)]);
        bytes.extend_from_slice(&torn_tail());
        assert!(
            matches!(decode_for_display(&bytes), Err(RecordError::IncompleteTail)),
            "终态帧之后的残尾必须交人工"
        );
        assert!(
            matches!(recover_of(&bytes), Disposition::Manual { .. }),
            "恢复层同样交人工"
        );
    }

    #[test]
    fn a_tail_on_a_record_that_is_not_a_resumable_relocation_is_manual() {
        // 非搬移记录的重做不幂等：残尾在两层都必须转人工。
        let mut bytes = prefix(&[intent(b"step".to_vec()), progress(1)]);
        bytes.extend_from_slice(&torn_tail());
        assert!(matches!(
            decode_for_display(&bytes),
            Err(RecordError::IncompleteTail)
        ));
        assert!(matches!(recover_of(&bytes), Disposition::Manual { .. }));
    }

    #[test]
    fn record_id_is_the_sha256_prefix_of_the_record_bytes() {
        assert_eq!(record_id(b"abc"), "ba7816bf8f01cfea414140de5dae2223");
        assert_eq!(record_id(b""), "e3b0c44298fc1c149afbf4c8996fb924");
    }
}
