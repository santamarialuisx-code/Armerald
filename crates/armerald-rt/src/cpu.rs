//! The ARM7TDMI register file and the state recompiled code operates on.
//!
//! Recompiled functions are ordinary Rust functions over a `&mut Cpu`: registers live in
//! [`Cpu::regs`], flags in [`Cpu::cpsr`], memory behind the [`Bus`]. The instruction-set
//! state (ARM vs Thumb) is not a runtime register here — it is baked into each generated
//! function and dispatch table entry — but the mode bits, banked stack pointers and status
//! registers *are* modelled because the reset code switches to IRQ mode before it does
//! anything else.

use std::collections::{BTreeSet, VecDeque};
use std::fmt;

use crate::bios;
use crate::bus::Bus;
use crate::flags::{C, N, V, Z, add_with_carry, condition_holds, sub_with_carry};
use crate::ppu::{Frame, FrameControl, SCREEN_HEIGHT, SCREEN_WIDTH};
use crate::stop::Stop;

/// Result type every generated function returns.
pub type Step = Result<(), Stop>;

/// Number of register banks: user/system, FIQ, IRQ, supervisor, abort, undefined.
const BANKS: usize = 6;

/// CPSR mode bits for the user/system bank.
pub const MODE_USER: u32 = 0x10;
/// FIQ mode.
pub const MODE_FIQ: u32 = 0x11;
/// IRQ mode.
pub const MODE_IRQ: u32 = 0x12;
/// Supervisor mode.
pub const MODE_SVC: u32 = 0x13;

/// A banked stack pointer, link register and saved status register.
#[derive(Debug, Clone, Copy, Default)]
struct Bank {
    sp: u32,
    lr: u32,
    spsr: u32,
}

/// Counters the runtime keeps for diagnostics and the acceptance trace.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Stats {
    /// Basic blocks entered.
    pub blocks: u64,
    /// Instructions retired (as accounted by the block sizes).
    pub instructions: u64,
    /// Direct calls executed.
    pub calls: u64,
    /// Indirect transfers routed through the generated dispatcher.
    pub indirect: u64,
    /// Indirect transfers whose target was not recompiled.
    pub unresolved: u64,
    /// BIOS calls executed.
    pub swis: u64,
    /// Instructions executed by the interpreter fallback.
    pub interpreted: u64,
    /// Times the interpreter fallback was entered.
    pub interpreter_calls: u64,
    /// Exceptions taken (M5 will make this non-zero).
    pub interrupts: u64,
    /// Instructions rejected by a fault.
    pub faults: u64,
}

/// Optional execution trace used by tests to prove the run stayed inside recompiled code.
#[derive(Debug, Default)]
pub struct Trace {
    /// Most recent block addresses, oldest first.
    pub recent: VecDeque<u32>,
    /// Every block address executed, in order (capped).
    pub all: Vec<u32>,
    /// The first block addresses executed, in order (capped).
    pub first: Vec<u32>,
    /// Every distinct block address executed.
    pub unique: BTreeSet<u32>,
}

/// How many recent block addresses the trace retains.
const TRACE_RECENT: usize = 512;
/// Upper bound on [`Trace::all`], so a runaway loop cannot exhaust memory.
const TRACE_ALL: usize = 2_000_000;
/// How many leading block addresses the trace retains.
const TRACE_FIRST: usize = 64;

/// Link-register sentinel that marks "return from an interrupt handler".
///
/// The handler executes through generated code or the interpreter; its `bx lr` epilogue
/// jumps back to this address, and the generated dispatcher treats it as the interrupt
/// return. The actual `CPSR`/`PC` restore is performed by [`Cpu::service_interrupts`].
pub const IRQ_RETURN_SENTINEL: u32 = 0xFFFF_FFF0;

/// The frame callback slot. A separate type so [`Cpu`] can keep its derived `Debug`.
/// Signature of a frame observer installed with [`Runtime::run_with`](crate::Runtime::run_with).
type FrameCallback = Box<dyn FnMut(Frame<'_>) -> FrameControl + Send>;

/// Wrapper so `Cpu` can hold and temporarily take the observer without borrowing issues.
struct FrameObserver(Option<FrameCallback>);

impl fmt::Debug for FrameObserver {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("FrameObserver")
            .field("installed", &self.0.is_some())
            .finish()
    }
}

