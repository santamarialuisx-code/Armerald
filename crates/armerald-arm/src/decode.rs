//! ARM and Thumb decoders.
//!
//! Full ARMv4T coverage: data processing, branches, `bx`, single/halfword/block transfers,
//! multiplies, swaps, status-register transfers, the Thumb extension and stack helpers, and
//! the coprocessor encodings the ARM7TDMI exposes but the GBA never wires up.
//!
//! Encodings that are *not* legal ARMv4T — reserved patterns and everything ARMv5 or later
//! added (`blx`, `clz`, `ldrd`/`strd`, `rev`, `bkpt`, …) — decode to [`Op::Undefined`] with
//! their raw bits preserved. Nothing is ever guessed: a wrong instruction is worse than a
//! visible gap, because the analyzer uses "this range is not code" as a signal.

use crate::condition::Condition;
use crate::instruction::{
    Addressing, AluOp, BlockMode, BlockTransfer, CoprocessorOp, DataProcessing, ExtensionKind,
    HalfwordKind, HalfwordOffset, HalfwordTransfer, Instruction, Multiply, MultiplyLong, Op,
    Operand2, PsrOperand, Shift, ShiftAmount, ShiftKind, SingleTransfer,
};
use crate::register::Reg;

/// Instruction-set state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    /// 32-bit ARM instructions, four-byte aligned.
    Arm,
    /// 16/32-bit Thumb instructions, two-byte aligned.
    Thumb,
}

impl Mode {
    /// Size of the smallest instruction in this state.
    #[must_use]
    pub const fn instruction_size(self) -> u8 {
        match self {
            Self::Arm => 4,
            Self::Thumb => 2,
        }
    }

    /// The lowercase name used on the command line.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Arm => "arm",
            Self::Thumb => "thumb",
        }
    }
}

impl core::fmt::Display for Mode {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A decoded instruction and how many bytes it occupies.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Decoded {
    /// The instruction itself.
    pub instruction: Instruction,
    /// Width in bytes: 4 for ARM, 2 or 4 for Thumb (the `bl` pair is 4).
    pub size: u8,
}

/// Why a byte range could not be decoded.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum DecodeError {
    /// The buffer ended before the instruction did.
    #[error("truncated instruction: {needed} bytes needed, {available} available")]
    Truncated {
        /// Bytes the encoding requires.
        needed: usize,
        /// Bytes actually handed in.
        available: usize,
    },
    /// The address does not match the alignment the state requires.
    #[error("address {address:#010X} is not {alignment}-byte aligned")]
    Unaligned {
        /// The address that was asked for.
        address: u32,
        /// Required alignment in bytes.
        alignment: u32,
    },
}

/// Decodes one instruction in `mode`.
///
/// # Errors
///
/// See [`DecodeError`].
pub fn decode(mode: Mode, bytes: &[u8], address: u32) -> Result<Decoded, DecodeError> {
    match mode {
        Mode::Arm => decode_arm(bytes, address),
        Mode::Thumb => decode_thumb(bytes, address),
    }
}

/// Decodes one ARM-state instruction from `bytes`, which is located at `address`.
///
/// `address` is needed because PC-relative branches are resolved to absolute targets.
///
/// # Errors
///
/// Returns [`DecodeError::Unaligned`] if `address` is not a multiple of four and
/// [`DecodeError::Truncated`] if fewer than four bytes were supplied.
pub fn decode_arm(bytes: &[u8], address: u32) -> Result<Decoded, DecodeError> {
    if address % 4 != 0 {
        return Err(DecodeError::Unaligned {
            address,
            alignment: 4,
        });
    }
    if bytes.len() < 4 {
        return Err(DecodeError::Truncated {
            needed: 4,
            available: bytes.len(),
        });
    }

    let opcode = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
    let condition = Condition::from_bits(opcode >> 28);
    let op = decode_arm_op(opcode, address);

    Ok(Decoded {
        instruction: Instruction::new(condition, op),
        size: 4,
    })
}

/// Decodes one Thumb-state instruction from `bytes`, which is located at `address`.
///
/// A `bl` occupies two halfwords and is returned as a single four-byte instruction.
///
/// # Errors
///
/// Returns [`DecodeError::Unaligned`] if `address` is odd, and
/// [`DecodeError::Truncated`] when the halfword (or the second half of a `bl`) is missing.
pub fn decode_thumb(bytes: &[u8], address: u32) -> Result<Decoded, DecodeError> {
    if address % 2 != 0 {
        return Err(DecodeError::Unaligned {
            address,
            alignment: 2,
        });
    }
    if bytes.len() < 2 {
        return Err(DecodeError::Truncated {
            needed: 2,
            available: bytes.len(),
        });
    }

    let first = u16::from_le_bytes([bytes[0], bytes[1]]);
    let first_word = u32::from(first);

    if bits(first_word, 15, 11) == 0b11110 {
        if bytes.len() < 4 {
            return Err(DecodeError::Truncated {
                needed: 4,
                available: bytes.len(),
            });
        }
        let second = u16::from_le_bytes([bytes[2], bytes[3]]);
        let op = if bits(u32::from(second), 15, 11) == 0b11111 {
            decode_thumb_bl(first, second, address)
        } else {
            // Second half of a `blx` suffix: ARMv5+, not available on an ARM7TDMI.
            Op::Undefined {
                raw: (first_word << 16) | u32::from(second),
            }
        };
        return Ok(Decoded {
            instruction: Instruction::always(op),
            size: 4,
        });
    }

    if bits(first_word, 15, 11) == 0b11111 {
        // Orphan second half of a `bl`: decoded alone it means nothing.
        return Ok(Decoded {
            instruction: Instruction::always(Op::Undefined { raw: first_word }),
            size: 2,
        });
    }

    let (condition, op) = decode_thumb_op(first, address);
    Ok(Decoded {
        instruction: Instruction::new(condition, op),
        size: 2,
    })
}

// ---------------------------------------------------------------------------
// Bit helpers
// ---------------------------------------------------------------------------

/// Extracts the inclusive bit range `high..=low` of `value`.
const fn bits(value: u32, high: u32, low: u32) -> u32 {
    (value >> low) & ((1u32 << (high - low + 1)) - 1)
}

