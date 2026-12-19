//! `records` 的判定：列出、校验、扫描记录与呈现记录现场。
//!
//! 记录字节由纯核解码；本模块只决定"有哪些记录、某条是否可信"，不碰目录内容以外
//! 的任何宿主状态。

use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

use crate::app::observe::records::has_foreign_magic;
use crate::app::observe::snapshot::{RecordSiteSnapshot, RecordSnapshot};

use super::super::report_value::{
    self as report, RecordEntry, RecordEntryState, RecordSiteReport, RecordVerdict, RecordsReport,
    Report,
};
use super::super::{Decision, Refusal};
use super::step::{Step, StepKind};

/// 列出目标的记录。
pub fn list(snapshot: &RecordSnapshot, root: Option<PathBuf>) -> Decision {
    let mut records = Vec::new();
    if snapshot.record.directory.is_none() {
        return match &snapshot.record.unavailable {
            Some(why) => Decision::Refuse(Refusal::RecordUnavailable { why: why.clone() }),
            None => Decision::Refuse(Refusal::RecordDirectoryUnresolved {
                target: snapshot.target.display.clone(),
            }),
        };
    }
    match (&snapshot.record.bytes, &snapshot.record.unavailable) {
        (Some(bytes), _) => {
            let path = match &snapshot.record.file {
                Some(path) => path.clone(),
                None => match record_path(snapshot) {
                    Some(path) => path,
                    None => {
                        return Decision::Refuse(Refusal::RecordDirectoryUnresolved {
                            target: snapshot.target.display.clone(),
                        });
                    }
                },
            };
            let foreign = match decode_for_display(bytes) {
                Ok((prefix, _)) => match require_owned(&prefix.body, snapshot.target.identity) {
                    Ok(()) => None,
                    Err(Refusal::RecordForeign { why }) => Some(why),
                    Err(error) => return Decision::Refuse(error),
                },
                Err(_) => None,
            };
            records.push(entry(&path, bytes, foreign));
        }
        // 记录位置存在但读不出字节：如实拒绝，不能把"读不到"折成空列表。
        (None, Some(why)) => {
            let Some(path) = record_path(snapshot) else {
                return Decision::Refuse(Refusal::RecordUnavailable {
                    why: snapshot
                        .record
                        .unavailable
                        .clone()
                        .unwrap_or_else(|| "record path is unresolved".to_owned()),
                });
            };
            return Decision::Refuse(Refusal::RecordUnreadable {
                path: path.display().to_string(),
                why: why.clone(),
            });
        }
        // 没有记录：空列表是如实答案。
        (None, None) => {}
    }
    let complete = snapshot.record.bytes.is_some()
        || (snapshot.record.unavailable.is_none() && snapshot.record.file.is_some());
    let report = RecordsReport {
        root,
        records,
        scanned: None,
        complete,
        error: None,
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
            Some(why) => {
                let path = match record_path(snapshot) {
                    Some(path) => path,
                    None => {
                        return Decision::Refuse(Refusal::RecordUnavailable { why: why.clone() });
                    }
                };
                Decision::Refuse(Refusal::RecordUnreadable {
                    path: path.display().to_string(),
                    why: why.clone(),
                })
            }
            None => Decision::Refuse(Refusal::RecordNotFound {
                token: token.to_owned(),
            }),
        };
    };
    if record_id(bytes) != token {
        return Decision::Refuse(Refusal::RecordNotFound {
            token: token.to_owned(),
        });
    }
    let (prefix, _) = match decode_for_display(bytes) {
        Ok(decoded) => decoded,
        Err(error) => return Decision::Refuse(decode_refusal(bytes, &error)),
    };
    if let Err(refusal) = require_owned(&prefix.body, snapshot.target.identity) {
        return Decision::Refuse(refusal);
    }
    let Some(path) = record_path(snapshot) else {
        return Decision::Refuse(Refusal::RecordNotFound {
            token: token.to_owned(),
        });
    };
    let report = RecordsReport {
        root: snapshot.record.directory.clone(),
        records: vec![entry(&path, bytes, None)],
        scanned: None,
        complete: true,
        error: None,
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

/// 扫描时一个目录项的读取结果。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ScannedRecord {
    /// 普通文件的完整字节。
    Contents { path: PathBuf, bytes: Vec<u8> },
    /// 目录项存在但读取失败或读取时消失。
    Unreadable { path: PathBuf, why: String },
    /// 路径上不是普通记录文件。
    NotRecoveryFile { path: PathBuf },
}

impl ScannedRecord {
    pub fn path(&self) -> &Path {
        match self {
            Self::Contents { path, .. }
            | Self::Unreadable { path, .. }
            | Self::NotRecoveryFile { path } => path,
        }
    }
}

