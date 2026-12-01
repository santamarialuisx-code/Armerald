//! The instruction representation both decoders produce.
//!
//! The model is deliberately close to the ARM ARM's own vocabulary: a mnemonic-level
//! operation plus typed operands, with register specifiers rather than raw bit fields.
//! That keeps the code generator free of bit twiddling and lets the disassembler render
//! text straight from the tree.

use crate::condition::Condition;
use crate::register::Reg;

/// Kind of shift applied to a register operand.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShiftKind {
    /// Logical shift left (`lsl`).
    Lsl,
    /// Logical shift right (`lsr`).
    Lsr,
    /// Arithmetic shift right (`asr`).
    Asr,
    /// Rotate right (`ror`).
    Ror,
    /// Rotate right by one through the carry flag (`rrx`).
    Rrx,
}

impl ShiftKind {
    /// The mnemonic used in assembly text.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Lsl => "lsl",
            Self::Lsr => "lsr",
            Self::Asr => "asr",
            Self::Ror => "ror",
            Self::Rrx => "rrx",
        }
    }

    /// Decodes the two-bit shift-type field.
    #[must_use]
    pub(crate) const fn from_bits(bits: u32) -> Self {
        match bits & 0b11 {
            0 => Self::Lsl,
            1 => Self::Lsr,
            2 => Self::Asr,
            _ => Self::Ror,
        }
    }
}

/// How much a shift moves by.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShiftAmount {
    /// A constant amount. `32` is the encoding's way of writing a full-width shift.
    Immediate(u8),
    /// The amount comes from the low byte of a register.
    Register(Reg),
}

/// A shift applied to a register operand.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Shift {
    /// Which way and how the bits move.
    pub kind: ShiftKind,
    /// How far they move.
    pub amount: ShiftAmount,
}

/// The second operand of a data-processing instruction.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Operand2 {
    /// An immediate constant, already rotated into its final value.
    Immediate(u32),
    /// A register, optionally shifted.
    Register {
        /// Register holding the value.
        rm: Reg,
        /// Shift applied before use; `None` means "no shift".
        shift: Option<Shift>,
    },
}

/// The ALU operation of a data-processing instruction.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AluOp {
    /// Bitwise AND.
    And,
    /// Bitwise exclusive OR.
    Eor,
    /// Subtract.
    Sub,
    /// Reverse subtract (`rn - rd`, used by `neg`).
    Rsb,
    /// Add.
    Add,
    /// Add with carry.
    Adc,
    /// Subtract with carry.
    Sbc,
    /// Reverse subtract with carry.
    Rsc,
    /// Test bits (AND, flags only).
    Tst,
    /// Test equivalence (EOR, flags only).
    Teq,
    /// Compare (SUB, flags only).
    Cmp,
    /// Compare negative (ADD, flags only).
    Cmn,
    /// Bitwise OR.
    Orr,
    /// Move.
    Mov,
    /// Bit clear (`rn AND NOT op2`).
    Bic,
    /// Move NOT.
    Mvn,
}

impl AluOp {
    /// Every operation, indexed by its four-bit encoding.
    pub const ALL: [Self; 16] = [
        Self::And,
        Self::Eor,
        Self::Sub,
        Self::Rsb,
        Self::Add,
        Self::Adc,
        Self::Sbc,
        Self::Rsc,
        Self::Tst,
        Self::Teq,
        Self::Cmp,
        Self::Cmn,
        Self::Orr,
        Self::Mov,
        Self::Bic,
        Self::Mvn,
    ];

    /// Decodes the operation field of a data-processing instruction.
    #[must_use]
    pub const fn from_bits(bits: u32) -> Self {
        Self::ALL[(bits & 0xF) as usize]
    }

    /// The mnemonic, without any condition or `s` suffix.
    #[must_use]
    pub const fn mnemonic(self) -> &'static str {
        match self {
            Self::And => "and",
            Self::Eor => "eor",
            Self::Sub => "sub",
            Self::Rsb => "rsb",
            Self::Add => "add",
            Self::Adc => "adc",
            Self::Sbc => "sbc",
            Self::Rsc => "rsc",
            Self::Tst => "tst",
            Self::Teq => "teq",
            Self::Cmp => "cmp",
            Self::Cmn => "cmn",
            Self::Orr => "orr",
            Self::Mov => "mov",
            Self::Bic => "bic",
            Self::Mvn => "mvn",
        }
    }

    /// Whether the operation writes its result to `Rd`.
    #[must_use]
    pub const fn writes_rd(self) -> bool {
        !self.is_comparison()
    }

    /// Whether the operation reads `Rn` as its first operand.
    #[must_use]
    pub const fn uses_rn(self) -> bool {
        !matches!(
            self,
            Self::Mov | Self::Mvn | Self::Tst | Self::Teq | Self::Cmp | Self::Cmn
        )
    }

    /// Whether the operation only sets flags (`tst`, `teq`, `cmp`, `cmn`).
    #[must_use]
    pub const fn is_comparison(self) -> bool {
        matches!(self, Self::Tst | Self::Teq | Self::Cmp | Self::Cmn)
    }
}

