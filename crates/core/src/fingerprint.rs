//! 目标指纹与其可比较等级。
//!
//! 指纹只回答"这两次观测是不是同一个目标"。设备事实收窄出的强身份是
//! [`StrongFingerprint`]；用户声明的名字只在受控入口下作为这类目标的身份，用于
//! 相互比较与记录命名空间；不可用等级不构成身份，比较一律不成立。身份来源（设备
//! 事实还是用户声明）也是身份的一部分：来源不同就不能互相认定。

/// 指纹的可比较等级。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Strength {
    /// 达到可比较等级（来自设备事实或用户声明）。
    Strong,
    /// 不足以识别目标，比较不成立。
    Unusable,
}

/// 载荷来源标记：该指纹不可用于比较。
const FLAG_UNUSABLE: u8 = 0b01;
/// 载荷来源标记：身份来自用户声明的名字。
const FLAG_DECLARED: u8 = 0b10;

/// 目标的稳定指纹：等级 + 32 字节。
///
/// 不实现 `PartialEq`/`Eq`：两个不可用等级指纹按派生相等会被判成同一目标，而身份
/// 认定只由 [`matches`](Self::matches) 给出。
#[derive(Clone, Copy, Debug)]
pub struct Fingerprint {
    strength: Strength,
    bytes: [u8; 32],
    /// 身份来自用户声明的名字而非设备事实；只有它在设备自身证明不了身份时才会出现。
    declared: bool,
}

impl Fingerprint {
    /// 由可稳定识别目标的材料构造。
    pub const fn strong(bytes: [u8; 32]) -> Self {
        Self {
            strength: Strength::Strong,
            bytes,
            declared: false,
        }
    }

    /// 由不足以识别目标的材料构造。
    pub const fn unusable(bytes: [u8; 32]) -> Self {
        Self {
            strength: Strength::Unusable,
            bytes,
            declared: false,
        }
    }

    /// 由用户声明的名字派生指纹。
    ///
    /// 这是命名空间的键，不是设备事实：同一名字在两次调用之间稳定地指同一目标，
    /// 同一个载体续跑必须沿用同一个名字，换了名字就找不到原有记录。
    /// 只用于自动身份不可得的目标；能被设备自身稳定识别的目标不使用它。
    pub fn declared(name: &str) -> Self {
        // 32 字节由规范编码经 SHA-256 展开；算法固定、跨版本稳定，仅供相等比较。
        let bytes = crate::record::seal::digest(crate::record::seal::DECLARED_DOMAIN, |encoder| {
            encoder.field(name.as_bytes());
        });
        Self {
            strength: Strength::Strong,
            bytes,
            declared: true,
        }
    }

    /// 由记录里持久化的字节与来源标记重建指纹。
    ///
    /// 标记字节只能包含已定义的来源位；出现未定义位时拒绝，不按当前语义猜测。
    pub const fn from_persisted(bytes: [u8; 32], flags: u8) -> Option<Self> {
        if flags & !(FLAG_UNUSABLE | FLAG_DECLARED) != 0 {
            return None;
        }
        let strength = if flags & FLAG_UNUSABLE == 0 {
            Strength::Strong
        } else {
            Strength::Unusable
        };
        Some(Self {
            strength,
            bytes,
            declared: flags & FLAG_DECLARED != 0,
        })
    }

    /// 记录载荷里使用的来源标记。
    pub const fn source_flags(self) -> u8 {
        let strength = match self.strength {
            Strength::Strong => 0,
            Strength::Unusable => FLAG_UNUSABLE,
        };
        strength | if self.declared { FLAG_DECLARED } else { 0 }
    }

    pub const fn strength(self) -> Strength {
        self.strength
    }

    /// 身份是否只是用户声明的名字：这样的身份无法再用设备事实核对。
    pub const fn is_declared(self) -> bool {
        self.declared
    }

    pub const fn bytes(self) -> [u8; 32] {
        self.bytes
    }

    /// 两个指纹是否指向同一目标；任一方不可比较，或一方是声明名字而另一方不是，结论为否。
    pub fn matches(self, other: Self) -> bool {
        self.strength == Strength::Strong
            && other.strength == Strength::Strong
            && self.declared == other.declared
            && self.bytes == other.bytes
    }

    /// 计划身份是否接受这次观测；`None` 表示设备现场给不出可比对的身份。
    ///
    /// 观测能自证就比事实；观测自证不了（或压根给不出），只有受控声明身份才接受。
    pub fn accepts(self, observed: Option<Fingerprint>) -> bool {
        match observed {
            Some(observed) if observed.strength() == Strength::Strong => self.matches(observed),
            _ => self.is_declared(),
        }
    }
}

/// 可用于写计划的强身份：可比较等级且不是用户声明的名字。
///
/// 只能由 [`Fingerprint::try_strong`] 从设备事实指纹收窄得到；`unusable` 与
/// `declared` 都拿不到这个类型，构造写计划的入口因此在类型上拒绝身份不足的观测。
#[derive(Clone, Copy, Debug)]
pub struct StrongFingerprint(Fingerprint);

impl StrongFingerprint {
    /// 取出背后的指纹；记录与会话绑定仍按指纹本身走。
    pub const fn inner(self) -> Fingerprint {
        self.0
    }

    pub const fn bytes(self) -> [u8; 32] {
        self.0.bytes()
    }

    /// 与另一枚指纹是否指向同一目标。
    pub fn matches(self, other: Fingerprint) -> bool {
        self.0.matches(other)
    }
}