/// Tests a single bit.
const fn bit(value: u32, index: u32) -> bool {
    (value >> index) & 1 != 0
}

/// Sign-extends the low `width` bits of `value`.
const fn sign_extend(value: u32, width: u32) -> i32 {
    let shift = 32 - width;
    ((value << shift) as i32) >> shift
}

// ---------------------------------------------------------------------------
// ARM
// ---------------------------------------------------------------------------

fn decode_arm_op(opcode: u32, address: u32) -> Op {
    match bits(opcode, 27, 25) {
        0b000 => decode_arm_register_form(opcode),
        0b001 => decode_arm_immediate_form(opcode),
        0b010 | 0b011 => decode_arm_single_transfer(opcode),
        0b100 => decode_arm_block_transfer(opcode),
        0b101 => decode_arm_branch(opcode, address),
        0b110 => decode_arm_coprocessor_memory(opcode),
        _ => {
            if bits(opcode, 27, 24) == 0b1111 {
                Op::SoftwareInterrupt {
                    comment: opcode & 0x00FF_FFFF,
                }
            } else {
                decode_arm_coprocessor(opcode)
            }
        }
    }
}

/// Class `000`: data processing with a register operand, plus the miscellaneous group.
///
/// The order of the tests mirrors the ARM ARM's decode table, because several families
/// overlap in the top bits: the multiply/swap family is only told apart from data
/// processing by bits 7:4 (`1001`), and `mrs`/`msr` only by bits 27:24 plus bits 21:20.
fn decode_arm_register_form(opcode: u32) -> Op {
    // `bx` sits in `0001 0010 1111 1111 1111 0001 Rm`. ARMv5T reuses the rest of that
    // space for the register form of `blx`, which an ARM7TDMI does not have.
    if opcode & 0x0FFF_FF00 == 0x012F_FF00 {
        return if bits(opcode, 7, 4) == 0b0001 {
            Op::BranchExchange {
                rm: Reg::from_bits(bits(opcode, 3, 0)),
            }
        } else {
            Op::Undefined { raw: opcode }
        };
    }

    let extra_opcode = bits(opcode, 7, 4) == 0b1001;

    if extra_opcode {
        match bits(opcode, 24, 23) {
            // Multiply: `mul`/`mla`.
            0b00 => {
                return Op::Multiply(Multiply {
                    rd: Reg::from_bits(bits(opcode, 19, 16)),
                    rm: Reg::from_bits(bits(opcode, 3, 0)),
                    rs: Reg::from_bits(bits(opcode, 11, 8)),
                    accumulate: bit(opcode, 21).then(|| Reg::from_bits(bits(opcode, 15, 12))),
                    set_flags: bit(opcode, 20),
                });
            }
            // Multiply long: `umull`/`umlal`/`smull`/`smlal`.
            0b01 => {
                return Op::MultiplyLong(MultiplyLong {
                    rd_hi: Reg::from_bits(bits(opcode, 19, 16)),
                    rd_lo: Reg::from_bits(bits(opcode, 15, 12)),
                    rs: Reg::from_bits(bits(opcode, 11, 8)),
                    rm: Reg::from_bits(bits(opcode, 3, 0)),
                    signed: bit(opcode, 22),
                    accumulate: bit(opcode, 21),
                    set_flags: bit(opcode, 20),
                });
            }
            // `swp`/`swpb`: exchange a register with memory.
            0b10 => {
                return Op::Swap {
                    byte: bit(opcode, 22),
                    rd: Reg::from_bits(bits(opcode, 15, 12)),
                    rm: Reg::from_bits(bits(opcode, 3, 0)),
                    rn: Reg::from_bits(bits(opcode, 19, 16)),
                };
            }
            // `1SH1` with `SH == 00` is the `ldrd`/`strd` space (ARMv5TE).
            _ => return Op::Undefined { raw: opcode },
        }
    }

    // Status-register transfers: bits 27:24 = 0001, bit 23 = 0. Both forms also require
    // the `1111 0000 0000` pattern at bits 15:4; without it the encoding belongs to a data
    // processing instruction (which is how ARMv5 `clz` gets rejected right after this).
    if bits(opcode, 27, 24) == 0b0001 {
        match bits(opcode, 21, 20) {
            // A write mask of zero has nothing to write: reserved.
            0b10 if bits(opcode, 19, 16) != 0
                && bits(opcode, 15, 12) == 0xF
                && bits(opcode, 11, 4) == 0 =>
            {
                return Op::Msr {
                    spsr: bit(opcode, 22),
                    field_mask: bits(opcode, 19, 16) as u8,
                    operand: PsrOperand::Register(Reg::from_bits(bits(opcode, 3, 0))),
                };
            }
            0b00 if bits(opcode, 19, 16) == 0xF && bits(opcode, 11, 0) == 0 => {
                return Op::Mrs {
                    rd: Reg::from_bits(bits(opcode, 15, 12)),
                    spsr: bit(opcode, 22),
                };
            }
            _ => {}
        }
    }

    // Halfword and signed transfers: bit 7 and bit 4 set, bits 6:5 not both zero.
    if bit(opcode, 7) && bit(opcode, 4) && bits(opcode, 6, 5) != 0 {
        return decode_arm_halfword_transfer(opcode);
    }

    decode_arm_data_processing(opcode)
}

/// Class `001`: data processing with an immediate operand, plus `msr` with an immediate.
fn decode_arm_immediate_form(opcode: u32) -> Op {
    // `msr` immediate: bits 27:23 = 00110, bits 21:20 = 10 and the `1111` at bits 15:12.
    if bits(opcode, 27, 23) == 0b0_0110
        && bits(opcode, 21, 20) == 0b10
        && bits(opcode, 15, 12) == 0xF
    {
        // A write mask of zero has nothing to write: reserved.
        if bits(opcode, 19, 16) == 0 {
            return Op::Undefined { raw: opcode };
        }
        let rotate = bits(opcode, 11, 8) * 2;
        return Op::Msr {
            spsr: bit(opcode, 22),
            field_mask: bits(opcode, 19, 16) as u8,
            operand: PsrOperand::Immediate((opcode & 0xFF).rotate_right(rotate)),
        };
    }

    decode_arm_data_processing(opcode)
}

