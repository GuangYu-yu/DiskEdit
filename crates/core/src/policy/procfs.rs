//! `/proc` 命名空间身份与 `hidepid` 进程枚举权限的纯判定。
//!
//! 本模块不读写文件、不调用系统接口；平台层取得命名空间 inode 与进程 status 文本后
//! 把值传入这里，按同一组规则决定是否允许把进程枚举视为完整。

/// 初始 PID 命名空间在 nsfs 上的固定 inode。
pub const PID_NS_INIT_INO: u64 = 0xEFFF_FFFC;

/// 初始用户命名空间在 nsfs 上的固定 inode。
pub const USER_NS_INIT_INO: u64 = 0xEFFF_FFFD;

/// `CAP_SYS_PTRACE` 在 Linux capability 位掩码中的位编号。
pub const CAP_SYS_PTRACE: u32 = 19;

/// 校验进程 PID 命名空间文件的 inode 是否证明当前进程与挂载的 procfs 超块都在初始 PID 命名空间。
///
/// 仅 `Some(PID_NS_INIT_INO)` 返回 `None`；打开失败（`None`）或其它任何 inode 都返回英文原因。
/// `ns/mnt` 之外仅看 `NSpid` 项数会把“与 `/proc` 同处嵌套 PID 命名空间”误当成初始命名空间。
pub fn initial_pid_namespace_problem(ns_ino: Option<u64>) -> Option<&'static str> {
    match ns_ino {
        Some(PID_NS_INIT_INO) => None,
        None => Some(
            "cannot open /proc/self/ns/pid to verify the initial PID namespace; \
             mounts or processes outside this PID namespace cannot be enumerated completely",
        ),
        Some(_) => Some(
            "this process or its /proc mount is not in the initial PID namespace; \
             mounts or processes outside this PID namespace cannot be enumerated completely",
        ),
    }
}

/// 判定给定 `hidepid` 模式下进程凭据是否足以证明进程目录枚举完整。
///
/// - `0`（off）无需凭据，恒为 `true`。
/// - `1`（noaccess）与 `2`（invisible）要求 `in_init_user_ns`：组豁免比较挂载选项
///   `gid=` 与文件系统组 `fsgid` 或补充组 `Groups`；`CapEff` 含 `CAP_SYS_PTRACE` 也可授权。
///   预检通过后，单个进程 `ns/mnt` 仍因策略拒绝而读取失败时由调用方按错误上抛。
/// - `4`（ptraceable）没有组豁免，只认 `in_init_user_ns` 下的 `CAP_SYS_PTRACE`。
/// - 其它未知模式一律返回 `false`。
///
/// `fsgid` 与补充组编号、挂载选项 `gid=` 以及 `CAP_SYS_PTRACE` 都只在初始用户命名空间
/// 坐标下可比；非初始用户命名空间里的组或 capability 对宿主进程不成立。
pub fn hidepid_enumeration_authorized(
    hidepid_mode: u8,
    option_gid: Option<u32>,
    fsgid: u32,
    supplementary_gids: &[u32],
    cap_sys_ptrace_effective: bool,
    in_init_user_ns: bool,
) -> bool {
    match hidepid_mode {
        0 => true,
        1 | 2 => {
            in_init_user_ns
                && (cap_sys_ptrace_effective
                    || option_gid
                        .is_some_and(|gid| gid == fsgid || supplementary_gids.contains(&gid)))
        }
        4 => in_init_user_ns && cap_sys_ptrace_effective,
        _ => false,
    }
}

/// 从进程 `status` 文本的 `Gid:` 行解析文件系统组 `fsgid`（第四列）。
///
/// `Gid:` 必须恰好有四列 ASCII 十进制 `u32`（real、effective、saved、filesystem）；
/// 缺失、列数不符或含非十进制字符、溢出时返回 `None`。
pub fn filesystem_gid_from_status(status: &str) -> Option<u32> {
    let fields: Vec<&str> = status_field(status, "Gid:")?.split_whitespace().collect();
    if fields.len() != 4 {
        return None;
    }
    ascii_u32(fields[3])
}

/// 从进程 `status` 文本的 `Groups:` 行解析补充组列表。
///
/// 字段存在但列表为空（如 `"Groups:\t"`）返回 `Some(vec![])`；字段缺失或任一 token
/// 不是 ASCII 十进制 `u32` 时返回 `None`，不把解析失败折叠成空列表。
pub fn supplementary_gids_from_status(status: &str) -> Option<Vec<u32>> {
    status_field(status, "Groups:")?
        .split_whitespace()
        .map(ascii_u32)
        .collect()
}