/// 扫描一个目录树下的记录；`listing_complete` 来自目录遍历本身。
///
/// 可解码性只决定每一行的 `state`，不把已枚举记录从列表删除；任何条目读取失败
/// 或目录遍历提前结束都会让整份报告 `complete=false`。
pub fn scan_with(root: &Path, records: &[ScannedRecord], listing_complete: bool) -> Decision {
    let mut complete = listing_complete;
    let mut error = None;
    let entries: Vec<RecordEntry> = records
        .iter()
        .map(|record| match record {
            ScannedRecord::Contents { path, bytes } => entry(path, bytes, None),
            ScannedRecord::Unreadable { path, why } => {
                complete = false;
                error.get_or_insert_with(|| why.clone());
                unavailable_entry(path, RecordEntryState::Unreadable, why)
            }
            ScannedRecord::NotRecoveryFile { path } => {
                complete = false;
                let why = "not a regular recovery file";
                error.get_or_insert_with(|| why.to_owned());
                unavailable_entry(path, RecordEntryState::NotRecoveryFile, why)
            }
        })
        .collect();
    let report = RecordsReport {
        root: None,
        records: entries,
        scanned: Some(root.to_path_buf()),
        complete,
        error,
    };
    report::decision(
        Report::Records(report),
        vec![Step::new(StepKind::ScanRecords, Vec::new())],
    )
}