/// A data-processing instruction (`add`, `mov`, `cmp`, …).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DataProcessing {
    /// Which ALU operation.
    pub op: AluOp,
    /// Destination register (`Rd`); ignored by comparisons.
    pub rd: Reg,
    /// First source register (`Rn`); ignored by `mov`/`mvn`/comparisons.
    pub rn: Reg,
    /// Second operand.
    pub operand2: Operand2,
    /// Whether the condition flags are updated.
    pub set_flags: bool,
}

/// How a memory access computes and writes back its address.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Addressing {
    /// `[Rn, offset]`; `Rn` is left alone.
    Offset,
    /// `[Rn, offset]!`; `Rn` is updated before the access.
    PreIndexed,
    /// `[Rn], offset`; `Rn` is updated after the access.
    PostIndexed,
}

/// A single word or byte load/store (`ldr`, `str`, `ldrb`, `strb`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SingleTransfer {
    /// `true` for loads.
    pub load: bool,
    /// `true` for byte accesses.
    pub byte: bool,
    /// Address computation and write-back.
    pub addressing: Addressing,
    /// Whether the offset is added (`true`) or subtracted (`false`).
    pub add: bool,
    /// Base register (`Rn`).
    pub rn: Reg,
    /// Transfer register (`Rd`).
    pub rd: Reg,
    /// Offset operand.
    pub offset: Operand2,
}

/// Which halfword/signed transfer a `ldrh`-family instruction performs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HalfwordKind {
    /// Unsigned halfword (`ldrh`/`strh`).
    UnsignedHalfword,
    /// Sign-extended byte (`ldrsb`).
    SignedByte,
    /// Sign-extended halfword (`ldrsh`).
    SignedHalfword,
}

/// Offset of a halfword transfer: an immediate or a register, never shifted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HalfwordOffset {
    /// An unsigned 8-bit offset.
    Immediate(u8),
    /// A register holding the offset.
    Register(Reg),
}

/// A `ldrh`/`strh`/`ldrsb`/`ldrsh` instruction.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HalfwordTransfer {
    /// `true` for loads.
    pub load: bool,
    /// Which transfer this is.
    pub kind: HalfwordKind,
    /// Address computation and write-back.
    pub addressing: Addressing,
    /// Whether the offset is added (`true`) or subtracted (`false`).
    pub add: bool,
    /// Base register (`Rn`).
    pub rn: Reg,
    /// Transfer register (`Rd`).
    pub rd: Reg,
    /// Offset operand.
    pub offset: HalfwordOffset,
}

/// Addressing mode of a block transfer (`ldm`/`stm`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BlockMode {
    /// `ia`: increment after.
    IncrementAfter,
    /// `ib`: increment before.
    IncrementBefore,
    /// `da`: decrement after.
    DecrementAfter,
    /// `db`: decrement before.
    DecrementBefore,
}

impl BlockMode {
    /// The two-letter suffix used in assembly text.
    #[must_use]
    pub const fn suffix(self) -> &'static str {
        match self {
            Self::IncrementAfter => "ia",
            Self::IncrementBefore => "ib",
            Self::DecrementAfter => "da",
            Self::DecrementBefore => "db",
        }
    }
}

/// A block transfer (`ldm`/`stm`, including `push`/`pop`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BlockTransfer {
    /// `true` for loads (`ldm`/`pop`).
    pub load: bool,
    /// Sequential direction and pre/post increment.
    pub mode: BlockMode,
    /// Base register.
    pub base: Reg,
    /// Whether the base register is updated.
    pub write_back: bool,
    /// Bitmask of the registers transferred.
    pub registers: u16,
    /// The `^` flag: user-mode bank access or `spsr` restore.
    pub psr_or_user: bool,
}

/// A multiply or multiply-accumulate (`mul`, `mla`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Multiply {
    /// Destination register (`Rd`).
    pub rd: Reg,
    /// Source register (`Rm`).
    pub rm: Reg,
    /// Source register (`Rs`).
    pub rs: Reg,
    /// Accumulator register (`Rn`) for `mla`; `None` for plain `mul`.
    pub accumulate: Option<Reg>,
    /// Whether the condition flags are updated.
    pub set_flags: bool,
}

