//! 来宾工作进程：接收宿主的在线扩容请求，只写目标，回报几何。
//!
//! 它不是用户入口；引导脚本与非 TTY 协议测试会话以 `__worker` 进入，token 只用于通道配对。记录、锁与退出码
//! 都留在宿主，这里不读写记录目录，也不决定放置。

use std::ffi::OsString;
use std::io::{BufReader, IsTerminal, Read, stdin, stdout};
use std::path::Path;

use diskedit_core::fs::{ContentKind, MOUNT_STEP, ProbeTarget, UMOUNT_STEP, catalog, online_grow};
use diskedit_core::write::{DiskLength, WriteRequest, validate_batch};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::platform::{Platform, TargetIo, host, remove_empty_directory_best_effort};

use super::protocol::{self, GrowRequest, Reply};
use super::qemu::GUEST_DISK;

/// 引导脚本用来标记"已从 init 启动"的环境变量。
const FROM_INIT: &str = "DISKEDIT_WORKER_FROM_INIT";
/// 引导脚本转交的令牌。
const TOKEN: &str = "DISKEDIT_WORKER_TOKEN";
/// 来宾临时挂载点的目录名标签；目录落在平台临时目录下，卸载成功后才回收。
const MOUNT_TAG: &str = "online";

/// 参数是否为工作进程入口。
pub fn invoked(args: &[OsString]) -> bool {
    args.get(1).is_some_and(|arg| arg == "__worker")
}

/// 工作进程主循环；返回退出码。
pub fn run() -> u8 {
    if stdin().is_terminal() && std::env::var_os(FROM_INIT).is_none() {
        eprintln!("__worker is not a user entry point; boot it through the VM carrier");
        return 2;
    }
    let token = match std::env::var(TOKEN) {
        Ok(value) if !value.is_empty() => value,
        _ => {
            eprintln!("missing environment variable {TOKEN}");
            return 3;
        }
    };
    let platform = host();
    let mut input = BufReader::new(stdin());
    let mut output = stdout();

    if protocol::emit(&mut output, &protocol::boot()).is_err() {
        return 5;
    }
    let hello = match protocol::read_frame(&mut input) {
        Ok(frame) if frame.get("type").and_then(Value::as_str) == Some("hello") => frame,
        Ok(frame) => {
            let kind = frame
                .get("type")
                .and_then(Value::as_str)
                .map(protocol::sanitize_for_log)
                .unwrap_or_else(|| "non-string".to_owned());
            eprintln!("expected a hello frame, got {kind}");
            return 5;
        }
        Err(error) => {
            eprintln!("{error}");
            return 5;
        }
    };
    if hello.get("token").and_then(Value::as_str) != Some(token.as_str()) {
        eprintln!("token mismatch");
        return 3;
    }
    if hello.get("binary_version").and_then(Value::as_str) != Some(crate::version::VERSION) {
        eprintln!("binary version does not match the host");
        return 3;
    }
    let disk_size = match hello.get("disk_size").and_then(Value::as_u64) {
        Some(value) => value,
        None => return 5,
    };
    let sector = match hello.get("sector_size").and_then(Value::as_u64) {
        Some(value) if value > 0 => value,
        _ => return 5,
    };
    let mut handle = match platform.open_target(Path::new(GUEST_DISK)) {
        Ok(handle) => handle,
        Err(error) => {
            eprintln!("cannot open {GUEST_DISK}: {error}");
            return 3;
        }
    };
    if handle.len() != disk_size || handle.sector_size() != Some(sector) {
        eprintln!(
            "the guest target geometry ({} bytes, {:?}-byte sectors) differs from the host \
             declaration ({disk_size} bytes, {sector}-byte sectors)",
            handle.len(),
            handle.sector_size()
        );
        return 3;
    }

    let worker_sha256 = match running_worker_digest() {
        Ok(digest) => digest,
        Err(why) => {
            eprintln!("cannot digest the running worker executable: {why}");
            return 5;
        }
    };
    let sid = session_id();
    if protocol::emit(
        &mut output,
        &protocol::ready(
            crate::version::VERSION,
            disk_size,
            sector,
            &sid,
            &worker_sha256,
        ),
    )
    .is_err()
    {
        return 5;
    }

    loop {
        let frame = match protocol::read_frame(&mut input) {
            Ok(frame) => frame,
            Err(error) => {
                eprintln!("{error}");
                return 5;
            }
        };
        if frame.get("sid").and_then(Value::as_str) != Some(sid.as_str()) {
            eprintln!("frame session id mismatch");
            return 5;
        }
        match frame.get("type").and_then(Value::as_str) {
            Some("online_grow") => {
                let request = match protocol::decode_request(&frame, &sid) {
                    Ok(request) => request,
                    Err(error) => {
                        eprintln!("{error}");
                        return 5;
                    }
                };
                let reply = grow(&platform, &request);
                if protocol::emit(&mut output, &protocol::result(request.id, &sid, &reply)).is_err()
                {
                    return 5;
                }
            }
            Some("write_disk") => {
                let (id, writes) = match protocol::decode_write_disk(&frame, &sid, disk_size) {
                    Ok(decoded) => decoded,
                    Err(error) => {
                        eprintln!("{error}");
                        return 5;
                    }
                };
                let reply = write_segments(&mut *handle, &writes, sector);
                if protocol::emit(&mut output, &protocol::result(id, &sid, &reply)).is_err() {
                    return 5;
                }
            }
            Some("shutdown") => {
                drop(protocol::emit(&mut output, &protocol::bye(&sid)));
                return 0;
            }
            Some(other) => {
                eprintln!("unknown frame type {}", protocol::sanitize_for_log(other));
                return 5;
            }
            None => return 5,
        }
    }
}

