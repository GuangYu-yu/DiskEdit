//! 节点不可打开时 sysfs `backing_file` 回退判据的纯决策。

/// 当前用户能否在祖先目录中替换承载路径的目录项。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PathReplaceability {
    NonReplaceable,
    Replaceable,
    Unknown,
}

/// 节点不可打开时平台层取得的承载观测事实。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UnopenableLoopBacking {
    AttributeUnreadable,
    Unbound,
    IdentityResolved {
        dev: u64,
        ino: u64,
        replaceable: PathReplaceability,
    },
    IdentityUnresolved,
}

/// 回退结论；`Identity` 由调用方与目标身份比较，相等判占用、不同则跳过此 loop。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoopFallback {
    Unbound,
    Identity(u64, u64),
    Unknown(LoopUnknownReason),
}

/// `Unknown` 原因类别；平台层据此给出可读说明，不把未知写成空闲。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoopUnknownReason {
    AttributeUnreadable,
    IdentityUnresolved,
    PathReplaceable,
    ReplaceabilityUnknown,
}

/// 当前进程对祖先目录的内核 `access(W_OK)` 访问结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AncestorAccess {
    Writable,
    NotWritable,
    Error,
}

/// 判断当前用户能否操纵目录 `dir_uid` 中的目录项。
///
/// 返回 `Some(true)` 表示可操纵（目录属主可 `chmod` 加写位，或内核 `access(W_OK)`（含 ACL）
/// 判 可写）；`Some(false)` 表示目录非属主且内核判不可写；内核权限查询本身
/// 失败返回 `None`（不可判为不可操纵）。
pub fn directory_entry_manipulable(
    euid: u32,
    dir_uid: u32,
    access: AncestorAccess,
) -> Option<bool> {
    if euid == 0 || dir_uid == euid {
        return Some(true);
    }
    match access {
        AncestorAccess::Writable => Some(true),
        AncestorAccess::NotWritable => Some(false),
        AncestorAccess::Error => None,
    }
}

impl LoopUnknownReason {
    pub const fn phrase(self) -> &'static str {
        match self {
            Self::AttributeUnreadable => "sysfs backing_file cannot be read",
            Self::IdentityUnresolved => {
                "the backing_file path cannot be stat-ed to a current file identity"
            }
            Self::PathReplaceable => "the backing_file directory entry is replaceable by this user",
            Self::ReplaceabilityUnknown => {
                "whether this user can replace the backing_file directory entry cannot be established"
            }
        }
    }
}

/// 祖先链逐项聚合：只要当前层可操纵或不可确认立即返回对应非 `NonReplaceable` 结论；
/// 当前层确认不可操纵时保留已有结论（前缀均不可操纵时即为 `NonReplaceable`）。
pub fn merge_ancestor_manipulability(
    current: PathReplaceability,
    dir_manipulable: Option<bool>,
) -> PathReplaceability {
    match dir_manipulable {
        Some(true) => PathReplaceability::Replaceable,
        None => PathReplaceability::Unknown,
        Some(false) => current,
    }
}

