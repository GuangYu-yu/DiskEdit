//! 唯一写通道：把本步的写入限制在本步声明的区间内。
//!
//! 普通步骤的写入要求 [`Recorded`] 令牌，恢复写入由记录原像授权；两种构造都
//! 要求写前闸凭据。通道核对实际写入句柄与凭据见证的句柄设备号及强身份一致、
//! 区间被声明集合覆盖、长度与区间一致，并记住"写了哪段、写下去的摘要是什么"，
//! 后置核对据此回读比对。原始写原语只在通道内部调用。

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use diskedit_core::fingerprint::Fingerprint;
use diskedit_core::region::{Region, RegionSet};
use diskedit_core::write::{DiskLength, WriteRequest, validate_batch};

use super::ExecError;
use super::attempt::ExecutionAttempt;
use super::digest::{Digest, Hasher, digest};
use super::preflight::GatePass;
use super::token::{Recorded, RegionDigest, SessionId};
use crate::platform::{TargetHandle, TargetIo};

/// 目标屏障已成功的凭据；事务完成帧与提交帧必须持有它。
pub(crate) struct TargetDurable(());

impl TargetDurable {
    #[cfg(test)]
    pub(crate) const fn for_test() -> Self {
        Self(())
    }
}

/// 单次回读的块大小。
const VERIFY_CHUNK: usize = 1 << 20;

/// 当前最终图像中的一段；各段互不重叠，摘要只覆盖该段自身的字节。
#[derive(Clone, Copy)]
struct ExpectedWrite {
    region: Region,
    digest: Digest,
}

/// 一次新写入对既有覆盖段的替换。
struct ExpectedChanges {
    removed: Vec<u64>,
    remainders: Vec<ExpectedWrite>,
}

/// 一步写入的授权事实：令牌、会话、绑定身份、步骤号与声明区间。
///
/// 这些事实在通道构造时逐项对账；收成一个结构让调用方一次交齐，避免把同一组
/// 核对拆成散落的参数。
pub(crate) struct WriteGrant<'a> {
    session: SessionId,
    bound: Fingerprint,
    token: Recorded,
    step: u64,
    declared: &'a [Region],
}

impl<'a> WriteGrant<'a> {
    pub(crate) fn new(
        session: SessionId,
        bound: Fingerprint,
        token: Recorded,
        step: u64,
        declared: &'a [Region],
    ) -> Self {
        Self {
            session,
            bound,
            token,
            step,
            declared,
        }
    }
}

/// 受声明区间约束的写通道。
pub struct WriteChannel<'a> {
    target: &'a mut dyn TargetHandle,
    /// 本次执行的尝试现场：目标写入发出与结果不确定在这里记账。
    attempt: &'a mut ExecutionAttempt,
    declared: RegionSet,
    /// 构造时按值收下的令牌；通道持有它，调用方无法再用同一枚令牌开第二个通道。
    _token: Option<Recorded>,
    /// 写前闸铸造的凭据；通道只认闸里取出的身份与摘要，不另信调用方参数。
    _pass: Option<&'a GatePass>,
    written: Vec<(Region, Digest)>,
    /// 最终写入图像的覆盖关系，按起点有序且互不重叠。
    expected: BTreeMap<u64, ExpectedWrite>,
    /// 自上次成功 `finish` 后新增或拆分出的待回读段起点。
    pending: BTreeSet<u64>,
    writes_done: usize,
    fail_after: Option<usize>,
}

impl<'a> WriteChannel<'a> {
    /// 以本步令牌与声明区间建立通道。
    ///
    /// 令牌按值交入并留在通道里：会话、步骤号、区间摘要三者都要与本次构造一致。
    /// 任何一项不符都说明令牌不属于这一步，通道不会建立。
    pub(crate) fn new(
        target: &'a mut dyn TargetHandle,
        attempt: &'a mut ExecutionAttempt,
        pass: &'a GatePass,
        grant: WriteGrant<'a>,
    ) -> Result<Self, ExecError> {
        let WriteGrant {
            session,
            bound,
            token,
            step,
            declared,
        } = grant;
        if !pass.identity().matches(bound) {
            return Err(ExecError::InvalidPlan(
                "the gate pass does not match the record session's bound identity".to_owned(),
            ));
        }
        pass.verify_witnessed_handle(target)?;
        if token.session() != session {
            return Err(ExecError::InvalidPlan(
                "the write token was minted by a different record session".to_owned(),
            ));
        }
        if token.step() != step {
            return Err(ExecError::InvalidPlan(format!(
                "the write token was minted for step {}, not step {step}",
                token.step()
            )));
        }
        if token.region_digest() != RegionDigest::of(declared).finish() {
            return Err(ExecError::InvalidPlan(
                "the write token does not cover this step's declared regions".to_owned(),
            ));
        }
        Ok(Self {
            target,
            attempt,
            declared: RegionSet::from_regions(declared.iter().copied()),
            _token: Some(token),
            _pass: Some(pass),

            written: Vec::new(),
            expected: BTreeMap::new(),
            pending: BTreeSet::new(),
            writes_done: 0,
            fail_after: None,
        })
    }

    /// 把已由记录摘要验证的续跑前缀纳入最终图像核对，不加入 checkpoint 待读集合。
    pub(super) fn include_confirmed_prefix(
        &mut self,
        written: &[(Region, Digest)],
    ) -> Result<(), ExecError> {
        for (region, _) in written {
            if !self.declared.covers(*region) {
                return Err(ExecError::InvalidPlan(format!(
                    "confirmed prefix region [{}, {}) not declared by this step",
                    region.start(),
                    region.end()
                )));
            }
        }
        self.expected.extend(written.iter().map(|(region, digest)| {
            (
                region.start(),
                ExpectedWrite {
                    region: *region,
                    digest: *digest,
                },
            )
        }));
        Ok(())
    }

    /// 恢复回滚与表区回放专用：`pass` 复核目标身份与占用，记录里的原像帧授权
    /// 具体字节和区间，因此 `_token` 为 `None`。逐条内容准入由恢复执行器负责。
    pub(crate) fn for_recovery(
        target: &'a mut dyn TargetHandle,
        attempt: &'a mut ExecutionAttempt,
        pass: &'a GatePass,
        bound: Fingerprint,
        declared: &[Region],
    ) -> Result<Self, ExecError> {
        if !pass.identity().matches(bound) {
            return Err(ExecError::InvalidPlan(
                "the recovery gate pass does not match the record's bound identity".to_owned(),
            ));
        }
        pass.verify_witnessed_handle(target)?;
        Ok(Self {
            target,
            attempt,
            declared: RegionSet::from_regions(declared.iter().copied()),
            // 恢复令牌是记录里的原像帧；`pass` 证明身份与占用已在写前复核。
            _token: None,
            _pass: Some(pass),
            written: Vec::new(),
            expected: BTreeMap::new(),
            pending: BTreeSet::new(),
            writes_done: 0,
            fail_after: None,
        })
    }

