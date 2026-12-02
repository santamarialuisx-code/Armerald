//! Interpreter fallback for code the static graph cannot see.
//!
//! Two kinds of code reach it: routines the game decompresses onto its own stack and calls
//! through a register (the Flash save library does this), and destinations of computed
//! branches the analyzer could not turn into a static edge. The interpreter is deliberately
//! a **fallback**, not an engine: it runs one instruction at a time with the same decoder
//! and the same flag helpers as recompiled code, counts its calls and instructions, and
//! returns to the generated dispatcher on a return, a `Halt`-class call or a fault.
//!
//! It keeps its own call stack so `bl`/`bx lr` pairs inside interpreted code work. When the
//! outermost interpreted routine returns, the outcome is [`InterpretOutcome::Jump`] with the
//! return address; the generated dispatcher recognises it and resumes the compiled caller.

use armerald_arm::{
    Addressing, AluOp, BlockMode, BlockTransfer, DataProcessing, ExtensionKind, HalfwordKind,
    HalfwordOffset, HalfwordTransfer, Instruction, Mode, Multiply, MultiplyLong, Op, Operand2,
    PsrOperand, Reg, ShiftAmount, ShiftKind, SingleTransfer, decode,
};
use armerald_hw::Region;

use crate::cpu::Cpu;
use crate::stop::Stop;

// The interpreter has no per-call instruction limit: a fallback call can be the game's main
// loop, which legitimately never returns. Callers that need a bound set an instruction budget
// on `Cpu` or stop from the frame observer.
/// Upper bound on the interpreter's internal call depth.
const INTERPRET_DEPTH: usize = 1024;

/// Where an interpreted run ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InterpretOutcome {
    /// The interpreted code returned; the caller of the fallback should return too.
    Return,
    /// Control left the interpreted code; the generated dispatcher resolves `address`.
    Jump {
        /// Destination as the interpreted instruction produced it (bit 0 may be set).
        address: u32,
        /// Instruction set to resume in when the destination has to be interpreted again.
        thumb: bool,
    },
}

/// A control transfer produced by one interpreted instruction.
#[derive(Debug, Clone, Copy)]
enum Control {
    /// Advance to the next instruction.
    Continue,
    /// Write the program counter.
    Jump {
        /// Destination, with bit 0 selecting Thumb for `bx`.
        target: u32,
        /// Whether the instruction exchanges the instruction set (`bx`).
        exchange: bool,
    },
}

