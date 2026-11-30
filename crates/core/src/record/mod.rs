//! 持久记录：16 字节头、帧编解码与纯前缀恢复。
//!
//! 记录只追加，帧序号连续。载荷固定前缀描述目标身份与计划摘要，随后是帧。
//! 恢复器不读目标、不看时钟：输入为记录字节与当前指纹，输出为确定的恢复结论。

pub mod codec;
pub mod frame;
pub mod header;
pub mod recover;

/// 规范编码与摘要：全仓库只有这一份实现。
///
/// 所有参与绑定的摘要输入都先经过同一个 [`Encoder`]：每个字段带 8 字节小端长度
/// 前缀，域标签也是第一个字段。这样变长字段（名字、路径、字节流）之间不会因为
/// 直接拼接而互相吞并，几何、来源等级与容量也能作为独立字段进入摘要。
pub mod seal {
    use sha2::{Digest as _, Sha256};

    /// 内容字节流的域标签。
    pub const CONTENT_DOMAIN: &[u8] = b"diskedit/content/v1";
    /// 单段区域（起点、长度、内容）的域标签。
    pub const REGION_DOMAIN: &[u8] = b"diskedit/region/v1";
    /// 一组声明区间的域标签。
    pub const REGION_SET_DOMAIN: &[u8] = b"diskedit/regions/v1";
    /// 目标长度代次的域标签。
    pub const LENGTH_DOMAIN: &[u8] = b"diskedit/length-generation/v1";
    /// 用户声明名的域标签。
    pub const DECLARED_DOMAIN: &[u8] = b"diskedit/declared-name/v1";
    /// 计划摘要的域标签。
    pub const PLAN_DOMAIN: &[u8] = b"diskedit/plan/v1";
    /// 请求摘要的域标签。
    pub const REQUEST_DOMAIN: &[u8] = b"diskedit/request/v1";

    /// 带长度前缀的规范编码器。
    #[derive(Default)]
    pub struct Encoder {
        out: Vec<u8>,
    }

    impl Encoder {
        /// 以域标签开头的编码器：域标签本身就是第一个长度前缀字段。
        pub fn new(domain: &[u8]) -> Self {
            let mut encoder = Self::default();
            encoder.field(domain);
            encoder
        }

        /// 追加一个长度前缀字段。
        pub fn field(&mut self, bytes: &[u8]) {
            self.out
                .extend_from_slice(&(bytes.len() as u64).to_le_bytes());
            self.out.extend_from_slice(bytes);
        }

        pub fn u8(&mut self, value: u8) {
            self.field(&[value]);
        }

        pub fn u32(&mut self, value: u32) {
            self.field(&value.to_le_bytes());
        }

        pub fn u64(&mut self, value: u64) {
            self.field(&value.to_le_bytes());
        }

        /// 取走编码结果。
        pub fn finish(self) -> Vec<u8> {
            self.out
        }
    }

    /// 流式 SHA-256：域标签与前缀字段使用与 [`Encoder`] 相同的长度前缀编码。
    #[derive(Clone, Debug)]
    pub struct Hasher {
        inner: Sha256,
    }

    impl Hasher {
        pub fn new(domain: &[u8]) -> Self {
            let mut inner = Sha256::new();
            inner.update(Encoder::new(domain).finish());
            Self { inner }
        }

        /// 追加一个长度前缀字段。
        pub fn field(&mut self, bytes: &[u8]) {
            self.inner
                .update(&(bytes.len() as u64).to_le_bytes());
            self.inner.update(bytes);
        }

        /// 追加一个长度前缀的 `u64` 字段。
        pub fn feed_u64(&mut self, value: u64) {
            self.field(&value.to_le_bytes());
        }

        /// 追加不带长度前缀的原始字节；调用方负责先写入描述它的字段。
        pub fn update(&mut self, bytes: &[u8]) {
            self.inner.update(bytes);
        }

        /// 32 字节摘要。
        pub fn finish(&self) -> [u8; 32] {
            self.inner.clone().finalize().into()
        }

        /// 截断到 16 字节的摘要，供记录里的原像摘要字段使用。
        pub fn finish16(&self) -> [u8; 16] {
            let mut out = [0u8; 16];
            out.copy_from_slice(&self.finish()[..16]);
            out
        }
    }

    /// 一次性摘要：`build` 里的每个字段都由 [`Encoder`] 统一编码。
    pub fn digest(domain: &[u8], build: impl FnOnce(&mut Encoder)) -> [u8; 32] {
        let mut encoder = Encoder::new(domain);
        build(&mut encoder);
        let mut hasher = Sha256::new();
        hasher.update(encoder.finish());
        hasher.finalize().into()
    }