    /// 在第 `writes` 次写入后注入失败；仅测试使用。
    pub fn with_fail_after(mut self, writes: Option<usize>) -> Self {
        self.fail_after = writes;
        self
    }

    pub fn target_len(&self) -> u64 {
        self.target.len()
    }

    /// 读一段原始字节；读取不受声明区间限制。
    pub fn read_exact(&self, offset: u64, len: usize) -> Result<Vec<u8>, ExecError> {
        read_exact_region(&*self.target, offset, len)
    }

    /// 写一段字节；区间必须被本步声明覆盖。
    pub fn write(&mut self, region: Region, bytes: &[u8]) -> Result<(), ExecError> {
        if !self.declared.covers(region) {
            return Err(ExecError::InvalidPlan(format!(
                "write region [{}, {}) not declared by this step",
                region.start(),
                region.end()
            )));
        }
        let request = WriteRequest::from_region_bytes(region, bytes.to_vec())
            .map_err(|error| ExecError::InvalidPlan(error.to_string()))?;
        let disk_len = match self.target.kind() {
            crate::platform::TargetKind::Other => DiskLength::Unknown,
            crate::platform::TargetKind::File | crate::platform::TargetKind::BlockDevice => {
                DiskLength::Known(self.target.len())
            }
        };
        validate_batch(std::slice::from_ref(&request), disk_len, None)
            .map_err(|error| ExecError::InvalidPlan(error.to_string()))?;
        let bytes = request.bytes();
        if let Some(limit) = self.fail_after
            && self.writes_done >= limit
        {
            return Err(ExecError::Injected(
                "write channel interrupted during write".into(),
            ));
        }
        let changes = self.expected_changes(&*self.target, region)?;
        let mut offset = request.offset();
        let mut written_bytes = 0;
        // 底层写原语即将发出：此后目标可能已被改动。
        self.attempt.note_write_issued();
        while written_bytes < bytes.len() {
            let written = match self.target.write_at(offset, &bytes[written_bytes..]) {
                Ok(written) => written,
                // 一旦调用底层写原语，Err 就不能证明本次调用没有产生副作用；
                // 已确认的短写进度同样无法界定后续错误影响了哪些字节。
                Err(error) => {
                    self.attempt.note_write_uncertain();
                    return Err(ExecError::WriteUncertain(error.to_string()));
                }
            };
            // 零进展本身就是异常；即使本区段尚未写出字节，也无法确认磁盘状态，
            // 按不可确认处理。
            if written == 0 {
                self.attempt.note_write_uncertain();
                return Err(ExecError::WriteUncertain(format!(
                    "zero progress writing at {}",
                    offset
                )));
            }
            offset += written as u64;
            written_bytes += written;
        }
        self.writes_done += 1;
        let content_digest = digest(bytes);
        self.written.push((region, content_digest));
        for start in changes.removed {
            self.expected.remove(&start);
            self.pending.remove(&start);
        }
        for entry in changes.remainders {
            self.pending.insert(entry.region.start());
            self.expected.insert(entry.region.start(), entry);
        }
        let entry = ExpectedWrite {
            region,
            digest: content_digest,
        };
        self.pending.insert(region.start());
        self.expected.insert(region.start(), entry);
        Ok(())
    }

    /// 计算新写入会替换的覆盖段。部分覆盖前先核对旧段，再为未被覆盖的
    /// 首尾残余区间生成摘要；不复制或重新哈希整份写数据。
    fn expected_changes(
        &self,
        target: &dyn TargetHandle,
        write: Region,
    ) -> Result<ExpectedChanges, ExecError> {
        let mut removed = Vec::new();
        let mut remainders = Vec::new();
        let first = self
            .expected
            .range(..write.end())
            .next_back()
            .map(|(start, _)| *start);
        let mut current = first;
        while let Some(start) = current {
            let entry = self.expected[&start];
            let old = entry.region;
            if old.end() <= write.start() {
                break;
            }
            current = self
                .expected
                .range(..start)
                .next_back()
                .map(|(previous, _)| *previous);
            removed.push(start);
            if write.start() <= old.start() && old.end() <= write.end() {
                continue;
            }
            remainders.extend(split_region(target, old, entry.digest, write)?);
        }
        Ok(ExpectedChanges {
            removed,
            remainders,
        })
    }

    /// 持久化当前目标并回读最终图像中尚未核对的区间；记录推进只能发生在成功之后。
    pub(crate) fn finish(&mut self) -> Result<TargetDurable, ExecError> {
        self.finish_with(false)
    }

    /// 数据阶段收尾：先执行一次目标 barrier，再回读全部最终覆盖段，包括此前已
    /// checkpoint 的区间。同区间多次写只核对后写覆盖后的最终摘要。
    pub(crate) fn finish_final(&mut self) -> Result<TargetDurable, ExecError> {
        self.finish_with(true)
    }

    fn finish_with(&mut self, full_image: bool) -> Result<TargetDurable, ExecError> {
        let durable = barrier_target(self.target)?;
        let expected = if full_image {
            self.image_digests()
        } else {
            self.pending_digests()
        };
        verify_digests(&*self.target, &expected)?;
        self.pending.clear();
        Ok(durable)
    }

    /// 在写通道存活期间把执行尝试可变地重借给同一次执行的记录会话推进。
    pub(crate) fn attempt(&mut self) -> &mut ExecutionAttempt {
        self.attempt
    }

    /// 已写入的分段及其摘要，保留每次写入供审计与恢复使用。
    pub fn written(&self) -> &[(Region, Digest)] {
        &self.written
    }

    /// 按后写覆盖先写的最终图像回读全部已写区间。
    pub fn verify_written(&self) -> Result<(), ExecError> {
        verify_digests(&*self.target, &self.image_digests())
    }

    fn pending_digests(&self) -> Vec<(Region, Digest)> {
        self.pending
            .iter()
            .filter_map(|start| self.expected.get(start))
            .map(|entry| (entry.region, entry.digest))
            .collect()
    }

    fn image_digests(&self) -> Vec<(Region, Digest)> {
        self.expected
            .values()
            .map(|entry| (entry.region, entry.digest))
            .collect()
    }
}