impl Cpu {
    /// Interprets code starting at `target` until it returns, halts or faults.
    ///
    /// `thumb_hint` is the instruction set of the site that produced `target`; it matters
    /// for transfers that do not switch state (`mov pc, rN`, `ldr pc`, `pop {pc}`) and whose
    /// target is even, which is the norm for Thumb code inside the cartridge.
    ///
    /// # Errors
    ///
    /// Returns a stop when the code executes a `Halt`-class BIOS call, hits an undefined
    /// encoding, or asks for the coprocessor.
    pub fn interpret(&mut self, target: u32, thumb_hint: bool) -> Result<InterpretOutcome, Stop> {
        if !is_code_address(target & !1) {
            return Err(self.fault(target, "interpreter entered unmapped memory"));
        }
        if (target & !1) < 0x0000_4000 {
            return Err(self.fault(target, "interpreter entered the BIOS area"));
        }
        self.stats.interpreter_calls += 1;
        self.last_interpreted.clear();
        self.interpret_entries.push_back(target);
        if self.interpret_entries.len() > 256 {
            self.interpret_entries.pop_front();
        }
        let mut mode = if target & 1 != 0 || thumb_hint {
            Mode::Thumb
        } else {
            Mode::Arm
        };
        self.set_thumb(mode == Mode::Thumb);
        let mut pc = target & !1;
        let mut calls: Vec<u32> = Vec::new();
        let mut irq_check = 0u32;
        loop {
            if !is_code_address(pc) {
                return Err(self.fault(pc, "interpreter pc left the mapped image"));
            }
            if let Some(stop) = self.breakpoint_hit(pc) {
                return Err(stop);
            }
            irq_check += 1;
            if irq_check >= 4096 {
                irq_check = 0;
                self.pc = pc;
                self.service_interrupts()?;
                mode = if self.is_thumb() {
                    Mode::Thumb
                } else {
                    Mode::Arm
                };
            }
            self.pc = pc;
            self.stats.interpreted += 1;
            self.advance_interpreted()?;
            if self.last_interpreted.len() == 64 {
                self.last_interpreted.pop_front();
            }
            self.last_interpreted.push_back(pc);
            let mut bytes = [0u8; 4];
            for (index, byte) in bytes.iter_mut().enumerate() {
                *byte = self.read8(pc.wrapping_add(index as u32));
            }
            let decoded = match decode(mode, &bytes, pc) {
                Ok(decoded) => decoded,
                Err(_) => return Err(self.fault(pc, "interpreter cannot decode instruction")),
            };
            let instruction = decoded.instruction;
            let size = u32::from(decoded.size);
            let next = pc.wrapping_add(size);

            if !instruction.condition.is_always() && !self.cond(instruction.condition.code()) {
                pc = next;
                continue;
            }

            match self.execute(pc, mode, &instruction, decoded.size) {
                Ok(Control::Continue) => pc = next,
                Ok(Control::Jump { target, exchange }) => {
                    let address = target & !1;
                    if target == crate::cpu::IRQ_RETURN_SENTINEL {
                        return Ok(InterpretOutcome::Jump {
                            address: target,
                            thumb: mode == Mode::Thumb,
                        });
                    }
                    if !is_code_address(address) {
                        return Err(self.fault(pc, "interpreted branch left the mapped image"));
                    }
                    if address < 0x0000_4000 {
                        return Err(self.fault(pc, "interpreted jump into unsupported BIOS code"));
                    }
                    if matches!(instruction.op, Op::Branch { link: true, .. }) {
                        if calls.len() >= INTERPRET_DEPTH {
                            return Err(self.fault(pc, "interpreter call depth exceeded"));
                        }
                        calls.push(next);
                        pc = address;
                        continue;
                    }
                    // Loads and `bx` interwork through bit 0 of the destination; plain
                    // branches and `mov pc, rN` do not. The sound engine mixes ARM and Thumb
                    // and returns through `pop {pc}` with bit 0 set, so keeping the old mode
                    // there executes the Thumb caller as ARM and lands in literal pools.
                    let interworks = exchange || pc_load_interworks(&instruction);
                    let next_mode = if interworks {
                        if target & 1 != 0 {
                            Mode::Thumb
                        } else {
                            Mode::Arm
                        }
                    } else {
                        mode
                    };
                    self.set_thumb(next_mode == Mode::Thumb);
                    // Any jump that lands on the recorded return address is the interpreted
                    // routine returning, even when the address came through `pop {r0}; bx r0`
                    // or `ldr pc` instead of `bx lr`. Compiled Thumb epilogues use all three,
                    // and only popping on the `bx lr` form leaks one call frame per call.
                    let aligned = target & !1;
                    if let Some(&top) = calls.last() {
                        if (top & !1) == aligned {
                            calls.pop();
                            mode = next_mode;
                            pc = top & !1;
                            continue;
                        }
                    }
                    if is_return_instruction(&instruction) {
                        // A return that does not target the interpreter's recorded site (a
                        // tail call, a jump table or a return into native code).
                        if !is_code_address(aligned) {
                            return Err(self.fault(pc, "interpreted return left the mapped image"));
                        }
                        if self.resumes_natively(aligned) {
                            return Ok(InterpretOutcome::Jump {
                                address: target,
                                thumb: next_mode == Mode::Thumb,
                            });
                        }
                        // A return inside the interpreted handler chain, such as the IWRAM
                        // interrupt dispatcher's `bx` to a handler and the handler's
                        // `bx lr` back: stay in this interpreter context instead of
                        // unwinding to the generated dispatcher, which would restart the
                        // handler with a fresh interpreter state and recurse.
                        mode = next_mode;
                        pc = aligned;
                        continue;
                    }
                    mode = next_mode;
                    pc = address;
                }
                Err(stop) => return Err(stop),
            }
        }
    }

