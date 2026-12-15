//! `release` 的唯一执行器：持锁、锁内重探身份、归档记录。
//!
//! 放弃不写目标字节：记录同目录归档为 `record.<N>.abandoned`，编号顺延
//! 不覆盖。锁内现场与错误归档与 `undo` 共用。

use std::path::Path;

use super::undo::prepare;
use super::{ExecError, Outcome, failure};
use crate::app::decide::ConfirmedPlan;
use crate::app::observe::RecoverMode;
use crate::platform::{Platform, PlatformError};

/// 归档文件名的前缀：`record.<N>.abandoned`，编号顺延且不覆盖。
const ABANDONED_PREFIX: &str = "record.";

/// 执行一份已确认的放弃计划。
pub fn run(platform: &dyn Platform, target: &Path, plan: &ConfirmedPlan) -> Outcome {
    match execute(platform, target, plan) {
        Ok(outcome) => outcome,
        Err((error, wrote)) => failure(error, wrote),
    }
}

fn execute(
    platform: &dyn Platform,
    target: &Path,
    plan: &ConfirmedPlan,
) -> Result<Outcome, (ExecError, bool)> {
    let recovery_index = super::single_step_index(plan, "record recovery", |kind| {
        kind.recovery_mode().is_some()
    })?;
    let mode = plan.steps()[recovery_index]
        .kind
        .recovery_mode()
        .expect("按恢复步骤选出");
    let discard_replay = match mode {
        RecoverMode::Release { discard_replay } => discard_replay,
        RecoverMode::Undo | RecoverMode::ReplayTableOnly => {
            return Err((
                ExecError::InvalidPlan("the plan asks for a rollback, not a release".to_owned()),
                false,
            ));
        }
    };
    let identity = plan.identity();
    let site = prepare(platform, target, plan)?;
    let Some(bytes) = site.bytes else {
        return Ok(Outcome::completed());
    };
    let total_bytes = platform
        .open_target_read_only(target)
        .map_err(|error| (ExecError::from(error), false))?
        .len();
    release(
        platform,
        &site.directory,
        &site.file,
        bytes,
        identity,
        discard_replay,
        total_bytes,
    )
}

/// 锁内放弃记录：记录先过四道准入，再归档；目标字节不变。
fn release(
    platform: &dyn Platform,
    directory: &Path,
    file: &Path,
    bytes: Vec<u8>,
    identity: diskedit_core::fingerprint::Fingerprint,
    discard_replay: bool,
    total_bytes: u64,
) -> Result<Outcome, (ExecError, bool)> {
    // 锁内重读的记录可能已不是判定时看到的那一份：四道准入在这里重跑一遍。
    let plan = diskedit_core::record::recover(
        &bytes,
        diskedit_core::record::RecoveryExpectation::new(identity, total_bytes),
    );
    if let Err(block) = crate::app::recovery::admit_release(plan, discard_replay) {
        return Err((
            ExecError::Record(block.describe(&file.display().to_string())),
            false,
        ));
    }
    abandon(platform, directory, file, &bytes).map_err(|error| match error {
        AbandonError::BeforeArchive(error) => (error, false),
        AbandonError::ArchiveUncertain { archived, error } => (
            ExecError::WithContext {
                primary: Box::new(error),
                context: format!(
                    "the archive name {} has an uncertain state and the original record {} \
                     still needs checking; inspect both record files before retrying",
                    archived.display(),
                    file.display()
                ),
            },
            true,
        ),
        AbandonError::AfterArchive { archived, error } => (
            ExecError::WithContext {
                primary: Box::new(error),
                context: format!(
                    "the record was archived to {} but the original {} could not be removed; \
                     inspect both record files before retrying",
                    archived.display(),
                    file.display()
                ),
            },
            true,
        ),
    })?;
    Ok(Outcome::completed())
}

enum AbandonError {
    BeforeArchive(ExecError),
    ArchiveUncertain {
        archived: std::path::PathBuf,
        error: ExecError,
    },
    AfterArchive {
        archived: std::path::PathBuf,
        error: ExecError,
    },
}