impl From<StrongFingerprint> for Fingerprint {
    fn from(value: StrongFingerprint) -> Self {
        value.0
    }
}

impl Fingerprint {
    /// 收窄成可写计划的强身份；不可用等级或用户声明名字返回 `None`。
    pub fn try_strong(self) -> Option<StrongFingerprint> {
        (self.strength == Strength::Strong && !self.declared).then_some(StrongFingerprint(self))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_strong_fingerprints_compare() {
        let bytes = [7u8; 32];
        let strong = Fingerprint::strong(bytes);
        assert!(strong.matches(strong));
        assert!(!strong.matches(Fingerprint::unusable(bytes)));
        assert!(!Fingerprint::unusable(bytes).matches(Fingerprint::unusable(bytes)));

        let mut other = [7u8; 32];
        other[0] = 8;
        assert!(!strong.matches(Fingerprint::strong(other)));
    }

    #[test]
    fn bytes_and_strength_are_preserved() {
        let bytes = [0x5au8; 32];
        let strong = Fingerprint::strong(bytes);
        assert_eq!(strong.bytes(), bytes);
        assert_eq!(strong.strength(), Strength::Strong);
        assert_eq!(Fingerprint::unusable(bytes).strength(), Strength::Unusable);
    }

    #[test]
    fn declared_names_are_stable_and_distinct() {
        let first = Fingerprint::declared("export-a");
        let again = Fingerprint::declared("export-a");
        assert!(first.matches(again));
        assert!(!first.matches(Fingerprint::declared("export-b")));
        assert_ne!(first.bytes(), [0u8; 32], "展开结果不能退化成全零");
        // 声明名与设备事实是两种来源：只有前者允许"无法再用设备核对"。
        assert!(first.is_declared());
        assert!(!Fingerprint::strong([0x42; 32]).is_declared());
        assert!(!Fingerprint::unusable([0; 32]).is_declared());
    }

    #[test]
    fn persisted_source_flags_survive_a_round_trip() {
        for fingerprint in [
            Fingerprint::strong([0x11; 32]),
            Fingerprint::unusable([0x22; 32]),
            Fingerprint::declared("export-a"),
        ] {
            let decoded =
                Fingerprint::from_persisted(fingerprint.bytes(), fingerprint.source_flags())
                    .expect("已定义的来源标记应可还原");
            assert_eq!(decoded.bytes(), fingerprint.bytes());
            assert_eq!(decoded.strength(), fingerprint.strength());
            assert_eq!(decoded.is_declared(), fingerprint.is_declared());
        }
    }

    #[test]
    fn undefined_persisted_flags_are_refused() {
        for flags in [0x80, 0x04, 0xff] {
            assert!(
                Fingerprint::from_persisted([0x11; 32], flags).is_none(),
                "flags {flags:#04x} carry undefined bits"
            );
        }
    }

    #[test]
    fn the_identity_source_is_part_of_the_comparison() {
        let named = Fingerprint::declared("export-a");
        // 同一串字节，但来源不是用户声明：不能与声明身份互相认定。
        let device = Fingerprint::from_persisted(named.bytes(), 0).expect("无标记位");
        assert!(!device.is_declared());
        assert!(!named.matches(device));
        assert!(named.matches(Fingerprint::declared("export-a")));
    }

    #[test]
    fn attested_accepts_the_same_attested_fact() {
        let planned = Fingerprint::strong([0x42; 32]);
        let observed = Fingerprint::strong([0x42; 32]);
        assert!(planned.accepts(Some(observed)));
    }

    #[test]
    fn attested_rejects_another_attested_fact() {
        let planned = Fingerprint::strong([0x42; 32]);
        let observed = Fingerprint::strong([0x43; 32]);
        assert!(!planned.accepts(Some(observed)));
    }

    #[test]
    fn attested_rejects_an_unusable_observation() {
        let planned = Fingerprint::strong([0x42; 32]);
        let observed = Fingerprint::unusable([0x44; 32]);
        assert!(!planned.accepts(Some(observed)));
    }

    #[test]
    fn attested_rejects_a_missing_observation() {
        let planned = Fingerprint::strong([0x42; 32]);
        assert!(!planned.accepts(None));
    }

    #[test]
    fn declared_accepts_an_unusable_observation() {
        let planned = Fingerprint::declared("export-a");
        let observed = Fingerprint::unusable([0x44; 32]);
        assert!(planned.accepts(Some(observed)));
    }

    #[test]
    fn declared_accepts_a_missing_observation() {
        let planned = Fingerprint::declared("export-a");
        assert!(planned.accepts(None));
    }

    #[test]
    fn declared_accepts_the_same_declared_name() {
        let planned = Fingerprint::declared("export-a");
        let observed = Fingerprint::declared("export-a");
        assert!(planned.accepts(Some(observed)));
    }

    #[test]
    fn declared_rejects_a_different_declared_name() {
        let planned = Fingerprint::declared("export-a");
        let observed = Fingerprint::declared("export-b");
        assert!(!planned.accepts(Some(observed)));
    }

    #[test]
    fn declared_rejects_an_attested_fact() {
        let planned = Fingerprint::declared("export-a");
        // 观测中途开始自证设备事实：来源不同，按目标已变拒绝。
        let observed = Fingerprint::from_persisted(planned.bytes(), 0).expect("无标记位");
        assert!(!planned.accepts(Some(observed)));
    }
}