/// Knowledge the generated module installs so the interpreter fallback can tell a return to
/// native code from a return inside the code it is interpreting.
///
/// The interpreter can roam through handlers the game calls with `bx` (the IWRAM interrupt
/// dispatcher is the main case). When such a handler returns, the destination is not a native
/// return site and the interpreter must simply continue; a return to a `bl` return address or
/// to a recompiled block, on the other hand, has to leave the interpreter and resume the
/// generated caller.
#[derive(Debug, Clone, Copy, Default)]
pub struct CodeChecks {
    /// Whether an address starts a recompiled basic block.
    pub is_recompiled: Option<fn(u32) -> bool>,
    /// Whether an address is a native `bl` return site.
    pub is_return_address: Option<fn(u32) -> bool>,
}

impl CodeChecks {
    /// Whether `address` must be resumed by the generated dispatcher rather than interpreted.
    fn resumes_natively(self, address: u32) -> bool {
        self.is_recompiled.is_some_and(|check| check(address))
            || self.is_return_address.is_some_and(|check| check(address))
    }
}

/// The emulated CPU plus the bus it talks to.
#[derive(Debug)]
pub struct Cpu {
    /// General-purpose registers; index 13 is `sp`, 14 `lr`, 15 `pc`.
    pub regs: [u32; 16],
    /// Current program status register.
    pub cpsr: u32,
    /// Saved program status register of the current mode.
    pub spsr: u32,
    /// The address of the basic block being executed.
    ///
    /// Generated code keeps this in sync so a stop or fault can name the site and so the
    /// function-local dispatcher can route between blocks.
    pub pc: u32,
    /// Memory and hardware.
    pub bus: Bus,
    /// Counters for the acceptance trace.
    pub stats: Stats,
    /// Optional block trace.
    trace: Option<Trace>,
    /// The last few program counters executed by the interpreter fallback (diagnostics).
    pub last_interpreted: VecDeque<u32>,
    /// Debug breakpoint: address and how many more times to ignore it.
    breakpoint: Option<(u32, u32)>,
    /// Entry addresses of recent interpreter fallback calls, oldest first.
    pub interpret_entries: VecDeque<u32>,
    /// Arguments of the most recent BIOS call, for diagnostics: `(swi, r0, r1, r2, r3)`.
    pub last_bios: Option<(u32, u32, u32, u32, u32)>,
    /// Generated entry point of the user interrupt handler, when one is installed.
    irq_handler: Option<fn(&mut Cpu) -> Step>,
    /// Called once per completed frame while set.
    frame_observer: FrameObserver,
    /// Optional host keypad source, sampled once per completed frame.
    keypad_source: Option<std::sync::Arc<std::sync::atomic::AtomicU16>>,
    /// Generated-code knowledge used by the interpreter fallback.
    code_checks: CodeChecks,
    /// Prevents an interrupt from being taken while one is already being serviced.
    servicing_irq: bool,
    /// Instruction budget; `None` means unlimited.
    budget: Option<u64>,
    /// Banked registers, indexed by [`Cpu::bank_index`].
    banks: [Bank; BANKS],
}

impl Cpu {
    /// Creates a CPU with a fresh bus around the given cartridge image.
    ///
    /// The CPU starts in the ARM reset state (supervisor mode, IRQs masked); callers set
    /// [`Cpu::pc`] to the entry point before invoking generated code.
    #[must_use]
    pub fn new(rom: Vec<u8>) -> Self {
        Self {
            regs: [0; 16],
            cpsr: MODE_SVC | 0x00C0,
            spsr: 0,
            pc: 0,
            bus: Bus::new(rom),
            stats: Stats::default(),
            trace: None,
            last_interpreted: VecDeque::new(),
            breakpoint: None,
            interpret_entries: VecDeque::new(),
            last_bios: None,
            irq_handler: None,
            frame_observer: FrameObserver(None),
            keypad_source: None,
            code_checks: CodeChecks::default(),
            servicing_irq: false,
            budget: None,
            banks: [Bank::default(); BANKS],
        }
    }

