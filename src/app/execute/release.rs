//! `release` 的唯一执行器：持锁、锁内重探身份、归档记录。
//!
//! 放弃不写目标字节：记录同目录归档为 `record.<N>.abandoned`，编号顺延
//! 不覆盖。锁内现场与错误归档与 `undo` 共用。

use std::path::Path;

use super::attempt::{ExecutionAttempt, RecoveryCompletion};
use super::undo::{prepare, remove_record_if_matches};
use super::{ExecError, Outcome, SettledRecovery};
use crate::app::decide::ConfirmedPlan;
use crate::app::observe::RecoverMode;
use crate::platform::{Platform, PlatformError};

/// 归档文件名的前缀：`record.<N>.abandoned`，编号顺延且不覆盖。
const ABANDONED_PREFIX: &str = "record.";

/// 执行一份已确认的放弃计划。
pub fn run(platform: &dyn Platform, target: &Path, plan: &ConfirmedPlan) -> Outcome {
    let mut attempt = ExecutionAttempt::begin(plan);
    match execute(platform, target, plan, &mut attempt) {
        Ok(RecoveryCompletion::Settled(settled)) => attempt.settled_recovery(settled),
        Ok(RecoveryCompletion::Absent(reason)) => attempt.recovery_absent(reason),
        Err(error) => attempt.fail_recovery(error),
    }
}

fn execute(
    platform: &dyn Platform,
    target: &Path,
    plan: &ConfirmedPlan,
    attempt: &mut ExecutionAttempt,
) -> Result<RecoveryCompletion, ExecError> {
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
            return Err(ExecError::InvalidPlan(
                "the plan asks for a rollback, not a release".to_owned(),
            ));
        }
    };
    let identity = plan.identity();
    let site = prepare(platform, target, plan)?;
    let Some(bytes) = site.bytes else {
        return Ok(RecoveryCompletion::Absent(format!(
            "not executed: no recovery record at {} under the lock",
            site.file.display()
        )));
    };
    let total_bytes = platform
        .open_target_read_only(target)
        .map_err(ExecError::from)?
        .len();
    release(
        platform,
        &site.directory,
        &site.file,
        bytes,
        diskedit_core::record::RecoveryExpectation::new(identity, total_bytes),
        discard_replay,
        attempt,
    )
}