/// 一次读取旧段，同时验证整段摘要并计算未被覆盖的左右残余摘要。
fn split_region(
    target: &dyn TargetHandle,
    old: Region,
    old_digest: Digest,
    write: Region,
) -> Result<Vec<ExpectedWrite>, ExecError> {
    let left = (old.start() < write.start())
        .then(|| Region::new(old.start(), write.start()).expect("左残余区间有效"));
    let right = (write.end() < old.end())
        .then(|| Region::new(write.end(), old.end()).expect("右残余区间有效"));
    let mut whole = Hasher::new();
    let mut left_hasher = left.map(|_| Hasher::new());
    let mut right_hasher = right.map(|_| Hasher::new());
    let mut offset = old.start();
    let mut remaining = old.len();
    while remaining > 0 {
        let take = remaining.min(VERIFY_CHUNK as u64);
        let take_usize = usize::try_from(take).map_err(|_| {
            ExecError::InvalidPlan("a read-back chunk does not fit this platform".to_owned())
        })?;
        let bytes = read_exact_region(target, offset, take_usize)?;
        whole.update(&bytes);
        for (region, hasher) in [(left, left_hasher.as_mut()), (right, right_hasher.as_mut())] {
            if let (Some(region), Some(hasher)) = (region, hasher) {
                update_intersection(hasher, offset, &bytes, region);
            }
        }
        offset += take;
        remaining -= take;
    }
    if whole.finish() != old_digest {
        return Err(digest_mismatch(old));
    }
    let mut remainders = Vec::with_capacity(2);
    if let (Some(region), Some(hasher)) = (left, left_hasher) {
        remainders.push(ExpectedWrite {
            region,
            digest: hasher.finish(),
        });
    }
    if let (Some(region), Some(hasher)) = (right, right_hasher) {
        remainders.push(ExpectedWrite {
            region,
            digest: hasher.finish(),
        });
    }
    Ok(remainders)
}

/// 只把当前块与 `region` 的交集送入哈希器。
fn update_intersection(hasher: &mut Hasher, chunk_start: u64, bytes: &[u8], region: Region) {
    let chunk_end = chunk_start + bytes.len() as u64;
    let start = chunk_start.max(region.start());
    let end = chunk_end.min(region.end());
    if start >= end {
        return;
    }
    let from = usize::try_from(start - chunk_start).expect("交集起点位于当前读取块内");
    let to = usize::try_from(end - chunk_start).expect("交集终点位于当前读取块内");
    hasher.update(&bytes[from..to]);
}

fn digest_mismatch(region: Region) -> ExecError {
    ExecError::Postcondition(format!(
        "read-back digest mismatch for region [{}, {})",
        region.start(),
        region.end()
    ))
}

/// 读取一个区间并计算内容摘要，读取长度不足时失败。
fn read_digest(target: &dyn TargetHandle, region: Region) -> Result<Digest, ExecError> {
    let mut hasher = Hasher::new();
    let mut offset = region.start();
    let mut remaining = region.len();
    while remaining > 0 {
        let take = remaining.min(VERIFY_CHUNK as u64);
        let take_usize = usize::try_from(take).map_err(|_| {
            ExecError::InvalidPlan("a read-back chunk does not fit this platform".to_owned())
        })?;
        let bytes = read_exact_region(target, offset, take_usize)?;
        hasher.update(&bytes);
        offset += take;
        remaining -= take;
    }
    Ok(hasher.finish())
}

/// 从目标读满 `len` 字节；读到 0 表示对端提前结束。
fn read_exact_region(
    target: &dyn TargetHandle,
    offset: u64,
    len: usize,
) -> Result<Vec<u8>, ExecError> {
    let mut buffer = vec![0u8; len];
    let mut filled = 0;
    while filled < len {
        let read = target
            .read_at(offset + filled as u64, &mut buffer[filled..])
            .map_err(ExecError::from)?;
        if read == 0 {
            return Err(ExecError::Io(format!(
                "read at {} for {} bytes ended early",
                offset, len
            )));
        }
        filled += read;
    }
    Ok(buffer)
}

/// 逐区间回读并与期望摘要比对。
///
/// 只依赖目标句柄的读写，与目标上的文件系统无关：直写与载体写走同一条回读路径。
pub(crate) fn verify_digests(
    target: &dyn TargetHandle,
    expected: &[(Region, Digest)],
) -> Result<(), ExecError> {
    for (region, digest) in expected {
        if read_digest(target, *region)? != *digest {
            return Err(digest_mismatch(*region));
        }
    }
    Ok(())
}

/// 外部写者完成后，经同一目标端口持久化设备，再允许完成帧或提交帧落盘。
pub(crate) fn barrier_target(target: &mut dyn TargetHandle) -> Result<TargetDurable, ExecError> {
    target.barrier()?;
    Ok(TargetDurable(()))
}