    /// Starts recording the block trace.
    ///
    /// The trace is a test instrument: it remembers every distinct block address so a run
    /// can be checked against the recompiler's block map.
    pub fn start_trace(&mut self) {
        self.trace = Some(Trace::default());
    }

    /// The recorded trace, if tracing is enabled.
    #[must_use]
    pub fn trace(&self) -> Option<&Trace> {
        self.trace.as_ref()
    }

    /// Stops recording the block trace.
    pub fn stop_trace(&mut self) {
        self.trace = None;
    }

    /// Sets the pressed keys (active-high, see [`crate::KEY_A`] and friends).
    pub fn set_keypad(&mut self, pressed: u16) {
        self.bus.set_keypad(pressed);
    }

    /// Installs a host keypad source, sampled once per completed frame.
    ///
    /// The frontend updates the atomic from its event loop; the runtime applies it between
    /// frames, where applying input cannot race with instruction execution.
    pub fn set_keypad_source(&mut self, source: std::sync::Arc<std::sync::atomic::AtomicU16>) {
        self.keypad_source = Some(source);
    }

    /// Keys currently pressed, in the active-high input form.
    #[must_use]
    pub const fn pressed_keys(&self) -> u16 {
        self.bus.pressed_keys()
    }

    /// Sets an instruction budget; the next `advance` past it returns [`Stop::Budget`].
    pub fn set_budget(&mut self, instructions: u64) {
        self.budget = Some(instructions);
    }

    /// Removes the instruction budget.
    pub fn clear_budget(&mut self) {
        self.budget = None;
    }

    /// Installs the generated user-interrupt dispatcher.
    ///
    /// The hook is called when `IME & (IE & IF)` is non-zero; it must read the handler
    /// pointer the game wrote to `0x03007FFC` and call the generated dispatcher for it.
    pub fn set_irq_handler(&mut self, handler: fn(&mut Cpu) -> Step) {
        self.irq_handler = Some(handler);
    }