fn decode_arm_data_processing(opcode: u32) -> Op {
    let op = AluOp::from_bits(opcode >> 21);

    // The comparison operations always update the flags. With `S == 0` the encoding is in
    // the reserved space ARMv3 used for `mrs`/`msr`; ARMv4T calls it unpredictable. This
    // also catches ARMv5 instructions such as `clz` and `bkpt` on our CPU.
    if op.is_comparison() && !bit(opcode, 20) {
        return Op::Undefined { raw: opcode };
    }

    Op::DataProcessing(DataProcessing {
        op,
        rd: Reg::from_bits(bits(opcode, 15, 12)),
        rn: Reg::from_bits(bits(opcode, 19, 16)),
        operand2: decode_operand2(opcode),
        set_flags: bit(opcode, 20),
    })
}

fn decode_operand2(opcode: u32) -> Operand2 {
    if bit(opcode, 25) {
        let rotate = bits(opcode, 11, 8) * 2;
        Operand2::Immediate((opcode & 0xFF).rotate_right(rotate))
    } else {
        Operand2::Register {
            rm: Reg::from_bits(bits(opcode, 3, 0)),
            shift: decode_shift(opcode),
        }
    }
}

fn decode_shift(opcode: u32) -> Option<Shift> {
    let kind = ShiftKind::from_bits(bits(opcode, 6, 5));

    if bit(opcode, 4) {
        return Some(Shift {
            kind,
            amount: ShiftAmount::Register(Reg::from_bits(bits(opcode, 11, 8))),
        });
    }

    let raw = bits(opcode, 11, 7) as u8;
    match kind {
        ShiftKind::Lsl if raw == 0 => None,
        ShiftKind::Lsr | ShiftKind::Asr if raw == 0 => Some(Shift {
            kind,
            amount: ShiftAmount::Immediate(32),
        }),
        ShiftKind::Ror if raw == 0 => Some(Shift {
            kind: ShiftKind::Rrx,
            amount: ShiftAmount::Immediate(0),
        }),
        _ => Some(Shift {
            kind,
            amount: ShiftAmount::Immediate(raw),
        }),
    }
}

fn decode_arm_single_transfer(opcode: u32) -> Op {
    // For single data transfers bit 25 is "register offset" (the opposite polarity of the
    // immediate flag in data-processing instructions): 0 means an imm12 offset.
    let offset = if bit(opcode, 25) {
        Operand2::Register {
            rm: Reg::from_bits(bits(opcode, 3, 0)),
            shift: decode_shift(opcode),
        }
    } else {
        Operand2::Immediate(opcode & 0x0FFF)
    };

    Op::SingleTransfer(SingleTransfer {
        load: bit(opcode, 20),
        byte: bit(opcode, 22),
        addressing: match (bit(opcode, 24), bit(opcode, 21)) {
            (true, false) => Addressing::Offset,
            (true, true) => Addressing::PreIndexed,
            (false, _) => Addressing::PostIndexed,
        },
        add: bit(opcode, 23),
        rn: Reg::from_bits(bits(opcode, 19, 16)),
        rd: Reg::from_bits(bits(opcode, 15, 12)),
        offset,
    })
}

fn decode_arm_halfword_transfer(opcode: u32) -> Op {
    let load = bit(opcode, 20);
    let signed = bit(opcode, 6);
    let half = bit(opcode, 5);

    // `strsb` does not exist, and the store forms with `SH == 10`/`11` are `strd` (ARMv5TE).
    let kind = match (signed, half) {
        (false, true) => HalfwordKind::UnsignedHalfword,
        (true, false) if load => HalfwordKind::SignedByte,
        (true, true) if load => HalfwordKind::SignedHalfword,
        _ => return Op::Undefined { raw: opcode },
    };

    let offset = if bit(opcode, 22) {
        HalfwordOffset::Immediate((bits(opcode, 11, 8) << 4 | bits(opcode, 3, 0)) as u8)
    } else {
        HalfwordOffset::Register(Reg::from_bits(bits(opcode, 3, 0)))
    };

    Op::HalfwordTransfer(HalfwordTransfer {
        load,
        kind,
        addressing: match (bit(opcode, 24), bit(opcode, 21)) {
            (true, false) => Addressing::Offset,
            (true, true) => Addressing::PreIndexed,
            (false, _) => Addressing::PostIndexed,
        },
        add: bit(opcode, 23),
        rn: Reg::from_bits(bits(opcode, 19, 16)),
        rd: Reg::from_bits(bits(opcode, 15, 12)),
        offset,
    })
}

fn decode_arm_block_transfer(opcode: u32) -> Op {
    let mode = match (bit(opcode, 24), bit(opcode, 23)) {
        (false, true) => BlockMode::IncrementAfter,
        (true, true) => BlockMode::IncrementBefore,
        (false, false) => BlockMode::DecrementAfter,
        (true, false) => BlockMode::DecrementBefore,
    };

    Op::BlockTransfer(BlockTransfer {
        load: bit(opcode, 20),
        mode,
        base: Reg::from_bits(bits(opcode, 19, 16)),
        write_back: bit(opcode, 21),
        registers: bits(opcode, 15, 0) as u16,
        psr_or_user: bit(opcode, 22),
    })
}

fn decode_arm_branch(opcode: u32, address: u32) -> Op {
    let offset = sign_extend(bits(opcode, 23, 0), 24) << 2;
    Op::Branch {
        target: address.wrapping_add(8).wrapping_add_signed(offset),
        link: bit(opcode, 24),
    }
}

/// Class `111` (with bits 27:24 = 1110): `cdp`, `mcr`, `mrc`.
fn decode_arm_coprocessor(opcode: u32) -> Op {
    let coprocessor = bits(opcode, 11, 8) as u8;

    if bit(opcode, 4) {
        Op::Coprocessor(CoprocessorOp::Register {
            load: bit(opcode, 20),
            coprocessor,
            opcode: bits(opcode, 23, 21) as u8,
            rd: Reg::from_bits(bits(opcode, 15, 12)),
            crn: bits(opcode, 19, 16) as u8,
            crm: bits(opcode, 3, 0) as u8,
            info: bits(opcode, 7, 5) as u8,
        })
    } else {
        Op::Coprocessor(CoprocessorOp::Data {
            coprocessor,
            opcode: bits(opcode, 23, 20) as u8,
            crn: bits(opcode, 19, 16) as u8,
            crd: bits(opcode, 15, 12) as u8,
            crm: bits(opcode, 3, 0) as u8,
            info: bits(opcode, 7, 5) as u8,
        })
    }
}