    /// Executes one decoded instruction.
    fn execute(
        &mut self,
        pc: u32,
        mode: Mode,
        instruction: &Instruction,
        size: u8,
    ) -> Result<Control, Stop> {
        let next = pc.wrapping_add(u32::from(size));
        match instruction.op {
            Op::Branch { target, link } => {
                if link {
                    // Thumb `bl` marks the return address as Thumb in bit 0 of LR.
                    self.regs[14] = next | u32::from(mode == Mode::Thumb);
                }
                Ok(Control::Jump {
                    target,
                    exchange: false,
                })
            }
            Op::BranchExchange { rm } => Ok(Control::Jump {
                target: self.regs[rm.index()],
                exchange: true,
            }),
            Op::DataProcessing(data) => self.execute_data_processing(pc, mode, &data),
            Op::SingleTransfer(transfer) => self.execute_single_transfer(pc, mode, &transfer),
            Op::HalfwordTransfer(transfer) => self.execute_halfword_transfer(pc, mode, &transfer),
            Op::BlockTransfer(transfer) => self.execute_block_transfer(pc, mode, &transfer),
            Op::Multiply(multiply) => {
                self.execute_multiply(pc, mode, &multiply);
                Ok(Control::Continue)
            }
            Op::MultiplyLong(multiply) => {
                self.execute_multiply_long(pc, mode, &multiply);
                Ok(Control::Continue)
            }
            Op::Swap { byte, rd, rm, rn } => {
                self.execute_swap(pc, mode, byte, rd, rm, rn);
                Ok(Control::Continue)
            }
            Op::Extend { kind, rd, rm } => {
                let value = self.register(rm, pc, mode);
                let extended = match kind {
                    ExtensionKind::ZeroByte => value & 0xFF,
                    ExtensionKind::ZeroHalfword => value & 0xFFFF,
                    ExtensionKind::SignByte => ((value as u8 as i8) as i32) as u32,
                    ExtensionKind::SignHalfword => ((value as u16 as i16) as i32) as u32,
                };
                self.regs[rd.index()] = extended;
                Ok(Control::Continue)
            }
            Op::Mrs { rd, spsr } => {
                self.regs[rd.index()] = if spsr {
                    self.read_spsr()
                } else {
                    self.read_cpsr()
                };
                Ok(Control::Continue)
            }
            Op::Msr {
                spsr,
                field_mask,
                operand,
            } => {
                let value = match operand {
                    PsrOperand::Register(register) => self.register(register, pc, mode),
                    PsrOperand::Immediate(value) => value,
                };
                if spsr {
                    self.write_spsr(field_mask, value);
                } else {
                    self.write_cpsr(field_mask, value);
                }
                Ok(Control::Continue)
            }
            Op::SoftwareInterrupt { comment } => {
                self.swi(comment, pc)?;
                Ok(Control::Continue)
            }
            Op::Coprocessor(_) => {
                Err(self.fault(pc, "interpreter reached a coprocessor instruction"))
            }
            Op::Undefined { .. } => {
                Err(self.fault(pc, "interpreter reached an undefined encoding"))
            }
            _ => Err(self.fault(pc, "interpreter reached an unhandled instruction")),
        }
    }

    /// Reads a register, folding `pc` to its pipeline value.
    fn register(&self, register: Reg, pc: u32, mode: Mode) -> u32 {
        if register == Reg::PC {
            pipeline_pc(pc, mode)
        } else {
            self.regs[register.index()]
        }
    }

    fn operand2(&self, operand: &Operand2, pc: u32, mode: Mode) -> (u32, Option<bool>) {
        match operand {
            Operand2::Immediate(value) => (*value, Some(value >> 31 != 0)),
            Operand2::Register { rm, shift: None } => (self.register(*rm, pc, mode), None),
            Operand2::Register {
                rm,
                shift: Some(shift),
            } => {
                let value = self.register(*rm, pc, mode);
                let (amount, register_shift) = match shift.amount {
                    ShiftAmount::Immediate(amount) => (u32::from(amount), false),
                    ShiftAmount::Register(register) => (self.regs[register.index()], true),
                };
                crate::flags::shift(
                    shift_kind(shift.kind),
                    value,
                    amount,
                    register_shift,
                    self.c(),
                )
            }
        }
    }

