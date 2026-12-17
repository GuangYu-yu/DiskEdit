//! 确认计划所绑定的记录身份：记录字节摘要、长度与解析出的区间。
//!
//! 判定层看到的那一份记录在确认时连同摘要与区间一起固定在计划里；执行层在持锁
//! 重读记录后必须逐项比对。缺失、替换或字节改变都不得按新记录执行。

use diskedit_core::fingerprint::Fingerprint;
use diskedit_core::record::decode_prefix;
use diskedit_core::region::Region;
use sha2::{Digest as _, Sha256};

/// 判定时记录字节与目标身份的不可变绑定。
#[derive(Clone, Debug)]
pub struct RecordBinding {
    identity: Fingerprint,
    digest: [u8; 32],
    len: u64,
    regions: Vec<Region>,
}

impl RecordBinding {
    /// 用给定的解析区间绑定一份记录字节。
    pub fn new(identity: Fingerprint, bytes: &[u8], regions: Vec<Region>) -> Self {
        let digest: [u8; 32] = Sha256::digest(bytes).into();
        Self {
            identity,
            digest,
            len: bytes.len() as u64,
            regions,
        }
    }

    /// 从记录字节解析出帧里携带的区间并绑定。
    ///
    /// 记录无法按前缀解码时区间为空；摘要与长度仍绑定原始字节，任何替换都会改变
    /// 摘要。解析得出的区间与字节一一对应，执行层重算时会再次核对。
    pub fn for_record(identity: Fingerprint, bytes: &[u8]) -> Self {
        Self::new(identity, bytes, parse_regions(bytes))
    }

    pub fn identity(&self) -> Fingerprint {
        self.identity
    }

    /// 锁内重读的记录是否仍是确认时绑定的那一份。
    ///
    /// 身份、长度、字节摘要与解析区间必须同时一致；任何一项不同都返回可诊断原因，
    /// 调用方据此拒绝执行，不触碰新记录或目标字节。
    pub fn mismatch(&self, current_identity: Fingerprint, bytes: &[u8]) -> Option<String> {
        if !self.identity.matches(current_identity) {
            return Some("the target identity no longer matches the confirmed record".to_owned());
        }
        let digest: [u8; 32] = Sha256::digest(bytes).into();
        if self.len != bytes.len() as u64 || self.digest != digest {
            return Some(format!(
                "the record changed after confirmation: it now holds {} bytes with a different digest, expected {} bytes",
                bytes.len(),
                self.len
            ));
        }
        let regions = parse_regions(bytes);
        if regions != self.regions {
            return Some(
                "the record regions changed after confirmation even though its bytes match"
                    .to_owned(),
            );
        }
        None
    }
}

impl PartialEq for RecordBinding {
    fn eq(&self, other: &Self) -> bool {
        self.identity.matches(other.identity)
            && self.digest == other.digest
            && self.len == other.len
            && self.regions == other.regions
    }
}

impl Eq for RecordBinding {}

fn parse_regions(bytes: &[u8]) -> Vec<Region> {
    let Ok(decoded) = decode_prefix(bytes) else {
        return Vec::new();
    };
    decoded
        .frames
        .iter()
        .flat_map(|frame| frame.regions.iter())
        .filter_map(|preimage| Region::sized(preimage.offset, preimage.len).ok())
        .collect()
}
