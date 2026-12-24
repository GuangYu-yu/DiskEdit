//! 文件系统内容属性的纯事实：按写入通道准入的卷标值与 UUID 的可写形式。
//!
//! 卷标只有经 [`FsLabel::new`] 按通道（`set` 属性写或 `mkfs` 建卷）判定准入后才能构造；
//! 这里回答字段容量与工具/格式能否原样往返的判据，不拼命令行，也不判断宿主工具是否可用。
//! 能力是否落地由档案表的 `attrs`/`mkfs` 列给出，命令行与执行层都消费同一份结论。

use super::catalog::profile;
use super::profile::{ContentKind, FsKind};
use super::program::Program;

/// 一类内容能接受何种 UUID 写入请求（四态，不折成布尔）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UuidSupport {
    /// 既能写入指定值，也能要求目标生成新值。
    ExplicitAndGenerated,
    /// 只有指定值形式。
    ExplicitOnly,
    /// 只能生成新值；具体值无从落实，必须拒绝而不能静默丢弃。
    GeneratedOnly,
    /// 本实现不为这种内容接 UUID 工具，理由随变体携带。
    No(&'static str),
}

impl UuidSupport {
    /// 能否写入调用方给定的值。
    pub const fn accepts_explicit(self) -> bool {
        matches!(self, Self::ExplicitAndGenerated | Self::ExplicitOnly)
    }

    /// 能否要求目标生成新值。
    pub const fn accepts_generated(self) -> bool {
        matches!(self, Self::ExplicitAndGenerated | Self::GeneratedOnly)
    }

    /// 不支持的固定理由；其余形态为 `None`。
    pub const fn reason(self) -> Option<&'static str> {
        match self {
            Self::No(why) => Some(why),
            Self::ExplicitAndGenerated | Self::ExplicitOnly | Self::GeneratedOnly => None,
        }
    }
}

/// 该内容能否接受 UUID 写入，以及接受哪些形式。
///
/// 来源：各文件系统手册页给出的写入形式——ext/xfs/btrfs 既能写指定值也能要求生成新值、
/// swap 只有指定值形式、ntfs 只能生成 serial（且不是 Windows 卷 UUID）。
pub const fn uuid_support(kind: ContentKind) -> UuidSupport {
    match kind {
        ContentKind::Luks => UuidSupport::No(
            "target is a LUKS container, not a filesystem — the header UUID is changed with \
             `cryptsetup luksUUID --uuid`; this tool sets filesystem UUIDs only",
        ),
        ContentKind::BitLocker => UuidSupport::No(
            "target is a BitLocker volume, not a filesystem — Windows manages it (manage-bde); \
             this tool only identifies it",
        ),
        ContentKind::Filesystem(_)
        | ContentKind::Swap
        | ContentKind::Lvm2Pv
        | ContentKind::Unknown => match profile(kind).uuid_write {
            Some(write) => match (write.explicit.is_some(), write.generated.is_some()) {
                (true, true) => UuidSupport::ExplicitAndGenerated,
                (true, false) => UuidSupport::ExplicitOnly,
                (false, true) => UuidSupport::GeneratedOnly,
                (false, false) => {
                    UuidSupport::No("not wired to a tool — use the filesystem's own utility")
                }
            },
            None => UuidSupport::No("not wired to a tool — use the filesystem's own utility"),
        },
    }
}

/// 一次 UUID 写入请求需要的程序；请求形式落不到工具时为 `None`。
pub const fn uuid_program(kind: ContentKind, generate: bool) -> Option<Program> {
    match profile(kind).uuid_write {
        Some(write) => {
            let supported = if generate {
                write.generated.is_some()
            } else {
                write.explicit.is_some()
            };
            if supported { Some(write.program) } else { None }
        }
        None => None,
    }
}

/// 写卷标需要的程序；内容没有卷标工具时为 `None`。
pub const fn label_program(kind: ContentKind) -> Option<Program> {
    match profile(kind).label_write {
        Some(write) => Some(write.program),
        None => None,
    }
}

/// 卷标写入通道：`set label` 属性写或 `mkfs` 建卷。
///
/// 同一文件系统在不同通道调用不同工具：XFS `set` 经 `xfs_admin` 脚本拼 shell 命令，
/// `mkfs` 直接把 `-L` 交给 `mkfs.xfs`，可安全往返的字符域因此不同。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LabelChannel {
    /// 通过档案 `label_write` 工具原地写卷标。
    Set,
    /// 通过建卷工具的卷标参数在建卷时写卷标。
    Mkfs,
}