    fn execute_data_processing(
        &mut self,
        pc: u32,
        mode: Mode,
        data: &DataProcessing,
    ) -> Result<Control, Stop> {
        let (op2, shifter_carry) = self.operand2(&data.operand2, pc, mode);
        let rn = self.register(data.rn, pc, mode);
        let value = match data.op {
            AluOp::Mov => op2,
            AluOp::Mvn => !op2,
            AluOp::And => rn & op2,
            AluOp::Eor => rn ^ op2,
            AluOp::Orr => rn | op2,
            AluOp::Bic => rn & !op2,
            AluOp::Add => {
                if data.set_flags {
                    self.add_flags(rn, op2, false)
                } else {
                    rn.wrapping_add(op2)
                }
            }
            AluOp::Adc => {
                if data.set_flags {
                    self.add_flags(rn, op2, self.c())
                } else {
                    rn.wrapping_add(op2).wrapping_add(u32::from(self.c()))
                }
            }
            AluOp::Sub => {
                if data.set_flags {
                    self.sub_flags(rn, op2, true)
                } else {
                    rn.wrapping_sub(op2)
                }
            }
            AluOp::Sbc => {
                if data.set_flags {
                    self.sub_flags(rn, op2, self.c())
                } else {
                    rn.wrapping_add(!op2).wrapping_add(u32::from(self.c()))
                }
            }
            AluOp::Rsb => {
                if data.set_flags {
                    self.sub_flags(op2, rn, true)
                } else {
                    op2.wrapping_sub(rn)
                }
            }
            AluOp::Rsc => {
                if data.set_flags {
                    self.sub_flags(op2, rn, self.c())
                } else {
                    op2.wrapping_add(!rn).wrapping_add(u32::from(self.c()))
                }
            }
            AluOp::Tst => {
                self.set_logic_flags(rn & op2, shifter_carry);
                return Ok(Control::Continue);
            }
            AluOp::Teq => {
                self.set_logic_flags(rn ^ op2, shifter_carry);
                return Ok(Control::Continue);
            }
            AluOp::Cmp => {
                self.sub_flags(rn, op2, true);
                return Ok(Control::Continue);
            }
            AluOp::Cmn => {
                self.add_flags(rn, op2, false);
                return Ok(Control::Continue);
            }
        };

        if data.set_flags && is_logical(data.op) {
            self.set_logic_flags(value, shifter_carry);
        }
        if data.rd == Reg::PC {
            if data.set_flags {
                self.exception_return();
            }
            return Ok(Control::Jump {
                target: value,
                exchange: false,
            });
        }
        self.regs[data.rd.index()] = value;
        Ok(Control::Continue)
    }

    fn effective_address(
        &self,
        rn: Reg,
        offset: &Operand2,
        add: bool,
        addressing: Addressing,
        pc: u32,
        mode: Mode,
    ) -> (u32, Option<u32>) {
        let base = self.register(rn, pc, mode);
        let (offset, _) = self.operand2(offset, pc, mode);
        let changed = if add {
            base.wrapping_add(offset)
        } else {
            base.wrapping_sub(offset)
        };
        match addressing {
            Addressing::Offset => (changed, None),
            Addressing::PreIndexed => (changed, Some(changed)),
            Addressing::PostIndexed => (base, Some(changed)),
        }
    }

    fn execute_single_transfer(
        &mut self,
        pc: u32,
        mode: Mode,
        transfer: &SingleTransfer,
    ) -> Result<Control, Stop> {
        let (address, writeback) = self.effective_address(
            transfer.rn,
            &transfer.offset,
            transfer.add,
            transfer.addressing,
            pc,
            mode,
        );
        let mut pc_value = None;
        if transfer.load {
            let value = if transfer.byte {
                u32::from(self.read8(address))
            } else {
                self.read32(address)
            };
            if transfer.rd == Reg::PC {
                pc_value = Some(value);
            } else {
                self.regs[transfer.rd.index()] = value;
            }
        } else {
            let value = self.register(transfer.rd, pc, mode);
            if transfer.byte {
                self.write8(address, value as u8);
            } else {
                self.write32(address, value);
            }
        }
        if let Some(writeback) = writeback {
            if transfer.rn != Reg::PC {
                self.regs[transfer.rn.index()] = writeback;
            }
        }
        match pc_value {
            Some(value) => Ok(Control::Jump {
                target: value,
                exchange: false,
            }),
            None => Ok(Control::Continue),
        }
    }