/// Class `110`: `ldc`/`stc`.
fn decode_arm_coprocessor_memory(opcode: u32) -> Op {
    Op::Coprocessor(CoprocessorOp::Memory {
        load: bit(opcode, 20),
        long: bit(opcode, 22),
        coprocessor: bits(opcode, 11, 8) as u8,
        crd: bits(opcode, 15, 12) as u8,
        rn: Reg::from_bits(bits(opcode, 19, 16)),
        addressing: match (bit(opcode, 24), bit(opcode, 21)) {
            (true, false) => Addressing::Offset,
            (true, true) => Addressing::PreIndexed,
            (false, _) => Addressing::PostIndexed,
        },
        add: bit(opcode, 23),
        offset: bits(opcode, 7, 0) * 4,
    })
}

// ---------------------------------------------------------------------------
// Thumb
// ---------------------------------------------------------------------------

/// Decodes a Thumb halfword, returning its condition and operation.
fn decode_thumb_op(halfword: u16, address: u32) -> (Condition, Op) {
    let word = u32::from(halfword);

    // Formats 1 and 2: shift by immediate, add/subtract.
    if bits(word, 15, 13) == 0b000 {
        return (Condition::Al, decode_thumb_shift_or_add_subtract(word));
    }

    // Format 3: move/compare/add/subtract with an 8-bit immediate.
    if bits(word, 15, 13) == 0b001 {
        let rd = Reg::from_bits(bits(word, 10, 8));
        let value = bits(word, 7, 0);
        let op = match bits(word, 12, 11) {
            0 => AluOp::Mov,
            1 => AluOp::Cmp,
            2 => AluOp::Add,
            _ => AluOp::Sub,
        };
        return (
            Condition::Al,
            Op::DataProcessing(DataProcessing {
                op,
                rd,
                rn: rd,
                operand2: Operand2::Immediate(value),
                set_flags: true,
            }),
        );
    }

    // Format 4: data-processing register.
    if bits(word, 15, 10) == 0b010000 {
        return (Condition::Al, decode_thumb_alu(word));
    }

    // Format 5: hi-register operations and `bx`.
    if bits(word, 15, 10) == 0b010001 {
        return (Condition::Al, decode_thumb_hi_register(word));
    }

    // Format 6: PC-relative load.
    if bits(word, 15, 11) == 0b01001 {
        return (
            Condition::Al,
            Op::SingleTransfer(SingleTransfer {
                load: true,
                byte: false,
                addressing: Addressing::Offset,
                add: true,
                rn: Reg::PC,
                rd: Reg::from_bits(bits(word, 10, 8)),
                offset: Operand2::Immediate(bits(word, 7, 0) * 4),
            }),
        );
    }

    // Formats 7 and 8: load/store with a register offset, including the sign-extended forms.
    if bits(word, 15, 12) == 0b0101 {
        return (Condition::Al, decode_thumb_load_store_register(word));
    }

    // Formats 9 and 10: load/store with an immediate offset.
    if bits(word, 15, 13) == 0b011 {
        let byte = bit(word, 12);
        let scale = if byte { 1 } else { 4 };
        return (
            Condition::Al,
            Op::SingleTransfer(SingleTransfer {
                load: bit(word, 11),
                byte,
                addressing: Addressing::Offset,
                add: true,
                rn: Reg::from_bits(bits(word, 5, 3)),
                rd: Reg::from_bits(bits(word, 2, 0)),
                offset: Operand2::Immediate(bits(word, 10, 6) * scale),
            }),
        );
    }

    // Format 11: halfword load/store with an immediate offset.
    if bits(word, 15, 12) == 0b1000 {
        return (
            Condition::Al,
            Op::HalfwordTransfer(HalfwordTransfer {
                load: bit(word, 11),
                kind: HalfwordKind::UnsignedHalfword,
                addressing: Addressing::Offset,
                add: true,
                rn: Reg::from_bits(bits(word, 5, 3)),
                rd: Reg::from_bits(bits(word, 2, 0)),
                offset: HalfwordOffset::Immediate((bits(word, 10, 6) * 2) as u8),
            }),
        );
    }

    // Format 12: stack-pointer-relative load/store.
    if bits(word, 15, 12) == 0b1001 {
        return (
            Condition::Al,
            Op::SingleTransfer(SingleTransfer {
                load: bit(word, 11),
                byte: false,
                addressing: Addressing::Offset,
                add: true,
                rn: Reg::SP,
                rd: Reg::from_bits(bits(word, 10, 8)),
                offset: Operand2::Immediate(bits(word, 7, 0) * 4),
            }),
        );
    }

    // Format 13: load address of a PC/SP-relative slot.
    if bits(word, 15, 12) == 0b1010 {
        return (
            Condition::Al,
            Op::DataProcessing(DataProcessing {
                op: AluOp::Add,
                rd: Reg::from_bits(bits(word, 10, 8)),
                rn: if bit(word, 11) { Reg::SP } else { Reg::PC },
                operand2: Operand2::Immediate(bits(word, 7, 0) * 4),
                set_flags: false,
            }),
        );
    }

    // Format 14: miscellaneous.
    if bits(word, 15, 12) == 0b1011 {
        return (Condition::Al, decode_thumb_miscellaneous(word));
    }

    // Format 15: multiple load/store.
    if bits(word, 15, 12) == 0b1100 {
        let registers = bits(word, 7, 0) as u16;
        let base = Reg::from_bits(bits(word, 10, 8));
        let load = bit(word, 11);
        return (
            Condition::Al,
            Op::BlockTransfer(BlockTransfer {
                load,
                mode: BlockMode::IncrementAfter,
                base,
                write_back: registers & (1 << base.bits()) == 0,
                registers,
                psr_or_user: false,
            }),
        );
    }

    // Format 16: conditional branch, or `swi`.
    if bits(word, 15, 12) == 0b1101 {
        let condition_bits = bits(word, 11, 8);
        if condition_bits == 0xF {
            return (
                Condition::Al,
                Op::SoftwareInterrupt {
                    comment: bits(word, 7, 0),
                },
            );
        }
        if condition_bits == 0xE {
            // `udf` on ARMv5+: not part of ARMv4T.
            return (Condition::Al, Op::Undefined { raw: word });
        }
        let offset = sign_extend(bits(word, 7, 0), 8) * 2;
        return (
            Condition::from_bits(condition_bits),
            Op::Branch {
                target: address.wrapping_add(4).wrapping_add_signed(offset),
                link: false,
            },
        );
    }

    // Format 17/18: unconditional branch.
    if bits(word, 15, 11) == 0b11100 {
        let offset = sign_extend(bits(word, 10, 0), 11) * 2;
        return (
            Condition::Al,
            Op::Branch {
                target: address.wrapping_add(4).wrapping_add_signed(offset),
                link: false,
            },
        );
    }

    (Condition::Al, Op::Undefined { raw: word })
}

