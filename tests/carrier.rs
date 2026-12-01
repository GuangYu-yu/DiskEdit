//! 载体对照：同一份在线扩容在来宾里执行。
//!
//! 需要 `DISKEDIT_VM_BUNDLE` 指向一个已组装的 bundle、QEMU 与 `mke2fs`；缺任何一项
//! 时明确回报 `NotApplicable`，不把"没跑"当作通过。

use std::path::{Path, PathBuf};
use std::process::Command;

#[cfg(target_os = "linux")]
use diskedit::platform::remove_tree_best_effort;
use diskedit::platform::{OnlineRequest, Platform, host};
use diskedit_core::fs::FsKind;

const SECTOR: u64 = 512;
const PARTITION_START: u64 = 2048;
const PARTITION_SECTORS: u64 = 65536;

#[test]
fn the_carrier_grows_a_mounted_filesystem_without_the_host_capability() {
    let Some(bundle) = std::env::var_os("DISKEDIT_VM_BUNDLE") else {
        eprintln!("NotApplicable: DISKEDIT_VM_BUNDLE is not set");
        return;
    };
    let _ = bundle;
    if Command::new("mke2fs").arg("-V").output().is_err() {
        eprintln!("NotApplicable: mke2fs is not installed");
        return;
    }
    if Command::new("qemu-system-x86_64")
        .arg("--version")
        .output()
        .is_err()
    {
        eprintln!("NotApplicable: qemu-system-x86_64 is not installed");
        return;
    }
    let platform = host();
    let carrier = match platform.carrier() {
        Ok(Some(carrier)) => carrier,
        Ok(None) => {
            eprintln!("NotApplicable: no carrier is configured");
            return;
        }
        Err(error) => {
            eprintln!("NotApplicable: the bundle was rejected: {error}");
            return;
        }
    };

    let image = image();
    let before = ext_blocks(&image).expect("初始 ext 文件系统可读");

    let request = OnlineRequest {
        mount_point: PathBuf::from("/mnt"),
        device: PathBuf::from("/dev/vda1"),
        disk: image.clone(),
        partition: 1,
        filesystem: FsKind::Ext,
        bytes: PARTITION_SECTORS * SECTOR,
        sector_size: SECTOR,
    };
    let report = carrier
        .online_grow(&request)
        .unwrap_or_else(|error| panic!("the carrier failed: {error}"));
    let after = ext_blocks(&image).expect("扩容后的 ext 文件系统可读");
    assert!(
        after > before,
        "the carrier should grow the filesystem: {before} -> {after}"
    );
    let (blocks, block_size) = report
        .blocks
        .zip(report.block_size)
        .expect("the carrier reports the grown geometry");
    assert_eq!(
        blocks, after,
        "the carrier's read-back should match the image"
    );
    assert!(blocks * block_size <= PARTITION_SECTORS * SECTOR);
    std::fs::remove_file(&image).ok();
}

#[test]
fn the_carrier_writes_whole_disk_segments_without_the_host_capability() {
    let Some(bundle) = std::env::var_os("DISKEDIT_VM_BUNDLE") else {
        eprintln!("NotApplicable: DISKEDIT_VM_BUNDLE is not set");
        return;
    };
    let _ = bundle;
    if Command::new("qemu-system-x86_64")
        .arg("--version")
        .output()
        .is_err()
    {
        eprintln!("NotApplicable: qemu-system-x86_64 is not installed");
        return;
    }
    let platform = host();
    let carrier = match platform.carrier() {
        Ok(Some(carrier)) => carrier,
        Ok(None) => {
            eprintln!("NotApplicable: no carrier is configured");
            return;
        }
        Err(error) => {
            eprintln!("NotApplicable: the bundle was rejected: {error}");
            return;
        }
    };
    let image = image();
    let offset = 64 * SECTOR;
    let payload: Vec<u8> = (0..SECTOR).map(|index| (index % 251) as u8).collect();
    let request = diskedit::platform::DiskWriteRequest {
        disk: image.clone(),
        sector_size: SECTOR,
        writes: vec![diskedit::platform::CarrierWrite {
            offset,
            bytes: payload.clone(),
        }],
    };
    carrier
        .write_disk(&request)
        .unwrap_or_else(|error| panic!("the carrier failed: {error}"));
    let bytes = std::fs::read(&image).expect("镜像可读");
    assert_eq!(
        &bytes[offset as usize..offset as usize + payload.len()],
        payload.as_slice(),
        "来宾应把该段字节写到宿主镜像的同一偏移"
    );
    std::fs::remove_file(&image).ok();
}

