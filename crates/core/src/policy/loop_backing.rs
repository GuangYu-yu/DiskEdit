//! 节点不可打开时 sysfs `backing_file` 原始字节观测的纯决策。

/// 节点不可打开时的回退结论。
///
/// 只有内核把 `backing_file` 报成 0 字节（`lo_backing_file == NULL`）才能证明该 loop
/// 未绑定；其余情况一律 `Unknown`，不按路径文本排除任何 loop。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoopFallback {
    Unbound,
    Unknown(LoopUnknownReason),
}

/// `Unknown` 的原因类别；正文只说明当前语义，不含内部编号。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoopUnknownReason {
    AttributeUnreadable,
    NonEmptyBackingAttribute,
}

impl LoopUnknownReason {
    pub const fn phrase(self) -> &'static str {
        match self {
            Self::AttributeUnreadable => "the sysfs backing attribute cannot be read",
            Self::NonEmptyBackingAttribute => {
                "a non-empty sysfs backing attribute is path text, not a kernel binding identity"
            }
        }
    }
}

/// 按内核 `loop_attr_backing_file_show` 的语义判定不可打开的 loop。
///
/// `observed` 为 `None` 表示属性读不出；`Some(&[])` 是内核证明 `lo_backing_file == NULL`
/// 的唯一形态（0 字节）；任何非空内容，包括单独一个换行，都是 `Unknown`。
pub fn classify_unopenable_loop_backing(observed: Option<&[u8]>) -> LoopFallback {
    match observed {
        None => LoopFallback::Unknown(LoopUnknownReason::AttributeUnreadable),
        Some([]) => LoopFallback::Unbound,
        Some(_) => LoopFallback::Unknown(LoopUnknownReason::NonEmptyBackingAttribute),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_zero_bytes_yields_unbound() {
        assert_eq!(
            classify_unopenable_loop_backing(Some(b"")),
            LoopFallback::Unbound
        );
        for observed in [
            None,
            Some(b"\n".as_slice()),
            Some(b"/tmp/image.img\n".as_slice()),
            Some(b"/tmp/image.img\n\n".as_slice()),
            Some(b"/tmp/foo (deleted)\n".as_slice()),
            Some(&[0xff, 0xfe][..]),
        ] {
            match classify_unopenable_loop_backing(observed) {
                LoopFallback::Unknown(_) => {}
                other => panic!("{observed:?} must be unknown, got {other:?}"),
            }
        }
    }

    #[test]
    fn unknown_reasons_state_the_semantics_without_internal_ids() {
        for reason in [
            LoopUnknownReason::AttributeUnreadable,
            LoopUnknownReason::NonEmptyBackingAttribute,
        ] {
            let phrase = reason.phrase();
            assert!(!phrase.is_empty());
            assert!(!phrase.contains("  "));
            assert!(!phrase.contains("backing_file"));
            assert!(!phrase.contains("C-"));
        }
    }
}
