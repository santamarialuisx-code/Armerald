//! Text rendering of decoded instructions, in canonical lowercase assembly syntax.

use core::fmt::{self, Formatter};

use crate::instruction::{
    Addressing, BlockMode, BlockTransfer, CoprocessorOp, HalfwordKind, HalfwordOffset, Instruction,
    Multiply, MultiplyLong, Op, Operand2, PsrOperand, Shift, ShiftAmount, ShiftKind,
    SingleTransfer,
};
use crate::register::Reg;

/// An immediate operand: `#0` … `#9`, then `#0x10` and above.
struct Imm(u32);

impl fmt::Display for Imm {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        if self.0 < 10 {
            write!(f, "#{}", self.0)
        } else {
            write!(f, "#{:#x}", self.0)
        }
    }
}

/// An immediate operand that may be subtracted.
struct SignedImm {
    add: bool,
    value: u32,
}

impl fmt::Display for SignedImm {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        if self.add {
            write!(f, "{}", Imm(self.value))
        } else if self.value < 10 {
            write!(f, "#-{}", self.value)
        } else {
            write!(f, "#-{:#x}", self.value)
        }
    }
}

/// A shift operand, with the amount always in decimal (`lsl #2`), or `rrx`.
struct ShiftText(Shift);

impl fmt::Display for ShiftText {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        match self.0.amount {
            ShiftAmount::Immediate(_) if self.0.kind == ShiftKind::Rrx => f.write_str("rrx"),
            ShiftAmount::Immediate(amount) => write!(f, "{} #{amount}", self.0.kind.as_str()),
            ShiftAmount::Register(reg) => write!(f, "{} {reg}", self.0.kind.as_str()),
        }
    }
}

impl fmt::Display for Instruction {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        let cond = self.condition.suffix();

        match self.op {
            Op::DataProcessing(dp) => {
                let mnemonic = dp.op.mnemonic();
                if dp.op.is_comparison() {
                    write!(f, "{mnemonic}{cond} {}, ", dp.rn)?;
                } else if dp.op.uses_rn() {
                    let flag_suffix = if dp.set_flags { "s" } else { "" };
                    write!(f, "{mnemonic}{cond}{flag_suffix} {}, {}, ", dp.rd, dp.rn)?;
                } else {
                    let flag_suffix = if dp.set_flags { "s" } else { "" };
                    write!(f, "{mnemonic}{cond}{flag_suffix} {}, ", dp.rd)?;
                }
                write_operand2(f, dp.operand2)
            }
            Op::Branch { target, link } => {
                let long = if link { "bl" } else { "b" };
                write!(f, "{long}{cond} {target:#010x}")
            }
            Op::BranchExchange { rm } => write!(f, "bx{cond} {rm}"),
            Op::SingleTransfer(st) => write_single_transfer(f, cond, st),
            Op::HalfwordTransfer(ht) => {
                let mnemonic = match (ht.load, ht.kind) {
                    (true, HalfwordKind::UnsignedHalfword) => "ldrh",
                    (true, HalfwordKind::SignedByte) => "ldrsb",
                    (true, HalfwordKind::SignedHalfword) => "ldrsh",
                    (false, _) => "strh",
                };
                let operand = match ht.offset {
                    HalfwordOffset::Immediate(value) => Operand2::Immediate(u32::from(value)),
                    HalfwordOffset::Register(rm) => Operand2::Register { rm, shift: None },
                };
                write_indexed(
                    f,
                    cond,
                    Indexed {
                        mnemonic,
                        rd: ht.rd,
                        rn: ht.rn,
                        addressing: ht.addressing,
                        add: ht.add,
                        offset: operand,
                    },
                )
            }
            Op::BlockTransfer(bt) => write_block_transfer(f, cond, bt),
            Op::Multiply(m) => write_multiply(f, cond, m),
            Op::MultiplyLong(m) => write_multiply_long(f, cond, m),
            Op::Swap { byte, rd, rm, rn } => {
                let byte_suffix = if byte { "b" } else { "" };
                write!(f, "swp{cond}{byte_suffix} {rd}, {rm}, [{rn}]")
            }
            Op::Extend { kind, rd, rm } => write!(f, "{}{cond} {rd}, {rm}", kind.mnemonic()),
            Op::Coprocessor(operation) => write_coprocessor(f, cond, operation),
            Op::Mrs { rd, spsr } => write!(f, "mrs{cond} {rd}, {}", psr_name(spsr)),
            Op::Msr {
                spsr,
                field_mask,
                operand,
            } => {
                write!(
                    f,
                    "msr{cond} {}{}",
                    psr_name(spsr),
                    psr_field_suffix(field_mask)
                )?;
                match operand {
                    PsrOperand::Register(rm) => write!(f, ", {rm}"),
                    PsrOperand::Immediate(value) => write!(f, ", {}", Imm(value)),
                }
            }
            Op::SoftwareInterrupt { comment } => write!(f, "swi{cond} {comment:#x}"),
            Op::Undefined { raw } => write!(f, "(undefined {raw:#x})"),
        }
    }
}