/// 已通过指定通道卷标准入的卷标文本。
///
/// 字段私有，唯一构造器 [`FsLabel::new`] 在构造时完成全部判据；计划与执行层携带
/// `FsLabel` 而不是裸字符串，未准入的标签无法进入执行计划。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FsLabel {
    text: String,
}

impl FsLabel {
    /// 按通道与内容类别校验卷标；准入通过才构造值，否则返回给用户看的英文拒绝理由。
    ///
    /// 通用规则：不超过该格式的字段容量、不含控制字符、不以空白开头或结尾、不以 `-`
    /// 开头（新标签通道作为工具取值参数防选项解析）、不是保留无标签拼写 `none`/`NONE`
    /// 或 `<none>`。叠加各通道特定域：XFS `Set` 另拒 `'` 与一切空白，VFAT 两通道另拒
    /// dosfstools 禁字符集，Exfat 两通道统一限可打印 ASCII 并拒 `exfat_bad_char`。
    pub fn new(channel: LabelChannel, kind: ContentKind, text: &str) -> Result<Self, String> {
        match label_problem(channel, kind, text) {
            Some(why) => Err(why),
            None => Ok(Self {
                text: text.to_owned(),
            }),
        }
    }

    /// 已准入的卷标文本。
    pub fn text(&self) -> &str {
        &self.text
    }
}

/// dosfstools v4.2 `src/common.c` `validate_volume_label` 的 0x04 禁字符集（十进制字节值
/// 对应的十六进制区间）：0x22、0x2A..=0x2C、0x2E、0x2F、0x3A..=0x3F、0x5B..=0x5D、0x7C。
/// 0x02 的 <0x20 控制字符已由通用控制字符规则拒绝；0x2D（`-`）不在禁集内。
fn vfat_forbidden_char(ch: char) -> bool {
    matches!(
        ch as u32,
        0x22 | 0x2A..=0x2C | 0x2E | 0x2F | 0x3A..=0x3F | 0x5B..=0x5D | 0x7C
    )
}

/// exfatprogs 1.4.4 `include/libexfat.h` `exfat_bad_char` 判据：0x22、0x2A、0x2F、0x3A、
/// 0x3C、0x3E、0x3F、0x5C、0x7C 以及小于 0x20 的控制字符（后者已由通用规则拒绝）。
fn exfat_forbidden_char(ch: char) -> bool {
    (ch as u32) < 0x20
        || matches!(
            ch as u32,
            0x22 | 0x2A | 0x2F | 0x3A | 0x3C | 0x3E | 0x3F | 0x5C | 0x7C
        )
}

