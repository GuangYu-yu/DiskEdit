//! 真实内核文件系统场景：把当前机器当作一次性专用测试机，在 root 下直接执行。
//!
//! 这里只测文件系统语义：loop 设备、建/挂/卸、离线与在线缩放、mkfs、LVM 链。
//! 需要载体语义时由 `tests/carrier.rs` 在同一 job 内启动 QEMU，不把文件系统场景
//! 塞进来宾，也不在测试侧构建来宾。
//!
//! `DISKEDIT_ROOT=1` 表示本地主动运行；`DISKEDIT_REQUIRE_ROOT=1` 表示本档为必跑：
//! 缺 root 或前置条件时失败，而不是静默视为通过。场景开始前先做环境前置校验，
//! 每种目标文件系统必须能建、能挂、能卸；缺工具或缺模块直接计入失败。

use std::fs;
use std::io::{Read, Seek, SeekFrom};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::process::{Output, Stdio};

mod support;

type R = Result<(), String>;

#[test]
fn real_kernel_behaviour_suite() {
    let required = std::env::var("DISKEDIT_REQUIRE_ROOT").as_deref() == Ok("1");
    if !required && std::env::var("DISKEDIT_ROOT").as_deref() != Ok("1") {
        support::evidence::record(&support::evidence::Run {
            gate: "root",
            anchors: ROOT_ANCHORS,
            executor: "host-root",
            acceleration: "none",
            passed: 0,
            failed: 0,
            skipped: 1,
            not_applicable: Some("DISKEDIT_ROOT is not set"),
            no_network: false,
        });
        eprintln!("NoEnvironment: set DISKEDIT_ROOT=1 to run the root suite");
        return;
    }

    let euid = host_command("id")
        .arg("-u")
        .output()
        .expect("run id")
        .stdout;
    if String::from_utf8_lossy(&euid).trim() != "0" {
        support::evidence::record(&support::evidence::Run {
            gate: "root",
            anchors: ROOT_ANCHORS,
            executor: "host-root",
            acceleration: "none",
            passed: 0,
            failed: 0,
            skipped: 1,
            not_applicable: Some("the suite needs euid 0"),
            no_network: false,
        });
        unavailable(required, "the suite needs euid 0");
        return;
    }

    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("target/real-kernel")
        .join(format!("run-{}", std::process::id()));
    drop(fs::remove_dir_all(&dir));
    fs::create_dir_all(&dir).expect("create the scenario directory");

    let ctx = Ctx {
        de: support::process::Scenario::binary().into(),
        dir,
    };

    let planned = SCENARIOS.len();
    let mut ran = 0;
    let mut passed = 0;
    let mut failed = 0;
    let mut failures = Vec::new();

    match preflight(&ctx) {
        Ok(()) => {
            for scenario in SCENARIOS {
                ran += 1;
                let outcome = catch_unwind(AssertUnwindSafe(|| (scenario.run)(&ctx)));
                match outcome {
                    Ok(Ok(())) => {
                        passed += 1;
                        println!("PASS {}", scenario.name);
                    }
                    Ok(Err(detail)) => {
                        failed += 1;
                        println!("FAIL {} :: {detail}", scenario.name);
                        failures.push(scenario.name);
                    }
                    Err(_) => {
                        failed += 1;
                        println!("FAIL {} :: panicked", scenario.name);
                        failures.push(scenario.name);
                    }
                }
            }
        }
        Err(detail) => {
            failed += 1;
            println!("FAIL preflight :: {detail}");
            failures.push("preflight");
        }
    }

    println!(
        "=== REAL_KERNEL_SUMMARY set=job planned={planned} ran={ran} pass={passed} fail={failed} failed=[{}] ===",
        failures.join(" ")
    );
    assert_eq!(failed, 0, "kernel checks failed: {}", failures.join(" "));
    assert_eq!(ran, planned, "the scenario set did not run in full");
    assert!(passed > 0, "no checks ran");
    support::evidence::record(&support::evidence::Run {
        gate: "root",
        anchors: ROOT_ANCHORS,
        executor: "host-root",
        acceleration: "none",
        passed,
        failed,
        skipped: if ran < planned { 1 } else { 0 },
        not_applicable: None,
        no_network: false,
    });
}

struct Ctx {
    de: PathBuf,
    dir: PathBuf,
}

impl Ctx {
    fn de(&self, args: &[&str]) -> Output {
        support::process::product(&self.de, "real-kernel")
            .args(args)
            // 外部工具的输出可能被宿主语言环境改写；固定 C 让结构化解析稳定。
            .env("LC_ALL", "C")
            .env("LANG", "C")
            .env("XDG_STATE_HOME", self.dir.join("state"))
            .output()
            .unwrap_or_else(|error| panic!("run {}: {error}", self.de.display()))
    }

    fn de_ok(&self, args: &[&str]) -> Result<String, String> {
        let output = self.de(args);
        if output.status.code() == Some(0) {
            Ok(String::from_utf8_lossy(&output.stdout).into_owned())
        } else {
            Err(format!(
                "disk edit {args:?} exited with {:?}: {}{}",
                output.status.code(),
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            ))
        }
    }

    fn image(&self, name: &str) -> PathBuf {
        self.dir.join(format!("{name}.img"))
    }
}

struct Scenario {
    name: &'static str,
    run: fn(&Ctx) -> R,
}

const SCENARIOS: &[Scenario] = &[
    Scenario {
        name: "s01_offline_ext4_grow",
        run: s01,
    },
    Scenario {
        name: "s02_offline_ext4_shrink",
        run: s02,
    },
    Scenario {
        name: "s03_mbr_ext4_grow",
        run: s03,
    },
    Scenario {
        name: "s04_btrfs_grow",
        run: s04,
    },
    Scenario {
        name: "s05_online_ext4_grow",
        run: s05,
    },
    Scenario {
        name: "s06_swap_grow",
        run: s06,
    },
    Scenario {
        name: "s07_lvm_online_pv_grow",
        run: s07,
    },
    Scenario {
        name: "s08_move_preserves_data",
        run: s08,
    },
    Scenario {
        name: "s09_alias_refused",
        run: s09,
    },
    Scenario {
        name: "s10_table_edits",
        run: s10,
    },
    Scenario {
        name: "s11_mkfs_and_check",
        run: s11,
    },
    Scenario {
        name: "s12_online_xfs_grow",
        run: s12,
    },
    Scenario {
        name: "s13_vfat_mkfs",
        run: s13,
    },
    Scenario {
        name: "s14_multidevice_btrfs_refused",
        run: s14,
    },
    Scenario {
        name: "s15_ntfs_mkfs_check",
        run: s15,
    },
    Scenario {
        name: "s16_exfat_mkfs_check",
        run: s16,
    },
    Scenario {
        name: "s17_f2fs_mkfs_check",
        run: s17,
    },
    Scenario {
        name: "s18_ntfs_grow",
        run: s18,
    },
    Scenario {
        name: "s19_f2fs_grow",
        run: s19,
    },
    Scenario {
        name: "s20_vfat_grow_refused",
        run: s20,
    },
    Scenario {
        name: "s21_ntfs_shrink",
        run: s21,
    },
    Scenario {
        name: "s22_btrfs_shrink",
        run: s22,
    },
    Scenario {
        name: "s23_lvm_offline_chain",
        run: s23,
    },
    Scenario {
        name: "s24_set_label_uuid",
        run: s24,
    },
];