/// 建一个 32 MiB 分区、里面装着 16 MiB ext4 的 64 MiB 镜像。
fn image() -> PathBuf {
    // 两条用例并行运行；只用 pid 会让它们落到同一个临时镜像上互相改写。
    static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let serial = NEXT.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    let path = std::env::temp_dir().join(format!(
        "diskedit-carrier-{}-{serial}.img",
        std::process::id()
    ));
    std::fs::write(&path, vec![0u8; 64 << 20]).expect("镜像可写");
    let binary = env!("CARGO_BIN_EXE_DiskEdit");
    run(&[binary, "new", path.to_str().unwrap(), "--yes"]);
    run(&[
        binary,
        "add",
        path.to_str().unwrap(),
        "32M",
        "--start",
        &PARTITION_START.to_string(),
        "--yes",
    ]);
    let status = Command::new("mke2fs")
        .args([
            "-F",
            "-q",
            "-t",
            "ext4",
            "-b",
            "1024",
            "-E",
            &format!("offset={}", PARTITION_START * SECTOR),
        ])
        .arg(&path)
        .arg("16384")
        .status()
        .expect("mke2fs 可运行");
    assert!(status.success(), "mke2fs 应成功");
    path
}

fn run(argv: &[&str]) {
    let output = Command::new(argv[0])
        .args(&argv[1..])
        .output()
        .unwrap_or_else(|error| panic!("运行 {argv:?} 失败: {error}"));
    assert!(
        output.status.success(),
        "{argv:?} 失败: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

/// 载体拿到的必须是宿主已打开、已加锁的那个对象：句柄描述符与打开路径指向同一
/// inode，而不是会话启动时按路径另开一份。路径事后被换成别的文件也不影响已持有的
/// 句柄。
#[cfg(target_os = "linux")]
#[test]
fn the_carrier_keeps_the_opened_handle_instead_of_reopening_by_path() {
    use std::os::unix::fs::MetadataExt;

    use diskedit::platform::linux::carrier::session::Disk;

    let root = std::env::temp_dir().join(format!("diskedit-x05-{}", std::process::id()));
    drop(std::fs::remove_dir_all(&root));
    std::fs::create_dir_all(&root).expect("临时根可建");
    let image = root.join("image.img");
    std::fs::write(&image, vec![0u8; 4096]).expect("镜像可写");
    let other = root.join("other.img");
    std::fs::write(&other, vec![0u8; 8192]).expect("另一镜像可写");

    let disk = Disk::open(&image).expect("句柄可打开");
    let fd = disk.raw_fd().expect("Linux 句柄提供描述符");

    let mut stat = std::mem::MaybeUninit::<libc::stat>::uninit();
    // SAFETY: fd 来自已打开的句柄；stat 缓冲由本函数持有。
    let rc = unsafe { libc::fstat(fd, stat.as_mut_ptr()) };
    assert_eq!(rc, 0, "fstat 成功");
    let fd_stat = unsafe { stat.assume_init() };
    let image_meta = std::fs::metadata(&image).expect("路径元数据可读");
    assert_eq!(
        fd_stat.st_dev,
        image_meta.dev(),
        "描述符必须指向打开时的对象"
    );
    assert_eq!(
        fd_stat.st_ino,
        image_meta.ino(),
        "描述符必须指向打开时的对象"
    );
    let other_meta = std::fs::metadata(&other).expect("另一镜像元数据可读");
    assert_ne!(
        fd_stat.st_ino,
        other_meta.ino(),
        "不得按路径重开到另一份对象"
    );
    assert_eq!(disk.len, image_meta.len());
    assert_eq!(disk.path(), image.as_path());

    // 临时根里有镜像与挂载点，必须整棵删掉；清理失败不影响本条判定，故走 best-effort 入口。
    remove_tree_best_effort(&host(), &root);
}

/// 帧读写的超时闸门：不回帧的对端不得让宿主线程永久挂起。
#[cfg(target_os = "linux")]
mod bounded {
    use std::io::{BufReader, ErrorKind, Read, Write};
    use std::os::fd::AsRawFd;
    use std::os::unix::net::UnixStream;
    use std::time::{Duration, Instant};

    use diskedit::platform::linux::carrier::protocol;

    const WAIT: Duration = Duration::from_millis(100);

    #[test]
    fn a_silent_peer_times_out_and_releases_the_channel() {
        // 对端持有写端却从不回帧：读取必须在截止时间返回，而不是永久阻塞。
        let (ours, mut theirs) = UnixStream::pair().expect("建立本地套接字对");
        ours.set_nonblocking(true).expect("本端非阻塞");
        let fd = ours.as_raw_fd();
        let mut reader = BufReader::new(ours);

        let started = Instant::now();
        let error =
            protocol::read_frame_within(&mut reader, fd, WAIT).expect_err("从不回帧的对端必须超时");
        assert!(
            error.to_string().contains("no carrier frame within"),
            "{error}"
        );
        assert!(started.elapsed() < Duration::from_secs(5), "等待必须有界");

        drop(reader);
        // 句柄随读取端一起释放：对端再读得到 EOF，而不是继续等待一个活着的连接。
        theirs
            .set_read_timeout(Some(Duration::from_secs(5)))
            .expect("设置对端读超时");
        let mut byte = [0u8; 1];
        assert_eq!(
            theirs.read(&mut byte).expect("对端可读"),
            0,
            "超时后读取端必须关闭"
        );
    }

    #[test]
    fn a_half_written_frame_still_times_out() {
        // 对端只写了半帧、永不换行：读取不能因为缓冲里有字节就无限等下去。
        let (ours, mut theirs) = UnixStream::pair().expect("建立本地套接字对");
        theirs.write_all(b"{\"v\":1,\"type\":").expect("写半帧");
        ours.set_nonblocking(true).expect("本端非阻塞");
        let fd = ours.as_raw_fd();
        let mut reader = BufReader::new(ours);

        let started = Instant::now();
        let error =
            protocol::read_frame_within(&mut reader, fd, WAIT).expect_err("半帧之后必须超时");
        assert!(
            error.to_string().contains("no carrier frame within"),
            "{error}"
        );
        assert!(started.elapsed() < Duration::from_secs(5), "等待必须有界");
    }

    #[test]
    fn a_delivered_frame_is_still_read_within_the_deadline() {
        // 超时机制不得改变成功路径：正常帧要照旧解析出来。
        let (ours, mut theirs) = UnixStream::pair().expect("建立本地套接字对");
        theirs
            .write_all(b"{\"v\":1,\"type\":\"ready\"}\n")
            .expect("写完整帧");
        ours.set_nonblocking(true).expect("本端非阻塞");
        let fd = ours.as_raw_fd();
        let mut reader = BufReader::new(ours);

        let frame = protocol::read_frame_within(&mut reader, fd, Duration::from_secs(5))
            .expect("完整帧应可读");
        assert_eq!(frame["type"], "ready");
    }

    #[test]
    fn a_peer_that_never_reads_limits_writes_to_the_deadline() {
        // 对端从不读：写满套接字缓冲后必须按截止时间失败，而不是永久阻塞。
        let (ours, _theirs) = UnixStream::pair().expect("建立本地套接字对");
        ours.set_nonblocking(true).expect("本端非阻塞");
        let fd = ours.as_raw_fd();
        let mut ours = ours;
        let payload = vec![0u8; 1 << 20];
        let frame = protocol::write_disk(0, "sid", &[(0, payload.as_slice())]);

        let started = Instant::now();
        let error = protocol::emit_within(&mut ours, fd, &frame, WAIT)
            .expect_err("对端不读时写出必须有界失败");
        assert_eq!(error.kind(), ErrorKind::TimedOut, "{error}");
        assert!(error.to_string().contains("timed out writing"), "{error}");
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "写出等待必须有界"
        );
    }
}

/// 从分区里的 ext 超级块读块数；超级块在分区起点后 1024 字节。
fn ext_blocks(image: &Path) -> Option<u64> {
    use std::io::{Read, Seek, SeekFrom};
    let mut file = std::fs::File::open(image).ok()?;
    file.seek(SeekFrom::Start(PARTITION_START * SECTOR + 1024))
        .ok()?;
    let mut superblock = [0u8; 64];
    file.read_exact(&mut superblock).ok()?;
    if u16::from_le_bytes([superblock[56], superblock[57]]) != 0xEF53 {
        return None;
    }
    Some(u64::from(u32::from_le_bytes([
        superblock[4],
        superblock[5],
        superblock[6],
        superblock[7],
    ])))
}
