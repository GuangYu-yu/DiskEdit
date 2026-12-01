//! 来宾工作进程：接收宿主的在线扩容请求，只写目标，回报几何。
//!
//! 它不是用户入口；只有引导脚本以 `__worker` 调用时才会进入。记录、锁与退出码
//! 都留在宿主，这里不读写记录目录，也不决定放置。

use std::ffi::OsString;
use std::io::{BufReader, IsTerminal, stdin, stdout};
use std::path::Path;

use diskedit_core::fs::{FsKind, Program};
use serde_json::Value;

use crate::platform::{Platform, execution, host, remove_empty_directory_best_effort};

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
            eprintln!("expected a hello frame, got {:?}", frame.get("type"));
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
    if hello.get("binary_version").and_then(Value::as_str) != Some(env!("CARGO_PKG_VERSION")) {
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

    let sid = session_id();
    if protocol::emit(
        &mut output,
        &protocol::ready(env!("CARGO_PKG_VERSION"), disk_size, sector, &sid),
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
                let reply = match protocol::decode_request(&frame, &sid) {
                    Ok(request) => grow(&platform, &request),
                    Err(error) => Reply::Failed(error.to_string()),
                };
                let id = frame.get("id").and_then(Value::as_u64).unwrap_or(0);
                if protocol::emit(&mut output, &protocol::result(id, &sid, &reply)).is_err() {
                    return 5;
                }
            }
            Some("write_disk") => {
                let reply = match protocol::decode_write_disk(&frame, &sid, disk_size) {
                    Ok((_, writes)) => write_segments(&mut *handle, &writes),
                    Err(error) => Reply::Failed(error.to_string()),
                };
                let id = frame.get("id").and_then(Value::as_u64).unwrap_or(0);
                if protocol::emit(&mut output, &protocol::result(id, &sid, &reply)).is_err() {
                    return 5;
                }
            }
            Some("shutdown") => {
                drop(protocol::emit(&mut output, &protocol::bye(&sid)));
                return 0;
            }
            Some(other) => {
                eprintln!("unknown frame type {other}");
                return 5;
            }
            None => return 5,
        }
    }
}