/// 这套场景同时证明的三条性质。
const ROOT_ANCHORS: &[&str] = &[
    "tests/real_kernel.rs::real_kernel_behaviour_suite",
    "tests/real_kernel.rs::DISKEDIT_REQUIRE_ROOT",
    "tests/real_kernel.rs::the_readiness_predicate_parses_partition_geometry",
];

macro_rules! ensure {
    ($cond:expr, $($arg:tt)*) => {
        if !$cond {
            return Err(format!($($arg)*));
        }
    };
}

fn unavailable(required: bool, why: &str) {
    assert!(!required, "the suite is required but unavailable: {why}");
    eprintln!("NotApplicable: {why}");
}

// ---- 进程与清理 -------------------------------------------------------------

/// root 场景的外部工具直接操作宿主设备与 LVM；保留调用方的用户/缓存/临时目录配置。
fn host_command(program: &str) -> support::process::IsolatedCommand {
    let mut command = support::process::external(program, "real-kernel-host");
    command.inherit_vars(&[
        "HOME",
        "XDG_STATE_HOME",
        "XDG_DATA_HOME",
        "XDG_CACHE_HOME",
        "TMPDIR",
    ]);
    command
}

fn output(program: &str, args: &[&str], stdin: Option<&str>) -> Result<Output, String> {
    let mut command = host_command(program);
    command.args(args);
    if stdin.is_some() {
        command.stdin(Stdio::piped());
    }
    command.stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = command
        .spawn()
        .map_err(|error| format!("cannot run {program}: {error}"))?;
    if let Some(input) = stdin {
        use std::io::Write;
        child
            .stdin
            .as_mut()
            .expect("piped stdin")
            .write_all(input.as_bytes())
            .map_err(|error| format!("cannot write to {program}: {error}"))?;
    }
    child
        .wait_with_output()
        .map_err(|error| format!("cannot wait for {program}: {error}"))
}