/// 锁内放弃记录：记录先重跑 `admit_release` 准入，再归档；目标字节不变。
fn release(
    platform: &dyn Platform,
    directory: &Path,
    file: &Path,
    bytes: Vec<u8>,
    expectation: diskedit_core::record::RecoveryExpectation,
    discard_replay: bool,
    attempt: &mut ExecutionAttempt,
) -> Result<RecoveryCompletion, ExecError> {
    // 锁内重读的记录可能已不是判定时看到的那一份：释放准入在这里重跑一遍。
    let plan = diskedit_core::record::recover(&bytes, expectation);
    if let Err(block) = crate::app::recovery::admit_release(plan, discard_replay) {
        return Err(ExecError::Record(
            block.describe(&file.display().to_string()),
        ));
    }
    abandon(platform, directory, file, &bytes).map_err(|error| match error {
        AbandonError::BeforeArchive(error) => error,
        AbandonError::ArchiveUncertain { archived, error } => {
            // 归档写入结果不确定：可能已经产生归档副作用，按待恢复归档。
            attempt.note_write_uncertain();
            ExecError::WithContext {
                primary: Box::new(error),
                context: format!(
                    "the archive name {} has an uncertain state and the original record {} \
                     still needs checking; inspect both record files before retrying",
                    archived.display(),
                    file.display()
                ),
            }
        }
        AbandonError::AfterArchive { archived, error } => {
            // 归档已落盘但原记录未清理：归档副作用已经发生，按待恢复归档。
            attempt.note_write_issued();
            ExecError::WithContext {
                primary: Box::new(error),
                context: format!(
                    "the record was archived to {} but the original {} could not be removed; \
                     inspect both record files before retrying",
                    archived.display(),
                    file.display()
                ),
            }
        }
    })?;
    Ok(RecoveryCompletion::Settled(SettledRecovery::Released {
        discard_replay,
    }))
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
        match platform.create_record(&candidate, bytes) {
            Ok(()) => break candidate,
            Err(error) if error.kind() == Some(std::io::ErrorKind::AlreadyExists) => {}
            Err(error) => {
                let error = ExecError::from(error);
                if matches!(
                    &error,
                    ExecError::Platform(PlatformError::RecordStateUncertain { .. })
                ) {
                    return Err(AbandonError::ArchiveUncertain {
                        archived: candidate,
                        error,
                    });
                }
                return Err(AbandonError::BeforeArchive(error));
            }
        }
        number += 1;
        if number == u64::MAX {
            return Err(AbandonError::BeforeArchive(ExecError::Record(
                "cannot find a free abandoned name".to_owned(),
            )));
        }
    };
    remove_record_if_matches(platform, file, bytes).map_err(|error| {
        AbandonError::AfterArchive {
            archived: archived.clone(),
            error,
        }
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

    fn release_plan(bytes: &[u8]) -> ConfirmedPlan {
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
            crate::app::decide::RecordBinding::for_record(IDENTITY, bytes),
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

        let outcome = run(&memory, Path::new("memory"), &release_plan(&record));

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

        let outcome = run(&memory, Path::new("memory"), &release_plan(&record));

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

    /// 归档写入成功后改写原记录，模拟归档与删除之间的外部写者。
    struct MutatingPlatform {
        inner: FakePlatform,
        record: PathBuf,
        archived: PathBuf,
        replacement: Vec<u8>,
    }

    impl crate::platform::RecordStore for MutatingPlatform {
        fn state_root(&self) -> Option<PathBuf> {
            self.inner.state_root()
        }

        fn is_directory(&self, path: &Path) -> bool {
            crate::platform::RecordStore::is_directory(&self.inner, path)
        }

        fn list_record_entries(
            &self,
            root: &Path,
            name: &str,
        ) -> crate::platform::PlatformResult<crate::platform::RecordListing> {
            self.inner.list_record_entries(root, name)
        }

        fn read_record(
            &self,
            path: &Path,
        ) -> crate::platform::PlatformResult<crate::platform::RecordEntry> {
            self.inner.read_record(path)
        }

        fn write_record(&self, path: &Path, bytes: &[u8]) -> crate::platform::PlatformResult<()> {
            self.inner.write_record(path, bytes)?;
            if path == self.archived {
                self.inner
                    .files
                    .lock()
                    .unwrap()
                    .insert(self.record.clone(), self.replacement.clone());
            }
            Ok(())
        }

        fn create_record(&self, path: &Path, bytes: &[u8]) -> crate::platform::PlatformResult<()> {
            self.inner.create_record(path, bytes)?;
            if path == self.archived {
                self.inner
                    .files
                    .lock()
                    .unwrap()
                    .insert(self.record.clone(), self.replacement.clone());
            }
            Ok(())
        }

        fn remove_record(&self, path: &Path) -> crate::platform::PlatformResult<()> {
            self.inner.remove_record(path)
        }

        fn rename_record(&self, from: &Path, to: &Path) -> crate::platform::PlatformResult<()> {
            self.inner.rename_record(from, to)
        }

        fn lock_state(
            &self,
            path: &Path,
        ) -> crate::platform::PlatformResult<Box<dyn crate::platform::StateLock>> {
            self.inner.lock_state(path)
        }
    }

    impl crate::platform::ToolRunner for MutatingPlatform {
        fn check_arguments(&self, program: diskedit_core::fs::Program) -> &'static [&'static str] {
            self.inner.check_arguments(program)
        }

        fn run(
            &self,
            program: diskedit_core::fs::Program,
            args: &[String],
            deadline: std::time::Duration,
        ) -> crate::platform::Launched<crate::platform::ToolRun> {
            crate::platform::ToolRunner::run(&self.inner, program, args, deadline)
        }

        fn tool_available(&self, program: diskedit_core::fs::Program) -> bool {
            crate::platform::ToolRunner::tool_available(&self.inner, program)
        }

        fn tool_name(&self, program: diskedit_core::fs::Program) -> &'static str {
            self.inner.tool_name(program)
        }

        fn entropy(&self, len: usize) -> crate::platform::PlatformResult<Vec<u8>> {
            self.inner.entropy(len)
        }
    }

    impl crate::platform::TargetIo for MutatingPlatform {
        fn open_target(
            &self,
            path: &Path,
        ) -> crate::platform::PlatformResult<Box<dyn crate::platform::TargetHandle>> {
            self.inner.open_target(path)
        }

        fn open_target_read_only(
            &self,
            path: &Path,
        ) -> crate::platform::PlatformResult<Box<dyn crate::platform::TargetHandle>> {
            self.inner.open_target_read_only(path)
        }

        fn open_target_direct(
            &self,
            path: &Path,
        ) -> crate::platform::PlatformResult<Box<dyn crate::platform::TargetHandle>> {
            self.inner.open_target_direct(path)
        }

        fn path_kind(&self, path: &Path) -> crate::platform::TargetKind {
            self.inner.path_kind(path)
        }

        fn partition_node_probe(&self, path: &Path) -> crate::platform::PlatformResult<bool> {
            self.inner.partition_node_probe(path)
        }

        fn partition_node_probe_handle(
            &self,
            handle: &dyn crate::platform::TargetHandle,
        ) -> crate::platform::PlatformResult<bool> {
            self.inner.partition_node_probe_handle(handle)
        }

        fn identity(
            &self,
            path: &Path,
        ) -> crate::platform::PlatformResult<diskedit_core::fingerprint::Fingerprint> {
            self.inner.identity(path)
        }

        fn compare_devices(&self, target: &Path, reported: &Path) -> crate::platform::DeviceMatch {
            self.inner.compare_devices(target, reported)
        }
    }

    impl crate::platform::OccupancyProbe for MutatingPlatform {
        fn occupancy(
            &self,
            path: &Path,
        ) -> crate::platform::PlatformResult<crate::platform::Occupancy> {
            self.inner.occupancy(path)
        }

        fn occupancy_for_lvm(
            &self,
            path: &Path,
        ) -> crate::platform::PlatformResult<crate::platform::Occupancy> {
            self.inner.occupancy_for_lvm(path)
        }

        fn occupancy_attached_to(
            &self,
            path: &Path,
            handle: &dyn crate::platform::TargetHandle,
            request: crate::platform::OccupancyRequest,
        ) -> crate::platform::PlatformResult<crate::platform::Occupancy> {
            self.inner.occupancy_attached_to(path, handle, request)
        }

        fn partition_occupancy(
            &self,
            disk: &Path,
            number: u32,
        ) -> crate::platform::PlatformResult<crate::platform::Occupancy> {
            self.inner.partition_occupancy(disk, number)
        }

        fn minimum_content_bytes(
            &self,
            path: &Path,
        ) -> crate::platform::PlatformResult<Option<u64>> {
            self.inner.minimum_content_bytes(path)
        }

        fn content_occupancy_at(
            &self,
            path: &Path,
            offset: u64,
        ) -> crate::platform::PlatformResult<crate::platform::Occupancy> {
            self.inner.content_occupancy_at(path, offset)
        }
    }

    impl crate::platform::MountControl for MutatingPlatform {
        fn filesystem_ready(&self, path: &Path) -> bool {
            crate::platform::MountControl::filesystem_ready(&self.inner, path)
        }

        fn mount_facts(
            &self,
            path: &Path,
        ) -> crate::platform::PlatformResult<crate::platform::MountFacts> {
            self.inner.mount_facts(path)
        }

        fn device_mount_point(
            &self,
            device: &Path,
        ) -> crate::platform::PlatformResult<Option<std::path::PathBuf>> {
            self.inner.device_mount_point(device)
        }

        fn verify_online_mount_device(
            &self,
            facts: &crate::platform::MountedFacts,
            disk_rdev: Option<u64>,
        ) -> crate::platform::PlatformResult<()> {
            self.inner.verify_online_mount_device(facts, disk_rdev)
        }

        fn partition_mount(
            &self,
            disk: &Path,
            partition: u32,
        ) -> crate::platform::PlatformResult<crate::platform::PartitionMount> {
            self.inner.partition_mount(disk, partition)
        }

        fn swap_active(
            &self,
            disk: &Path,
            partition: u32,
        ) -> crate::platform::PlatformResult<bool> {
            self.inner.swap_active(disk, partition)
        }

        fn resize_partition_live(
            &self,
            disk: &Path,
            partition: u32,
            start_bytes: u64,
            len_bytes: u64,
            expected: diskedit_core::fingerprint::Fingerprint,
        ) -> crate::platform::PlatformResult<()> {
            self.inner
                .resize_partition_live(disk, partition, start_bytes, len_bytes, expected)
        }

        fn kernel_partition(
            &self,
            disk: &Path,
            partition: u32,
        ) -> crate::platform::PlatformResult<Option<(u64, u64)>> {
            self.inner.kernel_partition(disk, partition)
        }

        fn kernel_partitions(&self, disk: &Path) -> crate::platform::PlatformResult<Vec<u32>> {
            self.inner.kernel_partitions(disk)
        }

        fn bind_loop(
            &self,
            path: &Path,
            offset: u64,
            len: u64,
        ) -> crate::platform::Launched<crate::platform::LoopBindOutcome> {
            crate::platform::MountControl::bind_loop(&self.inner, path, offset, len)
        }

        fn release_loop(
            &self,
            binding: crate::platform::LoopBinding,
        ) -> crate::platform::PlatformResult<()> {
            crate::platform::MountControl::release_loop(&self.inner, binding)
        }

        fn verify_loop_binding(
            &self,
            binding: &crate::platform::LoopBinding,
            target: &Path,
            expected_target: diskedit_core::fingerprint::Fingerprint,
            offset: u64,
            len: u64,
        ) -> crate::platform::PlatformResult<()> {
            self.inner
                .verify_loop_binding(binding, target, expected_target, offset, len)
        }

        fn open_verified_partition(
            &self,
            disk: &Path,
            expected_disk_rdev: Option<u64>,
            partition: u32,
            start: u64,
            len: u64,
        ) -> crate::platform::PlatformResult<PathBuf> {
            self.inner
                .open_verified_partition(disk, expected_disk_rdev, partition, start, len)
        }

        fn partition_device(
            &self,
            disk: &Path,
            number: u32,
        ) -> crate::platform::PlatformResult<PathBuf> {
            self.inner.partition_device(disk, number)
        }
    }

    impl crate::platform::HostEnvironment for MutatingPlatform {
        fn carrier(
            &self,
        ) -> crate::platform::PlatformResult<Option<Box<dyn crate::platform::Carrier>>> {
            self.inner.carrier()
        }

        fn create_directory_all(&self, path: &Path) -> crate::platform::PlatformResult<()> {
            self.inner.create_directory_all(path)
        }

        fn remove_directory(&self, path: &Path) -> crate::platform::PlatformResult<()> {
            self.inner.remove_directory(path)
        }

        fn remove_directory_tree(&self, path: &Path) -> crate::platform::PlatformResult<()> {
            self.inner.remove_directory_tree(path)
        }

        fn temporary_directory(&self, tag: &str) -> crate::platform::PlatformResult<PathBuf> {
            self.inner.temporary_directory(tag)
        }
    }

    impl crate::platform::PlatformRole for MutatingPlatform {}
    impl crate::platform::Platform for MutatingPlatform {}

    #[test]
    fn a_record_changed_after_archiving_is_refused_and_needs_recovery() {
        let original = vec![0xAAu8; SECTOR];
        let memory = FakePlatform::with_target(vec![0x55u8; SECTOR]);
        let record = record_bytes(&memory, &[first_preimage_frame(&original)]);
        put(&memory, &record_path(), record.clone());
        let archive_path = record_path().with_file_name("record.1.abandoned");
        let replacement = vec![0xEEu8; 8];
        let platform = MutatingPlatform {
            inner: memory,
            record: record_path(),
            archived: archive_path.clone(),
            replacement: replacement.clone(),
        };

        let outcome = run(&platform, Path::new("memory"), &release_plan(&record));

        assert_eq!(
            outcome.state(),
            ExecutionState::NeedsRecovery,
            "{outcome:?}"
        );
        assert_eq!(outcome.failure(), Some(FailureKind::NeedsRecovery));
        assert_eq!(
            get(&platform.inner, &record_path()),
            Some(replacement),
            "被外部改写的原记录必须保留，不得删除"
        );
        assert_eq!(
            get(&platform.inner, &archive_path),
            Some(record),
            "归档副本必须是 prepare 时读到的记录"
        );
        assert!(
            !platform
                .inner
                .events
                .lock()
                .unwrap()
                .contains(&"record-remove"),
            "比对不一致时不得删除原记录"
        );
        assert_eq!(platform.inner.target_bytes().as_slice(), &[0x55u8; SECTOR]);
        let reason = outcome.reason().expect("保留失败原因");
        assert!(reason.contains("record.1.abandoned"), "{reason}");
    }

    #[test]
    fn a_record_replaced_after_confirmation_is_not_archived_or_removed() {
        let original = vec![0xAAu8; SECTOR];
        let memory = FakePlatform::with_target(vec![0x55u8; SECTOR]);
        let record = record_bytes(&memory, &[first_preimage_frame(&original)]);
        put(&memory, &record_path(), record.clone());
        let plan = release_plan(&record);
        let replacement = b"replacement-record".to_vec();
        put(&memory, &record_path(), replacement.clone());

        let outcome = run(&memory, Path::new("memory"), &plan);

        assert_eq!(
            outcome.recovery(),
            Some(crate::app::execute::RecoveryResult::Changed),
            "{outcome:?}"
        );
        assert_eq!(outcome.state(), ExecutionState::Unwritten);
        assert_eq!(get(&memory, &record_path()), Some(replacement));
        assert_eq!(
            get(&memory, &record_path().with_file_name("record.1.abandoned")),
            None
        );
        assert!(!memory.events.lock().unwrap().contains(&"record-remove"));
        assert_eq!(memory.target_bytes().as_slice(), &[0x55u8; SECTOR]);
    }

    #[test]
    fn a_record_missing_under_the_lock_is_reported_absent_without_archive() {
        let original = vec![0xAAu8; SECTOR];
        let memory = FakePlatform::with_target(vec![0x55u8; SECTOR]);
        let record = record_bytes(&memory, &[first_preimage_frame(&original)]);
        put(&memory, &record_path(), record.clone());
        let plan = release_plan(&record);
        memory.files.lock().unwrap().remove(&record_path());

        let outcome = run(&memory, Path::new("memory"), &plan);

        assert_eq!(
            outcome.recovery(),
            Some(crate::app::execute::RecoveryResult::Absent),
            "{outcome:?}"
        );
        assert_eq!(outcome.state(), ExecutionState::Unwritten);
        assert!(
            outcome
                .reason()
                .is_some_and(|why| why.contains("not executed")),
            "{:?}",
            outcome.reason()
        );
        assert_eq!(
            get(&memory, &record_path().with_file_name("record.1.abandoned")),
            None
        );
        assert_eq!(memory.target_bytes().as_slice(), &[0x55u8; SECTOR]);
    }

    #[test]
    fn an_unchanged_record_is_archived_and_removed() {
        let original = vec![0xAAu8; SECTOR];
        let memory = FakePlatform::with_target(vec![0x55u8; SECTOR]);
        let record = record_bytes(&memory, &[first_preimage_frame(&original)]);
        put(&memory, &record_path(), record.clone());

        let outcome = run(&memory, Path::new("memory"), &release_plan(&record));

        assert_eq!(outcome.state(), ExecutionState::Committed, "{outcome:?}");
        assert_eq!(get(&memory, &record_path()), None);
        assert_eq!(
            get(&memory, &record_path().with_file_name("record.1.abandoned")),
            Some(record)
        );
        assert!(
            memory.events.lock().unwrap().contains(&"record-remove"),
            "一致时应删除原记录"
        );
        assert_eq!(memory.target_bytes().as_slice(), &[0x55u8; SECTOR]);
    }
}