    fn execute_halfword_transfer(
        &mut self,
        pc: u32,
        mode: Mode,
        transfer: &HalfwordTransfer,
    ) -> Result<Control, Stop> {
        let base = self.register(transfer.rn, pc, mode);
        let offset = match transfer.offset {
            HalfwordOffset::Immediate(value) => u32::from(value),
            HalfwordOffset::Register(register) => self.regs[register.index()],
        };
        let changed = if transfer.add {
            base.wrapping_add(offset)
        } else {
            base.wrapping_sub(offset)
        };
        let (address, writeback) = match transfer.addressing {
            Addressing::Offset => (changed, None),
            Addressing::PreIndexed => (changed, Some(changed)),
            Addressing::PostIndexed => (base, Some(changed)),
        };
        let mut pc_value = None;
        if transfer.load {
            let value = match transfer.kind {
                HalfwordKind::UnsignedHalfword => u32::from(self.read16(address)),
                HalfwordKind::SignedHalfword => i32::from(self.read16(address) as i16) as u32,
                HalfwordKind::SignedByte => i32::from(self.read8(address) as i8) as u32,
            };
            if transfer.rd == Reg::PC {
                pc_value = Some(value);
            } else {
                self.regs[transfer.rd.index()] = value;
            }
        } else {
            self.write16(address, self.register(transfer.rd, pc, mode) as u16);
        }
        if let Some(writeback) = writeback {
            if transfer.rn != Reg::PC {
                self.regs[transfer.rn.index()] = writeback;
            }
        }
        match pc_value {
            Some(value) => Ok(Control::Jump {
                target: value,
                exchange: false,
            }),
            None => Ok(Control::Continue),
        }
    }

    fn execute_block_transfer(
        &mut self,
        pc: u32,
        mode: Mode,
        transfer: &BlockTransfer,
    ) -> Result<Control, Stop> {
        if transfer.registers == 0 {
            return Err(self.fault(pc, "interpreter reached an empty block transfer"));
        }
        let base = self.register(transfer.base, pc, mode);
        let count = transfer.registers.count_ones();
        let start = match transfer.mode {
            BlockMode::IncrementAfter => base,
            BlockMode::IncrementBefore => base.wrapping_add(4),
            BlockMode::DecrementAfter => base.wrapping_sub(4 * (count - 1)),
            BlockMode::DecrementBefore => base.wrapping_sub(4 * count),
        };
        let mut pc_value = None;
        let mut index = 0u32;
        for register in 0..16u8 {
            if transfer.registers & (1 << register) == 0 {
                continue;
            }
            let address = start.wrapping_add(4 * index);
            if transfer.load {
                if register == 15 {
                    pc_value = Some(self.read32(address));
                } else {
                    self.regs[register as usize] = self.read32(address);
                }
            } else {
                let value = self.register(Reg::from_bits(u32::from(register)), pc, mode);
                self.write32(address, value);
            }
            index += 1;
        }
        if transfer.write_back && transfer.base != Reg::PC {
            let writeback = match transfer.mode {
                BlockMode::IncrementAfter | BlockMode::IncrementBefore => {
                    base.wrapping_add(4 * count)
                }
                BlockMode::DecrementAfter | BlockMode::DecrementBefore => {
                    base.wrapping_sub(4 * count)
                }
            };
            self.regs[transfer.base.index()] = writeback;
        }
        match pc_value {
            Some(value) => {
                if transfer.psr_or_user {
                    self.exception_return();
                }
                Ok(Control::Jump {
                    target: value,
                    exchange: false,
                })
            }
            None => Ok(Control::Continue),
        }
    }