/// 节点不可打开时对 sysfs 承载观测的纯回退判定。
///
/// 与 `LOOP_GET_STATUS64` 主路径不同，只有节点本身打不开时才允许用 sysfs 属性排除
/// 未绑定或证明与目标不是同一文件；任何解析歧义都返回 `Unknown` 而不是折叠为空闲。
pub fn classify_unopenable_loop_backing(
    obs: &UnopenableLoopBacking,
    target: (u64, u64),
) -> LoopFallback {
    match obs {
        UnopenableLoopBacking::AttributeUnreadable => {
            LoopFallback::Unknown(LoopUnknownReason::AttributeUnreadable)
        }
        UnopenableLoopBacking::Unbound => LoopFallback::Unbound,
        UnopenableLoopBacking::IdentityUnresolved => {
            LoopFallback::Unknown(LoopUnknownReason::IdentityUnresolved)
        }
        UnopenableLoopBacking::IdentityResolved {
            dev,
            ino,
            replaceable,
        } => {
            if (*dev, *ino) == target || *replaceable == PathReplaceability::NonReplaceable {
                LoopFallback::Identity(*dev, *ino)
            } else if *replaceable == PathReplaceability::Replaceable {
                LoopFallback::Unknown(LoopUnknownReason::PathReplaceable)
            } else {
                LoopFallback::Unknown(LoopUnknownReason::ReplaceabilityUnknown)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_unbound_attribute_yields_unbound_and_unreadable_attribute_is_unknown() {
        assert_eq!(
            classify_unopenable_loop_backing(&UnopenableLoopBacking::Unbound, (8, 10)),
            LoopFallback::Unbound
        );
        assert_eq!(
            classify_unopenable_loop_backing(&UnopenableLoopBacking::AttributeUnreadable, (8, 10)),
            LoopFallback::Unknown(LoopUnknownReason::AttributeUnreadable)
        );
        assert_eq!(
            classify_unopenable_loop_backing(&UnopenableLoopBacking::IdentityUnresolved, (8, 10)),
            LoopFallback::Unknown(LoopUnknownReason::IdentityUnresolved)
        );
    }

    #[test]
    fn unrelated_non_replaceable_backing_does_not_block_an_unrelated_target() {
        let obs = UnopenableLoopBacking::IdentityResolved {
            dev: 7,
            ino: 42,
            replaceable: PathReplaceability::NonReplaceable,
        };
        assert_eq!(
            classify_unopenable_loop_backing(&obs, (7, 999)),
            LoopFallback::Identity(7, 42),
            "已解析且不可替换的其它文件身份应交由调用方排除本 loop，而不是给整个目标报 Unknown"
        );
    }

    #[test]
    fn matching_backing_identity_is_returned_even_when_path_is_replaceable() {
        for replaceable in [
            PathReplaceability::NonReplaceable,
            PathReplaceability::Replaceable,
        ] {
            let obs = UnopenableLoopBacking::IdentityResolved {
                dev: 7,
                ino: 999,
                replaceable,
            };
            assert_eq!(
                classify_unopenable_loop_backing(&obs, (7, 999)),
                LoopFallback::Identity(7, 999),
                "解析出的身份与目标一致就是绑定事实，与路径可替换性无关"
            );
        }
    }

    #[test]
    fn different_but_replaceable_or_unknown_replaceability_is_unknown() {
        for (replaceable, reason) in [
            (
                PathReplaceability::Replaceable,
                LoopUnknownReason::PathReplaceable,
            ),
            (
                PathReplaceability::Unknown,
                LoopUnknownReason::ReplaceabilityUnknown,
            ),
        ] {
            let obs = UnopenableLoopBacking::IdentityResolved {
                dev: 7,
                ino: 42,
                replaceable,
            };
            assert_eq!(
                classify_unopenable_loop_backing(&obs, (7, 999)),
                LoopFallback::Unknown(reason)
            );
        }
        for reason in [
            LoopUnknownReason::AttributeUnreadable,
            LoopUnknownReason::IdentityUnresolved,
            LoopUnknownReason::PathReplaceable,
            LoopUnknownReason::ReplaceabilityUnknown,
        ] {
            assert!(!reason.phrase().is_empty());
            assert!(!reason.phrase().contains("C-"));
        }
    }

    #[test]
    fn ancestor_manipulability_honors_owner_chmod_acl_write_and_access_errors() {
        assert_eq!(
            directory_entry_manipulable(1000, 1000, AncestorAccess::NotWritable),
            Some(true),
            "目录属主即使当前权限位只读也可 chmod 加写后替换其中目录项"
        );
        assert_eq!(
            directory_entry_manipulable(1000, 0, AncestorAccess::Writable),
            Some(true),
            "非属主在 ACL 或组授权下可写目录时必须判可操纵（由内核 access 结果体现）"
        );
        assert_eq!(
            directory_entry_manipulable(1000, 0, AncestorAccess::NotWritable),
            Some(false)
        );
        assert_eq!(
            directory_entry_manipulable(1000, 0, AncestorAccess::Error),
            None,
            "内核权限查询错误不可折叠为不可操纵"
        );
        assert_eq!(
            directory_entry_manipulable(0, 0, AncestorAccess::Error),
            Some(true)
        );
    }

    #[test]
    fn ancestor_merge_only_all_non_manipulable_yields_non_replaceable() {
        use PathReplaceability::{NonReplaceable, Replaceable, Unknown};
        let mut cur = NonReplaceable;
        cur = merge_ancestor_manipulability(cur, Some(false));
        assert_eq!(
            cur, NonReplaceable,
            "祖先全不可操纵时聚合必须保持 NonReplaceable"
        );
        cur = merge_ancestor_manipulability(cur, None);
        assert_eq!(cur, Unknown);
        cur = merge_ancestor_manipulability(NonReplaceable, Some(true));
        assert_eq!(cur, Replaceable);
        assert_eq!(
            merge_ancestor_manipulability(Replaceable, Some(false)),
            Replaceable
        );
    }
}