/// 放弃：同目录归档为 `record.<N>.abandoned`，编号顺延不覆盖。
fn abandon(
    platform: &dyn Platform,
    directory: &Path,
    file: &Path,
    bytes: &[u8],
) -> Result<(), AbandonError> {
    let mut number = 1u64;
    let archived = loop {
        let candidate = directory.join(format!("{ABANDONED_PREFIX}{number}.abandoned"));
        if crate::app::observe::records::read_bytes(platform, &candidate)
            .map_err(|error| AbandonError::BeforeArchive(ExecError::from(error)))?
            .is_none()
        {
            break candidate;
        }
        number += 1;
        if number == u64::MAX {
            return Err(AbandonError::BeforeArchive(ExecError::Record(
                "cannot find a free abandoned name".to_owned(),
            )));
        }
    };
    platform.write_record(&archived, bytes).map_err(|error| {
        let error = ExecError::from(error);
        if matches!(
            error,
            ExecError::Platform(PlatformError::RecordStateUncertain { .. })
        ) {
            AbandonError::ArchiveUncertain {
                archived: archived.clone(),
                error,
            }
        } else {
            AbandonError::BeforeArchive(error)
        }
    })?;
    platform
        .remove_record(file)
        .map_err(|error| AbandonError::AfterArchive {
            archived: archived.clone(),
            error: ExecError::from(error),
        })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::atomic::Ordering;

    use diskedit_core::record::{Frame, FrameKind, Preimage as RecordPreimage, RecordBody, encode};

    use super::*;
    use crate::app::decide::{OccupancyScope, OccupancySnapshot, Plan, Step, StepKind, confirm};
    use crate::app::execute::digest::Hasher;
    use crate::app::execute::{ExecutionState, FailureKind};
    use crate::app::observe::records::{RECORD_FILE, hex16};
    use crate::platform::testing::{FakePlatform, IDENTITY, SECTOR};

    fn record_path() -> PathBuf {
        PathBuf::from("/state")
            .join("images")
            .join(hex16(IDENTITY))
            .join(RECORD_FILE)
    }

    fn record_bytes(memory: &FakePlatform, frames: &[Frame]) -> Vec<u8> {
        let body = RecordBody {
            target: IDENTITY,
            length_generation: diskedit_core::record::length_generation(
                memory.target_bytes().len() as u64,
            ),
            plan_digest: [0x11; 32],
        };
        encode(&body, frames).expect("记录可编码")
    }

    fn first_preimage_frame(original: &[u8]) -> Frame {
        let mut hasher = Hasher::new();
        hasher.update(original);
        Frame {
            seq: 0,
            kind: FrameKind::Preimage,
            completed: true,
            irreversible: false,
            intent: Vec::new(),
            regions: vec![RecordPreimage {
                offset: 0,
                len: original.len() as u64,
                digest: hasher.finish(),
                data: original.to_vec(),
                after: Vec::new(),
            }],
        }
    }

    fn release_plan() -> ConfirmedPlan {
        let step = Step::new(
            StepKind::RecoverRecords {
                mode: RecoverMode::Release {
                    discard_replay: true,
                },
            },
            Vec::new(),
        );
        let occupancy = OccupancySnapshot {
            scope: OccupancyScope::Target,
            occupancy: crate::platform::Occupancy::Idle,
            partition: None,
            extra_partitions: Vec::new(),
        };
        let plan = Plan::recover_write_with_occupancy(
            vec![step],
            IDENTITY.try_strong().expect("强身份"),
            occupancy,
        )
        .expect("写计划需要强身份");
        let current = diskedit_core::evidence::Observation::known(
            IDENTITY,
            diskedit_core::evidence::Source::new("test"),
        );
        confirm(plan, true, &current).expect("确认应成立")
    }

    fn put(memory: &FakePlatform, path: &Path, bytes: Vec<u8>) {
        memory
            .files
            .lock()
            .unwrap()
            .insert(path.to_path_buf(), bytes);
    }

    fn get(memory: &FakePlatform, path: &Path) -> Option<Vec<u8>> {
        memory.files.lock().unwrap().get(path).cloned()
    }

    #[test]
    fn an_archive_write_with_an_uncertain_state_keeps_both_records_and_needs_recovery() {
        let original = vec![0xAAu8; SECTOR];
        let memory = FakePlatform::with_target(vec![0x55u8; SECTOR]);
        let record = record_bytes(&memory, &[first_preimage_frame(&original)]);
        put(&memory, &record_path(), record.clone());
        memory
            .fail_next_write_uncertain
            .store(true, Ordering::SeqCst);

        let outcome = run(&memory, Path::new("memory"), &release_plan());

        assert_eq!(
            outcome.state(),
            ExecutionState::NeedsRecovery,
            "{outcome:?}"
        );
        assert_eq!(outcome.failure(), Some(FailureKind::NeedsRecovery));
        let original_path = record_path();
        let archive_path = original_path.with_file_name("record.1.abandoned");
        assert_eq!(
            get(&memory, &original_path),
            Some(record.clone()),
            "原记录必须保留，等待人工检查"
        );
        assert_eq!(
            get(&memory, &archive_path),
            Some(record),
            "归档候选名已经落盘，内容与原记录一致"
        );
        let reason = outcome.reason().expect("不确定状态应带原因");
        assert!(reason.contains("uncertain state"), "{reason}");
        assert!(reason.contains("record.1.abandoned"), "{reason}");
        assert!(
            reason.contains(&original_path.display().to_string()),
            "{reason}"
        );
        assert_eq!(memory.target_bytes().as_slice(), &[0x55u8; SECTOR]);
    }

    #[test]
    fn an_archive_write_failure_before_the_rename_stays_unwritten_without_an_archive() {
        let memory = FakePlatform::with_target(vec![0x55u8; SECTOR]);
        let record = record_bytes(&memory, &[first_preimage_frame(&vec![0xAAu8; SECTOR])]);
        put(&memory, &record_path(), record.clone());
        memory.fail_next_write.store(true, Ordering::SeqCst);

        let outcome = run(&memory, Path::new("memory"), &release_plan());

        assert_eq!(outcome.state(), ExecutionState::Unwritten, "{outcome:?}");
        assert_eq!(outcome.failure(), Some(FailureKind::FailedBeforeWrite));
        assert_eq!(get(&memory, &record_path()), Some(record));
        assert_eq!(
            get(&memory, &record_path().with_file_name("record.1.abandoned")),
            None,
            "写前失败不得留下归档"
        );
        assert_eq!(memory.target_bytes().as_slice(), &[0x55u8; SECTOR]);
    }
}