    /// Installs the callback the runtime calls once per completed frame.
    ///
    /// The observer sees a borrowed [`Frame`]; it can copy the pixels or just hash them.
    pub fn set_frame_observer(
        &mut self,
        observer: Box<dyn FnMut(Frame<'_>) -> FrameControl + Send>,
    ) {
        self.frame_observer.0 = Some(observer);
    }

    /// Removes the frame callback.
    pub fn clear_frame_observer(&mut self) {
        self.frame_observer.0 = None;
    }

    /// Installs the generated code's block and return-site checks.
    ///
    /// Called by the generated `entry` so the interpreter fallback can distinguish a return
    /// to native code from a return inside an interpreted handler.
    pub fn set_code_checks(
        &mut self,
        is_recompiled: fn(u32) -> bool,
        is_return_address: fn(u32) -> bool,
    ) {
        self.code_checks = CodeChecks {
            is_recompiled: Some(is_recompiled),
            is_return_address: Some(is_return_address),
        };
    }

    /// Whether the generated dispatcher can resume at `address`.
    pub(crate) fn resumes_natively(&self, address: u32) -> bool {
        self.code_checks.resumes_natively(address)
    }

    /// Stops the next `skip` times `address` is reached, then returns [`Stop::Breakpoint`].
    ///
    /// A test instrument: it is checked at basic-block boundaries and at every interpreted
    /// instruction, so it works for both compiled and fallback code.
    pub fn set_breakpoint(&mut self, address: u32, skip: u32) {
        self.breakpoint = Some((address, skip));
    }

    /// Removes the debug breakpoint.
    pub fn clear_breakpoint(&mut self) {
        self.breakpoint = None;
    }

    /// Reports whether `address` should stop the machine.
    pub(crate) fn breakpoint_hit(&mut self, address: u32) -> Option<Stop> {
        let (target, skip) = self.breakpoint?;
        if address != target {
            return None;
        }
        if skip == 0 {
            self.breakpoint = None;
            return Some(Stop::Breakpoint { address });
        }
        self.breakpoint = Some((target, skip - 1));
        None
    }

    /// Takes a pending user interrupt, if the hardware would.
    ///
    /// M4 models the exception entry (mode, saved `CPSR`, link register) and calls the game
    /// handler through generated code. Per-scanline interrupt timing is M5 work; the check
    /// happens at basic-block boundaries here.
    pub fn service_interrupts(&mut self) -> Step {
        if self.servicing_irq {
            return Ok(());
        }
        let Some(handler) = self.irq_handler else {
            return Ok(());
        };
        let enabled = self.cpsr & 0x80 == 0
            && self.bus.read16(0x0400_0208) & 1 != 0
            && (self.bus.interrupt_flags() & self.bus.read16(0x0400_0200)) != 0;
        if !enabled {
            return Ok(());
        }
        let user_handler = self.bus.read32(0x0300_7FFC);
        if user_handler == 0 {
            return Ok(());
        }

        self.stats.interrupts += 1;
        // The BIOS IRQ vector saves r0-r3/r12/lr around the user handler. We call the user
        // handler directly, so the runtime has to preserve the interrupted registers itself;
        // otherwise a handler that does not save them (the game's dispatcher only saves its
        // own SPSR/IE/IF/IO values) resumes the interrupted code with clobbered registers.
        let interrupted = [
            self.regs[0],
            self.regs[1],
            self.regs[2],
            self.regs[3],
            self.regs[12],
            self.regs[14],
        ];
        let saved = self.cpsr;
        self.write_cpsr(0b0001, MODE_IRQ | 0x80);
        self.write_spsr(0b1111, saved);
        self.regs[14] = IRQ_RETURN_SENTINEL;
        self.servicing_irq = true;
        let result = handler(self);
        self.servicing_irq = false;
        if self.mode() == MODE_IRQ {
            self.exception_return();
        } else if self.mode() != (saved & 0x1F) {
            self.write_cpsr(0b1001, saved);
        }
        self.regs[0..4].copy_from_slice(&interrupted[0..4]);
        self.regs[12] = interrupted[4];
        self.regs[14] = interrupted[5];
        result
    }

    // -- registers and flags ------------------------------------------------------------

    /// The current register bank index for a mode field.
    const fn bank_index(mode: u32) -> usize {
        match mode & 0x1F {
            MODE_FIQ => 1,
            MODE_IRQ => 2,
            MODE_SVC => 3,
            0x17 => 4,
            0x1B => 5,
            // User and system share one bank.
            _ => 0,
        }
    }

    /// The mode field of `CPSR`.
    #[must_use]
    pub const fn mode(&self) -> u32 {
        self.cpsr & 0x1F
    }

    /// Whether the CPU is executing Thumb instructions.
    #[must_use]
    pub const fn is_thumb(&self) -> bool {
        self.cpsr & 0x20 != 0
    }

    /// Updates the `CPSR.T` bit from the interpreter's current instruction set.
    pub(crate) fn set_thumb(&mut self, thumb: bool) {
        if thumb {
            self.cpsr |= 0x20;
        } else {
            self.cpsr &= !0x20;
        }
    }

    /// Whether the carry flag is set.
    #[must_use]
    pub const fn c(&self) -> bool {
        self.cpsr & C != 0
    }

    /// Evaluates an ARM condition code (`0` = `eq` … `14` = `al`).
    #[must_use]
    pub const fn cond(&self, code: u8) -> bool {
        condition_holds(code, self.cpsr)
    }

    /// Sets N and Z from `value`, leaving C and V alone.
    pub fn set_nz(&mut self, value: u32) {
        self.cpsr &= !(N | Z);
        if value & N != 0 {
            self.cpsr |= N;
        }
        if value == 0 {
            self.cpsr |= Z;
        }
    }

    /// Sets C and V, leaving N and Z alone.
    pub fn set_cv(&mut self, carry: bool, overflow: bool) {
        self.cpsr &= !(C | V);
        if carry {
            self.cpsr |= C;
        }
        if overflow {
            self.cpsr |= V;
        }
    }

    /// Writes N/Z from a result and optionally C, leaving V alone (logical operations).
    pub fn set_logic_flags(&mut self, value: u32, carry: Option<bool>) {
        self.set_nz(value);
        if let Some(carry) = carry {
            self.cpsr = if carry { self.cpsr | C } else { self.cpsr & !C };
        }
    }

    /// Adds and writes the arithmetic flags (`add`, `adc`, `cmn`).
    pub fn add_flags(&mut self, a: u32, b: u32, carry_in: bool) -> u32 {
        let (result, carry, overflow) = add_with_carry(a, b, carry_in);
        self.set_nz(result);
        self.set_cv(carry, overflow);
        result
    }

    /// Subtracts and writes the arithmetic flags (`sub`, `sbc`, `rsb`, `rsc`, `cmp`).
    pub fn sub_flags(&mut self, a: u32, b: u32, carry_in: bool) -> u32 {
        let (result, carry, overflow) = sub_with_carry(a, b, carry_in);
        self.set_nz(result);
        self.set_cv(carry, overflow);
        result
    }

    /// Writes the N/Z flags for a multiply, which leaves C and V untouched.
    pub fn set_multiply_flags(&mut self, value: u32) {
        self.set_nz(value);
    }

    /// Writes the N/Z flags for a 64-bit multiply: N is bit 63, Z is the whole product.
    pub fn set_multiply_flags_64(&mut self, value: u64) {
        self.cpsr &= !(N | Z);
        if value & (1u64 << 63) != 0 {
            self.cpsr |= N;
        }
        if value == 0 {
            self.cpsr |= Z;
        }
    }

    // -- status registers ---------------------------------------------------------------

    /// Reads `CPSR` for `mrs`.
    #[must_use]
    pub const fn read_cpsr(&self) -> u32 {
        self.cpsr
    }

    /// Reads the current bank's `SPSR` for `mrs`.
    #[must_use]
    pub fn read_spsr(&self) -> u32 {
        self.banks[Self::bank_index(self.mode())].spsr
    }

    /// Writes selected bytes of `CPSR` (`msr cpsr_<fields>`).
    ///
    /// `mask` uses the instruction encoding: bit 3 = flags, 2 = status, 1 = extension,
    /// 0 = control. A write to the control byte can switch modes and therefore banks.
    pub fn write_cpsr(&mut self, mask: u8, value: u32) {
        let mut next = self.cpsr;
        if mask & 0b1000 != 0 {
            next = (next & 0x00FF_FFFF) | (value & 0xFF00_0000);
        }
        if mask & 0b0100 != 0 {
            next = (next & 0xFF00_FFFF) | (value & 0x00FF_0000);
        }
        if mask & 0b0010 != 0 {
            next = (next & 0xFFFF_00FF) | (value & 0x0000_FF00);
        }
        if mask & 0b0001 != 0 {
            next = (next & 0xFFFF_FF00) | (value & 0xFF);
        }
        let previous_mode = self.mode();
        let next_mode = next & 0x1F;
        if next_mode != previous_mode {
            self.switch_mode(previous_mode, next_mode);
        }
        self.cpsr = next;
    }

    /// Writes selected bytes of the current bank's `SPSR`.
    pub fn write_spsr(&mut self, mask: u8, value: u32) {
        let bank = Self::bank_index(self.mode());
        let mut next = self.banks[bank].spsr;
        if mask & 0b1000 != 0 {
            next = (next & 0x00FF_FFFF) | (value & 0xFF00_0000);
        }
        if mask & 0b0100 != 0 {
            next = (next & 0xFF00_FFFF) | (value & 0x00FF_0000);
        }
        if mask & 0b0010 != 0 {
            next = (next & 0xFFFF_00FF) | (value & 0x0000_FF00);
        }
        if mask & 0b0001 != 0 {
            next = (next & 0xFFFF_FF00) | (value & 0xFF);
        }
        self.banks[bank].spsr = next;
    }

    /// Saves the outgoing bank and loads the incoming one.
    fn switch_mode(&mut self, previous: u32, next: u32) {
        let old = Self::bank_index(previous);
        let new = Self::bank_index(next);
        if old == new {
            return;
        }
        self.banks[old].sp = self.regs[13];
        self.banks[old].lr = self.regs[14];
        self.regs[13] = self.banks[new].sp;
        self.regs[14] = self.banks[new].lr;
    }

    /// Restores `CPSR` from the current bank's `SPSR` (`movs pc, lr`, `ldm …^`).
    pub fn exception_return(&mut self) {
        let bank = Self::bank_index(self.mode());
        let restored = self.banks[bank].spsr;
        let previous_mode = self.mode();
        let next_mode = restored & 0x1F;
        self.cpsr = restored;
        if next_mode != previous_mode {
            self.switch_mode(previous_mode, next_mode);
        }
    }

    // -- memory -------------------------------------------------------------------------

    /// Reads one byte through the bus.
    pub fn read8(&mut self, address: u32) -> u8 {
        self.bus.read8(address)
    }

    /// Reads a halfword through the bus, rotating unaligned loads.
    pub fn read16(&mut self, address: u32) -> u16 {
        self.bus.read16(address)
    }

    /// Reads a word through the bus, rotating unaligned loads.
    pub fn read32(&mut self, address: u32) -> u32 {
        self.bus.read32(address)
    }

    /// Writes one byte through the bus.
    pub fn write8(&mut self, address: u32, value: u8) {
        self.bus.write8(address, value);
    }

    /// Writes a halfword through the bus.
    pub fn write16(&mut self, address: u32, value: u16) {
        self.bus.write16(address, value);
    }

    /// Writes a word through the bus.
    pub fn write32(&mut self, address: u32, value: u32) {
        self.bus.write32(address, value);
    }

    // -- control ------------------------------------------------------------------------

    /// Accounts for a basic block and advances the machine's clock.
    ///
    /// Generated code calls this at the top of every block; it is the single place where
    /// cycles, the trace and the budget are updated.
    pub fn advance(&mut self, instructions: u32) -> Step {
        if let Some(stop) = self.breakpoint_hit(self.pc) {
            return Err(stop);
        }
        self.stats.blocks += 1;
        self.stats.instructions += u64::from(instructions);
        if let Some(trace) = &mut self.trace {
            trace.unique.insert(self.pc);
            if trace.all.len() < TRACE_ALL {
                trace.all.push(self.pc);
            }
            if trace.first.len() < TRACE_FIRST {
                trace.first.push(self.pc);
            }
            trace.recent.push_back(self.pc);
            if trace.recent.len() > TRACE_RECENT {
                trace.recent.pop_front();
            }
        }
        self.bus.advance(instructions);
        self.deliver_frame()?;
        if let Some(limit) = self.budget {
            if self.stats.instructions > limit {
                return Err(Stop::Budget {
                    instructions: self.stats.instructions,
                    address: self.pc,
                });
            }
        }
        self.service_interrupts()?;
        Ok(())
    }

    /// Advances the machine by one instruction executed by the interpreter fallback.
    ///
    /// Interpreted instructions have to drive the same clock as native blocks: the PPU and
    /// timers advance, completed frames reach the observer, and the instruction budget
    /// applies. Interrupt distribution keeps the interpreter's coarser cadence (the caller
    /// services pending interrupts every few thousand instructions); doing it after every
    /// instruction would change the game's VBlank timing.
    pub(crate) fn advance_interpreted(&mut self) -> Step {
        self.stats.instructions += 1;
        self.bus.advance(1);
        self.deliver_frame()?;
        if let Some(limit) = self.budget {
            if self.stats.instructions > limit {
                return Err(Stop::Budget {
                    instructions: self.stats.instructions,
                    address: self.pc,
                });
            }
        }
        Ok(())
    }

    /// Advances parked time, delivering any frame the PPU completes while the CPU waits.
    ///
    /// Used by the BIOS wait calls (`Halt`, `IntrWait`, `VBlankIntrWait`): the CPU executes no
    /// instructions, but the display keeps running, so the frame observer must still see the
    /// completed frames and may stop the run with [`Stop::Frame`].
    pub(crate) fn wait_cycles(&mut self, cycles: u64) -> Step {
        self.bus.advance_cycles(cycles);
        self.deliver_frame()
    }

    /// Hands a completed frame to the observer, if any.
    fn deliver_frame(&mut self) -> Step {
        if let Some(source) = &self.keypad_source {
            let pressed = source.load(std::sync::atomic::Ordering::Relaxed);
            if pressed != self.bus.pressed_keys() {
                self.bus.set_keypad(pressed);
            }
        }
        if let Some(index) = self.bus.take_frame() {
            if let Some(mut observer) = self.frame_observer.0.take() {
                let frame = Frame {
                    index,
                    width: SCREEN_WIDTH,
                    height: SCREEN_HEIGHT,
                    pixels: self.bus.framebuffer(),
                    display: self.bus.display_frame(),
                };
                let control = observer(frame);
                self.frame_observer.0 = Some(observer);
                if control == FrameControl::Stop {
                    return Err(Stop::Frame { frame: index });
                }
            }
        }
        Ok(())
    }

    /// Executes a BIOS call.
    pub fn swi(&mut self, comment: u32, address: u32) -> Step {
        self.stats.swis += 1;
        bios::call(self, comment, address)
    }

    /// Records an indirect transfer and reports an unresolved destination.
    pub fn unresolved(&mut self, target: u32, address: u32) -> Stop {
        self.stats.unresolved += 1;
        Stop::Unresolved { target, address }
    }

    /// Records a fault at `address`.
    pub fn fault(&mut self, address: u32, reason: &'static str) -> Stop {
        self.stats.faults += 1;
        Stop::Fault { address, reason }
    }

    /// Notes that control entered a recompiled function through the dispatcher.
    pub fn note_indirect(&mut self) {
        self.stats.indirect += 1;
    }

    /// Notes that a direct call was taken.
    pub fn note_call(&mut self) {
        self.stats.calls += 1;
    }
}

#[cfg(test)]
mod tests {
    use super::{Cpu, MODE_IRQ, MODE_SVC, MODE_USER};
    use crate::flags::{C, N, V, Z};