    fn execute_multiply(&mut self, pc: u32, mode: Mode, multiply: &Multiply) {
        let rm = self.register(multiply.rm, pc, mode);
        let rs = self.register(multiply.rs, pc, mode);
        let mut value = rm.wrapping_mul(rs);
        if let Some(accumulator) = multiply.accumulate {
            value = value.wrapping_add(self.register(accumulator, pc, mode));
        }
        if multiply.set_flags {
            self.set_multiply_flags(value);
        }
        self.regs[multiply.rd.index()] = value;
    }

    fn execute_multiply_long(&mut self, pc: u32, mode: Mode, multiply: &MultiplyLong) {
        let rm = self.register(multiply.rm, pc, mode);
        let rs = self.register(multiply.rs, pc, mode);
        let product = if multiply.signed {
            (i64::from(rm as i32).wrapping_mul(i64::from(rs as i32))) as u64
        } else {
            u64::from(rm).wrapping_mul(u64::from(rs))
        };
        let product = if multiply.accumulate {
            let high = u64::from(self.regs[multiply.rd_hi.index()]);
            let low = u64::from(self.regs[multiply.rd_lo.index()]);
            product.wrapping_add((high << 32) | low)
        } else {
            product
        };
        self.regs[multiply.rd_lo.index()] = product as u32;
        self.regs[multiply.rd_hi.index()] = (product >> 32) as u32;
        if multiply.set_flags {
            self.set_multiply_flags_64(product);
        }
    }

    fn execute_swap(&mut self, pc: u32, mode: Mode, byte: bool, rd: Reg, rm: Reg, rn: Reg) {
        let address = self.register(rn, pc, mode);
        let value = self.register(rm, pc, mode);
        if byte {
            let old = self.read8(address);
            self.write8(address, value as u8);
            self.regs[rd.index()] = u32::from(old);
        } else {
            let old = self.read32(address);
            self.write32(address, value);
            self.regs[rd.index()] = old;
        }
    }
}

/// Whether an address can hold executable code.
fn is_code_address(address: u32) -> bool {
    matches!(
        Region::of(address),
        Some(
            Region::Bios
                | Region::Ewram
                | Region::Iwram
                | Region::CartridgeRom0
                | Region::CartridgeRom1
                | Region::CartridgeRom2
        )
    )
}

/// Whether an instruction is one of the return idioms.
///
/// The interpreter only needs to know this to pop its own call stack; the computed target is
/// still what decides where control goes.
fn is_return_instruction(instruction: &Instruction) -> bool {
    match instruction.op {
        Op::BranchExchange { rm } => rm == Reg::LR,
        Op::DataProcessing(data) => {
            data.rd == Reg::PC
                && matches!(
                    data.operand2,
                    Operand2::Register {
                        rm: Reg::LR,
                        shift: None
                    }
                )
        }
        Op::SingleTransfer(transfer) => transfer.load && transfer.rd == Reg::PC,
        Op::HalfwordTransfer(transfer) => transfer.load && transfer.rd == Reg::PC,
        Op::BlockTransfer(transfer) => {
            transfer.load && transfer.registers & (1 << Reg::PC.index()) != 0
        }
        _ => false,
    }
}

/// Whether this instruction writes PC from memory or `bx` and therefore interworks.
///
/// On the ARM7TDMI, `bx`, `ldr pc`, `ldrh pc` and `pop`/`ldm` with PC switch instruction set
/// according to bit 0 of the loaded value; immediate branches and `mov pc, rN` do not.
fn pc_load_interworks(instruction: &Instruction) -> bool {
    match instruction.op {
        Op::BranchExchange { .. } => true,
        Op::SingleTransfer(transfer) => transfer.load && transfer.rd == Reg::PC,
        Op::HalfwordTransfer(transfer) => transfer.load && transfer.rd == Reg::PC,
        Op::BlockTransfer(transfer) => {
            transfer.load && transfer.registers & (1 << Reg::PC.index()) != 0
        }
        _ => false,
    }
}

/// PC value visible to an instruction, including the pipeline offset.
fn pipeline_pc(pc: u32, mode: Mode) -> u32 {
    match mode {
        Mode::Arm => pc.wrapping_add(8),
        Mode::Thumb => pc.wrapping_add(4) & !3,
    }
}

