//! ARM general-purpose register specifiers.

use core::fmt;

/// A register specifier (`r0`..`r15`).
///
/// The wrapped value is always the raw 4-bit field of the encoding, so it can only be
/// `0..=15`. [`Reg::SP`], [`Reg::LR`] and [`Reg::PC`] are the aliases every disassembler
/// prints instead of `r13`/`r14`/`r15`.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Reg(u8);

impl Reg {
    /// `r0`.
    pub const R0: Self = Self(0);
    /// `r1`.
    pub const R1: Self = Self(1);
    /// `r2`.
    pub const R2: Self = Self(2);
    /// `r3`.
    pub const R3: Self = Self(3);
    /// `r4`.
    pub const R4: Self = Self(4);
    /// `r5`.
    pub const R5: Self = Self(5);
    /// `r6`.
    pub const R6: Self = Self(6);
    /// `r7`.
    pub const R7: Self = Self(7);
    /// `r8`.
    pub const R8: Self = Self(8);
    /// `r9`.
    pub const R9: Self = Self(9);
    /// `r10`.
    pub const R10: Self = Self(10);
    /// `r11`.
    pub const R11: Self = Self(11);
    /// `r12`.
    pub const R12: Self = Self(12);
    /// `r13`, the stack pointer.
    pub const SP: Self = Self(13);
    /// `r14`, the link register.
    pub const LR: Self = Self(14);
    /// `r15`, the program counter.
    pub const PC: Self = Self(15);

    /// Builds a register from the raw 4-bit field, ignoring any higher bits.
    #[must_use]
    pub const fn from_bits(bits: u32) -> Self {
        Self((bits & 0xF) as u8)
    }

    /// The register number (`0..=15`).
    #[must_use]
    pub const fn index(self) -> usize {
        self.0 as usize
    }

    /// The raw 4-bit encoding of this register.
    #[must_use]
    pub const fn bits(self) -> u32 {
        self.0 as u32
    }

    /// The name a disassembler prints (`r0`, `sp`, `lr`, `pc`).
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self.0 {
            0 => "r0",
            1 => "r1",
            2 => "r2",
            3 => "r3",
            4 => "r4",
            5 => "r5",
            6 => "r6",
            7 => "r7",
            8 => "r8",
            9 => "r9",
            10 => "r10",
            11 => "r11",
            12 => "r12",
            13 => "sp",
            14 => "lr",
            _ => "pc",
        }
    }
}

impl fmt::Display for Reg {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

impl fmt::Debug for Reg {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

#[cfg(test)]
mod tests {
    use super::Reg;

    #[test]
    fn wraps_the_raw_field() {
        assert_eq!(Reg::from_bits(0), Reg::R0);
        assert_eq!(Reg::from_bits(13), Reg::SP);
        assert_eq!(Reg::from_bits(0x1E), Reg::LR, "higher bits are ignored");
        assert_eq!(Reg::PC.bits(), 15);
    }

    #[test]
    fn prints_the_canonical_names() {
        assert_eq!(Reg::R0.to_string(), "r0");
        assert_eq!(Reg::R12.to_string(), "r12");
        assert_eq!(Reg::SP.to_string(), "sp");
        assert_eq!(Reg::LR.to_string(), "lr");
        assert_eq!(Reg::PC.to_string(), "pc");
        assert_eq!(format!("{:?}", Reg::LR), "lr");
    }
}