    fn cpu() -> Cpu {
        Cpu::new(vec![0u8; 0x10000])
    }

    #[test]
    fn reset_state_is_supervisor_with_interrupts_masked() {
        let cpu = cpu();
        assert_eq!(cpu.mode(), MODE_SVC);
        assert_eq!(cpu.cpsr & 0xC0, 0xC0);
        assert_eq!(cpu.pc, 0);
    }

    #[test]
    fn msr_cpsr_switches_banks_and_keeps_stacks_separate() {
        let mut cpu = cpu();
        // Enter IRQ mode, set its stack, then system mode and its own stack.
        cpu.write_cpsr(0b1001, MODE_IRQ);
        assert_eq!(cpu.mode(), MODE_IRQ);
        cpu.regs[13] = 0x0300_7E40;
        cpu.write_cpsr(0b1001, MODE_USER | 0x1F);
        assert_eq!(cpu.mode(), MODE_USER | 0x1F);
        cpu.regs[13] = 0x0300_7FA0;

        // Switching back to IRQ mode restores the IRQ stack.
        cpu.write_cpsr(0b0001, MODE_IRQ);
        assert_eq!(cpu.regs[13], 0x0300_7E40);
        cpu.write_cpsr(0b0001, MODE_USER | 0x1F);
        assert_eq!(cpu.regs[13], 0x0300_7FA0);
    }