/// Renders a coprocessor instruction.
///
/// The trailing `info` byte is only printed when it is non-zero, which is the form
/// assemblers accept.
fn write_coprocessor(f: &mut Formatter<'_>, cond: &str, operation: CoprocessorOp) -> fmt::Result {
    match operation {
        CoprocessorOp::Data {
            coprocessor,
            opcode,
            crn,
            crd,
            crm,
            info,
        } => {
            write!(
                f,
                "cdp{cond} p{coprocessor}, {opcode}, c{crd}, c{crn}, c{crm}"
            )?;
            if info != 0 {
                write!(f, ", {info}")?;
            }
            Ok(())
        }
        CoprocessorOp::Register {
            load,
            coprocessor,
            opcode,
            rd,
            crn,
            crm,
            info,
        } => {
            let mnemonic = if load { "mrc" } else { "mcr" };
            write!(
                f,
                "{mnemonic}{cond} p{coprocessor}, {opcode}, {rd}, c{crn}, c{crm}"
            )?;
            if info != 0 {
                write!(f, ", {info}")?;
            }
            Ok(())
        }
        CoprocessorOp::Memory {
            load,
            long,
            coprocessor,
            crd,
            rn,
            addressing,
            add,
            offset,
        } => {
            let mnemonic = if load { "ldc" } else { "stc" };
            let long_suffix = if long { "l" } else { "" };

            match addressing {
                Addressing::Offset | Addressing::PreIndexed => {
                    write!(
                        f,
                        "{mnemonic}{long_suffix}{cond} p{coprocessor}, c{crd}, [{rn}"
                    )?;
                    if offset != 0 {
                        write!(f, ", {}", SignedImm { add, value: offset })?;
                    }
                    f.write_str("]")?;
                    if addressing == Addressing::PreIndexed {
                        f.write_str("!")?;
                    }
                }
                Addressing::PostIndexed => {
                    write!(
                        f,
                        "{mnemonic}{long_suffix}{cond} p{coprocessor}, c{crd}, [{rn}], "
                    )?;
                    write!(f, "{}", SignedImm { add, value: offset })?;
                }
            }
            Ok(())
        }
    }
}

fn psr_name(spsr: bool) -> &'static str {
    if spsr { "spsr" } else { "cpsr" }
}

/// Renders the `_cxs f` field suffix of an `msr`, e.g. `_fc` for mask `0b1001`.
fn psr_field_suffix(mask: u8) -> String {
    let mut fields = String::new();
    for (bit, letter) in [(3u8, 'f'), (2, 's'), (1, 'x'), (0, 'c')] {
        if mask & (1 << bit) != 0 {
            fields.push(letter);
        }
    }
    if fields.is_empty() {
        String::new()
    } else {
        format!("_{fields}")
    }
}

fn write_operand2(f: &mut Formatter<'_>, operand: Operand2) -> fmt::Result {
    match operand {
        Operand2::Immediate(value) => write!(f, "{}", Imm(value)),
        Operand2::Register { rm, shift } => {
            write!(f, "{rm}")?;
            if let Some(shift) = shift {
                write!(f, ", {}", ShiftText(shift))?;
            }
            Ok(())
        }
    }
}

fn write_signed_operand2(f: &mut Formatter<'_>, add: bool, operand: Operand2) -> fmt::Result {
    match operand {
        Operand2::Immediate(value) => write!(f, "{}", SignedImm { add, value }),
        Operand2::Register { .. } => {
            if !add {
                f.write_str("-")?;
            }
            write_operand2(f, operand)
        }
    }
}

/// Writes `, <offset>` for an indexed address, dropping `, #0` unless `always`.
fn write_offset(f: &mut Formatter<'_>, add: bool, operand: Operand2, always: bool) -> fmt::Result {
    if !always && matches!(operand, Operand2::Immediate(0)) {
        return Ok(());
    }
    f.write_str(", ")?;
    write_signed_operand2(f, add, operand)
}

