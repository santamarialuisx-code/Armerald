//! ARMv4T (ARM7TDMI) instruction decoding and text rendering.
//!
//! The crate answers one question: *what does this sequence of bytes mean?* It knows
//! nothing about memory, hardware or the game; it turns bytes plus an address into an
//! [`Instruction`] tree that the analyzer and the code generator can consume, and it can
//! render that tree back to assembly text for humans and for golden snapshots.
//!
//! Phase 1 covers the encodings needed to walk real code (data processing, branches,
//! `bx`, single/halfword/block transfers, multiplies, status-register transfers). Every
//! other encoding decodes to [`Op::Unsupported`] with its raw bits preserved rather than
//! to a wrong instruction; milestone M2 completes the coverage.
//!
//! ```
//! use armerald_arm::decode_arm;
//!
//! let decoded = decode_arm(&0xE3A0_0000u32.to_le_bytes(), 0x0800_0204)?;
//! assert_eq!(decoded.instruction.to_string(), "mov r0, #0");
//! # Ok::<(), armerald_arm::DecodeError>(())
//! ```

#![forbid(unsafe_code)]

pub mod condition;
pub mod decode;
pub mod instruction;
pub mod register;

mod format;

pub use condition::Condition;
pub use decode::{DecodeError, Decoded, Mode, decode, decode_arm, decode_thumb};
pub use instruction::{
    Addressing, AluOp, BlockMode, BlockTransfer, CoprocessorOp, DataProcessing, ExtensionKind,
    HalfwordKind, HalfwordOffset, HalfwordTransfer, Instruction, Multiply, MultiplyLong, Op,
    Operand2, PsrOperand, Shift, ShiftAmount, ShiftKind, SingleTransfer,
};
pub use register::Reg;