/// `verify` 无法形成记录路径时的结构化原因。
fn record_path(snapshot: &RecordSnapshot) -> Option<PathBuf> {
    snapshot.record.file.clone().or_else(|| {
        snapshot
            .record
            .directory
            .clone()
            .map(|directory| directory.join("record"))
    })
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
                Err(error) => return Decision::Refuse(decode_refusal(bytes, &error)),
            };
            if let Err(refusal) = require_owned(&prefix.body, snapshot.target.identity) {
                return Decision::Refuse(refusal);
            }
            RecordVerdict::Present {
                bytes: bytes.len() as u64,
                decoded: decode_summary(&prefix.body, resumable),
                resumable,
            }
        }
        (None, Some(why)) => {
            let path = snapshot
                .record
                .file
                .clone()
                .unwrap_or_else(|| directory.clone());
            return Decision::Refuse(Refusal::RecordUnreadable {
                path: path.display().to_string(),
                why: why.clone(),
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

fn record_is_foreign(
    body: &diskedit_core::record::RecordBody,
    identity: Option<diskedit_core::fingerprint::Fingerprint>,
) -> Option<bool> {
    use diskedit_core::fingerprint::Strength;
    identity
        .filter(|identity| identity.strength() == Strength::Strong)
        .map(|identity| !body.target.matches(identity))
}

fn require_owned(
    body: &diskedit_core::record::RecordBody,
    identity: Option<diskedit_core::fingerprint::Fingerprint>,
) -> Result<(), Refusal> {
    match record_is_foreign(body, identity) {
        Some(false) => Ok(()),
        Some(true) => Err(Refusal::RecordForeign {
            why: "identity: the record belongs to a different target — it must not be \
                  cleaned up or replayed for this target"
                .to_owned(),
        }),
        None => Err(Refusal::IdentityUnprovable {
            why: "the current target exposes no comparable identity, so record ownership \
                  cannot be certified"
                .to_owned(),
        }),
    }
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
/// （`observe::new::prior_from_decoded`）都用 `record::torn_tail_is_resumable`
/// 判同一件事，这里沿用同一判据，避免同一份残尾在两个层里得出相反结论。
fn decode_for_display(
    bytes: &[u8],
) -> Result<(diskedit_core::record::DecodedPrefix, bool), diskedit_core::record::RecordError> {
    use diskedit_core::record::{RecordError, decode_prefix, torn_tail_is_resumable};
    let decoded = decode_prefix(bytes)?;
    if decoded.trailing == 0 {
        return Ok((decoded, false));
    }
    if torn_tail_is_resumable(&decoded.frames) && decoded.tail_is_single_truncated_frame {
        return Ok((decoded, true));
    }
    Err(RecordError::IncompleteTail)
}

/// `verify`/`show` 与列表使用同一分类：完整非 DREC magic 是外来格式，只有
/// DREC 记录的结构损坏才是 `RecordDamaged`。
fn decode_refusal(bytes: &[u8], error: &diskedit_core::record::RecordError) -> Refusal {
    let why = damage(error);
    if has_foreign_magic(bytes) {
        Refusal::RecordForeign { why }
    } else {
        Refusal::RecordDamaged { why }
    }
}

/// 生成解码失败的具体人工处理说明；非 DREC 的外来格式由调用方另归 `RecordForeign`。
fn damage(error: &diskedit_core::record::RecordError) -> String {
    use diskedit_core::record::RecordError;
    match error {
        RecordError::ForeignFormat { .. } => {
            "format: the record magic is not recognized as DREC, so the record is foreign and \
             was not decoded — keep it for manual inspection, or use `diskedit release` to \
             archive it as `record.<N>.abandoned`; no write may adopt or overwrite it"
                .to_owned()
        }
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
        RecordError::PayloadTooLarge(_)
        | RecordError::FrameSequence { .. }
        | RecordError::UnknownFrameKind(_)
        | RecordError::ReservedFrameFlags(_)
        | RecordError::FramesAfterTerminal
        | RecordError::TooManyFrames
        | RecordError::IntentTooLong
        | RecordError::TooManyRegions
        | RecordError::PreimageLengthMismatch
        | RecordError::PostimageLengthMismatch
        | RecordError::PreimageTooLarge
        | RecordError::ZeroLengthPreimage
        | RecordError::ReservedFingerprintFlags(_)
        | RecordError::RegionOverlap
        | RecordError::OverlappingPreimages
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

fn entry(path: &Path, bytes: &[u8], foreign: Option<String>) -> RecordEntry {
    let (state, decoded) = match decode_for_display(bytes) {
        Ok((prefix, resumable)) => {
            let summary = decode_summary(&prefix.body, resumable);
            match foreign {
                Some(why) => (RecordEntryState::Foreign, format!("{summary}; {why}")),
                None => (RecordEntryState::Valid, summary),
            }
        }
        Err(error) => {
            use diskedit_core::record::RecordError;
            let foreign = has_foreign_magic(bytes);
            let state = if foreign {
                RecordEntryState::Foreign
            } else {
                match error {
                    RecordError::ForeignFormat { .. } => {
                        unreachable!("foreign magic was handled above")
                    }
                    RecordError::TooShort { .. }
                    | RecordError::HeaderCrcMismatch
                    | RecordError::PayloadCrcMismatch
                    | RecordError::BodyCrcMismatch
                    | RecordError::IncompletePrefix
                    | RecordError::IncompleteTail
                    | RecordError::FrameCrcMismatch { .. }
                    | RecordError::RegionDigestMismatch
                    | RecordError::PayloadTooLarge(_)
                    | RecordError::FrameSequence { .. }
                    | RecordError::UnknownFrameKind(_)
                    | RecordError::ReservedFrameFlags(_)
                    | RecordError::FramesAfterTerminal
                    | RecordError::TooManyFrames
                    | RecordError::IntentTooLong
                    | RecordError::TooManyRegions
                    | RecordError::PreimageLengthMismatch
                    | RecordError::PostimageLengthMismatch
                    | RecordError::PreimageTooLarge
                    | RecordError::ZeroLengthPreimage
                    | RecordError::ReservedFingerprintFlags(_)
                    | RecordError::RegionOverlap
                    | RecordError::OverlappingPreimages
                    | RecordError::RegionGeometry { .. } => RecordEntryState::Damaged,
                }
            };
            let summary = if foreign {
                "record has a foreign format"
            } else {
                "record is unreadable/damaged"
            };
            (state, format!("{summary}: {error:?}"))
        }
    };
    RecordEntry {
        id: Some(record_id(bytes)),
        path: path.to_path_buf(),
        bytes: Some(bytes.len() as u64),
        state,
        damaged: state.damaged(),
        decoded,
    }
}

fn unavailable_entry(path: &Path, state: RecordEntryState, why: &str) -> RecordEntry {
    RecordEntry {
        id: None,
        path: path.to_path_buf(),
        bytes: None,
        state,
        damaged: state.damaged(),
        decoded: why.to_owned(),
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
    use std::path::{Path, PathBuf};

    use diskedit_core::fingerprint::Fingerprint;
    use diskedit_core::record::{
        Disposition, Frame, FrameKind, RecordBody, RecordError, RecoveryExpectation,
        RelocationSpec, encode, encode_frame, length_generation, recover,
    };

    use super::{RecordEntryState, ScannedRecord, decode_for_display, record_id, scan_with};
    use crate::app::decide::{Decision, Report};
    use crate::app::observe::records::has_foreign_magic;
    use crate::app::report::{json, text};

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
                sectors: 1024,
                dest_lba: 8192,
                chunk: 64 * 512,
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

    /// 旧追加格式中写到一半的帧：与长度字段损坏在字节上不可区分。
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

    fn scanned_report(
        records: &[ScannedRecord],
        listing_complete: bool,
    ) -> crate::app::decide::report_value::RecordsReport {
        let Decision::Report { report, .. } =
            scan_with(Path::new("/state"), records, listing_complete)
        else {
            panic!("扫描必须给出报告");
        };
        let Report::Records(report) = report else {
            panic!("报告类型必须是 records");
        };
        report
    }

    #[test]
    fn damaged_and_unreadable_entries_stay_visible_and_incomplete_reads_mark_the_report() {
        let records = [
            ScannedRecord::Contents {
                path: PathBuf::from("/state/a/record"),
                bytes: b"DREC damaged payload".to_vec(),
            },
            ScannedRecord::Unreadable {
                path: PathBuf::from("/state/b/record"),
                why: "permission denied".to_owned(),
            },
            ScannedRecord::NotRecoveryFile {
                path: PathBuf::from("/state/c/record"),
            },
        ];
        let report = scanned_report(&records, true);
        assert!(!report.complete, "任一条目读取失败都不是完整读取");
        assert_eq!(report.records.len(), 3, "不得删除损坏或不可读行");
        assert!(report.records.iter().all(|entry| entry.damaged));
        assert_eq!(report.records[0].state, RecordEntryState::Damaged);
        assert_eq!(report.records[1].state, RecordEntryState::Unreadable);
        assert_eq!(report.records[2].state, RecordEntryState::NotRecoveryFile);
        let json = json::records(&report);
        let value: serde_json::Value = serde_json::from_str(&json).expect("记录 JSON 可解析");
        assert_eq!(value["complete"], false);
        assert!(
            value["error"]
                .as_str()
                .is_some_and(|error| error.contains("permission denied")),
            "部分读取失败必须给出顶层 error：{value}"
        );
        assert_eq!(value["records"].as_array().expect("数组").len(), 3);
        assert_eq!(value["records"][0]["damaged"], true);
        assert_eq!(value["records"][0]["state"], "damaged");
        assert!(value["records"][1]["id"].is_null());
        assert!(value["records"][1]["bytes"].is_null());
        let line = text::record_entry(&report.records[0]);
        assert!(line.contains("damaged=true"), "{line}");
        assert!(line.contains("state=damaged"), "{line}");
    }

    #[test]
    fn an_interrupted_directory_walk_is_incomplete_even_when_every_selected_file_reads() {
        let records = [ScannedRecord::Contents {
            path: PathBuf::from("/state/a/record"),
            bytes: b"not a record".to_vec(),
        }];
        let report = scanned_report(&records, false);
        assert!(!report.complete, "目录遍历提前停止必须为 false");
        assert_eq!(report.records.len(), 1, "已发现条目仍需保留");
        assert!(report.error.is_none(), "目录遍历错误不冒充条目读取错误");
        let interrupted_json = json::records(&report);
        let interrupted: serde_json::Value =
            serde_json::from_str(&interrupted_json).expect("记录 JSON 可解析");
        assert!(interrupted.get("error").is_none());
        let complete = scanned_report(&[], true);
        assert!(complete.complete, "完整遍历且无条目读取失败才为 true");
    }

    #[test]
    fn non_drec_is_foreign_for_verify_and_show_too() {
        for len in [4, 8, 16, 200] {
            let bytes = vec![b'Z'; len];
            assert!(has_foreign_magic(&bytes), "{len}-byte foreign prefix");
        }
        assert!(!has_foreign_magic(b"DREC"));
        assert!(!has_foreign_magic(b"Z"));
        let bytes = b"ZZZZ\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00".to_vec();
        let id = record_id(&bytes);
        let snapshot = crate::app::observe::RecordSnapshot {
            target: crate::app::observe::TargetFacts {
                display: "disk.img".to_owned(),
                path: PathBuf::from("disk.img"),
                bytes: TOTAL_BYTES,
                kind: crate::platform::TargetKind::File,
                geometry: crate::app::observe::GeometryContext::fixed(
                    512,
                    crate::app::observe::SectorSource::ImageDefault,
                )
                .expect("测试扇区应合法"),
                identity: Some(TARGET),
                is_partition_node: None,
            },
            record: crate::app::observe::records::RecordState {
                directory: Some(PathBuf::from("/state/images/x")),
                directory_exists: true,
                file: Some(PathBuf::from("/state/images/x/record")),
                bytes: Some(bytes),
                unavailable: None,
            },
        };
        assert!(matches!(
            super::verify(&snapshot, &id),
            Decision::Refuse(crate::app::decide::Refusal::RecordForeign { .. })
        ));
        let site = crate::app::observe::RecordSiteSnapshot {
            target: snapshot.target,
            record: snapshot.record,
            occupancy: crate::platform::Occupancy::Idle,
        };
        assert!(matches!(
            super::show(&site),
            Decision::Refuse(crate::app::decide::Refusal::RecordForeign { .. })
        ));
    }

    #[test]
    fn record_id_is_the_sha256_prefix_of_the_record_bytes() {
        assert_eq!(record_id(b"abc"), "ba7816bf8f01cfea414140de5dae2223");
        assert_eq!(record_id(b""), "e3b0c44298fc1c149afbf4c8996fb924");
    }
}