pub(crate) fn sync_external_writer<P: TargetIo + ?Sized>(
    platform: &P,
    device: &Path,
) -> Result<TargetDurable, ExecError> {
    let mut handle = platform.open_target(device)?;
    barrier_target(handle.as_mut())
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU64, Ordering};

    use super::*;
    use crate::app::execute::attempt::Exposure;
    use crate::app::execute::transaction::Mint;
    use crate::platform::{PlatformResult, TargetKind};

    /// 长度由外部持有的原子值决定；用来验证通道每次都按此刻长度判上界。
    struct ResizableTarget {
        bytes: Vec<u8>,
        len: Arc<AtomicU64>,
    }

    impl TargetHandle for ResizableTarget {
        fn path(&self) -> &Path {
            Path::new("resizable")
        }

        fn len(&self) -> u64 {
            self.len.load(Ordering::SeqCst)
        }

        fn kind(&self) -> TargetKind {
            TargetKind::File
        }

        fn sector_size(&self) -> Option<u64> {
            Some(512)
        }

        fn raw_fd(&self) -> Option<i32> {
            // 内存测试句柄不持有宿主描述符，不能被载体按继承方式转交。
            None
        }

        fn read_at(&self, offset: u64, buf: &mut [u8]) -> PlatformResult<usize> {
            let start = offset as usize;
            let visible = (self.len() as usize).min(self.bytes.len());
            let end = (start + buf.len()).min(visible);
            if start >= end {
                return Ok(0);
            }
            let n = end - start;
            buf[..n].copy_from_slice(&self.bytes[start..end]);
            Ok(n)
        }

        fn write_at(&mut self, offset: u64, buf: &[u8]) -> PlatformResult<usize> {
            let start = offset as usize;
            let end = (start + buf.len()).min(self.bytes.len());
            if start >= end {
                return Ok(0);
            }
            let n = end - start;
            self.bytes[start..end].copy_from_slice(&buf[..n]);
            Ok(n)
        }

        fn barrier(&mut self) -> PlatformResult<()> {
            Ok(())
        }

        fn refresh_partitions(&mut self) -> PlatformResult<()> {
            Ok(())
        }
    }

    /// 内存目标：只用于验证写通道的边界与回读，不触盘。
    struct MemoryTarget {
        bytes: Vec<u8>,
    }

    impl TargetHandle for MemoryTarget {
        fn path(&self) -> &Path {
            Path::new("memory")
        }

        fn len(&self) -> u64 {
            self.bytes.len() as u64
        }

        fn kind(&self) -> TargetKind {
            TargetKind::File
        }

        fn sector_size(&self) -> Option<u64> {
            Some(512)
        }

        fn raw_fd(&self) -> Option<i32> {
            // 内存测试句柄不持有宿主描述符，不能被载体按继承方式转交。
            None
        }

        fn read_at(&self, offset: u64, buf: &mut [u8]) -> PlatformResult<usize> {
            let start = offset as usize;
            let end = (start + buf.len()).min(self.bytes.len());
            let n = end - start;
            buf[..n].copy_from_slice(&self.bytes[start..end]);
            Ok(n)
        }

        fn write_at(&mut self, offset: u64, buf: &[u8]) -> PlatformResult<usize> {
            let start = offset as usize;
            let end = (start + buf.len()).min(self.bytes.len());
            let n = end - start;
            self.bytes[start..end].copy_from_slice(&buf[..n]);
            Ok(n)
        }

        fn barrier(&mut self) -> PlatformResult<()> {
            Ok(())
        }

        fn refresh_partitions(&mut self) -> PlatformResult<()> {
            Ok(())
        }
    }

    fn token(session: SessionId, step: u64, declared: &[Region]) -> Recorded {
        Recorded::mint(&Mint::for_test(), session, step, declared)
    }

    fn channel<'a>(
        target: &'a mut MemoryTarget,
        pass: &'a GatePass,
        attempt: &'a mut ExecutionAttempt,
        session: SessionId,
        step: u64,
        declared: &'a [Region],
    ) -> Result<WriteChannel<'a>, ExecError> {
        WriteChannel::new(
            target,
            attempt,
            pass,
            WriteGrant::new(
                session,
                Fingerprint::strong([0x42; 32]),
                token(session, step, declared),
                step,
                declared,
            ),
        )
    }

    #[test]
    fn a_write_outside_the_declared_regions_is_rejected() {
        let mut attempt = ExecutionAttempt::for_test();
        let mut target = MemoryTarget {
            bytes: vec![0u8; 4096],
        };
        let declared = [Region::sized(0, 512).expect("区间")];
        let pass = GatePass::for_test();
        let mut channel = channel(
            &mut target,
            &pass,
            &mut attempt,
            SessionId::next(),
            0,
            &declared,
        )
        .expect("通道");
        let region = Region::sized(512, 512).expect("区间");
        let error = channel
            .write(region, &[0u8; 512])
            .expect_err("未声明的区间必须被拒绝");
        assert!(
            error.to_string().contains("not declared"),
            "实际错误：{error}"
        );
    }

    #[test]
    fn a_write_past_the_target_length_is_rejected() {
        let mut attempt = ExecutionAttempt::for_test();
        let mut target = MemoryTarget {
            bytes: vec![0u8; 4096],
        };
        let declared = [Region::sized(0, 8192).expect("区间")];
        let pass = GatePass::for_test();
        let mut channel = channel(
            &mut target,
            &pass,
            &mut attempt,
            SessionId::next(),
            0,
            &declared,
        )
        .expect("通道");
        let region = Region::sized(4096, 512).expect("区间");
        let error = channel
            .write(region, &[0u8; 512])
            .expect_err("越过目标长度的写入必须被拒绝");
        assert!(
            error.to_string().contains("past the target length"),
            "实际错误：{error}"
        );
    }

    #[test]
    fn a_declared_in_bounds_write_reads_back_identically() {
        let mut attempt = ExecutionAttempt::for_test();
        let mut target = MemoryTarget {
            bytes: vec![0u8; 4096],
        };
        let declared = [Region::sized(0, 1024).expect("区间")];
        let pass = GatePass::for_test();
        let mut channel = channel(
            &mut target,
            &pass,
            &mut attempt,
            SessionId::next(),
            0,
            &declared,
        )
        .expect("通道");
        let region = Region::sized(0, 512).expect("区间");
        channel
            .write(region, &[0x5au8; 512])
            .expect("区间内的写入应成功");
        channel.verify_written().expect("回读摘要应一致");
    }

    #[test]
    fn repeated_writes_to_one_region_read_back_the_final_bytes() {
        let mut attempt = ExecutionAttempt::for_test();
        let mut target = MemoryTarget {
            bytes: vec![0u8; 4096],
        };
        let region = Region::sized(0, 512).expect("区间");
        let declared = [region];
        let pass = GatePass::for_test();
        let mut channel = channel(
            &mut target,
            &pass,
            &mut attempt,
            SessionId::next(),
            0,
            &declared,
        )
        .expect("通道");
        for byte in [0xAA, 0xBB, 0xCC] {
            channel
                .write(region, &[byte; 512])
                .expect("同区间的连续写入应成功");
        }
        assert_eq!(channel.written().len(), 3, "每次写入都要保留审计记录");
        channel
            .finish()
            .expect("回读必须核对最后一次写入的 C，而不是旧摘要");
    }

    #[test]
    fn final_verification_rechecks_checkpointed_regions_with_the_current_image_digest() {
        let mut attempt = ExecutionAttempt::for_test();
        let first = Region::sized(0, 512).expect("第一区间");
        let second = Region::sized(512, 512).expect("第二区间");
        let declared = [first, second];
        let mut target = MemoryTarget {
            bytes: vec![0u8; 4096],
        };
        let pass = GatePass::for_test();
        let mut channel = channel(
            &mut target,
            &pass,
            &mut attempt,
            SessionId::next(),
            0,
            &declared,
        )
        .expect("通道");

        channel.write(first, &[0x11; 512]).expect("首块写入");
        channel.finish().expect("首块 checkpoint");
        channel.write(second, &[0x22; 512]).expect("次块写入");
        channel.finish().expect("次块 checkpoint");
        channel
            .target
            .write_at(first.start() + 7, &[0xEE])
            .expect("checkpoint 后改动首块");
        let error = channel
            .verify_written()
            .expect_err("最终全量回读必须覆盖已 checkpoint 的首块");
        assert!(
            error
                .to_string()
                .contains(&format!("[{}, {})", first.start(), first.end())),
            "应指出首块：{error}"
        );

        channel
            .target
            .write_at(first.start() + 7, &[0x11])
            .expect("恢复首块");
        let mut final_bytes = [0x11; 512];
        final_bytes[7] = 0x33;
        channel.write(first, &final_bytes).expect("同区间再次写入");
        channel.finish().expect("按当前图像推进 checkpoint");
        channel
            .target
            .write_at(first.start() + 7, &[0x11])
            .expect("把唯一变化的字节恢复成首次写入的旧值");
        let error = channel
            .finish_final()
            .err()
            .expect("最终摘要必须发现该字节；首次写入的旧摘要会误判通过");
        assert!(error.to_string().contains("mismatch"), "实际错误：{error}");
    }

    #[test]
    fn confirmed_prefixes_stay_out_of_checkpoint_pending_and_need_declared_regions() {
        let mut attempt = ExecutionAttempt::for_test();
        let region = Region::sized(0, 512).expect("首块区间");
        let bytes = vec![0x11; 512];
        let digest = digest(&bytes);
        let mut target = MemoryTarget { bytes };
        let declared = [region];
        let pass = GatePass::for_test();
        let mut channel = channel(
            &mut target,
            &pass,
            &mut attempt,
            SessionId::next(),
            0,
            &declared,
        )
        .expect("通道");

        let outside = Region::sized(512, 512).expect("未声明区间");
        let error = channel
            .include_confirmed_prefix(&[(outside, digest)])
            .expect_err("续跑前缀必须落在本步声明区间内");
        assert!(error.to_string().contains("not declared"), "{error}");

        channel
            .include_confirmed_prefix(&[(region, digest)])
            .expect("已声明前缀");
        channel
            .target
            .write_at(7, &[0xEE])
            .expect("模拟前缀在确认后被改动");
        channel
            .finish()
            .expect("前缀不加入普通 checkpoint 的待回读集合");
        let error = channel
            .verify_written()
            .expect_err("最终图像核对仍须覆盖前缀");
        assert!(error.to_string().contains("mismatch"), "{error}");
    }

    #[test]
    fn read_back_covers_adjacent_and_disjoint_regions() {
        let mut attempt = ExecutionAttempt::for_test();
        let first = Region::sized(0, 512).expect("区间");
        for second_start in [512, 1024] {
            let second = Region::sized(second_start, 512).expect("区间");
            for (tampered, expected) in [(first, first), (second, second)] {
                let mut target = MemoryTarget {
                    bytes: vec![0u8; 4096],
                };
                let declared = [first, second];
                let pass = GatePass::for_test();
                let mut channel = channel(
                    &mut target,
                    &pass,
                    &mut attempt,
                    SessionId::next(),
                    0,
                    &declared,
                )
                .expect("通道");
                channel.write(first, &[0x11; 512]).expect("第一段写入");
                channel.write(second, &[0x22; 512]).expect("第二段写入");
                channel
                    .target
                    .write_at(tampered.start() + 7, &[0xEE])
                    .expect("模拟外部改动");
                let error = channel.finish().err().expect("任一区间被改动都必须失败");
                let message = error.to_string();
                assert!(
                    message.contains(&format!("[{}, {})", expected.start(), expected.end())),
                    "应指出被改动的区间 {expected:?}：{message}"
                );
            }
        }
    }

    #[test]
    fn an_external_change_to_the_final_image_is_reported_after_repeated_writes() {
        let mut attempt = ExecutionAttempt::for_test();
        let mut target = MemoryTarget {
            bytes: vec![0u8; 4096],
        };
        let region = Region::sized(0, 512).expect("区间");
        let declared = [region];
        let pass = GatePass::for_test();
        let mut channel = channel(
            &mut target,
            &pass,
            &mut attempt,
            SessionId::next(),
            0,
            &declared,
        )
        .expect("通道");
        for byte in [0xAA, 0xBB, 0xCC] {
            channel.write(region, &[byte; 512]).expect("写入");
        }
        channel
            .target
            .write_at(region.end() - 1, &[0x5A])
            .expect("模拟最终字节被外部改动");
        let error = channel.finish().err().expect("最终字节不符必须失败");
        assert!(error.to_string().contains("mismatch"), "实际错误：{error}");
    }

    #[test]
    fn partially_overlapping_writes_keep_the_uncovered_bytes_in_the_image() {
        let mut attempt = ExecutionAttempt::for_test();
        let mut target = MemoryTarget {
            bytes: vec![0u8; 4096],
        };
        let whole = Region::sized(0, 1024).expect("区间");
        let replacement = Region::sized(256, 512).expect("区间");
        let declared = [whole];
        let pass = GatePass::for_test();
        let mut channel = channel(
            &mut target,
            &pass,
            &mut attempt,
            SessionId::next(),
            0,
            &declared,
        )
        .expect("通道");
        channel.write(whole, &[0xAA; 1024]).expect("首次写入");
        channel
            .write(replacement, &[0xBB; 512])
            .expect("部分覆盖写入");
        channel.finish().expect("首尾未覆盖字节仍应按 A 核对");

        channel
            .target
            .write_at(17, &[0x5A])
            .expect("改动未被覆盖的前缀");
        let error = channel
            .verify_written()
            .expect_err("未被新写入覆盖的前缀仍须参与最终图像核对");
        assert!(error.to_string().contains("mismatch"), "实际错误：{error}");
    }

    #[test]
    fn a_partial_overlap_does_not_adopt_a_change_made_after_checkpoint() {
        let mut attempt = ExecutionAttempt::for_test();
        let mut target = MemoryTarget {
            bytes: vec![0u8; 4096],
        };
        let whole = Region::sized(0, 1024).expect("区间");
        let replacement = Region::sized(256, 512).expect("区间");
        let declared = [whole];
        let pass = GatePass::for_test();
        let mut channel = channel(
            &mut target,
            &pass,
            &mut attempt,
            SessionId::next(),
            0,
            &declared,
        )
        .expect("通道");
        channel.write(whole, &[0xAA; 1024]).expect("首次写入");
        channel.finish().expect("首次 checkpoint 应成功");
        channel
            .target
            .write_at(17, &[0x5A])
            .expect("checkpoint 后模拟外部改动");
        let error = channel
            .write(replacement, &[0xBB; 512])
            .expect_err("部分覆盖前必须发现旧段已被外部改动");
        assert!(error.to_string().contains("mismatch"), "实际错误：{error}");
        assert_eq!(channel.written().len(), 1, "被拒绝的第二次写入不得记账");
    }

    #[test]
    fn a_pass_for_a_different_identity_is_rejected() {
        let mut attempt = ExecutionAttempt::for_test();
        let mut target = MemoryTarget {
            bytes: vec![0u8; 4096],
        };
        let declared = [Region::sized(0, 512).expect("区间")];
        let session = SessionId::next();
        let other = Fingerprint::strong([0x55; 32]);
        let error = WriteChannel::new(
            &mut target,
            &mut attempt,
            &GatePass::for_test(),
            WriteGrant::new(session, other, token(session, 0, &declared), 0, &declared),
        )
        .err()
        .expect("身份不符的闸凭据必须被拒绝");
        assert!(error.to_string().contains("gate pass"), "实际错误：{error}");
    }

    #[test]
    fn a_token_from_another_session_is_rejected() {
        let mut attempt = ExecutionAttempt::for_test();
        let mut target = MemoryTarget {
            bytes: vec![0u8; 4096],
        };
        let declared = [Region::sized(0, 512).expect("区间")];
        let foreign = token(SessionId::next(), 0, &declared);
        let error = WriteChannel::new(
            &mut target,
            &mut attempt,
            &GatePass::for_test(),
            WriteGrant::new(
                SessionId::next(),
                Fingerprint::strong([0x42; 32]),
                foreign,
                0,
                &declared,
            ),
        )
        .err()
        .expect("别的会话的令牌必须被拒绝");
        assert!(
            error.to_string().contains("different record session"),
            "实际错误：{error}"
        );
    }

    #[test]
    fn a_token_for_another_step_is_rejected() {
        let mut attempt = ExecutionAttempt::for_test();
        let mut target = MemoryTarget {
            bytes: vec![0u8; 4096],
        };
        let declared = [Region::sized(0, 512).expect("区间")];
        let session = SessionId::next();
        let error = WriteChannel::new(
            &mut target,
            &mut attempt,
            &GatePass::for_test(),
            WriteGrant::new(
                session,
                Fingerprint::strong([0x42; 32]),
                token(session, 2, &declared),
                3,
                &declared,
            ),
        )
        .err()
        .expect("别的步骤的令牌必须被拒绝");
        assert!(
            error.to_string().contains("minted for step 2"),
            "实际错误：{error}"
        );
    }

    #[test]
    fn a_token_for_another_region_set_is_rejected() {
        let mut attempt = ExecutionAttempt::for_test();
        let mut target = MemoryTarget {
            bytes: vec![0u8; 4096],
        };
        let declared = [Region::sized(0, 512).expect("区间")];
        let other = [Region::sized(0, 1024).expect("区间")];
        let session = SessionId::next();
        let error = WriteChannel::new(
            &mut target,
            &mut attempt,
            &GatePass::for_test(),
            WriteGrant::new(
                session,
                Fingerprint::strong([0x42; 32]),
                token(session, 0, &other),
                0,
                &declared,
            ),
        )
        .err()
        .expect("区间摘要不符的令牌必须被拒绝");
        assert!(
            error.to_string().contains("does not cover"),
            "实际错误：{error}"
        );
    }

    #[test]
    fn the_channel_checks_the_target_length_at_write_time() {
        let mut attempt = ExecutionAttempt::for_test();
        let len = Arc::new(AtomicU64::new(4096));
        let mut target = ResizableTarget {
            bytes: vec![0u8; 4096],
            len: Arc::clone(&len),
        };
        let declared = [Region::sized(0, 2048).expect("区间")];
        let session = SessionId::next();
        let pass = GatePass::for_test();
        let mut channel = WriteChannel::new(
            &mut target,
            &mut attempt,
            &pass,
            WriteGrant::new(
                session,
                Fingerprint::strong([0x42; 32]),
                token(session, 0, &declared),
                0,
                &declared,
            ),
        )
        .expect("通道");
        assert_eq!(channel.target_len(), 4096);
        // 通道建立后目标被外部截断：上界必须按此刻长度判，而不是建立时的缓存。
        len.store(1024, Ordering::SeqCst);
        assert_eq!(channel.target_len(), 1024);
        let region = Region::sized(0, 2048).expect("区间");
        let error = channel
            .write(region, &[0u8; 2048])
            .expect_err("按此刻长度已越界，必须拒绝");
        assert!(
            error.to_string().contains("past the target length"),
            "实际错误：{error}"
        );
    }

    #[test]
    fn a_read_back_that_differs_from_the_written_bytes_is_reported() {
        let mut attempt = ExecutionAttempt::for_test();
        let mut target = MemoryTarget {
            bytes: vec![0u8; 4096],
        };
        let declared = [Region::sized(0, 512).expect("区间")];
        let region = Region::sized(0, 512).expect("区间");
        {
            let pass = GatePass::for_test();
            let mut channel = channel(
                &mut target,
                &pass,
                &mut attempt,
                SessionId::next(),
                0,
                &declared,
            )
            .expect("通道");
            channel.write(region, &[0x5au8; 512]).expect("写入");
        }
        // 期望摘要取另一段字节：读回来的内容与之不符，必须报错。
        let mut hasher = Hasher::new();
        hasher.update(&[0x11u8; 512]);
        let error = verify_digests(&target, &[(region, hasher.finish())])
            .expect_err("回读与期望不符必须被报告");
        assert!(error.to_string().contains("mismatch"), "实际错误：{error}");
    }

    #[test]
    fn a_read_back_past_the_current_length_ends_early() {
        let mut attempt = ExecutionAttempt::for_test();
        let len = Arc::new(AtomicU64::new(4096));
        let mut target = ResizableTarget {
            bytes: vec![0u8; 4096],
            len: Arc::clone(&len),
        };
        let declared = [Region::sized(0, 2048).expect("区间")];
        let region = Region::sized(0, 2048).expect("区间");
        let session = SessionId::next();
        let pass = GatePass::for_test();
        let mut channel = WriteChannel::new(
            &mut target,
            &mut attempt,
            &pass,
            WriteGrant::new(
                session,
                Fingerprint::strong([0x42; 32]),
                token(session, 0, &declared),
                0,
                &declared,
            ),
        )
        .expect("通道");
        channel.write(region, &[0x5au8; 2048]).expect("写入");
        // 目标被外部截断到一扇区：回读越界，读取提前结束。
        len.store(512, Ordering::SeqCst);
        let error = channel
            .verify_written()
            .expect_err("回读不到声明长度必须失败");
        assert!(
            error.to_string().contains("ended early"),
            "实际错误：{error}"
        );
    }

    /// 原始写语每次返回 0 字节；用来钉住零进展分支，不允许循环空转。
    struct ZeroProgressTarget;

    impl TargetHandle for ZeroProgressTarget {
        fn path(&self) -> &Path {
            Path::new("zero-progress")
        }

        fn len(&self) -> u64 {
            4096
        }

        fn kind(&self) -> TargetKind {
            TargetKind::File
        }

        fn sector_size(&self) -> Option<u64> {
            Some(512)
        }

        fn raw_fd(&self) -> Option<i32> {
            // 内存测试句柄不持有宿主描述符，不能被载体按继承方式转交。
            None
        }

        fn read_at(&self, _offset: u64, _buf: &mut [u8]) -> PlatformResult<usize> {
            Ok(0)
        }

        fn write_at(&mut self, _offset: u64, _buf: &[u8]) -> PlatformResult<usize> {
            Ok(0)
        }

        fn barrier(&mut self) -> PlatformResult<()> {
            Ok(())
        }

        fn refresh_partitions(&mut self) -> PlatformResult<()> {
            Ok(())
        }
    }

    #[test]
    fn pre_write_rejections_keep_the_attempt_before_any_write_was_issued() {
        let mut attempt = ExecutionAttempt::for_test();
        let mut target = MemoryTarget {
            bytes: vec![0u8; 4096],
        };
        let declared = [Region::sized(0, 512).expect("区间")];
        let pass = GatePass::for_test();
        let mut failing = channel(
            &mut target,
            &pass,
            &mut attempt,
            SessionId::next(),
            0,
            &declared,
        )
        .expect("通道")
        .with_fail_after(Some(0));
        let region = declared[0];
        let injected = failing
            .write(region, &[0u8; 512])
            .expect_err("fail_after 在底层调用前注入");
        assert!(matches!(injected, ExecError::Injected(_)));
        drop(failing);
        assert_eq!(
            attempt.exposure(),
            Exposure::BeforeWrite,
            "底层写调用前被拒绝不得记账为已发出写入"
        );

        let mut checked = channel(
            &mut target,
            &pass,
            &mut attempt,
            SessionId::next(),
            0,
            &declared,
        )
        .expect("通道");
        let outside = Region::sized(512, 512).expect("未声明区间");
        let refused = checked
            .write(outside, &[0u8; 512])
            .expect_err("声明检查必须先于底层写");
        assert!(matches!(refused, ExecError::InvalidPlan(_)));
        assert_eq!(
            attempt.exposure(),
            Exposure::BeforeWrite,
            "声明检查拒绝不得记账为已发出写入"
        );
        assert_eq!(target.bytes, vec![0u8; 4096]);
    }

    struct FirstWriteErrorAfterSideEffect {
        bytes: Vec<u8>,
    }

    impl TargetHandle for FirstWriteErrorAfterSideEffect {
        fn path(&self) -> &Path {
            Path::new("write-error-after-side-effect")
        }
        fn len(&self) -> u64 {
            self.bytes.len() as u64
        }
        fn kind(&self) -> TargetKind {
            TargetKind::File
        }
        fn sector_size(&self) -> Option<u64> {
            Some(512)
        }
        fn raw_fd(&self) -> Option<i32> {
            None
        }
        fn read_at(&self, offset: u64, buf: &mut [u8]) -> PlatformResult<usize> {
            let start = offset as usize;
            let len = buf.len().min(self.bytes.len().saturating_sub(start));
            buf[..len].copy_from_slice(&self.bytes[start..start + len]);
            Ok(len)
        }
        fn write_at(&mut self, offset: u64, buf: &[u8]) -> PlatformResult<usize> {
            let start = offset as usize;
            self.bytes[start..start + buf.len()].copy_from_slice(buf);
            Err(crate::platform::PlatformError::parse(
                "injected side effect followed by error",
            ))
        }
        fn barrier(&mut self) -> PlatformResult<()> {
            Ok(())
        }
        fn refresh_partitions(&mut self) -> PlatformResult<()> {
            Ok(())
        }
    }

    #[test]
    fn a_first_write_error_after_a_target_side_effect_is_uncertain() {
        let mut attempt = ExecutionAttempt::for_test();
        let mut target = FirstWriteErrorAfterSideEffect {
            bytes: vec![0u8; 4096],
        };
        let declared = [Region::sized(0, 512).expect("区间")];
        let pass = GatePass::for_test();
        let session = SessionId::next();
        let mut channel = WriteChannel::new(
            &mut target,
            &mut attempt,
            &pass,
            WriteGrant::new(
                session,
                Fingerprint::strong([0x42; 32]),
                token(session, 0, &declared),
                0,
                &declared,
            ),
        )
        .expect("通道");
        let error = channel
            .write(declared[0], &[0x5a; 512])
            .expect_err("底层写原语返回 Err");
        assert!(matches!(error, ExecError::WriteUncertain(_)));
        drop(channel);
        assert_eq!(
            attempt.exposure(),
            Exposure::WriteUncertain,
            "底层写原语返回 Err 必须按写入结果不确定记账"
        );
        assert!(target.bytes[..512].iter().all(|byte| *byte == 0x5a));
    }

    #[test]
    fn a_write_that_makes_no_progress_is_rejected_without_looping() {
        let mut attempt = ExecutionAttempt::for_test();
        let mut target = ZeroProgressTarget;
        let declared = [Region::sized(0, 512).expect("区间")];
        let region = Region::sized(0, 512).expect("区间");
        let session = SessionId::next();
        let pass = GatePass::for_test();
        let mut channel = WriteChannel::new(
            &mut target,
            &mut attempt,
            &pass,
            WriteGrant::new(
                session,
                Fingerprint::strong([0x42; 32]),
                token(session, 0, &declared),
                0,
                &declared,
            ),
        )
        .expect("通道");
        let error = channel
            .write(region, &[0u8; 512])
            .expect_err("零进展必须报错，不得循环空转");
        assert!(
            error.to_string().contains("zero progress"),
            "实际错误：{error}"
        );
    }

    struct DistinctHandle {
        bytes: Arc<std::sync::Mutex<Vec<u8>>>,
        identity: Fingerprint,
    }

    impl TargetHandle for DistinctHandle {
        fn path(&self) -> &Path {
            Path::new("distinct-handle")
        }

        fn len(&self) -> u64 {
            self.bytes.lock().unwrap().len() as u64
        }

        fn kind(&self) -> TargetKind {
            TargetKind::File
        }

        fn identity(&self) -> PlatformResult<Fingerprint> {
            Ok(self.identity)
        }

        fn sector_size(&self) -> Option<u64> {
            Some(512)
        }

        fn raw_fd(&self) -> Option<i32> {
            None
        }

        fn read_at(&self, offset: u64, buf: &mut [u8]) -> PlatformResult<usize> {
            let bytes = self.bytes.lock().unwrap();
            let start = offset as usize;
            if start >= bytes.len() {
                return Ok(0);
            }
            let len = buf.len().min(bytes.len() - start);
            buf[..len].copy_from_slice(&bytes[start..start + len]);
            Ok(len)
        }

        fn write_at(&mut self, offset: u64, buf: &[u8]) -> PlatformResult<usize> {
            let mut bytes = self.bytes.lock().unwrap();
            let start = offset as usize;
            let end = start + buf.len();
            if end > bytes.len() {
                return Err(crate::platform::PlatformError::parse("write past end"));
            }
            bytes[start..end].copy_from_slice(buf);
            Ok(buf.len())
        }

        fn barrier(&mut self) -> PlatformResult<()> {
            Ok(())
        }

        fn refresh_partitions(&mut self) -> PlatformResult<()> {
            Ok(())
        }
    }

    fn fs_gate_plan(target: &[u8]) -> crate::app::decide::ConfirmedPlan {
        let identity = Fingerprint::strong([0x42; 32]);
        let stamp_region = Region::sized(0, 512).expect("stamp region");
        let stamp =
            diskedit_core::table::TableSnapshot::from_parts(vec![stamp_region], &[&target[..512]]);
        let region = Region::sized(1024, 1024).expect("fs region");
        let step = crate::app::decide::Step::new(
            crate::app::decide::StepKind::GrowFilesystem {
                partition: 1,
                filesystem: diskedit_core::fs::FsKind::Ext,
                bytes: 1024,
            },
            vec![region],
        );
        let context = crate::app::decide::WriteContext::new(
            stamp,
            crate::app::decide::OccupancySnapshot {
                scope: crate::app::decide::OccupancyScope::Target,
                occupancy: crate::platform::Occupancy::Idle,
                partition: None,
                extra_partitions: Vec::new(),
            },
            crate::app::decide::GeometryExpectation::NotApplicable(512),
        );
        let plan = crate::app::decide::Plan::write(
            vec![step],
            identity.try_strong().expect("strong identity"),
            context,
        )
        .expect("plan");
        crate::app::decide::confirm(
            plan,
            true,
            &diskedit_core::evidence::Observation::known(
                identity,
                diskedit_core::evidence::Source::new("test"),
            ),
        )
        .expect("confirmed plan")
    }

    #[test]
    fn gate_pass_for_handle_a_cannot_open_write_channel_on_handle_b() {
        use crate::platform::testing::FakePlatform;

        let identity = Fingerprint::strong([0x42; 32]);
        let platform = FakePlatform::with_target(vec![0x11u8; 4096])
            .with_occupancy(crate::platform::Occupancy::Idle);
        let plan = fs_gate_plan(&vec![0x11u8; 4096]);
        let handle_a = platform
            .open_target(Path::new("memory"))
            .expect("handle A opens");
        let pass = super::super::preflight::gate_for_step(
            &platform,
            Path::new("memory"),
            &plan,
            0,
            handle_a.as_ref(),
            None,
            super::super::preflight::Phase::TableAndData,
        )
        .expect("gate passes on handle A");
        assert!(identity.matches(pass.identity()));

        let b_bytes = Arc::new(std::sync::Mutex::new(vec![0xC3u8; 4096]));
        let mut handle_b = DistinctHandle {
            bytes: Arc::clone(&b_bytes),
            identity: Fingerprint::strong([0x99; 32]),
        };
        let declared = [Region::sized(1024, 1024).expect("declared")];
        let session = SessionId::next();
        let mut attempt = ExecutionAttempt::for_test();
        let channel = WriteChannel::new(
            &mut handle_b,
            &mut attempt,
            &pass,
            WriteGrant::new(
                session,
                pass.identity(),
                token(session, 0, &declared),
                0,
                &declared,
            ),
        );
        let refused = channel.is_err();
        drop(channel);
        assert!(
            refused,
            "write channel must refuse a handle that differs from the handle witnessed by GatePass"
        );
        assert_eq!(
            *b_bytes.lock().unwrap(),
            vec![0xC3u8; 4096],
            "refused handle must not have any byte modified"
        );
    }

    #[test]
    fn gate_pass_still_writes_a_handle_matching_its_witnessed_identity() {
        use crate::platform::testing::FakePlatform;

        let identity = Fingerprint::strong([0x42; 32]);
        let platform = FakePlatform::with_target(vec![0x11u8; 4096])
            .with_occupancy(crate::platform::Occupancy::Idle);
        let plan = fs_gate_plan(&vec![0x11u8; 4096]);
        let handle_a = platform
            .open_target(Path::new("memory"))
            .expect("handle A opens");
        let pass = super::super::preflight::gate_for_step(
            &platform,
            Path::new("memory"),
            &plan,
            0,
            handle_a.as_ref(),
            None,
            super::super::preflight::Phase::TableAndData,
        )
        .expect("gate passes on handle A");

        let same_bytes = Arc::new(std::sync::Mutex::new(vec![0x11u8; 4096]));
        let mut handle_same = DistinctHandle {
            bytes: Arc::clone(&same_bytes),
            identity,
        };
        let declared = [Region::sized(1024, 1024).expect("declared")];
        let session = SessionId::next();
        let mut attempt = ExecutionAttempt::for_test();
        let mut channel = WriteChannel::new(
            &mut handle_same,
            &mut attempt,
            &pass,
            WriteGrant::new(
                session,
                pass.identity(),
                token(session, 0, &declared),
                0,
                &declared,
            ),
        )
        .expect("matching handle opens channel");
        channel
            .write(declared[0], &[0x5A; 1024])
            .expect("write succeeds on matching handle");
        channel.finish().expect("readback matches");
        assert_eq!(&same_bytes.lock().unwrap()[1024..2048], &[0x5A; 1024]);
    }
}