fn text(output: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

fn ok(program: &str, args: &[&str]) -> Result<String, String> {
    let result = output(program, args, None)?;
    let body = text(&result);
    if result.status.code() == Some(0) {
        Ok(body)
    } else {
        Err(format!(
            "{program} {args:?} exited with {:?}: {body}",
            result.status.code()
        ))
    }
}

/// 只取标准输出：观测只认结构化字段，诊断信息不能混进解析。
fn out_text(program: &str, args: &[&str]) -> Result<String, String> {
    let result = output(program, args, None)?;
    if result.status.code() == Some(0) {
        Ok(String::from_utf8_lossy(&result.stdout).into_owned())
    } else {
        Err(format!(
            "{program} {args:?} exited with {:?}: {}",
            result.status.code(),
            String::from_utf8_lossy(&result.stderr)
        ))
    }
}

fn must(program: &str, args: &[&str]) -> R {
    ok(program, args).map(|_| ())
}

fn exists(program: &str) -> bool {
    host_command("sh")
        .args(["-c", &format!("command -v {program} >/dev/null 2>&1")])
        .status()
        .map(|status| status.success())
        .unwrap_or(false)
}

struct Loop {
    device: String,
    backing: PathBuf,
}

impl Loop {
    fn new(ctx: &Ctx, name: &str, megabytes: u64) -> Result<Loop, String> {
        let backing = ctx.image(name);
        ok(
            "truncate",
            &["-s", &format!("{megabytes}M"), path(&backing)],
        )?;
        let device = ok("losetup", &["-fP", "--show", path(&backing)])?
            .trim()
            .to_owned();
        ensure!(!device.is_empty(), "losetup returned no device for {name}");
        Ok(Loop { device, backing })
    }

    fn part(&self, number: u32) -> String {
        format!("{}p{number}", self.device)
    }

    fn rescan(&self) -> R {
        // 写表后先让内核重读整表，再同步。整表重读失败时清掉旧节点、按盘上表
        // 重建；只有内核视图与盘上表的 (起始, 扇区数) 完全一致才算就绪。
        // 只看命令退出码会让旧视图通过，后面的工具就会按旧偏移写入。
        let expected = table_geometry(&self.dump()?);
        let mut last = String::new();
        for attempt in 0..20 {
            if attempt > 0 {
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
            drop(output("udevadm", &["settle"], None));
            let reread = output("blockdev", &["--rereadpt", &self.device], None)
                .is_ok_and(|output| output.status.success());
            if !reread {
                drop(output("partx", &["-d", &self.device], None));
                if let Ok(ref added) = output("partx", &["-a", &self.device], None) {
                    last = text(added);
                }
            }
            drop(output("sync", &[], None));
            let actual = match self.kernel_geometry() {
                Ok(geometry) => geometry,
                Err(error) => {
                    // 读不到 sysfs 就不是就绪；空表和空视图相等会把这个错误洗掉。
                    last = error;
                    continue;
                }
            };
            if actual == expected {
                drop(output("udevadm", &["settle"], None));
                std::thread::sleep(std::time::Duration::from_millis(100));
                return Ok(());
            }
        }
        Err(format!(
            "kernel partition view for {} did not match the table: {last}",
            self.device
        ))
    }

    /// 内核真正暴露的分区几何：每对 (起始扇区, 扇区数) 直接来自 sysfs。
    fn kernel_geometry(&self) -> Result<Vec<(u64, u64)>, String> {
        let base = self.device.trim_start_matches("/dev/");
        let directory = PathBuf::from("/sys/block").join(base);
        let mut geometry = Vec::new();
        for entry in
            fs::read_dir(&directory).map_err(|error| format!("read {directory:?}: {error}"))?
        {
            let entry = entry.map_err(|error| format!("read {directory:?}: {error}"))?;
            let name = entry.file_name().to_string_lossy().into_owned();
            if !name.starts_with(&format!("{base}p")) {
                continue;
            }
            let read = |field: &str| {
                let path = entry.path().join(field);
                fs::read_to_string(&path)
                    .map_err(|error| format!("read {path:?}: {error}"))
                    .and_then(|value| {
                        value
                            .trim()
                            .parse::<u64>()
                            .map_err(|error| format!("parse {path:?}: {error}"))
                    })
            };
            geometry.push((read("start")?, read("size")?));
        }
        geometry.sort_unstable();
        Ok(geometry)
    }

    fn diagnostic_content(&self, ctx: &Ctx, label: &str, partition_lba: u64) -> R {
        let layout = ctx
            .de_ok(&["layout", &self.device, "--json"])
            .unwrap_or_else(|error| format!("layout failed: {error}"));
        let sectors = out_text("blockdev", &["--getss", &self.device])
            .unwrap_or_else(|_| "unavailable".to_owned());
        let block_size = out_text("blockdev", &["--getbsz", &self.device])
            .unwrap_or_else(|_| "unavailable".to_owned());
        let dd = out_text(
            "dd",
            &[
                &format!("if={}", self.device),
                "bs=512",
                &format!("skip={partition_lba}"),
                "count=4",
                "status=none",
            ],
        )
        .unwrap_or_else(|error| format!("bytes failed: {error}"));
        let bytes = format_hex(dd.as_bytes());
        std::println!(
            "DIAG-CONTENT {label} disk={device} layout:\n{layout}\nsector_getss={sectors} block_getbsz={block_size} bytes:\n{bytes}",
            device = self.device
        );
        Ok(())
    }

    fn start_lba(&self, number: u32) -> u64 {
        let base = self.device.trim_start_matches("/dev/");
        out_text(
            "cat",
            &[&format!("/sys/block/{base}/{base}p{number}/start")],
        )
        .ok()
        .and_then(|value| value.trim().parse().ok())
        .unwrap_or(0)
    }

    fn diagnostic_geometry(&self, label: &str) -> R {
        let dump = self.dump()?;
        let partx = out_text("partx", &["-s", &self.device])?;
        let partition = self.part(1);
        let base = self.device.trim_start_matches("/dev/");
        let sys_start = out_text("cat", &[&format!("/sys/block/{}/{}p1/start", base, base)])
            .unwrap_or_else(|_| "unavailable".to_owned());
        let partition_sectors = out_text("blockdev", &["--getsz", &partition])
            .unwrap_or_else(|_| "unavailable".to_owned());
        let holders =
            out_text("fuser", &["-v", &partition]).unwrap_or_else(|_| "no holder".to_owned());
        let mounts = out_text("grep", &[&self.device, "/proc/mounts"])
            .unwrap_or_else(|_| "not mounted".to_owned());
        std::println!(
            "DIAG {label} disk={device}\ndump:\n{dump}\npartx:\n{partx}\nsys_start={sys_start} partition_sectors={partition_sectors}\nholders:\n{holders}\nmounts:\n{mounts}",
            device = self.device
        );
        Ok(())
    }

    fn table(&self, script: &str) -> R {
        let result = output("sfdisk", &[&self.device], Some(script))?;
        ensure!(result.status.success(), "sfdisk failed: {}", text(&result));
        Ok(())
    }

    fn dump(&self) -> Result<String, String> {
        ok("sfdisk", &["-d", &self.device])
    }
}

impl Drop for Loop {
    fn drop(&mut self) {
        drop(output("umount", &[path(&self.backing)], None));
        // 分区视图还没被内核释放时 losetup -d 会 EBUSY。留在这里的 loop 会
        // 污染后续场景（设备号复用后分区节点仍指向旧 backing），因此重试到成功。
        for attempt in 0..20 {
            if attempt > 0 {
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
            match output("losetup", &["-d", &self.device], None) {
                Ok(result) if result.status.success() => break,
                _ => continue,
            }
        }
        drop(fs::remove_file(&self.backing));
    }
}

/// 盘上表里每个分区的 (起始扇区, 扇区数)。
fn table_geometry(dump: &str) -> Vec<(u64, u64)> {
    dump.lines()
        .filter(|line| line.contains("start="))
        .filter_map(|line| {
            Some((
                geometry_field(line, "start=")?,
                geometry_field(line, "size=")?,
            ))
        })
        .collect()
}

/// 内核视图里每个分区的 (起始扇区, 扇区数)。
fn geometry_field(line: &str, key: &str) -> Option<u64> {
    let rest = line.split_once(key)?.1.trim_start();
    let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
    digits.parse().ok()
}

/// 就绪判据必须从 sfdisk 的分区行取出几何，而不是按行首逗号计数。
#[test]
fn the_readiness_predicate_parses_partition_geometry() {
    let dump = "label: gpt\n\
        unit: sectors\n\
        /dev/loop0p1 : start=        2048, size=      204800, type=X\n\
        /dev/loop0p2 : start=      206848, size=        1024, type=Y\n";
    assert_eq!(
        table_geometry(dump),
        [(2048, 204800), (206848, 1024)].to_vec()
    );
    assert_ne!(
        table_geometry("/dev/loop0p1 : start=        2048, size=      204800, type=X\n"),
        table_geometry(dump)
    );
    assert!(table_geometry("label: gpt\nunit: sectors\n").is_empty());
}

struct Mount {
    target: PathBuf,
}

impl Mount {
    fn new(device: &str, target: &Path) -> Result<Mount, String> {
        fs::create_dir_all(target)
            .map_err(|error| format!("mkdir {}: {error}", target.display()))?;
        must("mount", &[device, path(target)])?;
        Ok(Mount {
            target: target.to_path_buf(),
        })
    }
}

impl Drop for Mount {
    fn drop(&mut self) {
        drop(output("umount", &[path(&self.target)], None));
    }
}

/// LVM 链的清理守卫：无论场景成功还是中途返回，都先拆 VG/LV 再断开 loop。
struct Lvm {
    vg: String,
    pv: String,
}

impl Drop for Lvm {
    fn drop(&mut self) {
        drop(output("vgchange", &["-an", &self.vg], None));
        drop(output("vgremove", &["-ff", &self.vg], None));
        drop(output("pvremove", &["-y", &self.pv], None));
    }
}

fn path(value: &Path) -> &str {
    value.to_str().expect("临时路径可表示")
}

fn format_hex(bytes: &[u8]) -> String {
    bytes
        .chunks(16)
        .enumerate()
        .map(|(row, chunk)| {
            let offset = format!("{:08x}:", row * 16);
            let groups: Vec<String> = chunk
                .chunks(8)
                .map(|group| {
                    group
                        .iter()
                        .map(|byte| format!("{byte:02x}"))
                        .collect::<Vec<_>>()
                        .join(" ")
                })
                .collect();
            let ascii: String = chunk
                .iter()
                .map(|&byte| {
                    if byte.is_ascii_graphic() {
                        byte as char
                    } else {
                        '.'
                    }
                })
                .collect();
            format!("{offset} {}", groups.join("  "))
                .trim_end()
                .to_owned()
                + "  "
                + &ascii
        })
        .collect::<Vec<_>>()
        .join("\n")
}

// ---- 观测 -------------------------------------------------------------------

fn block_bytes(device: &str) -> Result<u64, String> {
    out_text("blockdev", &["--getsize64", device])?
        .trim()
        .parse()
        .map_err(|error| format!("blockdev size: {error}"))
}

fn ext_blocks(device: &str) -> Result<u64, String> {
    for line in out_text("dumpe2fs", &["-h", device])?.lines() {
        if let Some(value) = line.strip_prefix("Block count:") {
            return value
                .trim()
                .parse()
                .map_err(|error| format!("block count: {error}"));
        }
    }
    Err("dumpe2fs did not report Block count".to_owned())
}

/// f2fs 超级块里的 block_count：结构内偏移 36，绝对偏移 1024 + 36。
fn f2fs_blocks(device: &str) -> Result<u64, String> {
    let mut file = fs::File::open(device).map_err(|error| format!("open {device}: {error}"))?;
    let mut bytes = [0u8; 8];
    file.seek(SeekFrom::Start(1060))
        .and_then(|_| file.read_exact(&mut bytes))
        .map_err(|error| format!("read f2fs superblock: {error}"))?;
    Ok(u64::from_le_bytes(bytes))
}

fn btrfs_total(device: &str) -> Result<u64, String> {
    for line in out_text("btrfs", &["inspect-internal", "dump-super", device])?.lines() {
        let mut parts = line.split_whitespace();
        if parts.next() == Some("total_bytes") {
            return parts
                .next()
                .and_then(|value| value.parse().ok())
                .ok_or_else(|| "btrfs total_bytes is not numeric".to_owned());
        }
    }
    Err("btrfs did not report total_bytes".to_owned())
}

fn ntfs_bytes(device: &str) -> Result<u64, String> {
    for line in out_text("ntfsresize", &["--info", "--force", device])?.lines() {
        if let Some(rest) = line.trim().strip_prefix("Current volume size:") {
            let value = rest
                .split_whitespace()
                .next()
                .ok_or_else(|| "ntfs size is empty".to_owned())?;
            return value.parse().map_err(|error| format!("ntfs size: {error}"));
        }
    }
    Err("ntfsresize did not report the volume size".to_owned())
}

fn blkid(device: &str, field: &str) -> Result<String, String> {
    Ok(out_text("blkid", &["-o", "value", "-s", field, device])?
        .trim()
        .to_owned())
}

fn df_bytes(target: &Path) -> Result<u64, String> {
    let body = out_text("df", &["-B1", "--output=size", path(target)])?;
    body.lines()
        .nth(1)
        .and_then(|line| line.trim().parse().ok())
        .ok_or_else(|| format!("df did not report a size for {}", target.display()))
}

fn md5(file: &Path) -> Result<String, String> {
    Ok(out_text("md5sum", &[path(file)])?
        .split_whitespace()
        .next()
        .unwrap_or_default()
        .to_owned())
}

/// LVM 的字节数可能带小数（按物理范围取整），按浮点读再取整。
fn lvm_size(program: &str, field: &str, target: &str) -> Result<u64, String> {
    let body = out_text(
        program,
        &[
            "--noheadings",
            "--units",
            "b",
            "--nosuffix",
            "-o",
            field,
            target,
        ],
    )?;
    let value = body
        .lines()
        .next()
        .unwrap_or_default()
        .trim()
        .parse::<f64>()
        .map_err(|error| format!("{program} {field}: {error}"))?;
    Ok(value as u64)
}

fn pvs_size(pv: &str) -> Result<u64, String> {
    lvm_size("pvs", "pv_size", pv)
}

fn lvs_size(lv: &str) -> Result<u64, String> {
    lvm_size("lvs", "lv_size", lv)
}

fn mkfs(kind: &str, device: &str) -> R {
    let program = match kind {
        "ext4" => "mkfs.ext4",
        "xfs" => "mkfs.xfs",
        "btrfs" => "mkfs.btrfs",
        "vfat" => "mkfs.vfat",
        "exfat" => "mkfs.exfat",
        "ntfs" => "mkntfs",
        "f2fs" => "mkfs.f2fs",
        other => return Err(format!("unknown filesystem {other}")),
    };
    let args: &[&str] = match kind {
        "ext4" => &["-q", "-F", device],
        "xfs" | "btrfs" => &["-q", "-f", device],
        "f2fs" => &["-f", device],
        "vfat" => &["-F", "32", device],
        "ntfs" => &["-q", "-F", device],
        "exfat" => &[device],
        _ => unreachable!(),
    };
    must(program, args)
}

// ---- 前置校验 ---------------------------------------------------------------

fn preflight(ctx: &Ctx) -> R {
    println!(
        "=== PREFLIGHT set=job user={} kernel={} ===",
        whoami(),
        kernel()
    );
    let mut missing = Vec::new();
    for program in [
        "losetup",
        "partx",
        "blockdev",
        "sfdisk",
        "mkfs.ext4",
        "e2fsck",
        "dumpe2fs",
        "mkfs.btrfs",
        "btrfs",
        "mkswap",
        "swaplabel",
        "mkfs.xfs",
        "xfs_repair",
        "mkfs.vfat",
        "mkfs.exfat",
        "mkntfs",
        "ntfsresize",
        "mkfs.f2fs",
        "fsck.f2fs",
        "pvcreate",
        "vgcreate",
        "lvcreate",
        "vgmknodes",
        "pvs",
        "lvs",
        "blkid",
        "blockdev",
        "md5sum",
        "df",
        "mount",
        "umount",
        "truncate",
        "sync",
    ] {
        if !exists(program) {
            missing.push(program.to_owned());
        }
    }
    ensure!(missing.is_empty(), "missing tools: {}", missing.join(", "));

    let modules = [
        "ext4", "xfs", "btrfs", "vfat", "exfat", "fuse", "f2fs", "loop", "dm_mod",
    ];
    for module in modules {
        drop(output("modprobe", &[module], None));
        if !module_loaded(module) {
            missing.push(format!("module {module}"));
        }
    }
    ensure!(
        missing.is_empty(),
        "missing prerequisites: {}",
        missing.join(", ")
    );

    // 每种目标文件系统必须能建、能挂、能卸；不能只检查命令存在。
    for (name, kind, megabytes, partition) in [
        ("ext4", "ext4", 64, "48M"),
        ("xfs", "xfs", 512, "400M"),
        ("btrfs", "btrfs", 300, "200M"),
        ("vfat", "vfat", 128, "96M"),
        ("exfat", "exfat", 128, "96M"),
        ("ntfs", "ntfs", 256, "192M"),
        ("f2fs", "f2fs", 256, "192M"),
    ] {
        let disk = Loop::new(ctx, &format!("preflight-{name}"), megabytes)?;
        disk.table(&format!("label: gpt\n, {partition}, L\n"))?;
        disk.rescan()?;
        let part = disk.part(1);
        mkfs(kind, &part)?;
        let mount = Mount::new(&part, &ctx.dir.join(format!("preflight-{name}")))?;
        drop(mount);
    }

    // swap 与 LVM 链同样要在场景前证明可用。
    {
        let disk = Loop::new(ctx, "preflight-swap", 64)?;
        disk.table("label: gpt\n, 48M, L\n")?;
        disk.rescan()?;
        let part = disk.part(1);
        must("mkswap", &[&part])?;
        must("swapon", &[&part])?;
        drop(output("swapoff", &[&part], None));
    }
    {
        let disk = Loop::new(ctx, "preflight-lvm", 256)?;
        disk.table("label: gpt\n, 192M, L\n")?;
        disk.rescan()?;
        let part = disk.part(1);
        must("pvcreate", &["-y", "-ff", &part])?;
        must("vgcreate", &["vgpreflight", &part])?;
        let lvm = Lvm {
            vg: "vgpreflight".to_owned(),
            pv: part.clone(),
        };
        must(
            "lvcreate",
            &[
                "-y",
                "-l",
                "100%FREE",
                "-n",
                "lvpreflight",
                "vgpreflight",
                "--wipesignatures",
                "n",
                "-Z",
                "n",
            ],
        )?;
        must("vgmknodes", &[])?;
        must("mkfs.ext4", &["-q", "-F", "/dev/vgpreflight/lvpreflight"])?;
        drop(lvm);
    }
    println!("=== PREFLIGHT DONE ===");
    Ok(())
}

fn module_loaded(module: &str) -> bool {
    // 已加载或内建的模块都会出现在 /sys/module 下；宿主未必有 /lib/modules。
    if Path::new(&format!("/sys/module/{module}")).exists() {
        return true;
    }
    let loaded = fs::read_to_string("/proc/modules").unwrap_or_default();
    if loaded.lines().any(|line| {
        line.split_whitespace()
            .next()
            .is_some_and(|name| name == module || name.starts_with(&format!("{module}_")))
    }) {
        return true;
    }
    let builtin = format!("/lib/modules/{}/modules.builtin", kernel());
    fs::read_to_string(builtin)
        .map(|body| {
            body.lines()
                .any(|line| line.ends_with(&format!("{module}.ko")))
        })
        .unwrap_or(false)
}

fn kernel() -> String {
    fs::read_to_string("/proc/sys/kernel/osrelease")
        .map(|value| value.trim().to_owned())
        .unwrap_or_default()
}

fn whoami() -> String {
    ok("id", &["-u"])
        .map(|value| value.trim().to_owned())
        .unwrap_or_else(|_| "?".to_owned())
}

// ---- 场景 -------------------------------------------------------------------

fn s01(ctx: &Ctx) -> R {
    let disk = Loop::new(ctx, "s01", 300)?;
    disk.table("label: gpt\n, 120M, L\n")?;
    disk.rescan()?;
    let part = disk.part(1);
    mkfs("ext4", &part)?;
    let before = block_bytes(&part)?;
    let blocks_before = ext_blocks(&part)?;
    ctx.de_ok(&[
        "resize",
        &format!("{}:1", disk.device),
        "--grow-to-end",
        "--yes",
    ])?;
    ensure!(
        block_bytes(&part)? > before,
        "partition did not grow: {before} -> {}",
        block_bytes(&part)?
    );
    must("e2fsck", &["-fn", &part])?;
    ensure!(
        ext_blocks(&part)? > blocks_before,
        "filesystem did not grow"
    );
    Ok(())
}

fn s02(ctx: &Ctx) -> R {
    let disk = Loop::new(ctx, "s02", 300)?;
    disk.table("label: gpt\n, 200M, L\n")?;
    disk.rescan()?;
    let part = disk.part(1);
    mkfs("ext4", &part)?;
    let before = block_bytes(&part)?;
    let result = ctx.de(&[
        "resize",
        &format!("{}:1", disk.device),
        "--end",
        "104447",
        "--yes",
    ]);
    if !result.status.success() {
        // 收缩和写表都已提交，只有内核分区视图没刷新（exit 5）时，测试自己重读
        // 再按落盘结果核对；其它任何失败仍然不放过。
        let detail = format!(
            "{}{}",
            String::from_utf8_lossy(&result.stdout),
            String::from_utf8_lossy(&result.stderr)
        );
        ensure!(
            result.status.code() == Some(5) && detail.contains("kernel view did not refresh"),
            "disk edit resize exited with {:?}: {detail}",
            result.status.code()
        );
        disk.rescan()?;
    }
    let after = block_bytes(&part)?;
    ensure!(
        before > after,
        "partition did not shrink: {before} -> {after}"
    );
    must("e2fsck", &["-fn", &part])?;
    Ok(())
}

fn s03(ctx: &Ctx) -> R {
    let disk = Loop::new(ctx, "s03", 300)?;
    disk.table("label: dos\n, 120M, L\n")?;
    disk.rescan()?;
    let part = disk.part(1);
    mkfs("ext4", &part)?;
    let before = block_bytes(&part)?;
    ctx.de_ok(&[
        "resize",
        &format!("{}:1", disk.device),
        "--grow-to-end",
        "--yes",
    ])?;
    ensure!(block_bytes(&part)? > before, "partition did not grow");
    must("e2fsck", &["-fn", &part])?;
    Ok(())
}

fn s04(ctx: &Ctx) -> R {
    let disk = Loop::new(ctx, "s04", 320)?;
    disk.table("label: gpt\n, 200M, L\n")?;
    disk.rescan()?;
    let part = disk.part(1);
    mkfs("btrfs", &part)?;
    ctx.de_ok(&[
        "resize",
        &format!("{}:1", disk.device),
        "--grow-to-end",
        "--yes",
    ])?;
    let total = btrfs_total(&part)?;
    ensure!(
        total <= block_bytes(&part)?,
        "btrfs larger than its partition"
    );
    ensure!(total > 209_715_200, "btrfs did not grow: {total}");
    Ok(())
}

fn s05(ctx: &Ctx) -> R {
    let disk = Loop::new(ctx, "s05", 300)?;
    disk.table("label: gpt\n, 120M, L\n")?;
    disk.rescan()?;
    let part = disk.part(1);
    mkfs("ext4", &part)?;
    let mount = Mount::new(&part, &ctx.dir.join("s05"))?;
    let before = block_bytes(&part)?;
    let fs_before = df_bytes(&mount.target)?;
    ctx.de_ok(&[
        "resize",
        &format!("{}:1", disk.device),
        "--grow-to-end",
        "--yes",
    ])?;
    ensure!(block_bytes(&part)? > before, "partition did not grow");
    ensure!(
        df_bytes(&mount.target)? > fs_before,
        "mounted filesystem did not grow"
    );
    drop(mount);
    must("e2fsck", &["-fn", &part])?;
    Ok(())
}

fn s06(ctx: &Ctx) -> R {
    let disk = Loop::new(ctx, "s06", 300)?;
    disk.table("label: gpt\n, 120M, L\n")?;
    disk.rescan()?;
    let part = disk.part(1);
    must("mkswap", &["-L", "SWAPX", &part])?;
    let before = block_bytes(&part)?;
    ctx.de_ok(&[
        "resize",
        &format!("{}:1", disk.device),
        "--grow-to-end",
        "--yes",
    ])?;
    ensure!(block_bytes(&part)? > before, "partition did not grow");
    must("swapon", &[&part])?;
    let swaps = fs::read_to_string("/proc/swaps").unwrap_or_default();
    let size = swaps
        .lines()
        .nth(1)
        .and_then(|line| line.split_whitespace().nth(2))
        .and_then(|value| value.parse::<u64>().ok())
        .ok_or_else(|| "no active swap".to_owned())?;
    drop(output("swapoff", &[&part], None));
    ensure!(
        size * 1024 >= before.saturating_sub(64 * 1024),
        "swap did not grow"
    );
    let label = out_text("swaplabel", &[&part])?
        .lines()
        .find_map(|line| line.split_whitespace().nth(1).map(str::to_owned))
        .ok_or_else(|| "swaplabel reported no label".to_owned())?;
    ensure!(label == "SWAPX", "swap label changed to {label}");
    Ok(())
}

fn s07(ctx: &Ctx) -> R {
    let disk = Loop::new(ctx, "s07", 320)?;
    disk.table("label: gpt\n, 160M, L\n")?;
    disk.rescan()?;
    let part = disk.part(1);
    must("pvcreate", &["-y", "-ff", &part])?;
    must("vgcreate", &["vgtest", &part])?;
    let lvm = Lvm {
        vg: "vgtest".to_owned(),
        pv: part.clone(),
    };
    // 没有 udev 的环境里 lvcreate 默认要"擦除"新 LV 却拿不到设备节点。
    must(
        "lvcreate",
        &[
            "-y",
            "-l",
            "100%FREE",
            "-n",
            "lvtest",
            "vgtest",
            "--wipesignatures",
            "n",
            "-Z",
            "n",
        ],
    )?;
    must("vgmknodes", &[])?;
    must("mkfs.ext4", &["-q", "-F", "/dev/vgtest/lvtest"])?;
    let during = block_bytes(&part)?;
    let pv_before = pvs_size(&part)?;
    ctx.de_ok(&[
        "resize",
        &format!("{}:1", disk.device),
        "--grow-to-end",
        "--yes",
    ])?;
    ensure!(block_bytes(&part)? > during, "partition did not grow");
    ensure!(pvs_size(&part)? > pv_before, "PV did not grow");
    drop(lvm);
    Ok(())
}

fn s08(ctx: &Ctx) -> R {
    let disk = Loop::new(ctx, "s08", 300)?;
    disk.table("label: gpt\n, 60M, L\n")?;
    disk.rescan()?;
    let part = disk.part(1);
    mkfs("ext4", &part)?;
    let mount = Mount::new(&part, &ctx.dir.join("s08"))?;
    let payload = mount.target.join("payload");
    fs::write(
        &payload,
        (0..2_000_000u32)
            .map(|value| value as u8)
            .collect::<Vec<u8>>(),
    )
    .map_err(|error| format!("write payload: {error}"))?;
    let before = md5(&payload)?;
    drop(mount);
    ctx.de_ok(&[
        "move",
        &format!("{}:1", disk.device),
        "--start",
        "204800",
        "--chunk",
        "1",
        "--yes",
    ])?;
    disk.rescan()?;
    let mount = Mount::new(&part, &ctx.dir.join("s08"))?;
    ensure!(md5(&payload)? == before, "payload changed after the move");
    drop(mount);
    Ok(())
}

fn s09(ctx: &Ctx) -> R {
    let disk = Loop::new(ctx, "s09", 200)?;
    disk.table("label: gpt\n, 100M, L\n")?;
    disk.rescan()?;
    let before = disk.dump()?;
    let result = ctx.de(&[
        "resize",
        &format!("{}:1", disk.device),
        "--grow-to-end",
        "--alias",
        "nope",
        "--yes",
    ]);
    ensure!(
        result.status.code() == Some(2),
        "alias refusal exited with {:?}: {}",
        result.status.code(),
        text(&result)
    );
    ensure!(
        disk.dump()? == before,
        "refusal changed the partition table"
    );
    Ok(())
}

fn s10(ctx: &Ctx) -> R {
    let disk = Loop::new(ctx, "s10", 200)?;
    ctx.de_ok(&["new", &disk.device, "--table", "gpt", "--yes"])?;
    let layout = ctx.de_ok(&["layout", &disk.device, "--json"])?;
    ensure!(
        layout.contains("\"label\":\"gpt\""),
        "layout is not gpt: {layout}"
    );
    ctx.de_ok(&[
        "add",
        &disk.device,
        "64M",
        "--yes",
        "--type-guid",
        "0FC63DAF-8483-4772-8E79-3D69D8477DE4",
    ])?;
    disk.rescan()?;
    ensure!(
        Path::new(&disk.part(1)).exists(),
        "kernel did not create {}",
        disk.part(1)
    );
    ctx.de_ok(&["delete", &format!("{}:1", disk.device), "--yes"])?;
    disk.rescan()?;
    ensure!(
        !Path::new(&disk.part(1)).exists(),
        "kernel still exposes {}",
        disk.part(1)
    );
    Ok(())
}

fn s11(ctx: &Ctx) -> R {
    let disk = Loop::new(ctx, "s11", 200)?;
    disk.table("label: gpt\n, 100M, L\n")?;
    disk.rescan()?;
    disk.diagnostic_geometry("s11-before-mkfs")?;
    let part = disk.part(1);
    ctx.de_ok(&["mkfs", &format!("{}:1", disk.device), "ext4", "--yes"])?;
    ensure!(blkid(&part, "TYPE")? == "ext4", "mkfs did not produce ext4");
    disk.diagnostic_content(ctx, "s11-after-mkfs", 2048)?;
    ctx.de_ok(&["check", &format!("{}:1", disk.device)])?;
    Ok(())
}

fn s12(ctx: &Ctx) -> R {
    let disk = Loop::new(ctx, "s12", 400)?;
    disk.table("label: gpt\n, 320M, L\n")?;
    disk.rescan()?;
    let part = disk.part(1);
    mkfs("xfs", &part)?;
    let mount = Mount::new(&part, &ctx.dir.join("s12"))?;
    let before = block_bytes(&part)?;
    let fs_before = df_bytes(&mount.target)?;
    ctx.de_ok(&[
        "resize",
        &format!("{}:1", disk.device),
        "--grow-to-end",
        "--yes",
    ])?;
    ensure!(block_bytes(&part)? > before, "partition did not grow");
    ensure!(
        df_bytes(&mount.target)? > fs_before,
        "mounted xfs did not grow"
    );
    ensure!(
        ctx.de_ok(&["records", "show", &disk.device])?
            .contains("record: absent"),
        "online xfs grow left a pending record"
    );
    drop(mount);
    must("xfs_repair", &["-n", &part])?;
    Ok(())
}

fn s13(ctx: &Ctx) -> R {
    let disk = Loop::new(ctx, "s13", 120)?;
    disk.table("label: dos\n, 64M, L\n")?;
    disk.rescan()?;
    let part = disk.part(1);
    ctx.de_ok(&["mkfs", &format!("{}:1", disk.device), "vfat", "--yes"])?;
    ensure!(blkid(&part, "TYPE")? == "vfat", "mkfs did not produce vfat");
    disk.diagnostic_content(ctx, "s13-after-mkfs", disk.start_lba(1))?;
    ctx.de_ok(&["check", &format!("{}:1", disk.device)])?;
    Ok(())
}

fn s14(ctx: &Ctx) -> R {
    let a = Loop::new(ctx, "s14a", 256)?;
    let b = Loop::new(ctx, "s14b", 256)?;
    a.table("label: gpt\n, 160M, L\n")?;
    a.rescan()?;
    b.table("label: gpt\n, 160M, L\n")?;
    b.rescan()?;
    let pa = a.part(1);
    let pb = b.part(1);
    must(
        "mkfs.btrfs",
        &["-q", "-f", "-d", "raid0", "-m", "raid0", &pa, &pb],
    )?;
    let before = a.dump()?;
    // 收缩到 280000 扇区：比原来的 329727 小，且不越过分区起点。
    let result = ctx.de(&[
        "resize",
        &format!("{}:1", a.device),
        "--end",
        "280000",
        "--yes",
    ]);
    ensure!(
        result.status.code() == Some(6),
        "multidevice btrfs shrink exited with {:?}: {}{}",
        result.status.code(),
        String::from_utf8_lossy(&result.stdout),
        String::from_utf8_lossy(&result.stderr)
    );
    ensure!(a.dump()? == before, "refusal changed the partition table");
    let target = ctx.dir.join("s14");
    fs::create_dir_all(&target).map_err(|error| format!("create mount point: {error}"))?;
    let target = target.to_str().expect("utf8 mount point");
    must(
        "mount",
        &["-t", "btrfs", "-o", &format!("device={pb}"), &pa, target],
    )?;
    must("umount", &[target])?;
    Ok(())
}

fn s15(ctx: &Ctx) -> R {
    let disk = Loop::new(ctx, "s15", 200)?;
    disk.table("label: gpt\n, 128M, L\n")?;
    disk.rescan()?;
    let part = disk.part(1);
    ctx.de_ok(&["mkfs", &format!("{}:1", disk.device), "ntfs", "--yes"])?;
    ensure!(blkid(&part, "TYPE")? == "ntfs", "mkfs did not produce ntfs");
    disk.diagnostic_content(ctx, "s15-after-mkfs", 2048)?;
    ctx.de_ok(&["check", &format!("{}:1", disk.device)])?;
    Ok(())
}

fn s16(ctx: &Ctx) -> R {
    let disk = Loop::new(ctx, "s16", 200)?;
    disk.table("label: gpt\n, 64M, L\n")?;
    disk.rescan()?;
    let part = disk.part(1);
    ctx.de_ok(&["mkfs", &format!("{}:1", disk.device), "exfat", "--yes"])?;
    ensure!(
        blkid(&part, "TYPE")? == "exfat",
        "mkfs did not produce exfat"
    );
    ctx.de_ok(&["check", &format!("{}:1", disk.device)])?;
    Ok(())
}

fn s17(ctx: &Ctx) -> R {
    let disk = Loop::new(ctx, "s17", 200)?;
    disk.table("label: gpt\n, 64M, L\n")?;
    disk.rescan()?;
    let part = disk.part(1);
    ctx.de_ok(&["mkfs", &format!("{}:1", disk.device), "f2fs", "--yes"])?;
    ensure!(blkid(&part, "TYPE")? == "f2fs", "mkfs did not produce f2fs");
    let result = ctx.de(&["check", &format!("{}:1", disk.device)]);
    let check_text = format!(
        "{}{}",
        String::from_utf8_lossy(&result.stdout),
        String::from_utf8_lossy(&result.stderr)
    );
    ensure!(
        result.status.code() == Some(6)
            && check_text.contains("the f2fs checker has no read-only mode"),
        "f2fs check exited with {:?}: {check_text}",
        result.status.code()
    );
    Ok(())
}

fn s18(ctx: &Ctx) -> R {
    let disk = Loop::new(ctx, "s18", 300)?;
    disk.table("label: gpt\n, 96M, L\n")?;
    disk.rescan()?;
    let part = disk.part(1);
    mkfs("ntfs", &part)?;
    let before = ntfs_bytes(&part)?;
    ctx.de_ok(&[
        "resize",
        &format!("{}:1", disk.device),
        "--grow-to-end",
        "--yes",
    ])?;
    ensure!(ntfs_bytes(&part)? > before, "ntfs volume did not grow");
    Ok(())
}

fn s19(ctx: &Ctx) -> R {
    let disk = Loop::new(ctx, "s19", 300)?;
    disk.table("label: gpt\n, 96M, L\n")?;
    disk.rescan()?;
    disk.diagnostic_geometry("s19-before-resize")?;
    let part = disk.part(1);
    ctx.de_ok(&["mkfs", &format!("{}:1", disk.device), "f2fs", "--yes"])?;
    disk.diagnostic_content(ctx, "s19-after-mkfs", disk.start_lba(1))?;
    let before = f2fs_blocks(&part)?;
    ctx.de_ok(&[
        "resize",
        &format!("{}:1", disk.device),
        "--grow-to-end",
        "--yes",
    ])?;
    ensure!(f2fs_blocks(&part)? > before, "f2fs did not grow");
    Ok(())
}

fn s20(ctx: &Ctx) -> R {
    let disk = Loop::new(ctx, "s20", 300)?;
    disk.table("label: gpt\n, 96M, L\n")?;
    disk.rescan()?;
    let part = disk.part(1);
    mkfs("vfat", &part)?;
    let before = disk.dump()?;
    let result = ctx.de(&[
        "resize",
        &format!("{}:1", disk.device),
        "--grow-to-end",
        "--yes",
    ]);
    ensure!(
        result.status.code() == Some(6),
        "vfat grow exited with {:?}",
        result.status.code()
    );
    ensure!(
        disk.dump()? == before,
        "refusal changed the partition table"
    );
    let mount = Mount::new(&part, &ctx.dir.join("s20"))?;
    drop(mount);
    Ok(())
}

fn s21(ctx: &Ctx) -> R {
    let disk = Loop::new(ctx, "s21", 300)?;
    disk.table("label: gpt\n, 200M, L\n")?;
    disk.rescan()?;
    let part = disk.part(1);
    mkfs("ntfs", &part)?;
    let before = ntfs_bytes(&part)?;
    ctx.de_ok(&[
        "resize",
        &format!("{}:1", disk.device),
        "--end",
        "198655",
        "--yes",
    ])?;
    ensure!(ntfs_bytes(&part)? < before, "ntfs volume did not shrink");
    Ok(())
}

fn s22(ctx: &Ctx) -> R {
    let disk = Loop::new(ctx, "s22", 960)?;
    disk.table("label: gpt\n, 768M, L\n")?;
    disk.rescan()?;
    let part = disk.part(1);
    mkfs("btrfs", &part)?;
    ctx.de_ok(&[
        "resize",
        &format!("{}:1", disk.device),
        "--end",
        "1050623",
        "--yes",
    ])?;
    let total = btrfs_total(&part)?;
    ensure!(
        total <= block_bytes(&part)?,
        "btrfs larger than its partition"
    );
    ensure!(total < 600_000_000, "btrfs did not shrink: {total}");
    Ok(())
}

fn s23(ctx: &Ctx) -> R {
    let disk = Loop::new(ctx, "s23", 600)?;
    disk.table("label: gpt\n, 300M, L\n")?;
    disk.rescan()?;
    let part = disk.part(1);
    must("pvcreate", &["-y", "-ff", &part])?;
    must("vgcreate", &["vgsa", &part])?;
    let lvm = Lvm {
        vg: "vgsa".to_owned(),
        pv: part.clone(),
    };
    must(
        "lvcreate",
        &[
            "-y",
            "-L",
            "64M",
            "-n",
            "lvsa",
            "vgsa",
            "--wipesignatures",
            "n",
            "-Z",
            "n",
        ],
    )?;
    must("vgmknodes", &[])?;
    must("mkfs.ext4", &["-q", "-F", "/dev/vgsa/lvsa"])?;
    let pv_before = pvs_size(&part)?;
    let lv_before = lvs_size("vgsa/lvsa")?;
    ctx.de_ok(&[
        "resize",
        &format!("{}:1", disk.device),
        "--grow-to-end",
        "--grow-lv",
        "--yes",
    ])?;
    ensure!(pvs_size(&part)? > pv_before, "PV did not grow");
    ensure!(lvs_size("vgsa/lvsa")? > lv_before, "LV did not grow");
    must("e2fsck", &["-fn", "/dev/vgsa/lvsa"])?;
    drop(lvm);
    Ok(())
}

fn s24(ctx: &Ctx) -> R {
    let disk = Loop::new(ctx, "s24", 1000)?;
    disk.table(
        "label: gpt\n, 128M, L\n, 64M, L\n, 96M, L\n, 64M, L\n, 64M, L\n, 320M, L\n, 160M, L\n",
    )?;
    disk.rescan()?;

    let p1 = disk.part(1);
    mkfs("ext4", &p1)?;
    ctx.de_ok(&[
        "set",
        &format!("{}:1", disk.device),
        "label",
        "ROOTSA",
        "--yes",
    ])?;
    ensure!(blkid(&p1, "LABEL")? == "ROOTSA", "ext label not applied");
    let wanted = "4d4f4e4b-0000-4000-8000-000000000001";
    ctx.de_ok(&[
        "set",
        &format!("{}:1", disk.device),
        "uuid",
        wanted,
        "--yes",
    ])?;
    ensure!(blkid(&p1, "UUID")? == wanted, "ext uuid not applied");
    let old = blkid(&p1, "UUID")?;
    ctx.de_ok(&[
        "set",
        &format!("{}:1", disk.device),
        "uuid",
        "--random",
        "--yes",
    ])?;
    let new = blkid(&p1, "UUID")?;
    ensure!(
        !new.is_empty() && new != old,
        "ext random uuid did not change"
    );

    let p2 = disk.part(2);
    mkfs("vfat", &p2)?;
    ctx.de_ok(&[
        "set",
        &format!("{}:2", disk.device),
        "label",
        "VFLAB",
        "--yes",
    ])?;
    ensure!(blkid(&p2, "LABEL")? == "VFLAB", "vfat label not applied");
    let result = ctx.de(&[
        "set",
        &format!("{}:2", disk.device),
        "uuid",
        "--random",
        "--yes",
    ]);
    ensure!(
        result.status.code() == Some(3),
        "vfat uuid should be refused"
    );

    let p3 = disk.part(3);
    mkfs("ntfs", &p3)?;
    ctx.de_ok(&[
        "set",
        &format!("{}:3", disk.device),
        "label",
        "NLAB",
        "--yes",
    ])?;
    ensure!(blkid(&p3, "LABEL")? == "NLAB", "ntfs label not applied");
    ctx.de_ok(&[
        "set",
        &format!("{}:3", disk.device),
        "uuid",
        "--random",
        "--yes",
    ])?;
    let result = ctx.de(&[
        "set",
        &format!("{}:3", disk.device),
        "uuid",
        "11111111-1111-4111-8111-111111111111",
        "--yes",
    ]);
    ensure!(
        result.status.code() == Some(3),
        "ntfs explicit uuid should be refused"
    );

    let p4 = disk.part(4);
    mkfs("exfat", &p4)?;
    disk.diagnostic_content(ctx, "s24-before-set-p4", disk.start_lba(4))?;
    ctx.de_ok(&[
        "set",
        &format!("{}:4", disk.device),
        "label",
        "ELAB",
        "--yes",
    ])?;
    ensure!(blkid(&p4, "LABEL")? == "ELAB", "exfat label not applied");

    let p5 = disk.part(5);
    must("mkswap", &[&p5])?;
    let wanted = "22222222-2222-4222-8222-222222222222";
    ctx.de_ok(&[
        "set",
        &format!("{}:5", disk.device),
        "uuid",
        wanted,
        "--yes",
    ])?;
    ensure!(
        out_text("swaplabel", &[&p5])?.contains(wanted),
        "swap uuid not applied"
    );

    let p6 = disk.part(6);
    mkfs("xfs", &p6)?;
    ctx.de_ok(&[
        "set",
        &format!("{}:6", disk.device),
        "label",
        "XLAB",
        "--yes",
    ])?;
    ensure!(blkid(&p6, "LABEL")? == "XLAB", "xfs label not applied");

    let p7 = disk.part(7);
    mkfs("btrfs", &p7)?;
    ctx.de_ok(&[
        "set",
        &format!("{}:7", disk.device),
        "label",
        "BLAB",
        "--yes",
    ])?;
    ensure!(blkid(&p7, "LABEL")? == "BLAB", "btrfs label not applied");

    ensure!(
        ctx.de_ok(&["records", "show", &disk.device])?
            .contains("record: absent"),
        "set operations left a pending record"
    );
    Ok(())
}
