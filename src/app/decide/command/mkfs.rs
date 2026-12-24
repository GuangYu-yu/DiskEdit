//! `mkfs` 的判定：确认分区可写、内容能力允许，然后把建卷交给外部程序。
//!
//! 建卷不写分区表，只改写分区内容；因此计划里只有一步 `MakeFilesystem`，
//! 执行器负责把它翻成按家族挑选的工具调用与残留签名清理。

use diskedit_core::fs::{FsLabel, LabelChannel, Support, Verb, catalog, mkfs_programs};

use crate::app::observe::{Command, FilesystemSnapshot, Request};

use super::super::plan::step::{Step, StepKind};
use super::super::{Decision, Refusal};
use super::filesystem::{admission, finish, identity, region, selected};

/// 判定 `mkfs`。
///
/// 本步不探测分区内既有文件系统或数据，建卷直接覆盖分区内容。早期拒绝附带盘上
/// 已有的未收尾恢复记录上下文，不隐去记录事实。
// accepted-residual: D-MKFS — 建卷不探测分区既有内容，直接覆盖；可观察行为是目标分区原有数据不可恢复。
pub fn decide(snapshot: &FilesystemSnapshot, request: &Request) -> Decision {
    let path = super::filesystem::record_path(snapshot);
    let prior = super::super::prior_admission(&snapshot.prior, || path.clone());
    let decision = decide_inner(snapshot, request);
    super::super::with_prior_record_context(
        prior,
        snapshot.record.bytes.as_deref(),
        snapshot.target.bytes,
        &path,
        decision,
    )
}

fn decide_inner(snapshot: &FilesystemSnapshot, request: &Request) -> Decision {
    let Command::Mkfs {
        filesystem, label, ..
    } = request.command()
    else {
        return Decision::Refuse(Refusal::TableEdit {
            why: "mkfs reached with a different command".to_owned(),
        });
    };
    let partition = match selected(snapshot) {
        Ok(partition) => partition,
        Err(refusal) => return Decision::Refuse(refusal),
    };
    if let Some(refusal) = admission(snapshot, "mkfs") {
        return Decision::Refuse(refusal);
    }
    let fingerprint = match identity(snapshot) {
        Ok(identity) => identity,
        Err(refusal) => return Decision::Refuse(refusal),
    };
    let identity = match super::super::write_identity(fingerprint) {
        Ok(identity) => identity,
        Err(refusal) => return Decision::Refuse(refusal),
    };
    match catalog::profile(filesystem.content()).support(Verb::Mkfs) {
        Support::Tools(_) => {}
        Support::Unsupported(why) => {
            return Decision::Refuse(Refusal::ContentUnsupported {
                what: format!("mkfs {}", filesystem.as_str()),
                why: why.to_owned(),
            });
        }
        Support::NotApplicable => {
            return Decision::Refuse(Refusal::ContentUnsupported {
                what: format!("mkfs {}", filesystem.as_str()),
                why: "this content kind has no volume to create".to_owned(),
            });
        }
    }
    let label_admission = label
        .as_deref()
        .map(|text| FsLabel::new(LabelChannel::Mkfs, filesystem.content(), text))
        .transpose();
    // 工具存在性按 `MakeFilesystem::required_programs` 同一程序清单核对（含带标签时的
    // 标签回读程序）；缺工具按 `ToolMissing` 优先于卷标拒绝返回。
    if let Some(program) = mkfs_programs(*filesystem, label.is_some())
        .into_iter()
        .find(|program| {
            !snapshot
                .tools
                .iter()
                .any(|(known, ok)| known == program && *ok)
        })
    {
        return Decision::Refuse(Refusal::ToolMissing { program });
    }
    // 卷标是建卷参数的一部分：准入判据必须在擦除第一个字节之前给出，未准入标签不进入计划。
    let label = match label_admission {
        Ok(label) => label,
        Err(why) => return Decision::Refuse(Refusal::PropertyRefused { why }),
    };
    let kind = StepKind::MakeFilesystem {
        partition: partition.number,
        filesystem: *filesystem,
        label,
    };
    let region = match region(partition) {
        Ok(region) => region,
        Err(refusal) => return Decision::Refuse(refusal),
    };
    let step = Step::new(kind, vec![region]);
    finish(
        snapshot,
        super::filesystem::write_plan(snapshot, vec![step], identity),
        format!(
            "created {} on partition #{} (verify with: diskedit layout {})",
            filesystem.as_str(),
            partition.number,
            snapshot.target.display
        ),
    )
}