    /// 纯字节内容的 16 字节摘要。
    pub fn content_digest16(bytes: &[u8]) -> [u8; 16] {
        let mut hasher = Hasher::new(CONTENT_DOMAIN);
        hasher.update(bytes);
        hasher.finish16()
    }
}

pub use codec::{DecodedRecord, RecordError, decode, encode, encode_frame};
pub use frame::{Frame, FrameKind, Preimage};
pub use header::{HEADER_LEN, MAGIC, RecordHeader};
pub use recover::{ManualReason, RecoveryExpectation, RecoveryPlan, recover};

/// 记录标识的字符数。
pub const ID_HEX_LEN: usize = 32;

/// 记录标识：计划摘要前 16 字节的小写十六进制。
///
/// 标识只用于把 `records list` 的输出与 `records verify` 的参数对上；它不参与
/// 恢复判定，也不承载目标的身份。同一目标上的同一份计划重放得到同一标识——
/// 重放不是新记录。
pub fn id_of(record: &DecodedRecord) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(ID_HEX_LEN);
    for byte in &record.body.plan_digest[..ID_HEX_LEN / 2] {
        out.push(DIGITS[usize::from(byte >> 4)] as char);
        out.push(DIGITS[usize::from(byte & 0x0f)] as char);
    }
    out
}

use crate::fingerprint::Fingerprint;

/// 记录载荷固定前缀的字节数：指纹、来源标记、长度代次、计划摘要、前缀 CRC。
pub const BODY_LEN: usize = 32 + 1 + 8 + 32 + 4;

/// 载荷声明长度上限，字节。
pub const MAX_PAYLOAD_BYTES: u32 = 16 * 1024 * 1024;

/// 记录载荷固定前缀：这份记录属于哪个目标、对应哪一份计划。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RecordBody {
    /// 目标指纹；其中的等级与来源（`declared`）随载荷一起持久化。
    pub target: Fingerprint,
    /// 长度代次：目标总字节数经 [`length_generation`] 展开的值。零表示记录不带
    /// 长度证据，读到即按需要人工处理。
    pub length_generation: u64,
    pub plan_digest: [u8; 32],
}

/// 目标总字节数的长度代次。
///
/// 总字节数先经规范编码与 SHA-256 展开，取前 8 字节并置最低位：结果恒为奇数，
/// 零保留给不携带长度证据的记录。写入端存这个值，恢复端按当前目标长度重算并
/// 要求相等；长度变了代次就变。它只覆盖容量：字节偏移的可用范围由长度决定，
/// 扇区尺寸不参与比较。
pub fn length_generation(total_bytes: u64) -> u64 {
    let digest = seal::digest(seal::LENGTH_DOMAIN, |encoder| encoder.u64(total_bytes));
    let mut first = [0u8; 8];
    first.copy_from_slice(&digest[..8]);
    u64::from_le_bytes(first) | 1
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(plan_digest: [u8; 32]) -> DecodedRecord {
        DecodedRecord {
            body: RecordBody {
                target: Fingerprint::strong([0x11; 32]),
                length_generation: 0,
                plan_digest,
            },
            frames: Vec::new(),
        }
    }

    #[test]
    fn id_is_the_lowercase_hex_of_the_first_sixteen_digest_bytes() {
        let mut digest = [0u8; 32];
        digest[..16].copy_from_slice(&[
            0x00, 0x0f, 0xa5, 0xff, 0x10, 0x20, 0x30, 0x40, 0x50, 0x60, 0x70, 0x80, 0x90, 0xa0,
            0xb0, 0xc0,
        ]);
        assert_eq!(
            id_of(&record(digest)),
            "000fa5ff102030405060708090a0b0c0".to_owned()
        );
    }

    #[test]
    fn id_ignores_the_tail_of_the_digest() {
        let mut left = [0u8; 32];
        let mut right = [0u8; 32];
        right[16..].fill(0xff);
        assert_eq!(id_of(&record(left)), id_of(&record(right)));
        left[0] = 1;
        assert_ne!(id_of(&record(left)), id_of(&record(right)));
    }

    #[test]
    fn length_generation_is_nonzero_stable_and_separates_lengths() {
        assert_ne!(length_generation(0), 0, "零保留给无长度证据的记录");
        assert_eq!(length_generation(1 << 20), length_generation(1 << 20));
        assert_ne!(length_generation(1 << 20), length_generation((1 << 20) + 1));
        assert_ne!(length_generation(0), length_generation(1));
    }
}