fn write_single_transfer(f: &mut Formatter<'_>, cond: &str, st: SingleTransfer) -> fmt::Result {
    let mnemonic = match (st.load, st.byte) {
        (true, false) => "ldr",
        (true, true) => "ldrb",
        (false, false) => "str",
        (false, true) => "strb",
    };
    write_indexed(
        f,
        cond,
        Indexed {
            mnemonic,
            rd: st.rd,
            rn: st.rn,
            addressing: st.addressing,
            add: st.add,
            offset: st.offset,
        },
    )
}

/// The pieces every indexed memory access shares.
struct Indexed {
    mnemonic: &'static str,
    rd: Reg,
    rn: Reg,
    addressing: Addressing,
    add: bool,
    offset: Operand2,
}

fn write_indexed(f: &mut Formatter<'_>, cond: &str, access: Indexed) -> fmt::Result {
    let Indexed {
        mnemonic,
        rd,
        rn,
        addressing,
        add,
        offset,
    } = access;

    match addressing {
        Addressing::Offset => {
            write!(f, "{mnemonic}{cond} {rd}, [{rn}")?;
            write_offset(f, add, offset, false)?;
            f.write_str("]")
        }
        Addressing::PreIndexed => {
            write!(f, "{mnemonic}{cond} {rd}, [{rn}")?;
            write_offset(f, add, offset, false)?;
            f.write_str("]!")
        }
        Addressing::PostIndexed => {
            write!(f, "{mnemonic}{cond} {rd}, [{rn}], ")?;
            write_signed_operand2(f, add, offset)
        }
    }
}

fn write_block_transfer(f: &mut Formatter<'_>, cond: &str, bt: BlockTransfer) -> fmt::Result {
    let push =
        !bt.load && bt.mode == BlockMode::DecrementBefore && bt.base == Reg::SP && bt.write_back;
    let pop =
        bt.load && bt.mode == BlockMode::IncrementAfter && bt.base == Reg::SP && bt.write_back;

    if push || pop {
        write!(f, "{}{cond} ", if pop { "pop" } else { "push" })?;
    } else {
        let mnemonic = if bt.load { "ldm" } else { "stm" };
        let bang = if bt.write_back { "!" } else { "" };
        write!(
            f,
            "{mnemonic}{cond}{} {}{bang}, ",
            bt.mode.suffix(),
            bt.base
        )?;
    }

    write_registers(f, bt.registers)?;
    if bt.psr_or_user {
        f.write_str("^")?;
    }
    Ok(())
}

fn write_registers(f: &mut Formatter<'_>, registers: u16) -> fmt::Result {
    f.write_str("{")?;
    let mut first = true;
    for index in 0..16u32 {
        if registers & (1 << index) == 0 {
            continue;
        }
        if !first {
            f.write_str(", ")?;
        }
        write!(f, "{}", Reg::from_bits(index))?;
        first = false;
    }
    f.write_str("}")
}

fn write_multiply(f: &mut Formatter<'_>, cond: &str, m: Multiply) -> fmt::Result {
    let mnemonic = if m.accumulate.is_some() { "mla" } else { "mul" };
    let flag_suffix = if m.set_flags { "s" } else { "" };
    write!(
        f,
        "{mnemonic}{cond}{flag_suffix} {}, {}, {}",
        m.rd, m.rm, m.rs
    )?;
    if let Some(accumulator) = m.accumulate {
        write!(f, ", {accumulator}")?;
    }
    Ok(())
}

fn write_multiply_long(f: &mut Formatter<'_>, cond: &str, m: MultiplyLong) -> fmt::Result {
    let mnemonic = match (m.signed, m.accumulate) {
        (false, false) => "umull",
        (false, true) => "umlal",
        (true, false) => "smull",
        (true, true) => "smlal",
    };
    let flag_suffix = if m.set_flags { "s" } else { "" };
    write!(
        f,
        "{mnemonic}{cond}{flag_suffix} {}, {}, {}, {}",
        m.rd_lo, m.rd_hi, m.rm, m.rs
    )
}

#[cfg(test)]
mod tests {
    use crate::decode::{decode_arm, decode_thumb};
    use crate::instruction::{Instruction, Op};

    fn arm(opcode: u32) -> Instruction {
        decode_arm(&opcode.to_le_bytes(), 0)
            .expect("decodes")
            .instruction
    }

    fn thumb(halfword: u16) -> Instruction {
        decode_thumb(&halfword.to_le_bytes(), 0)
            .expect("decodes")
            .instruction
    }