    #[test]
    fn msr_only_writes_the_selected_bytes() {
        let mut cpu = cpu();
        cpu.cpsr = N | Z | C | V | MODE_SVC;
        cpu.write_cpsr(0b1000, 0);
        assert_eq!(cpu.cpsr & 0xFF00_0000, 0);
        assert_eq!(cpu.cpsr & 0x00FF_FFFF, MODE_SVC);
    }

    #[test]
    fn condition_codes_read_the_live_flags() {
        let mut cpu = cpu();
        cpu.cpsr |= Z;
        assert!(cpu.cond(0));
        assert!(!cpu.cond(1));
        cpu.cpsr &= !Z;
        cpu.cpsr |= N | V;
        assert!(cpu.cond(10), "ge is n == v");
        assert!(cpu.cond(14));
    }

    #[test]
    fn arithmetic_flag_helpers_update_the_status_register() {
        let mut cpu = cpu();
        assert_eq!(cpu.add_flags(0xFFFF_FFFF, 1, false), 0);
        assert!(cpu.c(), "carry out");
        assert!(cpu.cpsr & Z != 0);
        assert_eq!(cpu.sub_flags(0, 1, true), 0xFFFF_FFFF);
        assert!(!cpu.c());
        assert!(cpu.cpsr & N != 0);
    }

