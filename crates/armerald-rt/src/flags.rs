//! Barrel shifter and ALU flag arithmetic shared by every recompiled instruction.
//!
//! The functions here are pure: generated code passes register values and the current carry
//! in, and gets the result plus the carry out. Keeping them out of the emitter means the
//! tricky corner cases (shift by zero, `lsr #32`, `rrx`, carry vs overflow) exist once and
//! are tested once.

/// Negative flag (`CPSR` bit 31).
pub const N: u32 = 1 << 31;
/// Zero flag (`CPSR` bit 30).
pub const Z: u32 = 1 << 30;
/// Carry flag (`CPSR` bit 29).
pub const C: u32 = 1 << 29;
/// Overflow flag (`CPSR` bit 28).
pub const V: u32 = 1 << 28;

/// Shift type as encoded by [`armerald_arm::ShiftKind`], plus `rrx`.
pub mod shift_kind {
    /// Logical shift left.
    pub const LSL: u8 = 0;
    /// Logical shift right.
    pub const LSR: u8 = 1;
    /// Arithmetic shift right.
    pub const ASR: u8 = 2;
    /// Rotate right.
    pub const ROR: u8 = 3;
    /// Rotate right by one through the carry flag.
    pub const RRX: u8 = 4;
}

pub use shift_kind::{ASR, LSL, LSR, ROR, RRX};

fn bit(value: u32, index: u32) -> bool {
    (value >> index) & 1 != 0
}

/// Applies a shift to a register value.
///
/// `amount` is the raw amount: the five-bit immediate field, or the low byte of a register
/// when `register_shift` is set. Immediate `lsr`/`asr` by zero is already canonicalised to
/// `32` by the decoder. Returns the shifted value and `Some(carry_out)` when the shift
/// updates the carry flag, `None` when it leaves it untouched (a shift by zero).
#[must_use]
pub fn shift(
    kind: u8,
    value: u32,
    amount: u32,
    register_shift: bool,
    carry_in: bool,
) -> (u32, Option<bool>) {
    let amount = if register_shift {
        amount & 0xFF
    } else {
        amount
    };
    match kind {
        shift_kind::RRX => (
            (value >> 1) | (u32::from(carry_in) << 31),
            Some(value & 1 != 0),
        ),
        shift_kind::LSL => {
            if amount == 0 {
                (value, None)
            } else if amount < 32 {
                (value << amount, Some(bit(value, 31 - amount)))
            } else if amount == 32 {
                (0, Some(bit(value, 0)))
            } else {
                (0, Some(false))
            }
        }
        shift_kind::LSR => {
            if register_shift && amount == 0 {
                (value, None)
            } else if amount < 32 {
                (value >> amount, Some(bit(value, amount - 1)))
            } else {
                (0, Some(bit(value, 31)))
            }
        }
        shift_kind::ASR => {
            if register_shift && amount == 0 {
                (value, None)
            } else if amount < 32 {
                (
                    ((value as i32) >> amount) as u32,
                    Some(bit(value, amount - 1)),
                )
            } else {
                (((value as i32) >> 31) as u32, Some(bit(value, 31)))
            }
        }
        shift_kind::ROR => {
            if register_shift && amount == 0 {
                (value, None)
            } else {
                let amount = amount % 32;
                if amount == 0 {
                    (value, Some(bit(value, 31)))
                } else {
                    let result = value.rotate_right(amount);
                    (result, Some(bit(result, 31)))
                }
            }
        }
        _ => (value, None),
    }
}

/// Adds two values plus a carry in, returning the result, carry out and overflow.
#[must_use]
pub fn add_with_carry(a: u32, b: u32, carry_in: bool) -> (u32, bool, bool) {
    let sum = u64::from(a) + u64::from(b) + u64::from(carry_in);
    let result = sum as u32;
    let carry = sum > u64::from(u32::MAX);
    let overflow = ((a ^ result) & (b ^ result) & N) != 0;
    (result, carry, overflow)
}

/// Subtracts `b` from `a` with a borrow, returning the result, carry out and overflow.
///
/// ARM expresses subtraction as `a + NOT(b) + carry`, with carry set meaning "no borrow".
#[must_use]
pub fn sub_with_carry(a: u32, b: u32, carry_in: bool) -> (u32, bool, bool) {
    let sum = u64::from(a) + u64::from(!b) + u64::from(carry_in);
    let result = sum as u32;
    let carry = sum > u64::from(u32::MAX);
    let overflow = ((a ^ b) & (a ^ result) & N) != 0;
    (result, carry, overflow)
}