/// 从进程 `status` 文本的 `CapEff:` 行解析十六进制 capability 位掩码。
///
/// 字段缺失、为空或不是合法十六进制 `u64` 时返回 `None`。是否采信其中的位由
/// [`hidepid_enumeration_authorized`] 结合用户命名空间判定。
pub fn effective_capabilities_from_status(status: &str) -> Option<u64> {
    let field = status_field(status, "CapEff:")?.trim();
    if field.is_empty() || !field.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    u64::from_str_radix(field, 16).ok()
}

fn status_field<'a>(status: &'a str, label: &str) -> Option<&'a str> {
    status.lines().find_map(|line| line.strip_prefix(label))
}

fn ascii_u32(token: &str) -> Option<u32> {
    if token.is_empty() || !token.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    token.parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn namespace_inode_constants_are_the_kernel_static_values() {
        assert_eq!(PID_NS_INIT_INO, 0xEFFF_FFFC);
        assert_eq!(USER_NS_INIT_INO, 0xEFFF_FFFD);
        assert_eq!(CAP_SYS_PTRACE, 19);
    }

    #[test]
    fn initial_pid_namespace_accepts_only_its_own_inode() {
        assert_eq!(initial_pid_namespace_problem(Some(0xEFFF_FFFC)), None);
        for rejected in [
            None,
            Some(0xEFFF_FFFD),
            Some(0xEFFF_FFFB),
            Some(4_026_532_346),
            Some(0xF000_0000),
            Some(1),
            Some(0),
        ] {
            let reason = initial_pid_namespace_problem(rejected)
                .unwrap_or_else(|| panic!("{rejected:?} 必须给出拒绝原因"));
            assert!(!reason.is_empty() && reason.is_ascii(), "{reason}");
        }
    }

    #[test]
    fn hidepid_modes_enforce_the_kernel_credential_truth_table() {
        // 行序固定为 (mode, in_init_user_ns)，期望值逐项独立写出。
        const ROWS: [(u8, bool); 10] = [
            (0, true),
            (0, false),
            (1, true),
            (1, false),
            (2, true),
            (2, false),
            (4, true),
            (4, false),
            (3, true),
            (3, false),
        ];
        struct TruthCase {
            label: &'static str,
            option_gid: Option<u32>,
            fsgid: u32,
            groups: &'static [u32],
            cap: bool,
            expected: [bool; 10],
        }
        fn case(
            label: &'static str,
            option_gid: Option<u32>,
            fsgid: u32,
            groups: &'static [u32],
            cap: bool,
            expected: [bool; 10],
        ) -> TruthCase {
            TruthCase {
                label,
                option_gid,
                fsgid,
                groups,
                cap,
                expected,
            }
        }
        let cases = [
            case(
                "no credential matches, no cap",
                Some(1000),
                4000,
                &[4000],
                false,
                [
                    true, true, false, false, false, false, false, false, false, false,
                ],
            ),
            case(
                "no credential matches, cap set",
                Some(1000),
                4000,
                &[4000],
                true,
                [
                    true, true, true, false, true, false, true, false, false, false,
                ],
            ),
            case(
                "fsgid matches, empty groups, no cap",
                Some(2000),
                2000,
                &[],
                false,
                [
                    true, true, true, false, true, false, false, false, false, false,
                ],
            ),
            case(
                "fsgid matches, empty groups, cap set",
                Some(2000),
                2000,
                &[],
                true,
                [
                    true, true, true, false, true, false, true, false, false, false,
                ],
            ),
            case(
                "only egid matches (fsgid and groups differ), no cap",
                Some(1000),
                3000,
                &[3000],
                false,
                [
                    true, true, false, false, false, false, false, false, false, false,
                ],
            ),
            case(
                "only egid matches (fsgid and groups differ), cap set",
                Some(1000),
                3000,
                &[3000],
                true,
                [
                    true, true, true, false, true, false, true, false, false, false,
                ],
            ),
            case(
                "supplementary group matches, no cap",
                Some(1000),
                4000,
                &[5000, 1000],
                false,
                [
                    true, true, true, false, true, false, false, false, false, false,
                ],
            ),
            case(
                "supplementary group matches, cap set",
                Some(1000),
                4000,
                &[5000, 1000],
                true,
                [
                    true, true, true, false, true, false, true, false, false, false,
                ],
            ),
            case(
                "no option gid, no cap",
                None,
                1000,
                &[1000],
                false,
                [
                    true, true, false, false, false, false, false, false, false, false,
                ],
            ),
            case(
                "no option gid, cap set",
                None,
                1000,
                &[1000],
                true,
                [
                    true, true, true, false, true, false, true, false, false, false,
                ],
            ),
        ];
        let mut checked = 0usize;
        for case in cases {
            for ((mode, in_init_user_ns), expected) in ROWS.into_iter().zip(case.expected) {
                assert_eq!(
                    hidepid_enumeration_authorized(
                        mode,
                        case.option_gid,
                        case.fsgid,
                        case.groups,
                        case.cap,
                        in_init_user_ns,
                    ),
                    expected,
                    "{}: mode={mode}, init_user_ns={in_init_user_ns}, cap={}",
                    case.label,
                    case.cap
                );
                checked += 1;
            }
        }
        assert_eq!(checked, 100, "真值表不得漏项");

        let mut unknown_checked = 0usize;
        for mode in [5u8, 6, 7, 255] {
            for in_init_user_ns in [true, false] {
                for cap in [false, true] {
                    for groups in [&[][..], &[1000][..]] {
                        assert!(
                            !hidepid_enumeration_authorized(
                                mode,
                                Some(1000),
                                1000,
                                groups,
                                cap,
                                in_init_user_ns,
                            ),
                            "未知 hidepid 模式 {mode} 必须失败关闭"
                        );
                        unknown_checked += 1;
                    }
                }
            }
        }
        assert_eq!(unknown_checked, 32, "未知模式矩阵不得零命中");
    }

    #[test]
    fn gid_parser_requires_exactly_four_decimal_fields() {
        assert_eq!(filesystem_gid_from_status("Gid:\t1\t2\t3\t4\n"), Some(4));
        assert_eq!(
            filesystem_gid_from_status("Uid:\t0\t0\t0\t0\nGid: 1000 1001 1002 2000\n"),
            Some(2000)
        );
        for bad in [
            "",
            "Uid:\t0\t0\t0\t0\n",
            "Gid:\t\n",
            "Gid:\t1\t2\t3\n",
            "Gid:\t1\t2\t3\t4\t5\n",
            "Gid:\t1\t2\t3\t4x\n",
            "Gid:\t1\t2\t3\t+4\n",
            "Gid:\t1\t2\t3\t-4\n",
            "Gid:\t1\t2\t3\t4294967296\n",
        ] {
            assert_eq!(
                filesystem_gid_from_status(bad),
                None,
                "畸形 Gid 必须拒绝：{bad:?}"
            );
        }
    }

    #[test]
    fn groups_parser_distinguishes_empty_from_missing_or_malformed() {
        assert_eq!(supplementary_gids_from_status("Groups:\t\n"), Some(vec![]));
        assert_eq!(supplementary_gids_from_status("Groups:"), Some(vec![]));
        assert_eq!(
            supplementary_gids_from_status("Groups:\t1000\t2000\t4294967295\n"),
            Some(vec![1000, 2000, 4_294_967_295])
        );
        for bad in [
            "",
            "Gid:\t0\t0\t0\t0\n",
            "Groups:\t1000\txyz\n",
            "Groups:\t+1000\n",
            "Groups:\t-1\n",
            "Groups:\t4294967296\n",
        ] {
            assert_eq!(
                supplementary_gids_from_status(bad),
                None,
                "缺失或畸形 Groups 必须返回 None：{bad:?}"
            );
        }
    }

    #[test]
    fn cap_eff_parser_reads_hex_mask_and_rejects_garbage() {
        assert_eq!(
            effective_capabilities_from_status("CapEff:\t0000000000080000\n"),
            Some(1 << CAP_SYS_PTRACE)
        );
        assert_eq!(
            effective_capabilities_from_status("CapEff:\t00000000aBCdEf01\n"),
            Some(0xABCD_EF01)
        );
        for bad in [
            "",
            "CapEff:\t\n",
            "CapEff:\tnot-hex\n",
            "CapEff:\t0x80000\n",
        ] {
            assert_eq!(effective_capabilities_from_status(bad), None, "{bad:?}");
        }
    }
}