/// 卷标是否可按该通道落在该类内容盘上的定长字段里；不可准入给出拒绝理由。
///
/// 卷标落在定长字段里的类型按字段容量前置校验，超出即拒绝——截断与拒绝是两种结局，
/// 本层不把它们合并成一次"设置成功"。来源：ext 超级块 `s_volume_name[16]` 按字节、
/// xfs 超级块 `s_fname[12]` 按字节、btrfs 超级块 label 含结尾 NUL 共 256 字节、
/// ntfs 卷标字段 128 个 UTF-16 码元、VFAT 卷标字段 11 字节、exfat 11 个 UTF-16 码元、
/// swap 的 `volume_name[16]`（xstrncpy 至多 15 字节）。
fn label_problem(channel: LabelChannel, kind: ContentKind, label: &str) -> Option<String> {
    // 卷标作为取值参数交给外部工具；前导 `-` 会被工具按选项解析，故在唯一入口拒绝。
    // 空串不以前导 `-` 开头。
    if label.starts_with('-') {
        return Some(format!(
            "label {label:?} starts with `-` — it would be parsed as a tool option; \
             choose a label without a leading dash"
        ));
    }
    // 卷标会逐字传给工具并逐字回读比对；控制字符会破坏 argv/输出语法，首尾空白在
    // 工具回显里与格式填充不可区分，因此都在唯一入口拒绝而不是靠 trim 掩盖差异。
    if label.chars().any(char::is_control) {
        return Some(format!(
            "label {label:?} contains a control character; labels must be single-line text"
        ));
    }
    if label.starts_with(char::is_whitespace) || label.ends_with(char::is_whitespace) {
        return Some(format!(
            "label {label:?} starts or ends with whitespace; leading and trailing whitespace \
             cannot be round-tripped exactly through tool output"
        ));
    }
    // `none` 与 `<none>` 是工具表示"没有卷标"的保留写法，字面标签不能与之混淆。
    if label.eq_ignore_ascii_case("none") || label == "<none>" {
        return Some(format!(
            "label {label:?} is the reserved no-label spelling printed by filesystem tools; \
             it cannot be confirmed by reading the label back — choose another label"
        ));
    }
    match kind {
        // ext 超级块卷标字段 s_volume_name[16] 按字节存放，不要求结尾 NUL：填满 16 字节
        // 是合法值，超出即拒绝，不把判决留给工具的参数错误。
        ContentKind::Filesystem(FsKind::Ext) => (label.len() > 16).then(|| {
            format!(
                "ext label exceeds the 16-byte s_volume_name field (got {} bytes); \
                 the kernel and e2fsprogs read at most 16",
                label.len()
            )
        }),
        ContentKind::Filesystem(FsKind::Xfs) => {
            // XFS 标签上限 12 字节（superblock s_fname[12]）：超长时工具会静默截断。
            if label.len() > 12 {
                return Some(format!(
                    "xfs label exceeds 12 bytes (got {}); the on-disk field holds 12",
                    label.len()
                ));
            }
            // `set` 走 xfs_admin.sh：`-L` 值被拼进 `label '...'` 的 shell 字符串经 eval 传给
            // xfs_db 与 xfs_io；`'` 破坏 shell 引号造成注入或写错值，空白把标签切成多个
            // 参数使 xfs_db 报错参数个数却仍退 0 且不写标签。`mkfs` 直接 exec mkfs.xfs 无 shell。
            if channel == LabelChannel::Set && label.contains('\'') {
                return Some(format!(
                    "xfs set label {label:?} contains a single quote; the set-label helper wraps \
                     labels in a shell command where single quotes break quoting, so choose a \
                     label without single quotes (or set it with mkfs)"
                ));
            }
            if channel == LabelChannel::Set && label.chars().any(char::is_whitespace) {
                return Some(format!(
                    "xfs set label {label:?} contains whitespace; the set-label helper splits \
                     whitespace in labels into multiple arguments and the write can exit 0 without \
                     setting the label, so choose a label without whitespace (or set it with mkfs)"
                ));
            }
            None
        }
        // 超级块 label 含结尾 NUL 共 256 字节，超出时 btrfs 拒绝。
        ContentKind::Filesystem(FsKind::Btrfs) if label.len() > 255 => Some(format!(
            "btrfs label exceeds 255 bytes (got {}); btrfs would reject it",
            label.len()
        )),
        // 卷标字段 128 个 UTF-16 码元，超出时工具会截断。
        ContentKind::Filesystem(FsKind::Ntfs) => {
            let units = label.encode_utf16().count();
            (units > 128).then(|| {
                format!("ntfs label exceeds the 128 UTF-16 unit field (got {units} units)")
            })
        }
        // 字段容量是 11 字节；VFAT 按 DOS/OEM 代码页存取标签，所以判据是编码后的
        // 字节数。本实现不做代码页转换（无编码库依赖），因此只收 ASCII。
        // `fatlabel` 与 `mkfs.fat` 的 `validate_volume_label` 对 0x04 禁字符集都直接
        // 报错退出 1，两个通道前置拒绝这些字符不会损失任何可成功的标签。
        ContentKind::Filesystem(FsKind::Vfat) => {
            if !label.is_ascii() {
                Some(format!(
                    "vfat label {label:?} cannot be represented in a DOS code page by this tool \
                     (labels here are accepted as ASCII only); set it with the filesystem's own \
                     utility"
                ))
            } else if label.len() > 11 {
                Some(format!(
                    "vfat label exceeds the 11-byte on-disk field (got {} bytes)",
                    label.len()
                ))
            } else if label.chars().any(vfat_forbidden_char) {
                Some(format!(
                    "vfat label {label:?} contains characters that FAT volume labels do not allow \
                     (not allowed: *?.,;:/\\|+=<>[]\"); choose other characters"
                ))
            } else {
                None
            }
        }
        // 卷标字段 11 个 UTF-16 码元。exfatlabel 用 `exfat_check_name`（基于
        // `exfat_bad_char`）拒绝禁字符，mkfs.exfat 的 `-L` 虽不查 bad_char 但两者都经
        // mbstowcs/wcrtomb 按 locale 转换：固定 LC_ALL=C 下非 ASCII 无法逐字往返。
        // 两通道统一限可打印 ASCII 并拒 `exfat_bad_char` 字符。
        ContentKind::Filesystem(FsKind::Exfat) => {
            let units = label.encode_utf16().count();
            if units > 11 {
                Some(format!(
                    "exfat label exceeds the 11 UTF-16 unit field (got {units} units)"
                ))
            } else if !label.chars().all(|ch| ch.is_ascii() && !ch.is_control()) {
                Some(format!(
                    "exfat label {label:?} must be printable ASCII only: under LC_ALL=C the \
                     exFAT tools cannot round-trip non-ASCII characters through locale conversion"
                ))
            } else if label.chars().any(exfat_forbidden_char) {
                Some(format!(
                    "exfat label {label:?} contains a character forbidden by exFAT volume label \
                     rules (not allowed: \" * / : < > ? \\ |); choose another character"
                ))
            } else {
                None
            }
        }
        // f2fs volume_name 字段为 512 字节，标签按字节计数（多字节字符也一样）；
        // 超过 512 字节时提前拒绝，避免工具在擦除目标之后才失败。
        ContentKind::Filesystem(FsKind::F2fs) if label.len() > 512 => Some(format!(
            "f2fs label exceeds the 512-byte volume_name field (got {} bytes)",
            label.len()
        )),
        // volume_name[16] 留结尾 NUL，xstrncpy 至多复制 n-1 字节，故 15 字节是上限。
        ContentKind::Swap if label.len() > 15 => Some(format!(
            "swap label exceeds the 15-byte volume_name field (got {} bytes)",
            label.len()
        )),
        ContentKind::Filesystem(_)
        | ContentKind::Swap
        | ContentKind::Lvm2Pv
        | ContentKind::Luks
        | ContentKind::BitLocker
        | ContentKind::Unknown => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uuid_forms_follow_the_family_matrix() {
        for kind in [
            ContentKind::Filesystem(FsKind::Ext),
            ContentKind::Filesystem(FsKind::Xfs),
            ContentKind::Filesystem(FsKind::Btrfs),
        ] {
            assert_eq!(
                uuid_support(kind),
                UuidSupport::ExplicitAndGenerated,
                "{kind:?}"
            );
            assert!(uuid_program(kind, false).is_some());
            assert!(uuid_program(kind, true).is_some());
        }
        assert_eq!(uuid_support(ContentKind::Swap), UuidSupport::ExplicitOnly);
        assert!(uuid_program(ContentKind::Swap, false).is_some());
        assert!(uuid_program(ContentKind::Swap, true).is_none());

        assert_eq!(
            uuid_support(ContentKind::Filesystem(FsKind::Ntfs)),
            UuidSupport::GeneratedOnly
        );
        assert!(uuid_program(ContentKind::Filesystem(FsKind::Ntfs), true).is_some());
        assert!(
            uuid_program(ContentKind::Filesystem(FsKind::Ntfs), false).is_none(),
            "ntfs 只能生成 serial，指定值必须拒绝"
        );

        for kind in [
            ContentKind::Filesystem(FsKind::Vfat),
            ContentKind::Filesystem(FsKind::Exfat),
            ContentKind::Filesystem(FsKind::F2fs),
            ContentKind::Lvm2Pv,
            ContentKind::Unknown,
        ] {
            assert!(matches!(uuid_support(kind), UuidSupport::No(_)), "{kind:?}");
            assert!(uuid_program(kind, false).is_none(), "{kind:?}");
            assert!(uuid_program(kind, true).is_none(), "{kind:?}");
        }
        assert!(matches!(
            uuid_support(ContentKind::Luks),
            UuidSupport::No(why) if why.contains("cryptsetup")
        ));
        assert!(matches!(
            uuid_support(ContentKind::BitLocker),
            UuidSupport::No(why) if why.contains("manage-bde")
        ));
    }

    fn admits(channel: LabelChannel, kind: ContentKind, text: &str) -> bool {
        FsLabel::new(channel, kind, text).is_ok()
    }

    #[test]
    fn label_capacities_match_the_on_disk_fields() {
        for channel in [LabelChannel::Set, LabelChannel::Mkfs] {
            assert!(admits(
                channel,
                ContentKind::Filesystem(FsKind::Ext),
                &"x".repeat(16)
            ));
            assert!(!admits(
                channel,
                ContentKind::Filesystem(FsKind::Ext),
                &"x".repeat(17)
            ));

            assert!(admits(
                channel,
                ContentKind::Filesystem(FsKind::Xfs),
                &"x".repeat(12)
            ));
            assert!(!admits(
                channel,
                ContentKind::Filesystem(FsKind::Xfs),
                &"x".repeat(13)
            ));

            assert!(admits(
                channel,
                ContentKind::Filesystem(FsKind::Btrfs),
                &"x".repeat(255)
            ));
            assert!(!admits(
                channel,
                ContentKind::Filesystem(FsKind::Btrfs),
                &"x".repeat(256)
            ));

            assert!(admits(
                channel,
                ContentKind::Filesystem(FsKind::Ntfs),
                &"x".repeat(128)
            ));
            assert!(!admits(
                channel,
                ContentKind::Filesystem(FsKind::Ntfs),
                &"x".repeat(129)
            ));

            assert!(admits(
                channel,
                ContentKind::Filesystem(FsKind::Vfat),
                "LABEL"
            ));
            assert!(!admits(
                channel,
                ContentKind::Filesystem(FsKind::Vfat),
                &"x".repeat(12)
            ));
            assert!(
                !admits(channel, ContentKind::Filesystem(FsKind::Vfat), "卷标"),
                "本实现只接受 ASCII 卷标"
            );

            assert!(admits(
                channel,
                ContentKind::Filesystem(FsKind::Exfat),
                &"x".repeat(11)
            ));
            assert!(!admits(
                channel,
                ContentKind::Filesystem(FsKind::Exfat),
                &"x".repeat(12)
            ));

            assert!(admits(channel, ContentKind::Swap, &"x".repeat(15)));
            assert!(!admits(channel, ContentKind::Swap, &"x".repeat(16)));

            assert!(admits(
                channel,
                ContentKind::Filesystem(FsKind::F2fs),
                &"x".repeat(512)
            ));
            assert!(!admits(
                channel,
                ContentKind::Filesystem(FsKind::F2fs),
                &"x".repeat(513)
            ));
        }

        // 没有卷标字段的内容不在这里拒绝：能力闸会先把它们拦下。
        assert!(admits(LabelChannel::Set, ContentKind::Lvm2Pv, "anything"));
    }

    #[test]
    fn f2fs_labels_obey_the_installed_tool_byte_limit() {
        let f2fs = ContentKind::Filesystem(FsKind::F2fs);
        assert!(admits(LabelChannel::Mkfs, f2fs, &"x".repeat(512)));
        assert!(
            !admits(LabelChannel::Mkfs, f2fs, &"x".repeat(513)),
            "mkfs.f2fs rejects labels over 512 bytes"
        );
        assert!(admits(LabelChannel::Mkfs, f2fs, "é".repeat(256).as_str()));
        assert!(
            !admits(LabelChannel::Mkfs, f2fs, "é".repeat(257).as_str()),
            "limit is 512 bytes, not characters"
        );
    }

    #[test]
    fn edge_whitespace_and_control_characters_are_refused_in_labels() {
        for channel in [LabelChannel::Set, LabelChannel::Mkfs] {
            for kind in [
                ContentKind::Filesystem(FsKind::Ext),
                ContentKind::Filesystem(FsKind::Btrfs),
                ContentKind::Filesystem(FsKind::Ntfs),
                ContentKind::Filesystem(FsKind::Vfat),
                ContentKind::Filesystem(FsKind::Exfat),
                ContentKind::Swap,
            ] {
                assert!(admits(channel, kind, "DATA"), "{kind:?} {channel:?}");
                assert!(admits(channel, kind, "MY DATA"), "{kind:?} {channel:?}");
                assert!(!admits(channel, kind, " DATA"), "{kind:?} {channel:?}");
                assert!(!admits(channel, kind, "DATA "), "{kind:?} {channel:?}");
                assert!(!admits(channel, kind, "DA\nTA"), "{kind:?} {channel:?}");
            }
        }
    }

    #[test]
    fn channel_specific_label_domains_differ_only_where_tools_differ() {
        let xfs = ContentKind::Filesystem(FsKind::Xfs);
        assert!(FsLabel::new(LabelChannel::Mkfs, xfs, "it's ok").is_ok());
        assert!(FsLabel::new(LabelChannel::Mkfs, xfs, "AB\"CD").is_ok());
        assert!(FsLabel::new(LabelChannel::Set, xfs, "it's").is_err());
        assert!(FsLabel::new(LabelChannel::Set, xfs, "MY DATA").is_err());
        assert!(FsLabel::new(LabelChannel::Set, xfs, "AB\"CD").is_ok());

        let vfat = ContentKind::Filesystem(FsKind::Vfat);
        for channel in [LabelChannel::Set, LabelChannel::Mkfs] {
            assert!(!admits(channel, vfat, "A.B"));
            assert!(!admits(channel, vfat, "A,B"));
            assert!(!admits(channel, vfat, "A+B"));
            assert!(admits(channel, vfat, "A-B"));
        }

        let exfat = ContentKind::Filesystem(FsKind::Exfat);
        for channel in [LabelChannel::Set, LabelChannel::Mkfs] {
            assert!(admits(channel, exfat, "A.B"));
            assert!(!admits(channel, exfat, "A/B"));
            assert!(!admits(channel, exfat, "é"));
        }
        assert_eq!(
            FsLabel::new(LabelChannel::Set, xfs, "XFS")
                .expect("valid label")
                .text(),
            "XFS"
        );
    }

    #[test]
    fn labels_starting_with_a_dash_are_refused_for_every_writable_family() {
        let writable = [
            ContentKind::Filesystem(FsKind::Ext),
            ContentKind::Filesystem(FsKind::Xfs),
            ContentKind::Filesystem(FsKind::Btrfs),
            ContentKind::Filesystem(FsKind::Ntfs),
            ContentKind::Filesystem(FsKind::Vfat),
            ContentKind::Filesystem(FsKind::Exfat),
            ContentKind::Swap,
        ];
        for channel in [LabelChannel::Set, LabelChannel::Mkfs] {
            for kind in writable {
                assert!(label_program(kind).is_some(), "{kind:?} 应为可写卷标族");
                assert!(
                    !admits(channel, kind, "-rf"),
                    "{kind:?} {channel:?} 必须拒绝前导 `-` 的卷标"
                );
            }
        }
        // 空串仍走既有容量规则，不被前导判断误伤。
        assert!(admits(
            LabelChannel::Set,
            ContentKind::Filesystem(FsKind::Ext),
            ""
        ));
    }

    #[test]
    fn reserved_no_label_spellings_are_refused() {
        for channel in [LabelChannel::Set, LabelChannel::Mkfs] {
            for label in ["none", "NONE", "None", "<none>"] {
                for kind in [
                    ContentKind::Filesystem(FsKind::Ext),
                    ContentKind::Filesystem(FsKind::Xfs),
                    ContentKind::Filesystem(FsKind::Btrfs),
                    ContentKind::Swap,
                ] {
                    assert!(
                        !admits(channel, kind, label),
                        "{kind:?} {channel:?} must refuse the reserved label {label:?}"
                    );
                }
            }
        }
        assert!(admits(
            LabelChannel::Set,
            ContentKind::Filesystem(FsKind::Ext),
            "nonempty"
        ));
    }

    #[test]
    fn label_programs_come_from_the_attrs_column() {
        assert_eq!(
            label_program(ContentKind::Filesystem(FsKind::Ext)),
            Some(Program::Tune2fs)
        );
        assert_eq!(
            label_program(ContentKind::Filesystem(FsKind::Vfat)),
            Some(Program::Fatlabel)
        );
        assert_eq!(label_program(ContentKind::Swap), Some(Program::Swaplabel));
        assert_eq!(label_program(ContentKind::Lvm2Pv), None);
        assert_eq!(label_program(ContentKind::Unknown), None);
    }
}