/// Evaluates an ARM condition code (`0` = `eq` … `14` = `al`) against a `CPSR`.
#[must_use]
pub const fn condition_holds(code: u8, cpsr: u32) -> bool {
    let n = cpsr & N != 0;
    let z = cpsr & Z != 0;
    let c = cpsr & C != 0;
    let v = cpsr & V != 0;
    match code & 0xF {
        0 => z,
        1 => !z,
        2 => c,
        3 => !c,
        4 => n,
        5 => !n,
        6 => v,
        7 => !v,
        8 => c && !z,
        9 => !c || z,
        10 => n == v,
        11 => n != v,
        12 => !z && n == v,
        13 => z || n != v,
        14 => true,
        // `nv` is architecturally undefined on ARMv4T; the decoder never emits it.
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::{
        ASR, C, LSL, LSR, N, ROR, RRX, V, Z, add_with_carry, condition_holds, shift, sub_with_carry,
    };

    #[test]
    fn shifts_handle_the_special_amounts() {
        // Immediate shifts by zero leave the carry alone; lsl #0 is the plain no-op.
        assert_eq!(shift(LSL, 0x1234, 0, false, true), (0x1234, None));
        // `lsr #32` and `asr #32` are full-width shifts.
        assert_eq!(shift(LSR, 0x8000_0000, 32, false, false), (0, Some(true)));
        assert_eq!(
            shift(ASR, 0x8000_0000, 32, false, false),
            (0xFFFF_FFFF, Some(true))
        );
        // A register shift by zero is a no-op even for lsr/asr.
        assert_eq!(shift(LSR, 0x1234, 0, true, true), (0x1234, None));
        assert_eq!(shift(ASR, 0x1234, 0, true, true), (0x1234, None));
        // `ror #0` is rrx, but the decoder canonicalises it to the dedicated kind.
        assert_eq!(shift(ROR, 0x1234, 0, false, true), (0x1234, Some(false)));
        assert_eq!(
            shift(RRX, 0x1234_5678, 0, false, true),
            (0x891A_2B3C, Some(false))
        );
        assert_eq!(
            shift(RRX, 0x1234_5679, 0, false, false),
            (0x091A_2B3C, Some(true))
        );
    }

    #[test]
    fn register_shifts_use_the_low_byte() {
        // lsl by 33 is `value << (33 & 0xFF)`, which clears everything.
        assert_eq!(shift(LSL, 0xFFFF_FFFF, 33, true, false), (0, Some(false)));
        // lsl by 32 moves bit 0 into the carry.
        assert_eq!(shift(LSL, 3, 32, true, false), (0, Some(true)));
        assert_eq!(shift(ROR, 1, 33, true, false).0, 0x8000_0000);
    }

    #[test]
    fn addition_sets_carry_and_overflow() {
        assert_eq!(add_with_carry(1, 2, false), (3, false, false));
        assert_eq!(add_with_carry(0xFFFF_FFFF, 1, false), (0, true, false));
        assert_eq!(
            add_with_carry(0x7FFF_FFFF, 1, false),
            (0x8000_0000, false, true)
        );
        assert_eq!(add_with_carry(0, 0, true), (1, false, false));
    }

    #[test]
    fn subtraction_uses_carry_as_no_borrow() {
        assert_eq!(sub_with_carry(5, 3, true), (2, true, false));
        assert_eq!(sub_with_carry(3, 5, true), (0xFFFF_FFFE, false, false));
        assert_eq!(
            sub_with_carry(0x8000_0000, 1, true),
            (0x7FFF_FFFF, true, true)
        );
        // `rsb` is `sub_with_carry(op2, rn, true)`.
        assert_eq!(sub_with_carry(0, 1, true), (0xFFFF_FFFF, false, false));
    }

    #[test]
    fn every_condition_code_is_evaluated() {
        let none = 0;
        let all = N | Z | C | V;
        assert!(condition_holds(0, Z));
        assert!(!condition_holds(0, none));
        assert!(condition_holds(1, none));
        assert!(condition_holds(2, C));
        assert!(condition_holds(4, N));
        assert!(condition_holds(6, V));
        assert!(condition_holds(8, C) && !condition_holds(8, C | Z));
        assert!(condition_holds(9, none));
        assert!(condition_holds(10, none) && condition_holds(10, all));
        assert!(condition_holds(12, C) && !condition_holds(12, C | Z));
        assert!(condition_holds(13, Z));
        assert!(condition_holds(14, none));
        assert!(!condition_holds(15, all), "nv never holds");
    }
}