/// Formats 1 and 2: `lsl`/`lsr`/`asr` by immediate, or `add`/`sub`.
fn decode_thumb_shift_or_add_subtract(word: u32) -> Op {
    let rd = Reg::from_bits(bits(word, 2, 0));

    if bits(word, 12, 11) != 0b11 {
        let kind = match bits(word, 12, 11) {
            0 => ShiftKind::Lsl,
            1 => ShiftKind::Lsr,
            _ => ShiftKind::Asr,
        };
        let raw = bits(word, 10, 6);
        let amount = if raw == 0 && kind != ShiftKind::Lsl {
            32
        } else {
            raw
        };
        let shift = if amount == 0 {
            None
        } else {
            Some(Shift {
                kind,
                amount: ShiftAmount::Immediate(amount as u8),
            })
        };
        // `lsls Rd, Rs, #imm5`: the source register is `Rs`, the destination `Rd`.
        return Op::DataProcessing(DataProcessing {
            op: AluOp::Mov,
            rd,
            rn: rd,
            operand2: Operand2::Register {
                rm: Reg::from_bits(bits(word, 5, 3)),
                shift,
            },
            set_flags: true,
        });
    }

    let operand2 = if bit(word, 10) {
        Operand2::Immediate(bits(word, 8, 6))
    } else {
        Operand2::Register {
            rm: Reg::from_bits(bits(word, 8, 6)),
            shift: None,
        }
    };

    Op::DataProcessing(DataProcessing {
        op: if bit(word, 9) { AluOp::Sub } else { AluOp::Add },
        rd,
        rn: Reg::from_bits(bits(word, 5, 3)),
        operand2,
        set_flags: true,
    })
}

/// Format 4: the sixteen register-to-register ALU operations.
fn decode_thumb_alu(word: u32) -> Op {
    let rs = Reg::from_bits(bits(word, 5, 3));
    let rd = Reg::from_bits(bits(word, 2, 0));
    let plain = Operand2::Register {
        rm: rs,
        shift: None,
    };

    let data_processing = |op: AluOp, rn: Reg, operand2: Operand2| {
        Op::DataProcessing(DataProcessing {
            op,
            rd,
            rn,
            operand2,
            set_flags: true,
        })
    };

    match bits(word, 9, 6) {
        0x0 => data_processing(AluOp::And, rd, plain),
        0x1 => data_processing(AluOp::Eor, rd, plain),
        0x2 => data_processing(
            AluOp::Mov,
            rd,
            Operand2::Register {
                rm: rd,
                shift: Some(Shift {
                    kind: ShiftKind::Lsl,
                    amount: ShiftAmount::Register(rs),
                }),
            },
        ),
        0x3 => data_processing(
            AluOp::Mov,
            rd,
            Operand2::Register {
                rm: rd,
                shift: Some(Shift {
                    kind: ShiftKind::Lsr,
                    amount: ShiftAmount::Register(rs),
                }),
            },
        ),
        0x4 => data_processing(
            AluOp::Mov,
            rd,
            Operand2::Register {
                rm: rd,
                shift: Some(Shift {
                    kind: ShiftKind::Asr,
                    amount: ShiftAmount::Register(rs),
                }),
            },
        ),
        0x5 => data_processing(AluOp::Adc, rd, plain),
        0x6 => data_processing(AluOp::Sbc, rd, plain),
        0x7 => data_processing(
            AluOp::Mov,
            rd,
            Operand2::Register {
                rm: rd,
                shift: Some(Shift {
                    kind: ShiftKind::Ror,
                    amount: ShiftAmount::Register(rs),
                }),
            },
        ),
        0x8 => data_processing(AluOp::Tst, rd, plain),
        0x9 => data_processing(AluOp::Rsb, rs, Operand2::Immediate(0)),
        0xA => data_processing(AluOp::Cmp, rd, plain),
        0xB => data_processing(AluOp::Cmn, rd, plain),
        0xC => data_processing(AluOp::Orr, rd, plain),
        0xD => Op::Multiply(Multiply {
            rd,
            rm: rs,
            rs: rd,
            accumulate: None,
            set_flags: true,
        }),
        0xE => data_processing(AluOp::Bic, rd, plain),
        _ => data_processing(AluOp::Mvn, rd, plain),
    }
}

/// Format 5: operations on the high registers, `bx` and (ARMv5T) `blx`.
fn decode_thumb_hi_register(word: u32) -> Op {
    let operation = bits(word, 9, 8);
    let rd = Reg::from_bits(bits(word, 7, 7) << 3 | bits(word, 2, 0));

    if operation == 0b11 {
        // Bit 7 turns `bx` into `blx`, which an ARM7TDMI does not have.
        if bit(word, 7) || bits(word, 2, 0) != 0 {
            return Op::Undefined { raw: word };
        }
        return Op::BranchExchange {
            rm: Reg::from_bits(bits(word, 6, 3)),
        };
    }

    let rs = Reg::from_bits(bits(word, 6, 6) << 3 | bits(word, 5, 3));
    let operand2 = Operand2::Register {
        rm: rs,
        shift: None,
    };

    Op::DataProcessing(DataProcessing {
        op: match operation {
            0b00 => AluOp::Add,
            0b01 => AluOp::Cmp,
            _ => AluOp::Mov,
        },
        rd,
        rn: rd,
        operand2,
        // Only `cmp` updates the flags in this group.
        set_flags: operation == 0b01,
    })
}