/// 实际运行中的 worker 可执行文件的 SHA-256；从这里给宿主核对 bundle 制品。
fn running_worker_digest() -> Result<[u8; 32], String> {
    let mut file = std::fs::File::open("/proc/self/exe")
        .map_err(|error| format!("/proc/self/exe: {error}"))?;
    let mut hasher = Sha256::new();
    let mut buffer = vec![0u8; 1 << 16];
    loop {
        let read = file
            .read(&mut buffer)
            .map_err(|error| format!("reading /proc/self/exe: {error}"))?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(hasher.finalize().into())
}

/// 按绝对偏移逐段落盘，屏障并逐段回读，最后让来宾重读分区表。
fn write_segments(
    handle: &mut dyn crate::platform::TargetHandle,
    writes: &[WriteRequest],
    sector_size: u64,
) -> Reply {
    if let Err(error) = validate_batch(writes, DiskLength::Known(handle.len()), Some(sector_size)) {
        return Reply::Failed(error.to_string());
    }
    for write in writes {
        let bytes = write.bytes();
        match handle.write_at(write.offset(), bytes) {
            Ok(written) if written == bytes.len() => {}
            Ok(written) => {
                return Reply::Failed(format!(
                    "short write at offset {}: {written} of {} bytes",
                    write.offset(),
                    bytes.len()
                ));
            }
            Err(error) => {
                return Reply::Failed(format!(
                    "write at offset {} failed: {error}",
                    write.offset()
                ));
            }
        }
    }
    if let Err(error) = handle.barrier() {
        return Reply::Failed(format!("flush failed: {error}"));
    }
    for write in writes {
        match read_back_matches(handle, write) {
            Ok(()) => {}
            Err(cause) => return Reply::Failed(cause),
        }
    }
    if let Err(error) = handle.refresh_partitions() {
        return Reply::Failed(format!(
            "the guest could not re-read the partition table: {error}"
        ));
    }
    Reply::Applied(crate::platform::OnlineReport {
        blocks: None,
        block_size: None,
    })
}

/// 读满一段并与请求字节逐项比较；短读与读错误都按回读失败返回。
fn read_back_matches(
    handle: &dyn crate::platform::TargetHandle,
    write: &WriteRequest,
) -> Result<(), String> {
    let expected = write.bytes();
    let mut actual = vec![0u8; expected.len()];
    let mut filled = 0usize;
    while filled < actual.len() {
        let offset = write.offset() + filled as u64;
        let read = handle
            .read_at(offset, &mut actual[filled..])
            .map_err(|error| format!("read-back at offset {} failed: {error}", write.offset()))?;
        if read == 0 {
            return Err(format!(
                "read-back ended early at offset {offset}: {} of {} bytes read",
                filled,
                expected.len()
            ));
        }
        filled += read;
    }
    if actual != expected {
        return Err(format!(
            "readback mismatch at offset {} for {} bytes",
            write.offset(),
            expected.len()
        ));
    }
    Ok(())
}

/// 在来宾里把分区上的文件系统撑满分区；先校验档案与参数，再挂载，工具运行后
/// 回读，最后卸载。挂载成功之后的所有路径都必须经过统一卸载清理，不提前返回。
fn grow(platform: &dyn Platform, request: &GrowRequest) -> Reply {
    let content = ContentKind::Filesystem(request.filesystem);
    let Some(step) = online_grow(content).step() else {
        return Reply::Failed(format!(
            "{} has no online grow program",
            request.filesystem.as_str()
        ));
    };
    let device = match platform.partition_device(Path::new(GUEST_DISK), request.partition) {
        Ok(device) => device,
        Err(error) => return Reply::Failed(error.to_string()),
    };
    let mount = match platform.temporary_directory(MOUNT_TAG) {
        Ok(path) => path,
        Err(error) => return Reply::Failed(error.to_string()),
    };
    let mount_text = mount.display().to_string();
    let device_text = device.display().to_string();
    let invocation = match step.expand(Some(&device_text), Some(&mount_text), request.bytes) {
        Err(error) => {
            remove_empty_directory_best_effort(platform, &mount);
            return Reply::Failed(format!("invalid resize target: {error}"));
        }
        Ok(None) => {
            remove_empty_directory_best_effort(platform, &mount);
            return Reply::Failed(format!(
                "{} has no online grow argument form",
                request.filesystem.as_str()
            ));
        }
        Ok(Some(args)) => args,
    };
    match platform.run(
        MOUNT_STEP.program,
        &[device_text.clone(), mount_text.clone()],
        crate::platform::TOOL_DEADLINE,
    ) {
        crate::platform::Launched::Started(run) if run.succeeded() => {}
        crate::platform::Launched::Started(run) => {
            remove_empty_directory_best_effort(platform, &mount);
            return Reply::Failed(format!(
                "mount {}: {}",
                run.outcome_text(),
                run.stderr.trim()
            ));
        }
        crate::platform::Launched::Unstarted(error) => {
            remove_empty_directory_best_effort(platform, &mount);
            return Reply::Failed(error.to_string());
        }
    }
    let reply = match platform.run(step.program, &invocation, crate::platform::TOOL_DEADLINE) {
        crate::platform::Launched::Started(run) if run.succeeded() => {
            match read_geometry(platform, content, &device_text, &mount_text) {
                Ok(report) => Reply::Applied(report),
                Err(cause) => Reply::Failed(cause),
            }
        }
        crate::platform::Launched::Started(run) => Reply::Failed(format!(
            "{} {}: {}",
            platform.tool_name(step.program),
            run.outcome_text(),
            run.stderr.trim()
        )),
        crate::platform::Launched::Unstarted(error) => Reply::Failed(error.to_string()),
    };

    // 临时挂载点只在卸载成功后回收：卸载失败、被信号终止或出错都保留目录，
    // 避免文件系统仍挂着时删掉挂载点而留下残留。
    let unmount = platform.run(
        UMOUNT_STEP.program,
        std::slice::from_ref(&mount_text),
        crate::platform::TOOL_DEADLINE,
    );
    let unmount_error = match unmount {
        crate::platform::Launched::Started(run)
            if crate::platform::execution::may_remove_after_umount(&run) =>
        {
            remove_empty_directory_best_effort(platform, &mount);
            None
        }
        crate::platform::Launched::Started(run) => Some(format!(
            "umount {}: {}",
            run.outcome_text(),
            run.stderr.trim()
        )),
        crate::platform::Launched::Unstarted(error) => Some(error.to_string()),
    };
    if let Some(unmount_error) = unmount_error {
        return Reply::Failed(unmount_failure(&reply, &unmount_error, &mount_text));
    }
    reply
}

/// 卸载失败不能抹掉 FS 步骤已经成功这一事实。
fn unmount_failure(reply: &Reply, unmount_error: &str, mount_text: &str) -> String {
    let prefix = match reply {
        Reply::Applied(report) if report.blocks.is_some() => {
            "the filesystem grow step succeeded and its size readback completed, but unmount \
             failed; the mount point is retained"
        }
        Reply::Applied(_) => {
            "the filesystem was grown according to the tool exit status (no size readback was \
             performed), but unmount failed; the mount point is retained"
        }
        Reply::Failed(_) => {
            "the filesystem grow step did not complete successfully; unmount also failed and \
             the mount point is retained"
        }
    };
    let step_error = match reply {
        Reply::Failed(cause) => format!("; grow result: {cause}"),
        Reply::Applied(_) => String::new(),
    };
    format!("{prefix}: {unmount_error}{step_error}; mount point: {mount_text}")
}

/// 按档案登记的只读尺寸探针回读块几何；没有探针的族不回报几何。
fn read_geometry(
    platform: &dyn Platform,
    content: ContentKind,
    device: &str,
    mount: &str,
) -> Result<crate::platform::OnlineReport, String> {
    let Some((program, flags, parse, target)) = catalog::profile(content).size_readback.probe()
    else {
        return Ok(crate::platform::OnlineReport {
            blocks: None,
            block_size: None,
        });
    };
    let path = match target {
        ProbeTarget::Device => device,
        ProbeTarget::MountPoint => mount,
    };
    let mut args: Vec<String> = flags.iter().map(|flag| (*flag).to_owned()).collect();
    args.push(path.to_owned());
    let run = match platform.run(program, &args, crate::platform::TOOL_DEADLINE) {
        crate::platform::Launched::Started(run) => run,
        crate::platform::Launched::Unstarted(error) => return Err(error.to_string()),
    };
    if !run.succeeded() {
        return Err(format!(
            "{} {}: {}",
            platform.tool_name(program),
            run.outcome_text(),
            run.stderr.trim()
        ));
    }
    let (blocks, block_size) = diskedit_core::fs::geometry::probe_geometry(parse, &run.stdout)
        .ok_or_else(|| {
            format!(
                "{} did not report the filesystem geometry",
                platform.tool_name(program)
            )
        })?;
    Ok(crate::platform::OnlineReport {
        blocks: Some(blocks),
        block_size: Some(block_size),
    })
}

/// 会话号：只用来发现宿主与来宾接错通道。
fn session_id() -> String {
    use std::hash::{BuildHasher, Hasher};
    use std::time::{SystemTime, UNIX_EPOCH};
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|value| value.as_nanos())
        .unwrap_or(0);
    let mut hasher = std::collections::hash_map::RandomState::new().build_hasher();
    hasher.write_u128(nanos);
    format!("{:016x}", hasher.finish())
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;
    use crate::platform::{PlatformResult, TargetKind};

    /// 来宾写路径的内存目标。
    struct Memory {
        bytes: Vec<u8>,
        corrupt_readback: bool,
    }

    impl crate::platform::TargetHandle for Memory {
        fn path(&self) -> &Path {
            Path::new(GUEST_DISK)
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
            // 测试替身不持有可继承的宿主描述符。
            None
        }

        fn read_at(&self, offset: u64, buf: &mut [u8]) -> PlatformResult<usize> {
            let start = offset as usize;
            if start >= self.bytes.len() {
                return Ok(0);
            }
            let end = (start + buf.len()).min(self.bytes.len());
            let n = end - start;
            buf[..n].copy_from_slice(&self.bytes[start..end]);
            if self.corrupt_readback && n > 0 {
                buf[0] ^= 0xff;
            }
            Ok(n)
        }

        fn write_at(&mut self, offset: u64, buf: &[u8]) -> PlatformResult<usize> {
            let start = offset as usize;
            if start >= self.bytes.len() {
                return Ok(0);
            }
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

    fn request(offset: u64, len: usize) -> WriteRequest {
        WriteRequest::new(offset, vec![0x01; len]).expect("非空写请求")
    }

    #[test]
    fn unmount_failure_keeps_the_successful_grow_fact_visible() {
        let reply = Reply::Applied(crate::platform::OnlineReport {
            blocks: None,
            block_size: None,
        });
        let message = super::unmount_failure(&reply, "device busy", "/mnt/diskedit");
        assert!(message.contains("filesystem was grown according to the tool exit status"));
        assert!(message.contains("no size readback was performed"));
        assert!(message.contains("unmount failed"));
        assert!(message.contains("/mnt/diskedit"));

        let verified = Reply::Applied(crate::platform::OnlineReport {
            blocks: Some(100),
            block_size: Some(4096),
        });
        let message = super::unmount_failure(&verified, "device busy", "/mnt/diskedit");
        assert!(message.contains("size readback completed"), "{message}");
        assert!(!message.contains("no size readback"), "{message}");
    }

    #[test]
    fn a_write_segment_past_the_guest_target_is_refused() {
        let mut target = Memory {
            bytes: vec![0u8; 4096],
            corrupt_readback: false,
        };
        let past = [request(4096, 1)];
        assert!(matches!(
            write_segments(&mut target, &past, 512),
            Reply::Failed(_)
        ));

        let overflow = [request(u64::MAX, 2)];
        assert!(matches!(
            write_segments(&mut target, &overflow, 512),
            Reply::Failed(_)
        ));

        let inside = [request(0, 512)];
        assert!(matches!(
            write_segments(&mut target, &inside, 512),
            Reply::Applied(_)
        ));
        assert_eq!(target.bytes[0], 0x01);
    }

    #[test]
    fn an_out_of_bounds_batch_is_refused_before_any_segment_is_written() {
        let mut target = Memory {
            bytes: vec![0u8; 4096],
            corrupt_readback: false,
        };
        let writes = [request(0, 512), request(4096, 512)];
        let reply = write_segments(&mut target, &writes, 512);
        assert!(matches!(reply, Reply::Failed(_)), "{reply:?}");
        assert_eq!(target.bytes, vec![0u8; 4096], "整批校验必须先于首笔写入");
    }

    #[test]
    fn an_overlapping_batch_is_refused_before_any_segment_is_written() {
        let mut target = Memory {
            bytes: vec![0u8; 4096],
            corrupt_readback: false,
        };
        let writes = [request(0, 512), request(256, 512)];
        let reply = write_segments(&mut target, &writes, 512);
        assert!(matches!(reply, Reply::Failed(_)), "{reply:?}");
        assert_eq!(target.bytes, vec![0u8; 4096], "重叠批次也必须先整体拒绝");
    }

    #[test]
    fn a_read_back_mismatch_is_reported_as_failed() {
        let mut target = Memory {
            bytes: vec![0u8; 4096],
            corrupt_readback: true,
        };
        let reply = write_segments(&mut target, &[request(0, 512)], 512);
        let Reply::Failed(cause) = reply else {
            panic!("回读不符必须从来宾写出口返回 Failed");
        };
        assert!(cause.contains("readback mismatch"), "{cause}");
    }
}
