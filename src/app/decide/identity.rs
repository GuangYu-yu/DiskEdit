//! 写计划身份：按来源类型化的两种可接受身份。

use diskedit_core::fingerprint::{Fingerprint, Strength, StrongFingerprint};

/// 受控入口构造的声明身份。
///
/// 只有"目标自身证明不了身份、目标是块设备、且给了 `--alias`"这条观测路径能包装出
/// 本类型；字段私有，crate 外没有构造函数，裸字符串造不出声明身份。
/// 身份认定走 [`matches`](Self::matches)，不实现派生相等。
#[derive(Clone, Copy, Debug)]
pub struct DeclaredIdentity(Fingerprint);

impl DeclaredIdentity {
    /// 仅在 crate 内把一枚已核对为声明名的指纹包装成声明身份；非声明指纹返回 `None`。
    pub(crate) fn from_declared(fingerprint: Fingerprint) -> Option<Self> {
        (fingerprint.strength() == Strength::Strong && fingerprint.is_declared())
            .then_some(Self(fingerprint))
    }

    /// 取出背后的指纹；记录与会话绑定仍按指纹本身走。
    pub fn inner(self) -> Fingerprint {
        self.0
    }

    pub fn bytes(self) -> [u8; 32] {
        self.0.bytes()
    }

    /// 与另一枚指纹是否指向同一目标。
    pub fn matches(self, other: Fingerprint) -> bool {
        self.0.matches(other)
    }
}

impl From<DeclaredIdentity> for Fingerprint {
    fn from(value: DeclaredIdentity) -> Self {
        value.0
    }
}

/// 可构造写计划的身份：设备事实收窄的 [`Attested`](WriteIdentity::Attested)，
/// 或受控入口的 [`Declared`](WriteIdentity::Declared)。
#[derive(Clone, Copy, Debug)]
pub enum WriteIdentity {
    Attested(StrongFingerprint),
    Declared(DeclaredIdentity),
}

impl WriteIdentity {
    /// 取出背后的指纹。
    pub fn inner(self) -> Fingerprint {
        match self {
            WriteIdentity::Attested(attested) => attested.inner(),
            WriteIdentity::Declared(declared) => declared.inner(),
        }
    }

    /// 身份是否只是用户声明的名字。
    pub fn is_declared(self) -> bool {
        matches!(self, WriteIdentity::Declared(_))
    }
}

impl From<StrongFingerprint> for WriteIdentity {
    fn from(value: StrongFingerprint) -> Self {
        WriteIdentity::Attested(value)
    }
}

impl From<DeclaredIdentity> for WriteIdentity {
    fn from(value: DeclaredIdentity) -> Self {
        WriteIdentity::Declared(value)
    }
}