/// 按绝对偏移逐段落盘，随后屏障并让来宾重读分区表。
fn write_segments(
    handle: &mut dyn crate::platform::TargetHandle,
    writes: &[protocol::DiskWrite],
) -> Reply {
    for write in writes {
        let end = write.offset.checked_add(write.bytes.len() as u64);
        if end.is_none_or(|end| end > handle.len()) {
            return Reply::Failed(format!(
                "write at offset {} of {} bytes ends past the guest target length {}",
                write.offset,
                write.bytes.len(),
                handle.len()
            ));
        }
        match handle.write_at(write.offset, &write.bytes) {
            Ok(written) if written == write.bytes.len() => {}
            Ok(written) => {
                return Reply::Failed(format!(
                    "short write at offset {}: {written} of {} bytes",
                    write.offset,
                    write.bytes.len()
                ));
            }
            Err(error) => {
                return Reply::Failed(format!("write at offset {} failed: {error}", write.offset));
            }
        }
    }
    if let Err(error) = handle.barrier() {
        return Reply::Failed(format!("flush failed: {error}"));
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

/// 在来宾里把分区上的文件系统撑满分区；先挂载，工具运行后回读，再卸载。
fn grow(platform: &dyn Platform, request: &GrowRequest) -> Reply {
    let device = match platform.partition_device(Path::new(GUEST_DISK), request.partition) {
        Ok(device) => device,
        Err(error) => return Reply::Failed(error.to_string()),
    };
    let mount = match platform.temporary_directory(MOUNT_TAG) {
        Ok(path) => path,
        Err(error) => return Reply::Failed(error.to_string()),
    };
    let mounted = match platform.run(
        Program::Mount,
        &[device.display().to_string(), mount.display().to_string()],
    ) {
        Ok(run) if run.code == Some(0) => run,
        Ok(run) => {
            remove_empty_directory_best_effort(platform, &mount);
            return Reply::Failed(format!(
                "mount exited {}: {}",
                run.code
                    .map_or("by a signal".to_owned(), |code| code.to_string()),
                run.stderr.trim()
            ));
        }
        Err(error) => {
            remove_empty_directory_best_effort(platform, &mount);
            return Reply::Failed(error.to_string());
        }
    };
    drop(mounted);

    let mount_text = mount.display().to_string();
    let device_text = device.display().to_string();
    let invocation = match request.filesystem {
        FsKind::Ext => Some((Program::Resize2fs, vec![device_text.clone()])),
        FsKind::Xfs => Some((Program::XfsGrowfs, vec![mount_text.clone()])),
        FsKind::Btrfs => Some((
            Program::Btrfs,
            vec![
                "filesystem".to_owned(),
                "resize".to_owned(),
                "max".to_owned(),
                mount_text.clone(),
            ],
        )),
        FsKind::Squashfs
        | FsKind::Erofs
        | FsKind::F2fs
        | FsKind::Exfat
        | FsKind::Vfat
        | FsKind::Ntfs
        | FsKind::HfsPlus
        | FsKind::Apfs
        | FsKind::Bcachefs
        | FsKind::Jfs
        | FsKind::Reiserfs
        | FsKind::Udf => None,
    };
    let reply = match invocation {
        None => Reply::Failed(format!(
            "{} has no online grow program",
            request.filesystem.as_str()
        )),
        Some((program, args)) => match platform.run(program, &args) {
            Ok(run) if run.code == Some(0) => {
                if request.filesystem == FsKind::Ext {
                    match read_ext_geometry(platform, &device_text, request.bytes) {
                        Ok(report) => Reply::Applied(report),
                        Err(cause) => Reply::Failed(cause),
                    }
                } else {
                    Reply::Applied(crate::platform::OnlineReport {
                        blocks: None,
                        block_size: None,
                    })
                }
            }
            Ok(run) => Reply::Failed(format!(
                "{} exited {}: {}",
                platform.tool_name(program),
                run.code
                    .map_or("by a signal".to_owned(), |code| code.to_string()),
                run.stderr.trim()
            )),
            Err(error) => Reply::Failed(error.to_string()),
        },
    };

    // 临时挂载点只在卸载成功后回收：卸载失败、被信号终止或出错都保留目录，
    // 避免文件系统仍挂着时删掉挂载点而留下残留。
    match platform.run(Program::Umount, &[mount_text]) {
        Ok(run) if execution::may_remove_after_umount(&run) => {
            remove_empty_directory_best_effort(platform, &mount);
        }
        Ok(run) => {
            return Reply::Failed(format!(
                "umount exited {}: {}",
                run.code
                    .map_or("by a signal".to_owned(), |code| code.to_string()),
                run.stderr.trim()
            ));
        }
        Err(error) => return Reply::Failed(error.to_string()),
    }
    reply
}

/// 回读 ext 的块几何；没长到目标字节数时按失败报告。
fn read_ext_geometry(
    platform: &dyn Platform,
    device: &str,
    expected: u64,
) -> Result<crate::platform::OnlineReport, String> {
    let run = platform
        .run(Program::Dumpe2fs, &["-h".to_owned(), device.to_owned()])
        .map_err(|error| error.to_string())?;
    if run.code != Some(0) {
        return Err(format!(
            "dumpe2fs exited {}: {}",
            run.code
                .map_or("by a signal".to_owned(), |code| code.to_string()),
            run.stderr.trim()
        ));
    }
    let (blocks, block_size) = ext_geometry(&run.stdout)
        .ok_or_else(|| "dumpe2fs did not report the filesystem geometry".to_owned())?;
    let total = blocks
        .checked_mul(block_size)
        .ok_or_else(|| "the filesystem geometry overflows".to_owned())?;
    if total > expected || expected - total >= block_size {
        return Err(format!(
            "the filesystem is {total} bytes, not the expected {expected} bytes rounded to its \
             {block_size}-byte blocks"
        ));
    }
    Ok(crate::platform::OnlineReport {
        blocks: Some(blocks),
        block_size: Some(block_size),
    })
}

fn ext_geometry(stdout: &str) -> Option<(u64, u64)> {
    let mut count = None;
    let mut size = None;
    for line in stdout.lines() {
        if let Some(rest) = line.strip_prefix("Block count:") {
            count = rest
                .split_whitespace()
                .next()
                .and_then(|text| text.parse().ok());
        } else if let Some(rest) = line.strip_prefix("Block size:") {
            size = rest
                .split_whitespace()
                .next()
                .and_then(|text| text.parse().ok());
        }
    }
    count.zip(size)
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

    /// 固定长度的来宾目标；只用于验证按段写入的区间上界。
    struct Memory {
        bytes: Vec<u8>,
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

    #[test]
    fn a_write_segment_past_the_guest_target_is_refused() {
        let mut target = Memory {
            bytes: vec![0u8; 4096],
        };
        let past = [protocol::DiskWrite {
            offset: 4096,
            bytes: vec![0x01],
        }];
        assert!(matches!(
            write_segments(&mut target, &past),
            Reply::Failed(_)
        ));

        let overflow = [protocol::DiskWrite {
            offset: u64::MAX,
            bytes: vec![0x01, 0x02],
        }];
        assert!(matches!(
            write_segments(&mut target, &overflow),
            Reply::Failed(_)
        ));

        let inside = [protocol::DiskWrite {
            offset: 0,
            bytes: vec![0x03],
        }];
        assert!(matches!(
            write_segments(&mut target, &inside),
            Reply::Applied(_)
        ));
        assert_eq!(target.bytes[0], 0x03);
    }
}