/// Formats 7 and 8: load/store with a register offset.
fn decode_thumb_load_store_register(word: u32) -> Op {
    let rn = Reg::from_bits(bits(word, 5, 3));
    let rd = Reg::from_bits(bits(word, 2, 0));
    let offset_register = Reg::from_bits(bits(word, 8, 6));

    if !bit(word, 9) {
        return Op::SingleTransfer(SingleTransfer {
            load: bit(word, 11),
            byte: bit(word, 10),
            addressing: Addressing::Offset,
            add: true,
            rn,
            rd,
            offset: Operand2::Register {
                rm: offset_register,
                shift: None,
            },
        });
    }

    let half = bit(word, 11);
    let signed = bit(word, 10);
    let (load, kind) = match (half, signed) {
        (false, false) => (false, HalfwordKind::UnsignedHalfword),
        (false, true) => (true, HalfwordKind::SignedByte),
        (true, false) => (true, HalfwordKind::UnsignedHalfword),
        (true, true) => (true, HalfwordKind::SignedHalfword),
    };

    Op::HalfwordTransfer(HalfwordTransfer {
        load,
        kind,
        addressing: Addressing::Offset,
        add: true,
        rn,
        rd,
        offset: HalfwordOffset::Register(offset_register),
    })
}

/// Format 14: stack pointer adjustments, extensions and `push`/`pop`.
fn decode_thumb_miscellaneous(word: u32) -> Op {
    match bits(word, 15, 8) {
        // `add sp, #imm7 * 4` / `sub sp, #imm7 * 4`.
        0xB0 => Op::DataProcessing(DataProcessing {
            op: if bit(word, 7) { AluOp::Sub } else { AluOp::Add },
            rd: Reg::SP,
            rn: Reg::SP,
            operand2: Operand2::Immediate(bits(word, 6, 0) * 4),
            set_flags: false,
        }),
        // `sxth`/`sxtb`/`uxth`/`uxtb`.
        0xB2 => Op::Extend {
            kind: match bits(word, 7, 6) {
                0b00 => ExtensionKind::SignHalfword,
                0b01 => ExtensionKind::SignByte,
                0b10 => ExtensionKind::ZeroHalfword,
                _ => ExtensionKind::ZeroByte,
            },
            rd: Reg::from_bits(bits(word, 2, 0)),
            rm: Reg::from_bits(bits(word, 5, 3)),
        },
        // `push {rlist[, lr]}`: bit 8 asks for `lr` in addition to the list.
        0xB4 | 0xB5 => Op::BlockTransfer(BlockTransfer {
            load: false,
            mode: BlockMode::DecrementBefore,
            base: Reg::SP,
            write_back: true,
            registers: thumb_list(word)
                | if bit(word, 8) {
                    1 << Reg::LR.index()
                } else {
                    0
                },
            psr_or_user: false,
        }),
        // `pop {rlist[, pc]}`.
        0xBC | 0xBD => Op::BlockTransfer(BlockTransfer {
            load: true,
            mode: BlockMode::IncrementAfter,
            base: Reg::SP,
            write_back: true,
            registers: thumb_list(word)
                | if bit(word, 8) {
                    1 << Reg::PC.index()
                } else {
                    0
                },
            psr_or_user: false,
        }),
        // 0xBA is `rev`/`rev16`/`revsh` and 0xBE is `bkpt`, both ARMv5T+; every other
        // value in this block belongs to later architectures. An ARM7TDMI has none of it.
        _ => Op::Undefined { raw: word },
    }
}

/// The low eight bits of a Thumb miscellaneous instruction, as a register list.
fn thumb_list(word: u32) -> u16 {
    bits(word, 7, 0) as u16
}

/// The two-halfword `bl` encoding.
fn decode_thumb_bl(first: u16, second: u16, address: u32) -> Op {
    let first = u32::from(first);
    let second = u32::from(second);

    let sign = bits(first, 10, 10);
    let i1 = u32::from(!(bit(second, 13) ^ bit(first, 10)));
    let i2 = u32::from(!(bit(second, 11) ^ bit(first, 10)));

    let mut offset =
        (bits(first, 9, 0) << 12) | (i2 << 22) | (i1 << 23) | (bits(second, 10, 0) << 1);
    if sign == 1 {
        // Bit 24 is the sign of the displacement; fold it into a 32-bit two's complement.
        offset |= 0xFF00_0000;
    }

    Op::Branch {
        target: address.wrapping_add(4).wrapping_add_signed(offset as i32),
        link: true,
    }
}

#[cfg(test)]
mod tests {
    use super::{DecodeError, decode, decode_arm, decode_thumb};
    use crate::condition::Condition;
    use crate::instruction::{
        Addressing, AluOp, BlockMode, CoprocessorOp, HalfwordKind, HalfwordOffset, Op, Operand2,
        PsrOperand, ShiftAmount, ShiftKind,
    };
    use crate::register::Reg;

    /// Decodes a 32-bit ARM word placed at `address` and renders it.
    fn arm_text(opcode: u32, address: u32) -> String {
        let decoded = decode_arm(&opcode.to_le_bytes(), address).expect("four bytes are available");
        assert_eq!(decoded.size, 4);
        decoded.instruction.to_string()
    }

    /// Decodes a single Thumb halfword placed at `address` and renders it.
    fn thumb_text(halfword: u16, address: u32) -> String {
        let decoded = decode_thumb(&halfword.to_le_bytes(), address).expect("two bytes available");
        assert_eq!(decoded.size, 2);
        decoded.instruction.to_string()
    }

    #[test]
    fn decodes_mov_immediate() {
        let decoded = decode_arm(&0xE3A0_0000u32.to_le_bytes(), 0x0800_0000).expect("decodes");
        let Op::DataProcessing(dp) = decoded.instruction.op else {
            panic!(
                "expected a data-processing instruction, got {:?}",
                decoded.instruction
            );
        };
        assert_eq!(dp.op, AluOp::Mov);
        assert_eq!(dp.rd, Reg::R0);
        assert_eq!(dp.operand2, Operand2::Immediate(0));
        assert!(!dp.set_flags);
        assert_eq!(decoded.instruction.condition, Condition::Al);
        assert_eq!(arm_text(0xE3A0_0000, 0), "mov r0, #0");
    }

