//! ARM condition codes.

/// Execution condition of an instruction.
///
/// Every ARM instruction carries one; Thumb only has it on `b<cond>`. `Nv` (`0b1111`) is
/// architecturally *undefined* on ARMv4T — deprecated encodings used it for unconditional
/// instructions on ARMv5+ — so it is preserved here instead of being folded into `Al`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Condition {
    /// Equal (`eq`, `z == 1`).
    Eq,
    /// Not equal (`ne`).
    Ne,
    /// Carry set / unsigned higher or same (`cs`).
    Cs,
    /// Carry clear / unsigned lower (`cc`).
    Cc,
    /// Minus / negative (`mi`).
    Mi,
    /// Plus / positive or zero (`pl`).
    Pl,
    /// Overflow (`vs`).
    Vs,
    /// No overflow (`vc`).
    Vc,
    /// Unsigned higher (`hi`).
    Hi,
    /// Unsigned lower or same (`ls`).
    Ls,
    /// Signed greater than or equal (`ge`).
    Ge,
    /// Signed less than (`lt`).
    Lt,
    /// Signed greater than (`gt`).
    Gt,
    /// Signed less than or equal (`le`).
    Le,
    /// Always (`al`), the default.
    #[default]
    Al,
    /// Never / undefined on ARMv4T (`nv`).
    Nv,
}

impl Condition {
    /// All sixteen conditions, indexed by their 4-bit encoding.
    pub const ALL: [Self; 16] = [
        Self::Eq,
        Self::Ne,
        Self::Cs,
        Self::Cc,
        Self::Mi,
        Self::Pl,
        Self::Vs,
        Self::Vc,
        Self::Hi,
        Self::Ls,
        Self::Ge,
        Self::Lt,
        Self::Gt,
        Self::Le,
        Self::Al,
        Self::Nv,
    ];

    /// Decodes the four-bit condition field.
    #[must_use]
    pub const fn from_bits(bits: u32) -> Self {
        Self::ALL[(bits & 0xF) as usize]
    }

    /// The mnemonic suffix (`eq`, `ne`, …, or an empty string for `Al`).
    #[must_use]
    pub const fn suffix(self) -> &'static str {
        match self {
            Self::Eq => "eq",
            Self::Ne => "ne",
            Self::Cs => "cs",
            Self::Cc => "cc",
            Self::Mi => "mi",
            Self::Pl => "pl",
            Self::Vs => "vs",
            Self::Vc => "vc",
            Self::Hi => "hi",
            Self::Ls => "ls",
            Self::Ge => "ge",
            Self::Lt => "lt",
            Self::Gt => "gt",
            Self::Le => "le",
            Self::Al => "",
            Self::Nv => "nv",
        }
    }

    /// Whether the instruction always executes.
    #[must_use]
    pub const fn is_always(self) -> bool {
        matches!(self, Self::Al)
    }
}

#[cfg(test)]
mod tests {
    use super::Condition;

    #[test]
    fn round_trips_every_encoding() {
        for (bits, expected) in Condition::ALL.into_iter().enumerate() {
            assert_eq!(Condition::from_bits(bits as u32), expected);
        }
        assert_eq!(
            Condition::from_bits(0xEE),
            Condition::Al,
            "high bits ignored"
        );
    }

    #[test]
    fn renders_the_mnemonic_suffix() {
        assert_eq!(Condition::Eq.suffix(), "eq");
        assert_eq!(Condition::Al.suffix(), "");
        assert_eq!(Condition::Nv.suffix(), "nv");
        assert!(Condition::Al.is_always());
        assert!(!Condition::Eq.is_always());
    }
}
