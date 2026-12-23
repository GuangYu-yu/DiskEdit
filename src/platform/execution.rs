//! 平台中立的执行判据：写入边界与卸载后的临时目录回收。

use crate::platform::ToolRun;

/// 写入区间 `[offset, offset + buf_len)` 是否落在目标长度之内。
///
/// 越界或 u64 溢出时返回 `InvalidInput`；调用方把路径包成 [`crate::platform::PlatformError::Io`]。
/// 文件与块设备两个分支共用这一条判据，差别只在长度取自此刻元数据还是打开时记下的值。
pub fn write_range_end(
    offset: u64,
    buf_len: usize,
    target_len: u64,
) -> Result<u64, std::io::Error> {
    let end = offset.checked_add(buf_len as u64).ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "write range overflows u64",
        )
    })?;
    if end > target_len {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("write [{offset}, {end}) extends past the target length {target_len}"),
        ));
    }
    Ok(end)
}

/// 卸载成功（退出码 0）才允许回收挂载点临时目录。
///
/// 卸载失败、被信号终止或结局不可知（`ToolOutcome::Indeterminate`）都保留目录：
/// 文件系统还挂着时删掉挂载点会留下残留挂载点，故删除必须排在成功卸载之后。
pub fn may_remove_after_umount(run: &ToolRun) -> bool {
    run.succeeded()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn write_range_end_rejects_a_past_end_or_overflow() {
        let error = write_range_end(4095, 3, 4096).expect_err("越过末尾必须拒绝");
        assert!(error.to_string().contains("extends past"), "{error}");
        let error = write_range_end(u64::MAX, 2, u64::MAX).expect_err("区间溢出 u64 必须拒绝");
        assert!(error.to_string().contains("overflows u64"), "{error}");
    }

    #[test]
    fn write_range_end_accepts_an_in_range_write() {
        let end = write_range_end(4090, 3, 4096).expect("区间内写入成立");
        assert_eq!(end, 4093);
        let end = write_range_end(0, 4096, 4096).expect("贴末尾写入成立");
        assert_eq!(end, 4096);
    }

    #[test]
    fn mount_point_is_removed_only_after_a_successful_umount() {
        use crate::platform::{IndeterminateReason, ToolOutcome};

        let run = |outcome| ToolRun {
            outcome,
            stdout: String::new(),
            stderr: String::new(),
        };
        assert!(may_remove_after_umount(&run(ToolOutcome::Succeeded)));
        assert!(!may_remove_after_umount(&run(ToolOutcome::Failed(1))));
        assert!(!may_remove_after_umount(&run(ToolOutcome::Indeterminate(
            IndeterminateReason::TimedOut
        ))));
    }
}