    #[test]
    fn decodes_pc_relative_load() {
        let decoded = decode_arm(&0xE59F_1010u32.to_le_bytes(), 0x0800_0204).expect("decodes");
        let Op::SingleTransfer(st) = decoded.instruction.op else {
            panic!("expected a load");
        };
        assert!(st.load);
        assert!(!st.byte);
        assert_eq!(st.addressing, Addressing::Offset);
        assert_eq!(st.rn, Reg::PC);
        assert_eq!(st.rd, Reg::R1);
        assert_eq!(st.offset, Operand2::Immediate(0x10));
        assert_eq!(decoded.instruction.to_string(), "ldr r1, [pc, #0x10]");
    }

    #[test]
    fn decodes_negative_immediate_offset() {
        assert_eq!(arm_text(0xE501_0004, 0), "str r0, [r1, #-4]");
    }

    #[test]
    fn decodes_branch_exchange() {
        let decoded = decode_arm(&0xE12F_FF1Eu32.to_le_bytes(), 0).expect("decodes");
        assert_eq!(decoded.instruction.op, Op::BranchExchange { rm: Reg::LR });
        assert_eq!(decoded.instruction.to_string(), "bx lr");
    }

    #[test]
    fn resolves_branch_targets_against_the_program_counter() {
        // `bl` with a zero displacement at 0x08000100 lands at 0x08000100 + 8.
        assert_eq!(arm_text(0xEB00_0000, 0x0800_0100), "bl 0x08000108");
        // `b` with a +0x1FC displacement at 0x08000204 lands at 0x08000204 + 8 + 0x1FC.
        assert_eq!(arm_text(0xEA00_007F, 0x0800_0204), "b 0x08000408");
    }

    #[test]
    fn decodes_stack_operations_as_push_and_pop() {
        assert_eq!(arm_text(0xE92D_4000, 0), "push {lr}");
        assert_eq!(arm_text(0xE8BD_4010, 0), "pop {r4, lr}");
        // A block store that is not a `push` keeps its formal mnemonic.
        assert_eq!(arm_text(0xE880_0006, 0), "stmia r0, {r1, r2}");
    }

    #[test]
    fn decodes_shifted_register_operand() {
        let decoded = decode_arm(&0xE080_0101u32.to_le_bytes(), 0).expect("decodes");
        let Op::DataProcessing(dp) = decoded.instruction.op else {
            panic!("expected a data-processing instruction");
        };
        assert_eq!(dp.op, AluOp::Add);
        assert_eq!(
            dp.operand2,
            Operand2::Register {
                rm: Reg::R1,
                shift: Some(crate::instruction::Shift {
                    kind: ShiftKind::Lsl,
                    amount: ShiftAmount::Immediate(2),
                }),
            }
        );
        assert_eq!(decoded.instruction.to_string(), "add r0, r0, r1, lsl #2");
    }

    #[test]
    fn decodes_multiplication_and_status_transfers() {
        assert_eq!(arm_text(0xE000_0091, 0), "mul r0, r1, r0");
        assert_eq!(arm_text(0xE129_F000, 0), "msr cpsr_fc, r0");
        assert_eq!(arm_text(0xE10F_0000, 0), "mrs r0, cpsr");
        let decoded = decode_arm(&0xE129_F000u32.to_le_bytes(), 0).expect("decodes");
        assert_eq!(
            decoded.instruction.op,
            Op::Msr {
                spsr: false,
                field_mask: 0x9,
                operand: PsrOperand::Register(Reg::R0),
            }
        );
    }

    #[test]
    fn decodes_halfword_transfers() {
        assert_eq!(arm_text(0xE1D1_00B4, 0), "ldrh r0, [r1, #4]");
        assert_eq!(arm_text(0xE191_00D2, 0), "ldrsb r0, [r1, r2]");
        let decoded = decode_arm(&0xE1C1_00B0u32.to_le_bytes(), 0).expect("decodes");
        let Op::HalfwordTransfer(ht) = decoded.instruction.op else {
            panic!("expected a halfword transfer");
        };
        assert_eq!(ht.kind, HalfwordKind::UnsignedHalfword);
        assert_eq!(ht.offset, HalfwordOffset::Immediate(0));
        assert!(!ht.load);
    }

    #[test]
    fn decodes_thumb_instructions() {
        assert_eq!(thumb_text(0x2000, 0x0800_1000), "movs r0, #0");
        assert_eq!(thumb_text(0x4770, 0), "bx lr");
        assert_eq!(thumb_text(0xB500, 0), "push {lr}");
        assert_eq!(thumb_text(0xBD10, 0), "pop {r4, pc}");
        assert_eq!(thumb_text(0x0088, 0), "movs r0, r1, lsl #2");
        assert_eq!(thumb_text(0x1C88, 0), "adds r0, r1, #2");
        assert_eq!(thumb_text(0x4904, 0), "ldr r1, [pc, #0x10]");
        assert_eq!(thumb_text(0x6048, 0), "str r0, [r1, #4]");
        assert_eq!(thumb_text(0x8808, 0), "ldrh r0, [r1]");
        assert_eq!(thumb_text(0x2800, 0), "cmp r0, #0");
        assert_eq!(thumb_text(0xC00E, 0), "stmia r0!, {r1, r2, r3}");
    }

    #[test]
    fn decodes_thumb_conditional_and_long_branches() {
        // `d0 02` is `beq` +2 halfwords from pc+4 (little-endian bytes: `02 d0`).
        let decoded = decode_thumb(&[0x02, 0xD0], 0x0800_1000).expect("decodes");
        assert_eq!(decoded.instruction.condition, Condition::Eq);
        assert_eq!(decoded.instruction.to_string(), "beq 0x08001008");

        // `e000` is `b` +0 halfwords.
        assert_eq!(thumb_text(0xE000, 0x0800_1000), "b 0x08001004");

        // `f000 f800` is a `bl` with a zero displacement, four bytes wide.
        let decoded = decode_thumb(&[0x00, 0xF0, 0x00, 0xF8], 0x0800_1000).expect("decodes");
        assert_eq!(decoded.size, 4);
        assert_eq!(decoded.instruction.to_string(), "bl 0x08001004");

        let back = decode_thumb(&[0xFF, 0xF7, 0xFE, 0xFF], 0x0800_1000).expect("decodes");
        assert_eq!(back.size, 4);
        assert_eq!(back.instruction.to_string(), "bl 0x08001000");
    }