const fn shift_kind(kind: ShiftKind) -> u8 {
    match kind {
        ShiftKind::Lsl => 0,
        ShiftKind::Lsr => 1,
        ShiftKind::Asr => 2,
        ShiftKind::Ror => 3,
        ShiftKind::Rrx => 4,
    }
}

const fn is_logical(op: AluOp) -> bool {
    matches!(
        op,
        AluOp::And | AluOp::Eor | AluOp::Orr | AluOp::Bic | AluOp::Mov | AluOp::Mvn
    )
}

#[cfg(test)]
mod tests {
    use super::InterpretOutcome;
    use crate::cpu::{Cpu, IRQ_RETURN_SENTINEL};

    /// Thumb `bl pc -> target` (ARMv4T interworking-compatible encoding).
    fn thumb_bl(pc: u32, target: u32) -> [u16; 2] {
        let offset = target.wrapping_sub(pc.wrapping_add(4));
        let s = (offset >> 24) & 1;
        let i1 = (offset >> 23) & 1;
        let i2 = (offset >> 22) & 1;
        let imm10 = (offset >> 12) & 0x3FF;
        let imm11 = (offset >> 1) & 0x7FF;
        let j1 = u32::from(i1 ^ s == 0);
        let j2 = u32::from(i2 ^ s == 0);
        [
            (0xF000 | (s << 10) | imm10) as u16,
            (0xF800 | (j1 << 13) | (j2 << 11) | imm11) as u16,
        ]
    }

    #[test]
    fn pop_r0_bx_r0_returns_do_not_leak_call_frames() {
        let mut cpu = Cpu::new(vec![0; 0x10000]);
        cpu.regs[13] = 0x0300_7F00; // a real stack in IWRAM
        cpu.regs[14] = IRQ_RETURN_SENTINEL;

        let caller = 0x0200_0100u32;
        let callee = 0x0200_2000u32;
        cpu.write16(caller, 0xB500); // push {lr}
        let mut pc = caller + 2;
        // More calls than INTERPRET_DEPTH: each one must pop its frame, or the
        // interpreter aborts with "call depth exceeded".
        for _ in 0..1100 {
            let [first, second] = thumb_bl(pc, callee);
            cpu.write16(pc, first);
            cpu.write16(pc + 2, second);
            pc += 4;
        }
        cpu.write16(pc, 0xBD00); // pop {pc}

        cpu.write16(callee, 0xB500); // push {lr}
        cpu.write16(callee + 2, 0xBC01); // pop {r0}
        cpu.write16(callee + 4, 0x4700); // bx r0

        let outcome = cpu.interpret(caller | 1, true).expect("no depth fault");
        assert!(matches!(
            outcome,
            InterpretOutcome::Jump {
                address: IRQ_RETURN_SENTINEL,
                ..
            }
        ));
    }

    #[test]
    fn pc_loads_interwork_and_plain_branches_do_not() {
        use super::pc_load_interworks;
        use armerald_arm::{Mode, decode};

        let arm_pop = decode(Mode::Arm, &0xE8BD_8000u32.to_le_bytes(), 0)
            .expect("ARM pop {pc}")
            .instruction;
        assert!(pc_load_interworks(&arm_pop), "pop {{pc}} interworks");
        let arm_mov = decode(Mode::Arm, &0xE1A0_F00Eu32.to_le_bytes(), 0)
            .expect("ARM mov pc, lr")
            .instruction;
        assert!(!pc_load_interworks(&arm_mov), "mov pc does not interwork");

        let thumb_pop = decode(Mode::Thumb, &0xBD00u16.to_le_bytes(), 0)
            .expect("Thumb pop {pc}")
            .instruction;
        assert!(
            pc_load_interworks(&thumb_pop),
            "Thumb pop {{pc}} interworks"
        );
        let thumb_branch = decode(Mode::Thumb, &0xE000u16.to_le_bytes(), 0)
            .expect("Thumb b")
            .instruction;
        assert!(
            !pc_load_interworks(&thumb_branch),
            "plain branch keeps state"
        );
    }
}
