//! 状态根目录的环境变量解析：同一 XDG 与回退规则供 Unix 与 Windows 记录根共用。

use std::ffi::OsStr;
use std::path::{Component, Path, PathBuf};

/// 非空、绝对且不含 `.`/`..` 分量的路径才作为环境变量给出的目录基址。
///
/// 只做词法判定，不 `canonicalize`：状态目录在首次创建前尚不存在，规范化会失败；
/// 拒绝 `..` 后也不会把可穿越路径交给后续的逐级目录打开。
fn plain_absolute_base(value: &OsStr) -> Option<PathBuf> {
    if value.is_empty() {
        return None;
    }
    let path = Path::new(value);
    if !path.is_absolute()
        || path
            .components()
            .any(|component| matches!(component, Component::ParentDir | Component::CurDir))
        || path
            .to_string_lossy()
            .split(['/', '\\'])
            .any(|segment| segment == "." || segment == "..")
    {
        return None;
    }
    Some(path.to_path_buf())
}

/// 解析状态根：优先非空无遍历绝对 `XDG_STATE_HOME` 下的 `diskedit`；空串、相对值或
/// 含遍历分量按 XDG Base Directory 规范忽略并回退 `fallback_base/fallback_subdir`。
/// 两者都不是可用绝对基址时返回 `None`，由调用方按拒绝处理，绝不退回当前目录。
pub fn resolve_state_root(
    xdg_state_home: Option<&OsStr>,
    fallback_base: Option<&OsStr>,
    fallback_subdir: &Path,
) -> Option<PathBuf> {
    if let Some(xdg) = xdg_state_home.and_then(plain_absolute_base) {
        return Some(xdg.join("diskedit"));
    }
    fallback_base
        .and_then(plain_absolute_base)
        .map(|base| base.join(fallback_subdir))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_or_relative_xdg_falls_back_to_absolute_home() {
        let home = OsStr::new("/home/u");
        let expected = Some(PathBuf::from("/home/u/.local/state/diskedit"));
        for bad in ["", "relstate", "a/../b", "./state", "state/."] {
            assert_eq!(
                resolve_state_root(
                    Some(OsStr::new(bad)),
                    Some(home),
                    Path::new(".local/state/diskedit"),
                ),
                expected,
                "XDG_STATE_HOME={bad:?} 不是非空无遍历绝对路径，必须回退 HOME"
            );
        }
    }

    #[test]
    fn dot_dot_xdg_is_not_used_even_when_absolute() {
        assert_eq!(
            resolve_state_root(
                Some(OsStr::new("/srv/state/../escape")),
                Some(OsStr::new("/home/u")),
                Path::new(".local/state/diskedit"),
            ),
            Some(PathBuf::from("/home/u/.local/state/diskedit"))
        );
    }

    #[test]
    fn absolute_xdg_is_used_and_missing_both_returns_none() {
        assert_eq!(
            resolve_state_root(
                Some(OsStr::new("/srv/state")),
                Some(OsStr::new("relhome")),
                Path::new(".local/state/diskedit"),
            ),
            Some(PathBuf::from("/srv/state/diskedit"))
        );
        assert_eq!(
            resolve_state_root(
                None,
                Some(OsStr::new("/home/u")),
                Path::new(".local/state/diskedit")
            ),
            Some(PathBuf::from("/home/u/.local/state/diskedit"))
        );
        assert_eq!(
            resolve_state_root(
                Some(OsStr::new("")),
                Some(OsStr::new("")),
                Path::new("diskedit")
            ),
            None
        );
        assert_eq!(
            resolve_state_root(None, Some(OsStr::new("relhome")), Path::new("diskedit")),
            None
        );
    }

    #[test]
    fn fallback_subdir_controls_the_platform_layout() {
        assert_eq!(
            resolve_state_root(None, Some(OsStr::new("/base/local")), Path::new("diskedit"),),
            Some(PathBuf::from("/base/local/diskedit"))
        );
        assert_eq!(
            resolve_state_root(
                Some(OsStr::new("rel")),
                Some(OsStr::new("/base/local")),
                Path::new("diskedit")
            ),
            Some(PathBuf::from("/base/local/diskedit"))
        );
        assert_eq!(
            resolve_state_root(None, Some(OsStr::new("/base/../x")), Path::new("diskedit")),
            None
        );
    }
}