    #[test]
    fn exception_return_restores_the_saved_mode_and_flags() {
        let mut cpu = cpu();
        // Pretend an IRQ was taken: SPSR of the IRQ bank holds system mode + Z.
        cpu.write_cpsr(0b0001, MODE_IRQ);
        cpu.write_spsr(0b1000 | 0b0001, Z | MODE_USER | 0x1F);
        cpu.exception_return();
        assert_eq!(cpu.mode(), MODE_USER | 0x1F);
        assert!(cpu.cpsr & Z != 0);
    }

    #[test]
    fn advance_tracks_blocks_instructions_and_budget() {
        let mut cpu = cpu();
        cpu.pc = 0x0800_0000;
        cpu.start_trace();
        cpu.set_budget(4);
        assert!(cpu.advance(2).is_ok());
        assert!(cpu.advance(2).is_ok());
        let stop = cpu.advance(1).expect_err("budget must stop the run");
        assert!(matches!(stop, super::Stop::Budget { .. }));
        assert_eq!(cpu.stats.blocks, 3);
        assert_eq!(cpu.stats.instructions, 5);
        let trace = cpu.trace().expect("trace enabled");
        assert!(trace.unique.contains(&0x0800_0000));
        assert_eq!(trace.recent.len(), 3);
    }

    #[test]
    fn a_pending_interrupt_enters_irq_mode_and_returns() {
        fn handler(cpu: &mut Cpu) -> super::Step {
            assert_eq!(cpu.mode(), MODE_IRQ);
            cpu.regs[4] = 0x1234;
            // Deliberately clobber the registers the BIOS vector would preserve.
            cpu.regs[0] = 0xDEAD_0000;
            cpu.regs[1] = 0xDEAD_0001;
            cpu.regs[2] = 0xDEAD_0002;
            cpu.regs[3] = 0xDEAD_0003;
            cpu.regs[12] = 0xDEAD_000C;
            cpu.regs[14] = 0xDEAD_000E;
            cpu.stats.instructions += 1;
            Ok(())
        }

        let mut cpu = cpu();
        cpu.regs[0] = 0x1111_0000;
        cpu.regs[1] = 0x1111_0001;
        cpu.regs[2] = 0x1111_0002;
        cpu.regs[3] = 0x1111_0003;
        cpu.regs[12] = 0x1111_000C;
        cpu.regs[14] = 0x1111_000E;
        cpu.set_irq_handler(handler);
        cpu.write16(0x0400_0208, 1); // IME
        cpu.write16(0x0400_0200, 1); // IE: VBlank
        cpu.write32(0x0300_7FFC, 0x0800_0000); // user handler pointer
        cpu.bus.request_interrupt(0); // IF: VBlank pending
        let before = cpu.cpsr;
        cpu.cpsr |= 0x80; // IRQ disabled
        cpu.service_interrupts()
            .expect("masked interrupt is ignored");
        assert_eq!(cpu.stats.interrupts, 0, "CPSR.I must mask the IRQ");
        cpu.cpsr &= !0x80; // IRQ enabled
        cpu.service_interrupts().expect("handler returns");
        assert_eq!(cpu.stats.interrupts, 1);
        assert_eq!(cpu.regs[4], 0x1234, "handler ran");
        assert_eq!(cpu.mode(), before & 0x1F, "mode restored");
        assert_eq!(cpu.cpsr & 0x1F, before & 0x1F);
        assert_eq!(cpu.regs[0], 0x1111_0000, "r0 preserved");
        assert_eq!(cpu.regs[1], 0x1111_0001, "r1 preserved");
        assert_eq!(cpu.regs[2], 0x1111_0002, "r2 preserved");
        assert_eq!(cpu.regs[3], 0x1111_0003, "r3 preserved");
        assert_eq!(cpu.regs[12], 0x1111_000C, "r12 preserved");
        assert_eq!(cpu.regs[14], 0x1111_000E, "lr preserved");
    }
}
