//! 区域摘要：对写入前后的字节做稳定的 128 位摘要。
//!
//! 摘要用于核对"读回来的字节是否等于写下去的字节"、记录里的原像标识，以及
//! 写入令牌对声明区间的绑定。散列统一走 [`diskedit_core::record::seal`] 的
//! SHA-256 实现；区域摘要先以长度前缀字段喂入区间起点与长度，再增量喂内容，
//! 因此内容相同但区间不同的两段不会得到同一个摘要。

use diskedit_core::record::seal;
use diskedit_core::region::Region;

use super::ExecError;
use crate::platform::TargetHandle;

/// 128 位区域摘要。
pub type Digest = [u8; 16];

/// 增量摘要器。
#[derive(Clone, Debug)]
pub struct Hasher {
    inner: seal::Hasher,
}

impl Default for Hasher {
    fn default() -> Self {
        Self::new()
    }
}

impl Hasher {
    /// 只覆盖字节内容；记录的 16 字节原像摘要与回读核对共用这一种语义。
    pub fn new() -> Self {
        Self {
            inner: seal::Hasher::new(seal::CONTENT_DOMAIN),
        }
    }

    /// 覆盖区间几何与内容：起点、长度作为带长度前缀的字段先进入摘要。
    fn for_region(region: Region) -> Self {
        let mut inner = seal::Hasher::new(seal::REGION_DOMAIN);
        inner.feed_u64(region.start());
        inner.feed_u64(region.len());
        Self { inner }
    }

    pub fn update(&mut self, bytes: &[u8]) {
        self.inner.update(bytes);
    }

    pub fn finish(&self) -> Digest {
        self.inner.finish16()
    }
}

/// 一次性摘要。
pub fn digest(bytes: &[u8]) -> Digest {
    let mut hasher = Hasher::new();
    hasher.update(bytes);
    hasher.finish()
}

/// 读一段区域并增量摘要；按块读取，单次缓冲不超过 `chunk`。
///
/// 摘要绑定 `region` 的起点与长度，再覆盖读满 `region.len()` 之后的字节：任何
/// 一次读少于请求长度都按 IO 失败返回，不把残缺字节当成区域内容。
pub fn hash_region(
    target: &mut dyn TargetHandle,
    region: Region,
    chunk: usize,
) -> Result<Digest, ExecError> {
    let mut hasher = Hasher::for_region(region);
    let mut offset = region.start();
    let mut remaining = region.len();
    let mut buffer = vec![0u8; chunk.max(1)];
    while remaining > 0 {
        let take = remaining.min(buffer.len() as u64);
        let take_usize = usize::try_from(take).map_err(|_| {
            ExecError::InvalidPlan("a digest chunk does not fit this platform".to_owned())
        })?;
        let read = target
            .read_at(offset, &mut buffer[..take_usize])
            .map_err(ExecError::from)?;
        if read != take_usize {
            return Err(ExecError::Io(format!(
                "read of region ended early: expected {take_usize} bytes, got {read} bytes"
            )));
        }
        hasher.update(&buffer[..take_usize]);
        offset += take;
        remaining -= take;
    }
    Ok(hasher.finish())
}

/// 读一段区域的原始字节；用于表区原像。
///
/// 表区远小于数据区，整段读入是安全的。读取不足时按 IO 失败处理，不返回残缺
/// 原像。
pub fn read_region(
    target: &mut dyn TargetHandle,
    region: Region,
    chunk: usize,
) -> Result<Vec<u8>, ExecError> {
    let len = usize::try_from(region.len()).map_err(|_| {
        ExecError::Io("region length exceeds the range representable on this host".to_owned())
    })?;
    let mut buffer = vec![0u8; len];
    let mut offset = region.start();
    let mut filled = 0;
    while filled < len {
        let take = (len - filled).min(chunk.max(1));
        let read = target
            .read_at(offset, &mut buffer[filled..filled + take])
            .map_err(ExecError::from)?;
        if read != take {
            return Err(ExecError::Io(format!(
                "read of region ended early: expected {take} bytes, got {read} bytes"
            )));
        }
        filled += take;
        offset += take as u64;
    }
    Ok(buffer)
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;
    use crate::platform::{PlatformResult, TargetKind};

    /// 每次只吐出至多 `per_read` 字节的目标；用来注入短读。
    struct ShortReader {
        bytes: Vec<u8>,
        per_read: usize,
    }

    impl TargetHandle for ShortReader {
        fn path(&self) -> &Path {
            Path::new("short-reader")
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
            // 内存测试句柄不持有宿主描述符，不能被载体按继承方式转交。
            None
        }

        fn read_at(&self, offset: u64, buf: &mut [u8]) -> PlatformResult<usize> {
            let start = offset as usize;
            if start >= self.bytes.len() {
                return Ok(0);
            }
            let end = (start + buf.len()).min(self.bytes.len());
            let n = (end - start).min(self.per_read);
            buf[..n].copy_from_slice(&self.bytes[start..start + n]);
            Ok(n)
        }

        fn write_at(&mut self, _offset: u64, buf: &[u8]) -> PlatformResult<usize> {
            Ok(buf.len())
        }

        fn barrier(&mut self) -> PlatformResult<()> {
            Ok(())
        }

        fn refresh_partitions(&mut self) -> PlatformResult<()> {
            Ok(())
        }
    }

    #[test]
    fn same_bytes_same_digest_different_bytes_different_digest() {
        assert_eq!(digest(b"abc"), digest(b"abc"));
        assert_ne!(digest(b"abc"), digest(b"abd"));
        assert_ne!(digest(b""), digest(b"\0"));
    }

    #[test]
    fn incremental_matches_one_shot() {
        let mut hasher = Hasher::new();
        hasher.update(b"ab");
        hasher.update(b"c");
        assert_eq!(hasher.finish(), digest(b"abc"));
    }

    #[test]
    fn a_short_read_of_a_region_is_not_hashed_as_the_region() {
        let bytes = vec![0x5au8; 4096];
        let mut short = ShortReader {
            bytes: bytes.clone(),
            per_read: 100,
        };
        let region = Region::sized(0, 4096).expect("区间");
        let error = hash_region(&mut short, region, 1 << 20)
            .expect_err("短读必须失败，而不是对残缺字节求摘要");
        assert!(error.to_string().contains("ended early"), "{error}");

        let mut full = ShortReader {
            bytes,
            per_read: usize::MAX,
        };
        let mut expected = Hasher::for_region(region);
        expected.update(&[0x5au8; 4096]);
        assert_eq!(
            hash_region(&mut full, region, 1 << 20).expect("读满可求摘要"),
            expected.finish()
        );
    }

    #[test]
    fn the_region_digest_binds_the_start_and_length() {
        // 夹具长度必须覆盖两个区间的并集：第二个区间从 512 起，需要 4608 字节。
        let bytes = vec![0x5au8; 512 + 4096];
        let mut left = ShortReader {
            bytes: bytes.clone(),
            per_read: usize::MAX,
        };
        let mut right = ShortReader {
            bytes,
            per_read: usize::MAX,
        };
        let first = Region::sized(0, 4096).expect("区间");
        let second = Region::sized(512, 4096).expect("区间");
        assert_ne!(
            hash_region(&mut left, first, 1 << 20).expect("摘要"),
            hash_region(&mut right, second, 1 << 20).expect("摘要"),
            "内容相同但区间不同，摘要必须不同"
        );
        assert_ne!(
            digest(b"same bytes"),
            Hasher::for_region(first).finish(),
            "几何参与摘要，不能退化成只散列内容"
        );
    }
}