    #[test]
    fn reports_alignment_and_size_problems() {
        assert_eq!(
            decode_arm(&[0, 0, 0, 0], 0x0800_0002).unwrap_err(),
            DecodeError::Unaligned {
                address: 0x0800_0002,
                alignment: 4
            }
        );
        assert_eq!(
            decode_arm(&[0, 0], 0x0800_0000).unwrap_err(),
            DecodeError::Truncated {
                needed: 4,
                available: 2
            }
        );
        assert_eq!(
            decode_thumb(&[0], 0x0800_0001).unwrap_err(),
            DecodeError::Unaligned {
                address: 0x0800_0001,
                alignment: 2
            }
        );
        assert_eq!(
            decode_thumb(&[], 0x0800_0000).unwrap_err(),
            DecodeError::Truncated {
                needed: 2,
                available: 0
            }
        );
        assert_eq!(
            decode_thumb(&[0x00, 0xF0], 0x0800_0000).unwrap_err(),
            DecodeError::Truncated {
                needed: 4,
                available: 2
            }
        );
    }

    #[test]
    fn decodes_swap() {
        assert_eq!(arm_text(0xE102_0091, 0), "swp r0, r1, [r2]");
        assert_eq!(arm_text(0xE142_0091, 0), "swpb r0, r1, [r2]");
    }

    #[test]
    fn decodes_coprocessor_instructions() {
        assert_eq!(arm_text(0xEE00_0100, 0), "cdp p1, 0, c0, c0, c0");
        assert_eq!(arm_text(0xEE01_0F10, 0), "mcr p15, 0, r0, c1, c0");
        assert_eq!(arm_text(0xEE11_0F10, 0), "mrc p15, 0, r0, c1, c0");
        assert_eq!(arm_text(0xED90_0101, 0), "ldc p1, c0, [r0, #4]");

        let decoded = decode_arm(&0xEE01_0F10u32.to_le_bytes(), 0).expect("decodes");
        assert!(matches!(
            decoded.instruction.op,
            Op::Coprocessor(CoprocessorOp::Register {
                load: false,
                coprocessor: 15,
                opcode: 0,
                crn: 1,
                crm: 0,
                ..
            })
        ));
    }

    #[test]
    fn rejects_encodings_that_armv4t_does_not_have() {
        // `blx` (register), `clz` and `bkpt` all arrived with ARMv5T.
        for opcode in [0xE12F_FF30u32, 0xE16F_0F10, 0xE120_0070] {
            let decoded = decode_arm(&opcode.to_le_bytes(), 0).expect("decodes");
            assert!(
                decoded.instruction.is_undefined(),
                "{opcode:#010X} must be undefined"
            );
            assert_eq!(decoded.instruction.undefined_raw(), Some(opcode));
        }

        // `ldrd`/`strd` are ARMv5TE and share their space with `ldrsb`/`ldrsh`.
        for opcode in [0xE1C0_00D0u32, 0xE1C0_00F0] {
            let decoded = decode_arm(&opcode.to_le_bytes(), 0).expect("decodes");
            assert!(
                decoded.instruction.is_undefined(),
                "{opcode:#010X} must be undefined"
            );
        }

        // A comparison without `S` is the reserved ARMv3 `mrs`/`msr` space.
        let tst_without_flags = decode_arm(&0xE100_0001u32.to_le_bytes(), 0).expect("decodes");
        assert!(tst_without_flags.instruction.is_undefined());

        // `msr` with an empty write mask writes nothing.
        let empty_mask = decode_arm(&0xE120_F000u32.to_le_bytes(), 0).expect("decodes");
        assert!(empty_mask.instruction.is_undefined());
        assert_eq!(empty_mask.instruction.to_string(), "(undefined 0xe120f000)");
    }

    #[test]
    fn decodes_thumb_extensions() {
        assert_eq!(thumb_text(0xB208, 0), "sxth r0, r1");
        assert_eq!(thumb_text(0xB248, 0), "sxtb r0, r1");
        assert_eq!(thumb_text(0xB288, 0), "uxth r0, r1");
        assert_eq!(thumb_text(0xB2C8, 0), "uxtb r0, r1");
    }

    #[test]
    fn rejects_encodings_thumb_armv4t_does_not_have() {
        // `rev` and `bkpt` are ARMv5T.
        for halfword in [0xBA00u16, 0xBE00] {
            let decoded = decode_thumb(&halfword.to_le_bytes(), 0).expect("decodes");
            assert!(
                decoded.instruction.is_undefined(),
                "{halfword:#06X} must be undefined"
            );
        }

        // `blx` register form (bit 7 of the hi-register group).
        let blx_register = decode_thumb(&0x4780u16.to_le_bytes(), 0).expect("decodes");
        assert!(blx_register.instruction.is_undefined());

        // `blx` immediate: a `bl` prefix followed by the ARMv5T suffix.
        let blx_immediate = decode_thumb(&[0x00, 0xF0, 0x00, 0xE8], 0).expect("decodes");
        assert_eq!(blx_immediate.size, 4);
        assert!(blx_immediate.instruction.is_undefined());
    }

    #[test]
    fn dispatches_on_mode() {
        let arm = decode(super::Mode::Arm, &0xE3A0_0000u32.to_le_bytes(), 0).expect("decodes");
        assert_eq!(arm.size, 4);
        let thumb = decode(super::Mode::Thumb, &0x2000u16.to_le_bytes(), 0).expect("decodes");
        assert_eq!(thumb.size, 2);
        assert_eq!(thumb.instruction.to_string(), "movs r0, #0");
        assert_eq!(super::Mode::Thumb.to_string(), "thumb");
        assert_eq!(super::Mode::Arm.instruction_size(), 4);
        assert_eq!(super::Mode::Thumb.instruction_size(), 2);
        assert_eq!(BlockMode::DecrementBefore.suffix(), "db");
    }
}