    #[test]
    fn immediates_switch_from_decimal_to_hex() {
        assert_eq!(arm(0xE3A0_0000).to_string(), "mov r0, #0");
        assert_eq!(arm(0xE3A0_0009).to_string(), "mov r0, #9");
        assert_eq!(arm(0xE3A0_000A).to_string(), "mov r0, #0xa");
        assert_eq!(arm(0xE3A0_0012).to_string(), "mov r0, #0x12");
    }

    #[test]
    fn condition_suffixes_appear_after_the_mnemonic() {
        assert_eq!(arm(0x03A0_0001).to_string(), "moveq r0, #1");
        assert_eq!(arm(0x1B00_0000).to_string(), "blne 0x00000008");
        assert_eq!(arm(0x0A00_0000).to_string(), "beq 0x00000008");
    }

    #[test]
    fn flag_suffix_only_applies_to_operations_that_write_rd() {
        assert_eq!(arm(0xE3B0_0001).to_string(), "movs r0, #1");
        assert_eq!(arm(0xE290_0001).to_string(), "adds r0, r0, #1");
        assert_eq!(arm(0xE350_0001).to_string(), "cmp r0, #1");
        assert_eq!(arm(0xE310_0001).to_string(), "tst r0, #1");
    }

    #[test]
    fn register_lists_and_stack_shorthands_render_as_expected() {
        assert_eq!(arm(0xE92D_4000).to_string(), "push {lr}");
        assert_eq!(
            arm(0xE92D_4FF0).to_string(),
            "push {r4, r5, r6, r7, r8, r9, r10, r11, lr}"
        );
        assert_eq!(arm(0xE8BD_8010).to_string(), "pop {r4, pc}");
        assert_eq!(arm(0xE880_0003).to_string(), "stmia r0, {r0, r1}");
        assert_eq!(arm(0xE8C0_0003).to_string(), "stmia r0, {r0, r1}^");
    }

    #[test]
    fn post_indexed_accesses_keep_their_explicit_offset() {
        assert_eq!(arm(0xE490_0004).to_string(), "ldr r0, [r0], #4");
        assert_eq!(arm(0xE490_0000).to_string(), "ldr r0, [r0], #0");
        assert_eq!(arm(0xE590_1004).to_string(), "ldr r1, [r0, #4]");
        assert_eq!(arm(0xE5B0_1004).to_string(), "ldr r1, [r0, #4]!");
        assert_eq!(arm(0xE7D0_0001).to_string(), "ldrb r0, [r0, r1]");
    }

    #[test]
    fn thumb_specific_forms_render_correctly() {
        assert_eq!(thumb(0x2000).to_string(), "movs r0, #0");
        assert_eq!(thumb(0x0088).to_string(), "movs r0, r1, lsl #2");
        assert_eq!(thumb(0x1C88).to_string(), "adds r0, r1, #2");
        assert_eq!(thumb(0x1E88).to_string(), "subs r0, r1, #2");
        assert_eq!(thumb(0x4804).to_string(), "ldr r0, [pc, #0x10]");
        assert_eq!(thumb(0x9801).to_string(), "ldr r0, [sp, #4]");
        assert_eq!(thumb(0xA801).to_string(), "add r0, sp, #4");
        assert_eq!(thumb(0x4778).to_string(), "bx pc");
        assert_eq!(thumb(0xDF00).to_string(), "swi 0x0");
    }

    #[test]
    fn undefined_encodings_are_marked_in_text() {
        // `bkpt` is ARMv5T: not an ARM7TDMI instruction.
        let decoded = arm(0xE120_0070);
        assert!(matches!(decoded.op, Op::Undefined { raw } if raw == 0xE120_0070));
        assert_eq!(decoded.to_string(), "(undefined 0xe1200070)");
    }

    #[test]
    fn swap_extend_and_coprocessor_forms_render_correctly() {
        assert_eq!(arm(0xE102_0091).to_string(), "swp r0, r1, [r2]");
        assert_eq!(arm(0xEE00_0100).to_string(), "cdp p1, 0, c0, c0, c0");
        assert_eq!(arm(0xEE01_0F10).to_string(), "mcr p15, 0, r0, c1, c0");
        assert_eq!(arm(0xEE11_0F10).to_string(), "mrc p15, 0, r0, c1, c0");
        assert_eq!(thumb(0xB208).to_string(), "sxth r0, r1");
        assert_eq!(thumb(0xB248).to_string(), "sxtb r0, r1");
        assert_eq!(thumb(0xB288).to_string(), "uxth r0, r1");
        assert_eq!(thumb(0xB2C8).to_string(), "uxtb r0, r1");
    }
}