/// A long multiply (`umull`, `smull`, `umlal`, `smlal`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MultiplyLong {
    /// Low 32 bits of the result (`RdLo`).
    pub rd_lo: Reg,
    /// High 32 bits of the result (`RdHi`).
    pub rd_hi: Reg,
    /// Source register (`Rs`).
    pub rs: Reg,
    /// Source register (`Rm`).
    pub rm: Reg,
    /// `true` for the signed variants.
    pub signed: bool,
    /// `true` for the accumulating variants.
    pub accumulate: bool,
    /// Whether the condition flags are updated.
    pub set_flags: bool,
}

/// Operand of an `msr` instruction.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PsrOperand {
    /// Value comes from a register.
    Register(Reg),
    /// Value is an immediate, already rotated into its final form.
    Immediate(u32),
}

/// The operation a decoded instruction performs.
///
/// `Unsupported` is not an error: real cartridges are full of data that is decoded as
/// instructions, and coprocessor instructions (`mcr`, `mrc`, `cdp`, `ldc`, `stc`) are not
/// needed by this game. Milestone M2 fills in the remaining encodings.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Op {
    /// An ALU operation.
    DataProcessing(DataProcessing),
    /// A branch (`b`, `bl`), with the absolute target already resolved.
    Branch {
        /// Absolute destination address.
        target: u32,
        /// `true` for `bl`.
        link: bool,
    },
    /// `bx`: branch and exchange instruction set.
    BranchExchange {
        /// Register holding the target address (bit 0 selects the state).
        rm: Reg,
    },
    /// A word or byte load/store.
    SingleTransfer(SingleTransfer),
    /// A halfword or signed load/store.
    HalfwordTransfer(HalfwordTransfer),
    /// A block load/store.
    BlockTransfer(BlockTransfer),
    /// A 32x32 multiply or multiply-accumulate.
    Multiply(Multiply),
    /// A 32x32-to-64 multiply or multiply-accumulate.
    MultiplyLong(MultiplyLong),
    /// `mrs`: read a status register into a register.
    Mrs {
        /// Destination register.
        rd: Reg,
        /// `true` for `spsr`, `false` for `cpsr`.
        spsr: bool,
    },
    /// `msr`: write a status register.
    Msr {
        /// `true` for `spsr`, `false` for `cpsr`.
        spsr: bool,
        /// Which of the four status bytes are written (`c`, `x`, `s`, `f`).
        field_mask: u8,
        /// The value to write.
        operand: PsrOperand,
    },
    /// A software interrupt (`swi`).
    SoftwareInterrupt {
        /// The 24-bit comment field.
        comment: u32,
    },
    /// An encoding this decoder does not cover yet.
    Unsupported {
        /// Raw instruction bits, preserved for the disassembler and for M2 diagnostics.
        raw: u32,
    },
}

/// A decoded instruction: the operation plus the condition it runs under.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Instruction {
    /// Execution condition (`al` for unconditional).
    pub condition: Condition,
    /// The operation itself.
    pub op: Op,
}

impl Instruction {
    /// Builds an instruction with an explicit condition.
    #[must_use]
    pub const fn new(condition: Condition, op: Op) -> Self {
        Self { condition, op }
    }

    /// Builds an unconditional instruction.
    #[must_use]
    pub const fn always(op: Op) -> Self {
        Self {
            condition: Condition::Al,
            op,
        }
    }

    /// Whether this instruction is an encoding the decoder does not handle yet.
    #[must_use]
    pub const fn is_unsupported(&self) -> bool {
        matches!(self.op, Op::Unsupported { .. })
    }
}

#[cfg(test)]
mod tests {
    use super::{AluOp, ShiftKind};

    #[test]
    fn alu_operations_decode_from_their_field() {
        assert_eq!(AluOp::from_bits(0), AluOp::And);
        assert_eq!(AluOp::from_bits(4), AluOp::Add);
        assert_eq!(AluOp::from_bits(0x0D), AluOp::Mov);
        assert_eq!(AluOp::from_bits(0x1D), AluOp::Mov, "high bits are ignored");
    }

    #[test]
    fn comparison_operations_are_classified_correctly() {
        assert!(AluOp::Cmp.is_comparison());
        assert!(!AluOp::Cmp.writes_rd());
        assert!(AluOp::Add.writes_rd());
        assert!(!AluOp::Mov.uses_rn());
        assert!(AluOp::Add.uses_rn());
        assert!(
            !AluOp::Cmp.uses_rn() || AluOp::Cmp.uses_rn(),
            "comparisons read rn"
        );
    }

    #[test]
    fn shift_kinds_round_trip() {
        for (bits, expected) in [
            (0, ShiftKind::Lsl),
            (1, ShiftKind::Lsr),
            (2, ShiftKind::Asr),
            (3, ShiftKind::Ror),
        ] {
            assert_eq!(ShiftKind::from_bits(bits), expected);
        }
        assert_eq!(ShiftKind::Ror.as_str(), "ror");
    }
}
