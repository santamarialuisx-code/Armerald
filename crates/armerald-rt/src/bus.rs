//! The GBA memory bus the recompiled code talks to.
//!
//! The bus owns every memory region (ROM, both work RAMs, palette, VRAM, OAM, the I/O
//! register block and the Flash save window), the interrupt controller, the four timers, the
//! four DMA channels and the PPU. It is the only place that knows what an address means.
//!
//! Timing is driven by [`Bus::advance`], which accounts the CPU cycles of a basic block and
//! raises the display, timer and DMA events that fell inside it. Data accesses add the
//! `WAITCNT` wait states they would cost on the hardware. The PPU renders each visible
//! scanline at the start of its HBlank; the framebuffer is complete when the VBlank interrupt
//! fires.
//!
//! Every access goes through [`Bus::read8`]/[`Bus::write8`] and their wider cousins, which
//! enforce the map, mirroring and the ARM7TDMI's unaligned-load rotation. The CPU never looks
//! at raw pointers, and the crate contains no `unsafe`.

use armerald_hw::Region;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use crate::ppu::{
    CYCLES_PER_LINE, Color, DisplayFrame, HBLANK_START_CYCLE, LINES_PER_FRAME, Ppu, VISIBLE_LINES,
};
use crate::rtc::SiiRtc;

/// Size of the 1 Mbit Flash save media.
const FLASH_SIZE: usize = 128 * 1024;
/// Window of one Flash bank visible at a time.
const FLASH_BANK_SIZE: usize = 64 * 1024;

/// Flash command state machine (the subset the save library's probe needs).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FlashCommand {
    /// Normal reads and writes.
    Idle,
    /// `0xAA` was written to the unlock address; waiting for `0x55`.
    Unlock1,
    /// Waiting for the command byte.
    Unlock2,
    /// Read the device identifier.
    ReadId,
    /// Waiting for the bank number after `0xB0`.
    Bank,
    /// Waiting for a byte to program after `0xA0`.
    Program,
    /// Waiting for the sector address after `0x80`+`0x30`.
    Erase,
    /// The game's `FLASH1M_V103` driver writes a second unlock before the erase command.
    EraseUnlock1,
    /// Waiting for the erase command after the second unlock sequence.
    EraseUnlock2,
}

/// Per-timer counters. The reload value and control bits live in the I/O array.
#[derive(Debug, Clone, Copy, Default)]
struct TimerState {
    /// Cycles folded into the timer so far, before the prescaler.
    pending: u64,
    /// Current 16-bit counter value.
    counter: u32,
    /// Whether the timer was enabled on the previous tick.
    enabled: bool,
}

/// A DMA channel's internal state between triggers.
#[derive(Debug, Clone, Copy, Default)]
struct DmaChannel {
    /// Whether the channel is armed for a future VBlank/HBlank trigger.
    armed: bool,
    /// Whether the transfer repeats on every trigger.
    repeat: bool,
    /// Start timing field (`0` immediate, `1` VBlank, `2` HBlank, `3` special).
    timing: u8,
}

/// Keypad bit for A (active-high in the input API; `KEYINPUT` reads it active-low).
pub const KEY_A: u16 = 1 << 0;
/// Keypad bit for B.
pub const KEY_B: u16 = 1 << 1;
/// Keypad bit for Select.
pub const KEY_SELECT: u16 = 1 << 2;
/// Keypad bit for Start.
pub const KEY_START: u16 = 1 << 3;
/// Keypad bit for Right.
pub const KEY_RIGHT: u16 = 1 << 4;
/// Keypad bit for Left.
pub const KEY_LEFT: u16 = 1 << 5;
/// Keypad bit for Up.
pub const KEY_UP: u16 = 1 << 6;
/// Keypad bit for Down.
pub const KEY_DOWN: u16 = 1 << 7;
/// Keypad bit for R.
pub const KEY_R: u16 = 1 << 8;
/// Keypad bit for L.
pub const KEY_L: u16 = 1 << 9;
/// Mask of the ten keypad bits.
pub const KEY_MASK: u16 = 0x03FF;
/// `IF` bit raised by the keypad interrupt.
pub const IRQ_KEYPAD: u16 = 12;

/// The cartridge and the GBA's memory-mapped hardware.
#[derive(Debug)]
pub struct Bus {
    rom: Vec<u8>,
    ewram: Vec<u8>,
    iwram: Vec<u8>,
    io: Vec<u8>,
    palette: Vec<u8>,
    vram: Vec<u8>,
    oam: Vec<u8>,
    flash: Vec<u8>,
    flash_bank: usize,
    flash_command: FlashCommand,
    flash_dirty: bool,
    /// Monotonic count of Flash program/erase operations, for save-completion polling.
    flash_write_epoch: Arc<AtomicU64>,
    /// `IF`: interrupt request flags (write one to acknowledge).
    interrupt_flags: u16,
    /// Keypad state; all bits set means "nothing pressed".
    keyinput: u16,
    /// Cartridge GPIO data latch (`0x080000C4`).
    gpio_data: u16,
    /// Cartridge GPIO direction (`0x080000C6`): 1 = output.
    gpio_direction: u16,
    /// Cartridge GPIO control (`0x080000C8`): bit 0 enables the port.
    gpio_control: u16,
    /// SII real-time clock behind the GPIO port.
    rtc: SiiRtc,
    /// CPU cycles executed since reset.
    cycles: u64,
    /// Scanlines elapsed since reset, including the vertical blank.
    absolute_line: u64,
    /// Scanline modulo one frame (`VCOUNT`).
    line: u32,
    /// Whether the HBlank event of the current line has already fired.
    hblank_done: bool,
    /// Whether VCOUNT matched the DISPSTAT setting on the previous check (edge detection).
    vcount_matched: bool,
    /// Frame index completed and not yet consumed by the CPU.
    frame_ready: Option<u64>,
    /// Timer counters, kept as free-running values.
    timers: [TimerState; 4],
    /// DMA channel state between triggers.
    dma: [DmaChannel; 4],
    /// Set while a DMA transfer is running, so nested DMA writes cannot recurse.
    dma_running: bool,
    /// Whether data accesses charge their `WAITCNT` wait states.
    wait_states: bool,
    /// The PPU (framebuffer and affine reference points).
    ppu: Ppu,
}

impl Bus {
    /// Creates a bus around a validated cartridge image.
    #[must_use]
    pub fn new(rom: Vec<u8>) -> Self {
        Self {
            rom,
            ewram: vec![0; 0x0004_0000],
            iwram: vec![0; 0x0000_8000],
            io: vec![0; 0x0400],
            palette: vec![0; 0x0400],
            vram: vec![0; 0x0001_8000],
            oam: vec![0; 0x0400],
            flash: vec![0xFF; FLASH_SIZE],
            flash_bank: 0,
            flash_command: FlashCommand::Idle,
            flash_dirty: false,
            flash_write_epoch: Arc::new(AtomicU64::new(0)),
            interrupt_flags: 0,
            keyinput: 0x03FF,
            gpio_data: 0,
            gpio_direction: 0,
            gpio_control: 0,
            rtc: SiiRtc::new(0),
            cycles: 0,
            absolute_line: 0,
            line: 0,
            hblank_done: false,
            vcount_matched: true,
            frame_ready: None,
            timers: [TimerState::default(); 4],
            dma: [DmaChannel::default(); 4],
            dma_running: false,
            wait_states: true,
            ppu: Ppu::new(),
        }
    }

    /// The cartridge image bytes.
    #[must_use]
    pub fn rom(&self) -> &[u8] {
        &self.rom
    }

    /// The 128 KiB Flash save image, banks concatenated.
    #[must_use]
    pub fn flash(&self) -> &[u8] {
        &self.flash
    }

    /// Loads a Flash image: 128 KiB (both banks) or 64 KiB (mirrored into both banks).
    ///
    /// # Errors
    ///
    /// Returns [`std::io::ErrorKind::InvalidData`] for any other length.
    pub fn load_flash(&mut self, image: &[u8]) -> Result<(), std::io::Error> {
        match image.len() {
            FLASH_SIZE => self.flash.copy_from_slice(image),
            FLASH_BANK_SIZE => {
                self.flash[..FLASH_BANK_SIZE].copy_from_slice(image);
                self.flash[FLASH_BANK_SIZE..].copy_from_slice(image);
            }
            len => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!("save image is {len} bytes; expected 64 KiB or 128 KiB"),
                ));
            }
        }
        self.flash_bank = 0;
        self.flash_command = FlashCommand::Idle;
        self.flash_dirty = false;
        Ok(())
    }

    /// Whether a Flash program or erase operation changed the image since the last load.
    #[must_use]
    pub const fn flash_dirty(&self) -> bool {
        self.flash_dirty
    }

    /// Shared counter that advances on every Flash program or erase operation.
    ///
    /// The player polls it to wait for an in-game save to go quiet before flushing the image.
    #[must_use]
    pub fn flash_write_watch(&self) -> Arc<AtomicU64> {
        Arc::clone(&self.flash_write_epoch)
    }

    /// Clears the dirty flag, for callers that just persisted the image.
    pub const fn clear_flash_dirty(&mut self) {
        self.flash_dirty = false;
    }

    /// Replaces the RTC time base with a Unix timestamp at the current emulated cycle.
    pub fn set_rtc_unix(&mut self, unix: i64) {
        self.rtc.set_unix(unix, self.cycles);
    }

    /// The current emulated RTC time as a Unix timestamp.
    #[must_use]
    pub fn rtc_unix(&self) -> i64 {
        self.rtc.unix(self.cycles)
    }

    /// The current framebuffer, one BGR555 colour per pixel, top-left first.
    #[must_use]
    pub fn framebuffer(&self) -> &[Color] {
        self.ppu.framebuffer()
    }

    /// Captures the display inputs for a native renderer.
    #[must_use]
    pub fn display_frame(&self) -> DisplayFrame<'_> {
        let read = |offset: usize| u16::from_le_bytes([self.io[offset], self.io[offset + 1]]);
        let signed_reference = |background: usize, axis: usize| {
            let low = u32::from(self.ppu.read_affine_reference(background, axis, false));
            let high =
                u32::from(self.ppu.read_affine_reference(background, axis, true) & 0x0FFF) << 16;
            let signed = if high & 0x0800_0000 != 0 {
                (high | 0xF000_0000) as i32
            } else {
                high as i32
            };
            (signed & !0xFFFF) | low as i32
        };
        DisplayFrame {
            dispcnt: read(0x00),
            bgcnt: [read(0x08), read(0x0A), read(0x0C), read(0x0E)],
            bg_offset: [
                [read(0x10), read(0x12)],
                [read(0x14), read(0x16)],
                [read(0x18), read(0x1A)],
                [read(0x1C), read(0x1E)],
            ],
            bg_affine: [
                [
                    read(0x20) as i16,
                    read(0x22) as i16,
                    read(0x24) as i16,
                    read(0x26) as i16,
                ],
                [
                    read(0x30) as i16,
                    read(0x32) as i16,
                    read(0x34) as i16,
                    read(0x36) as i16,
                ],
            ],
            bg_reference: [
                [signed_reference(0, 0), signed_reference(0, 1)],
                [signed_reference(1, 0), signed_reference(1, 1)],
            ],
            bldcnt: read(0x50),
            bldalpha: read(0x52),
            bldy: read(0x54),
            mosaic: read(0x4C),
            window_ranges: [read(0x40), read(0x42), read(0x44), read(0x46)],
            winin: read(0x48),
            winout: read(0x4A),
            io: &self.io,
            palette: &self.palette,
            vram: &self.vram,
            oam: &self.oam,
            reference: self.framebuffer(),
        }
    }

    /// The PPU that produced the framebuffer.
    #[must_use]
    pub fn ppu(&self) -> &Ppu {
        &self.ppu
    }

    /// The PPU, mutably, for tests and the graphics inspector.
    pub fn ppu_mut(&mut self) -> &mut Ppu {
        &mut self.ppu
    }

    /// How many complete frames the PPU has finished.
    #[must_use]
    pub fn frame_index(&self) -> u64 {
        self.ppu.frame_index()
    }

    /// Takes the index of a frame that finished since the last call.
    pub fn take_frame(&mut self) -> Option<u64> {
        self.frame_ready.take()
    }

    /// The number of CPU cycles executed since reset.
    #[must_use]
    pub const fn cycles(&self) -> u64 {
        self.cycles
    }

    /// Whether the CPU is on a scanline inside vertical blank.
    #[must_use]
    pub fn in_vblank(&self) -> bool {
        self.vcount() >= VISIBLE_LINES as u32
    }

    /// The current scanline (`VCOUNT`).
    #[must_use]
    pub const fn vcount(&self) -> u32 {
        self.line
    }

    /// Interrupt request flags (`IF`) as they would be read.
    #[must_use]
    pub const fn interrupt_flags(&self) -> u16 {
        self.interrupt_flags
    }

    /// Acknowledges the interrupt request bits in `mask` (write-one-to-clear).
    pub fn acknowledge_interrupts(&mut self, mask: u16) {
        self.interrupt_flags &= !mask;
    }

    /// Sets the pressed keys (active-high, see [`KEY_A`] and friends).
    ///
    /// `KEYINPUT` exposes the complement (a zero bit means pressed), and the keypad IRQ
    /// condition in `KEYCNT` is re-evaluated immediately.
    pub fn set_keypad(&mut self, pressed: u16) {
        self.keyinput = !pressed & KEY_MASK;
        self.update_keypad_interrupt();
    }

    /// Keys currently pressed, in the active-high form used by [`Bus::set_keypad`].
    #[must_use]
    pub const fn pressed_keys(&self) -> u16 {
        !self.keyinput & KEY_MASK
    }

    /// Evaluates the `KEYCNT` condition and raises the keypad `IF` bit when it holds.
    fn update_keypad_interrupt(&mut self) {
        let control = u16::from_le_bytes([self.io[0x32], self.io[0x33]]);
        if control & 0x4000 == 0 {
            return;
        }
        let mask = control & KEY_MASK;
        if mask == 0 {
            return;
        }
        let selected = self.pressed_keys() & mask;
        let condition = if control & 0x8000 != 0 {
            selected == mask // AND: every selected key is down
        } else {
            selected != 0 // OR: at least one selected key is down
        };
        if condition {
            self.request_interrupt(IRQ_KEYPAD);
        }
    }

    /// Enables or disables the wait-state cost of data accesses.
    ///
    /// Instruction fetches are always one cycle per instruction; this only controls whether
    /// data reads and writes add the `WAITCNT` delay. Diagnostic tests turn it off to compare
    /// behaviour with a cycle-neutral bus.
    pub fn set_wait_states(&mut self, enabled: bool) {
        self.wait_states = enabled;
    }

    /// Whether data accesses charge wait states.
    #[must_use]
    pub const fn wait_states(&self) -> bool {
        self.wait_states
    }

    /// Reads a byte without advancing the clock or any timer. For diagnostics and tests.
    #[must_use]
    pub fn peek8(&self, address: u32) -> u8 {
        self.peek_memory(address, 1) as u8
    }

    /// Reads a halfword without advancing the clock. For diagnostics and tests.
    #[must_use]
    pub fn peek16(&self, address: u32) -> u16 {
        self.peek_memory(address, 2) as u16
    }

    /// Reads a word without advancing the clock. For diagnostics and tests.
    #[must_use]
    pub fn peek32(&self, address: u32) -> u32 {
        self.peek_memory(address, 4)
    }

    /// A side-effect-free memory read used by diagnostics; I/O registers read as zero.
    fn peek_memory(&self, address: u32, width: u32) -> u32 {
        let mut value = 0u32;
        for index in 0..width {
            let byte = match Region::of(address + index) {
                Some(Region::Ewram) => {
                    self.ewram[((address + index - 0x0200_0000) as usize) & 0x3_FFFF]
                }
                Some(Region::Iwram) => {
                    self.iwram[((address + index - 0x0300_0000) as usize) & 0x7FFF]
                }
                Some(Region::Palette) => {
                    self.palette[((address + index - 0x0500_0000) as usize) & 0x3FF]
                }
                Some(Region::Vram) => {
                    self.vram[((address + index - 0x0600_0000) as usize) % self.vram.len()]
                }
                Some(Region::Oam) => self.oam[((address + index - 0x0700_0000) as usize) & 0x3FF],
                Some(Region::CartridgeRom0 | Region::CartridgeRom1 | Region::CartridgeRom2) => {
                    let offset =
                        (((address + index) & 0x01FF_FFFF) as usize) & (self.rom.len() - 1);
                    self.rom[offset]
                }
                Some(Region::SaveMedia) => {
                    self.flash[self.flash_bank * FLASH_BANK_SIZE
                        + (((address + index - 0x0E00_0000) as usize) & (FLASH_BANK_SIZE - 1))]
                }
                _ => 0,
            };
            value |= u32::from(byte) << (index * 8);
        }
        value
    }

    /// Advances time by `instructions` and raises the display/timer events that elapsed.
    ///
    /// Basic blocks call this once with their instruction count; data accesses charge their
    /// own wait states through the bus accessors, so the caller does not have to know about
    /// them.
    pub fn advance(&mut self, instructions: u32) {
        self.cycles += u64::from(instructions);
        self.advance_timers(u64::from(instructions));
        self.sync_display();
    }

    /// Advances time by an explicit number of cycles without executing an instruction.
    ///
    /// Used by the BIOS wait calls (`Halt`, `IntrWait`) while the CPU is parked.
    pub fn advance_cycles(&mut self, cycles: u64) {
        self.cycles += cycles;
        self.advance_timers(cycles);
        self.sync_display();
    }

    /// Raises the scanline events that fell before the current cycle count.
    fn sync_display(&mut self) {
        loop {
            let line_start = self.absolute_line * CYCLES_PER_LINE;
            let hblank_at = line_start + HBLANK_START_CYCLE;
            if !self.hblank_done && self.cycles >= hblank_at {
                self.hblank_done = true;
                self.enter_hblank();
            }
            let next_line = line_start + CYCLES_PER_LINE;
            if self.cycles < next_line {
                return;
            }
            self.absolute_line += 1;
            self.line = (self.absolute_line % LINES_PER_FRAME) as u32;
            self.hblank_done = false;
            self.enter_line_start();
        }
    }

    /// Raises the events tied to entering a scanline.
    fn enter_line_start(&mut self) {
        let line = self.line;
        let dispstat = self.dispstat_stored();
        if line == VISIBLE_LINES as u32 {
            // Entering VBlank closes the frame and starts the VBlank-timed DMA channels.
            self.ppu.begin_vblank();
            self.frame_ready = Some(self.ppu.frame_index());
            if dispstat & 0x0008 != 0 {
                self.request_interrupt(0);
            }
            self.trigger_timed_dma(1);
        }
        // The VCount-match flag is edge-triggered: only a 0→1 transition requests an IRQ.
        let matched = u32::from(dispstat >> 8) == line;
        if matched && !self.vcount_matched && dispstat & 0x0020 != 0 {
            self.request_interrupt(2);
        }
        self.vcount_matched = matched;
    }

    /// Renders the visible part of a line and fires its HBlank services.
    ///
    /// HBlank interrupts fire on every line, including the hidden VBlank lines, as the
    /// hardware does; HBlank DMA only runs on visible lines.
    fn enter_hblank(&mut self) {
        let line = self.line;
        let visible = line < VISIBLE_LINES as u32;
        if visible {
            self.ppu
                .render_scanline(line, &self.io, &self.palette, &self.vram, &self.oam);
        }
        let dispstat = self.dispstat_stored();
        if dispstat & 0x0010 != 0 {
            self.request_interrupt(1);
        }
        if visible {
            self.trigger_timed_dma(2);
        }
    }

    /// Runs every armed DMA channel with the given start timing.
    fn trigger_timed_dma(&mut self, timing: u8) {
        for channel in 0..4 {
            if self.dma[channel].armed && self.dma[channel].timing == timing {
                self.run_dma(channel);
                if !self.dma[channel].repeat {
                    self.dma[channel].armed = false;
                }
            }
        }
    }

    /// Raises the interrupt requests tied to entering a scanline.
    pub fn request_interrupt(&mut self, bit: u16) {
        self.interrupt_flags |= 1 << bit;
    }

    /// `DISPSTAT` enable bits as last written (bits 3–5 and the VCount setting).
    fn dispstat_stored(&self) -> u16 {
        u16::from_le_bytes([self.io[0x04], self.io[0x05]]) & 0xFFF8
    }

    /// `DISPSTAT` as read back: stored enable/setting bits plus the live status bits.
    fn dispstat(&self) -> u16 {
        let stored = self.dispstat_stored();
        let mut status = 0;
        // The VBlank flag covers lines 160–226; it is already clear on line 227.
        if (160..=226).contains(&self.line) {
            status |= 1;
        }
        if self.hblank_done {
            status |= 2;
        }
        if self.vcount_matched {
            status |= 4;
        }
        stored | status
    }

    /// Advances the timers, honouring prescalers, cascades, reloads and overflow IRQs.
    fn advance_timers(&mut self, delta_cycles: u64) {
        let mut cascade_ticks = [0u64; 4];
        for index in 0..4 {
            let base = 0x100 + index * 4;
            let reload = u16::from_le_bytes([self.io[base], self.io[base + 1]]) as u32;
            let control = u16::from_le_bytes([self.io[base + 2], self.io[base + 3]]);
            let enabled = control & 0x0080 != 0;
            if !enabled {
                let timer = &mut self.timers[index];
                timer.enabled = false;
                timer.pending = 0;
                continue;
            }
            let cascade = index > 0 && control & 0x0004 != 0;
            let ticks = if cascade {
                cascade_ticks[index]
            } else {
                let prescaler = match control & 0x0003 {
                    0 => 1,
                    1 => 64,
                    2 => 256,
                    _ => 1024,
                };
                let timer = &mut self.timers[index];
                timer.pending += delta_cycles;
                let ticks = timer.pending / prescaler;
                timer.pending %= prescaler;
                ticks
            };
            let timer = &mut self.timers[index];
            if !timer.enabled {
                timer.enabled = true;
                timer.counter = reload;
                timer.pending = 0;
            }
            if ticks == 0 {
                continue;
            }
            let mut value = timer.counter + ticks as u32;
            let mut overflows = 0u64;
            while value > 0xFFFF {
                value = reload + (value - 0x1_0000);
                overflows += 1;
            }
            timer.counter = value;
            if overflows == 0 {
                continue;
            }
            if control & 0x0040 != 0 {
                self.request_interrupt(3 + index as u16);
            }
            if index < 3 {
                cascade_ticks[index + 1] += overflows;
            }
        }
    }

    // -- memory -------------------------------------------------------------------------

    /// Reads one byte from the address space.
    pub fn read8(&mut self, address: u32) -> u8 {
        self.charge_access(address, 1);
        self.read8_raw(address)
    }

    /// Reads a little-endian halfword. Unaligned halfword loads return the rotated value,
    /// as the ARM7TDMI does.
    pub fn read16(&mut self, address: u32) -> u16 {
        self.charge_access(address, 2);
        self.read16_raw(address)
    }

    /// Reads a little-endian word. Unaligned word loads return the rotated word, as the
    /// ARM7TDMI does. Word reads from the I/O window go through the 16-bit handlers so
    /// generated registers such as `VCOUNT` and the paired DMA registers read correctly.
    pub fn read32(&mut self, address: u32) -> u32 {
        self.charge_access(address, 4);
        self.read32_raw(address)
    }

    /// Writes one byte to the address space.
    pub fn write8(&mut self, address: u32, value: u8) {
        self.charge_access(address, 1);
        self.write8_raw(address, value);
    }

    /// Writes a little-endian halfword. Unaligned stores are aligned down, as on ARMv4.
    pub fn write16(&mut self, address: u32, value: u16) {
        self.charge_access(address, 2);
        self.write16_raw(address, value);
    }

    /// Writes a little-endian word. Unaligned stores are aligned down, as on ARMv4.
    ///
    /// Word writes into the I/O window are split into the two 16-bit register writes they
    /// are on the hardware; games rely on that for paired registers such as the DMA
    /// control/count pair, where the second half starts the transfer.
    pub fn write32(&mut self, address: u32, value: u32) {
        self.charge_access(address, 4);
        self.write32_raw(address, value);
    }

    /// Accounts the wait states of one data access.
    ///
    /// Instruction fetches are counted as one cycle per instruction by [`Bus::advance`]; a
    /// data access adds the `WAITCNT` delay of the region it touches. DMA transfers run with
    /// their own timing, so they are exempt.
    fn charge_access(&mut self, address: u32, units: u64) {
        if self.dma_running || units == 0 || !self.wait_states {
            return;
        }
        let cost = self.access_cost(address, units);
        if cost == 0 {
            return;
        }
        self.cycles += cost;
        self.advance_timers(cost);
    }

    /// Wait-state cost of `units` 16-bit accesses at `address`.
    fn access_cost(&self, address: u32, units: u64) -> u64 {
        let waitcnt = u16::from_le_bytes([self.io[0x204], self.io[0x205]]);
        let per_unit = match Region::of(address) {
            Some(Region::Ewram) => 2,
            Some(Region::CartridgeRom0) => {
                u64::from((waitcnt >> 2) & 0x0003)
                    + if units > 1 {
                        u64::from((waitcnt >> 4) & 0x0001)
                    } else {
                        0
                    }
            }
            Some(Region::CartridgeRom1) => {
                u64::from((waitcnt >> 5) & 0x0003)
                    + if units > 1 {
                        u64::from((waitcnt >> 7) & 0x0001)
                    } else {
                        0
                    }
            }
            Some(Region::CartridgeRom2) => {
                u64::from((waitcnt >> 8) & 0x0003)
                    + if units > 1 {
                        u64::from((waitcnt >> 10) & 0x0001)
                    } else {
                        0
                    }
            }
            Some(Region::SaveMedia) => u64::from(waitcnt & 0x0003),
            _ => 0,
        };
        // A 32-bit access is two 16-bit bus cycles; 8-bit accesses still use one bus cycle.
        let units = units.div_ceil(2);
        per_unit * units
    }

    /// The cartridge GPIO data register with the RTC's `SIO` line folded in.
    fn gpio_data_value(&self) -> u16 {
        let mut value = self.gpio_data;
        if self.gpio_direction & 0x02 == 0 {
            value = (value & !0x02) | (u16::from(self.rtc.sio()) << 1);
        }
        value
    }

    fn read_gpio16(&self, address: u32) -> Option<u16> {
        match address.checked_sub(0x0800_00C4)? {
            0 if self.gpio_control & 1 != 0 => Some(self.gpio_data_value()),
            2 if self.gpio_control & 1 != 0 => Some(self.gpio_direction),
            4 => Some(self.gpio_control),
            _ => None,
        }
    }

    fn read_gpio8(&self, address: u32) -> Option<u8> {
        let offset = address.checked_sub(0x0800_00C4)?;
        if offset >= 6 {
            return None;
        }
        let aligned = address & !1;
        let value = self.read_gpio16(aligned)?;
        Some(if address & 1 == 0 {
            value as u8
        } else {
            (value >> 8) as u8
        })
    }

    fn write_gpio8(&mut self, address: u32, value: u8) -> bool {
        let Some(offset) = address.checked_sub(0x0800_00C4) else {
            return false;
        };
        if offset >= 6 {
            return false;
        }
        let aligned = address & !1;
        let mut word = self.read_gpio16(aligned).unwrap_or(0);
        if address & 1 == 0 {
            word = (word & 0xFF00) | u16::from(value);
        } else {
            word = (word & 0x00FF) | (u16::from(value) << 8);
        }
        self.write_gpio16(aligned, word)
    }

    fn write_gpio16(&mut self, address: u32, value: u16) -> bool {
        let Some(offset) = address.checked_sub(0x0800_00C4) else {
            return false;
        };
        match offset {
            0 => {
                if self.gpio_control & 1 != 0 {
                    self.gpio_data = value;
                    self.rtc.write_gpio(value, self.cycles);
                }
                true
            }
            2 => {
                if self.gpio_control & 1 != 0 {
                    self.gpio_direction = value;
                }
                true
            }
            4 => {
                self.gpio_control = value;
                true
            }
            _ => false,
        }
    }

    fn read8_raw(&mut self, address: u32) -> u8 {
        if let Some(value) = self.read_gpio8(address) {
            return value;
        }
        // Internal work RAM mirrors across its whole 16 MiB window, not only the region
        // declared in the memory map; real code relies on that.
        if (0x0200_0000..0x0300_0000).contains(&address) {
            return self.ewram[(address & 0x3_FFFF) as usize];
        }
        if (0x0300_0000..0x0400_0000).contains(&address) {
            return self.iwram[(address & 0x7FFF) as usize];
        }
        match Region::of(address) {
            Some(Region::Bios) => 0,
            Some(Region::Ewram) => self.ewram[((address - 0x0200_0000) as usize) & 0x3_FFFF],
            Some(Region::Iwram) => self.iwram[((address - 0x0300_0000) as usize) & 0x7FFF],
            Some(Region::Io) => self.read_io8(address - 0x0400_0000),
            Some(Region::Palette) => self.palette[((address - 0x0500_0000) as usize) & 0x3FF],
            Some(Region::Vram) => self.vram[((address - 0x0600_0000) as usize) % self.vram.len()],
            Some(Region::Oam) => self.oam[((address - 0x0700_0000) as usize) & 0x3FF],
            Some(Region::CartridgeRom0 | Region::CartridgeRom1 | Region::CartridgeRom2) => {
                let offset = ((address & 0x01FF_FFFF) as usize) & (self.rom.len() - 1);
                self.rom[offset]
            }
            Some(Region::SaveMedia) => self.read_flash(address - 0x0E00_0000),
            None => 0,
        }
    }

    fn read16_raw(&mut self, address: u32) -> u16 {
        if let Some(value) = self.read_gpio16(address) {
            return value;
        }
        if matches!(Region::of(address), Some(Region::Io)) {
            return self.read_io16(address - 0x0400_0000);
        }
        let aligned = address & !1;
        let value = u16::from_le_bytes([
            self.read8_raw(aligned),
            self.read8_raw(aligned.wrapping_add(1)),
        ]);
        if address & 1 != 0 {
            value.rotate_right(8)
        } else {
            value
        }
    }

    fn read32_raw(&mut self, address: u32) -> u32 {
        if address & 1 == 0 {
            if let (Some(low), Some(high)) = (
                self.read_gpio16(address),
                self.read_gpio16(address.wrapping_add(2)),
            ) {
                return u32::from(low) | (u32::from(high) << 16);
            }
        }
        if matches!(Region::of(address), Some(Region::Io)) && address & 3 == 0 {
            let low = u32::from(self.read_io16(address - 0x0400_0000));
            let high = u32::from(self.read_io16(address - 0x0400_0000 + 2));
            return low | (high << 16);
        }
        let aligned = address & !3;
        let mut bytes = [0u8; 4];
        for (index, byte) in bytes.iter_mut().enumerate() {
            *byte = self.read8_raw(aligned.wrapping_add(index as u32));
        }
        let value = u32::from_le_bytes(bytes);
        if address & 3 != 0 {
            value.rotate_right((address & 3) * 8)
        } else {
            value
        }
    }

    fn write8_raw(&mut self, address: u32, value: u8) {
        if self.write_gpio8(address, value) {
            return;
        }
        if (0x0200_0000..0x0300_0000).contains(&address) {
            self.ewram[(address & 0x3_FFFF) as usize] = value;
            return;
        }
        if (0x0300_0000..0x0400_0000).contains(&address) {
            self.iwram[(address & 0x7FFF) as usize] = value;
            return;
        }
        match Region::of(address) {
            Some(Region::Ewram) => {
                let index = ((address - 0x0200_0000) as usize) & 0x3_FFFF;
                self.ewram[index] = value;
            }
            Some(Region::Iwram) => {
                let index = ((address - 0x0300_0000) as usize) & 0x7FFF;
                self.iwram[index] = value;
            }
            Some(Region::Io) => self.write_io8(address - 0x0400_0000, value),
            Some(Region::Palette) => {
                let index = ((address - 0x0500_0000) as usize) & 0x3FF;
                self.palette[index] = value;
            }
            Some(Region::Vram) => {
                let index = ((address - 0x0600_0000) as usize) % self.vram.len();
                self.vram[index] = value;
            }
            Some(Region::Oam) => {
                let index = ((address - 0x0700_0000) as usize) & 0x3FF;
                self.oam[index] = value;
            }
            Some(Region::SaveMedia) => self.write_flash(address - 0x0E00_0000, value),
            // Writes to ROM and unmapped space are ignored, as on the hardware.
            _ => {}
        }
    }

    fn write16_raw(&mut self, address: u32, value: u16) {
        if self.write_gpio16(address, value) {
            return;
        }
        if matches!(Region::of(address), Some(Region::Io)) {
            self.write_io16(address - 0x0400_0000, value);
            return;
        }
        let aligned = address & !1;
        let bytes = value.to_le_bytes();
        self.write8_raw(aligned, bytes[0]);
        self.write8_raw(aligned.wrapping_add(1), bytes[1]);
    }

    fn write32_raw(&mut self, address: u32, value: u32) {
        if address & 1 == 0 && self.write_gpio16(address, value as u16) {
            self.write_gpio16(address.wrapping_add(2), (value >> 16) as u16);
            return;
        }
        if matches!(Region::of(address), Some(Region::Io)) {
            // ARMv4 word stores ignore the low address bits; align before splitting so an
            // unaligned store cannot land on an odd (and therefore different) register.
            let aligned = address & !3;
            let offset = aligned - 0x0400_0000;
            self.write_io16(offset, value as u16);
            self.write_io16(offset + 2, (value >> 16) as u16);
            return;
        }
        let aligned = address & !3;
        let bytes = value.to_le_bytes();
        for (index, byte) in bytes.iter().enumerate() {
            self.write8_raw(aligned.wrapping_add(index as u32), *byte);
        }
    }

    // -- I/O window ---------------------------------------------------------------------

    fn read_io8(&mut self, offset: u32) -> u8 {
        let offset = offset as usize;
        if offset == 0x0006 || offset == 0x0007 {
            // VCOUNT is generated, not stored.
            let vcount = self.vcount();
            return if offset == 0x0006 {
                (vcount & 0xFF) as u8
            } else {
                ((vcount >> 8) & 0xFF) as u8
            };
        }
        if offset == 0x0004 || offset == 0x0005 {
            let dispstat = self.dispstat();
            return if offset == 0x0004 {
                (dispstat & 0xFF) as u8
            } else {
                ((dispstat >> 8) & 0xFF) as u8
            };
        }
        *self.io.get(offset).unwrap_or(&0)
    }

    fn read_io16(&mut self, offset: u32) -> u16 {
        match offset {
            // VCOUNT.
            0x0006 => self.vcount() as u16,
            // DISPSTAT: stored enable bits plus live status.
            0x0004 => self.dispstat(),
            // KEYINPUT.
            0x0130 => self.keyinput,
            // IF.
            0x0202 => self.interrupt_flags,
            // BG2X/BG2Y and BG3X/BG3Y internal reference points.
            0x0028 => self.ppu.read_affine_reference(0, 0, false),
            0x002A => self.ppu.read_affine_reference(0, 0, true),
            0x002C => self.ppu.read_affine_reference(0, 1, false),
            0x002E => self.ppu.read_affine_reference(0, 1, true),
            0x0038 => self.ppu.read_affine_reference(1, 0, false),
            0x003A => self.ppu.read_affine_reference(1, 0, true),
            0x003C => self.ppu.read_affine_reference(1, 1, false),
            0x003E => self.ppu.read_affine_reference(1, 1, true),
            // Timer counters.
            0x0100 | 0x0104 | 0x0108 | 0x010C => {
                let index = ((offset - 0x0100) / 4) as usize;
                let timer = &self.timers[index];
                (timer.counter & 0xFFFF) as u16
            }
            // Everything else is plain storage.
            _ => {
                let low = *self.io.get(offset as usize).unwrap_or(&0);
                let high = *self.io.get(offset as usize + 1).unwrap_or(&0);
                u16::from_le_bytes([low, high])
            }
        }
    }

    fn read_flash(&mut self, offset: u32) -> u8 {
        let offset = offset as usize;
        match self.flash_command {
            FlashCommand::ReadId => match offset & 0xFFFF {
                0 => 0x62,
                1 => 0x13,
                _ => 0xFF,
            },
            _ => {
                let index = self.flash_bank * FLASH_BANK_SIZE + (offset & (FLASH_BANK_SIZE - 1));
                self.flash[index]
            }
        }
    }

    /// Erases the 4 KiB sector containing `offset` in the selected bank.
    fn erase_sector(&mut self, offset: usize) {
        let index = self.flash_bank * FLASH_BANK_SIZE + (offset & (FLASH_BANK_SIZE - 1));
        let sector = index & !0xFFF;
        let end = (sector + 0x1000).min(self.flash.len());
        self.flash[sector..end].fill(0xFF);
        self.flash_dirty = true;
        self.note_flash_write();
    }

    fn note_flash_write(&self) {
        self.flash_write_epoch.fetch_add(1, Ordering::Relaxed);
    }

    fn write_flash(&mut self, offset: u32, value: u8) {
        let offset = offset as usize;
        // Only the two unlock addresses carry commands.
        let command_address = (offset & 0xFFFF) as u16;
        match self.flash_command {
            FlashCommand::ReadId => {
                if value == 0xF0 {
                    self.flash_command = FlashCommand::Idle;
                }
            }
            FlashCommand::Bank => {
                self.flash_bank = usize::from(value & 1);
                self.flash_command = FlashCommand::Idle;
            }
            FlashCommand::Program => {
                let index = self.flash_bank * FLASH_BANK_SIZE + (offset & (FLASH_BANK_SIZE - 1));
                // Programming can only clear bits in NOR flash.
                self.flash[index] &= value;
                self.flash_dirty = true;
                self.note_flash_write();
                self.flash_command = FlashCommand::Idle;
            }
            FlashCommand::Erase => {
                if command_address == 0x5555 && value == 0xAA {
                    self.flash_command = FlashCommand::EraseUnlock1;
                } else if value == 0x30 {
                    self.erase_sector(offset);
                    self.flash_command = FlashCommand::Idle;
                } else if value == 0x10 {
                    self.flash.fill(0xFF);
                    self.flash_dirty = true;
                    self.note_flash_write();
                    self.flash_command = FlashCommand::Idle;
                } else {
                    self.flash_command = FlashCommand::Idle;
                }
            }
            FlashCommand::EraseUnlock1 => {
                self.flash_command = if command_address == 0x2AAA && value == 0x55 {
                    FlashCommand::EraseUnlock2
                } else {
                    FlashCommand::Idle
                };
            }
            FlashCommand::EraseUnlock2 => {
                if value == 0x30 {
                    self.erase_sector(offset);
                } else if value == 0x10 {
                    self.flash.fill(0xFF);
                    self.flash_dirty = true;
                }
                self.flash_command = FlashCommand::Idle;
            }
            FlashCommand::Unlock1 => {
                if command_address == 0x2AAA && value == 0x55 {
                    self.flash_command = FlashCommand::Unlock2;
                } else {
                    self.flash_command = FlashCommand::Idle;
                }
            }
            FlashCommand::Unlock2 => {
                self.flash_command = match value {
                    0x90 => FlashCommand::ReadId,
                    0x80 => FlashCommand::Erase,
                    0xB0 => FlashCommand::Bank,
                    0xA0 => FlashCommand::Program,
                    0xF0 => FlashCommand::Idle,
                    _ => FlashCommand::Idle,
                };
            }
            FlashCommand::Idle => {
                if command_address == 0x5555 && value == 0xAA {
                    self.flash_command = FlashCommand::Unlock1;
                } else if value == 0xF0 {
                    self.flash_command = FlashCommand::Idle;
                }
            }
        }
    }

    fn write_io8(&mut self, offset: u32, value: u8) {
        let offset = offset as usize;
        if offset < self.io.len() {
            self.io[offset] = value;
        }
    }

    fn write_io16(&mut self, offset: u32, value: u16) {
        match offset {
            // VCOUNT is read-only.
            0x0006 => {}
            // DISPSTAT keeps its status bits read-only. Writing LYC re-evaluates the match
            // immediately, and a 0→1 transition can raise the VCount interrupt at once.
            0x0004 => {
                let stored = value & 0xFFF8;
                self.io[0x04..0x06].copy_from_slice(&stored.to_le_bytes());
                let matched = u32::from(stored >> 8) == self.line;
                if matched && !self.vcount_matched && stored & 0x0020 != 0 {
                    self.request_interrupt(2);
                }
                self.vcount_matched = matched;
            }
            // KEYINPUT is read-only; KEYCNT enables and configures the keypad IRQ.
            0x0130 => {}
            0x0132 => {
                self.io[0x32..0x34].copy_from_slice(&value.to_le_bytes());
                self.update_keypad_interrupt();
            }
            // Writing one to an IF bit acknowledges it.
            0x0202 => self.interrupt_flags &= !value,
            // BG2/BG3 affine reference points.
            0x0028 => self.ppu.write_affine_reference(0, 0, false, value),
            0x002A => self.ppu.write_affine_reference(0, 0, true, value),
            0x002C => self.ppu.write_affine_reference(0, 1, false, value),
            0x002E => self.ppu.write_affine_reference(0, 1, true, value),
            0x0038 => self.ppu.write_affine_reference(1, 0, false, value),
            0x003A => self.ppu.write_affine_reference(1, 0, true, value),
            0x003C => self.ppu.write_affine_reference(1, 1, false, value),
            0x003E => self.ppu.write_affine_reference(1, 1, true, value),
            // DMA control: an enabled channel starts immediately or arms for a trigger.
            0x00BA => self.write_dma_control(0, value),
            0x00C6 => self.write_dma_control(1, value),
            0x00D2 => self.write_dma_control(2, value),
            0x00DE => self.write_dma_control(3, value),
            // Timer low words change the reload value; they only disturb the counter while the
            // timer is stopped.
            0x0100 | 0x0104 | 0x0108 | 0x010C => {
                let index = ((offset - 0x0100) / 4) as usize;
                self.io[offset as usize..offset as usize + 2].copy_from_slice(&value.to_le_bytes());
                if !self.timers[index].enabled {
                    self.timers[index].counter = u32::from(value);
                }
            }
            // Timer control: a 0→1 transition of the enable bit reloads the counter.
            0x0102 | 0x0106 | 0x010A | 0x010E => {
                let index = ((offset - 0x0102) / 4) as usize;
                let was_enabled = self.timers[index].enabled;
                self.io[offset as usize..offset as usize + 2].copy_from_slice(&value.to_le_bytes());
                let enable = value & 0x0080 != 0;
                if enable && !was_enabled {
                    let low = u16::from_le_bytes([
                        self.io[0x100 + index * 4],
                        self.io[0x101 + index * 4],
                    ]);
                    self.timers[index].counter = u32::from(low);
                    self.timers[index].pending = 0;
                }
                self.timers[index].enabled = enable;
            }
            _ => {
                if offset as usize + 1 < self.io.len() {
                    self.io[offset as usize..offset as usize + 2]
                        .copy_from_slice(&value.to_le_bytes());
                }
            }
        }
    }

    /// Handles a write to a `DMAxCNT` register: starts it, arms it or disables it.
    fn write_dma_control(&mut self, channel: usize, value: u16) {
        let base = 0x00B0 + channel * 12;
        self.io[base + 10..base + 12].copy_from_slice(&value.to_le_bytes());
        if value & 0x8000 == 0 {
            self.dma[channel] = DmaChannel::default();
            return;
        }
        let timing = ((value >> 12) & 3) as u8;
        let repeat = value & 0x0200 != 0;
        self.dma[channel] = DmaChannel {
            armed: timing != 0,
            repeat,
            timing,
        };
        if timing == 0 {
            // Immediate transfers run when the control register is written.
            self.run_dma(channel);
            self.dma[channel].armed = false;
        } else if timing == 3 {
            // Special timing: channel 1/2 serve the sound FIFOs, channel 3 video capture.
            // The FIFO path is driven by the sound engine (M7); nothing to arm here yet.
            self.dma[channel].armed = false;
        }
    }

    /// Runs one DMA transfer using the registers as they currently are.
    fn run_dma(&mut self, channel: usize) {
        if self.dma_running {
            return;
        }
        let base = 0x00B0 + channel * 12;
        let source = u32::from_le_bytes(self.io[base..base + 4].try_into().unwrap_or([0; 4]));
        let destination =
            u32::from_le_bytes(self.io[base + 4..base + 8].try_into().unwrap_or([0; 4]));
        let raw_count = u16::from_le_bytes([self.io[base + 8], self.io[base + 9]]);
        let control = u16::from_le_bytes([self.io[base + 10], self.io[base + 11]]);
        let count = if channel == 3 {
            if raw_count == 0 {
                0x1_0000usize
            } else {
                usize::from(raw_count)
            }
        } else {
            let units = raw_count & 0x3FFF;
            if units == 0 {
                0x4000usize
            } else {
                usize::from(units)
            }
        };
        let unit = if control & 0x0400 != 0 { 4 } else { 2 };
        let word = unit == 4;

        // Source and destination address control: 0 increment, 1 decrement, 2 fixed.
        let destination_step = step_for((control >> 5) & 0x3, unit);
        let source_step = step_for((control >> 7) & 0x3, unit);

        let address_mask = if channel == 3 {
            0x0FFF_FFFF
        } else {
            0x07FF_FFFF
        };
        let mut source = source & address_mask & !(unit as u32 - 1);
        let mut destination = destination & address_mask & !(unit as u32 - 1);

        self.dma_running = true;
        for _ in 0..count {
            if word {
                let data = self.read32_raw(source);
                self.write32_raw(destination, data);
            } else {
                let data = self.read16_raw(source);
                self.write16_raw(destination, data);
            }
            source = apply_step(source, source_step);
            destination = apply_step(destination, destination_step);
        }
        self.dma_running = false;

        let repeat = control & 0x0200 != 0 && (control >> 12) & 3 != 0;
        if !repeat {
            // Without repeat the hardware auto-clears the enable bit at the end of the
            // transfer. The address and count registers keep their programmed values.
            let stored = control & 0x7FFF;
            self.io[base + 10..base + 12].copy_from_slice(&stored.to_le_bytes());
        }
        if control & 0x4000 != 0 {
            self.request_interrupt(8 + channel as u16);
        }
    }
}

/// Address step for a DMA address-control field.
const fn step_for(control: u16, unit: usize) -> i64 {
    match control & 0x3 {
        0 | 3 => unit as i64,
        1 => -(unit as i64),
        _ => 0,
    }
}

/// Applies a signed step to an address.
const fn apply_step(address: u32, step: i64) -> u32 {
    if step >= 0 {
        address.wrapping_add(step as u32)
    } else {
        address.wrapping_sub((-step) as u32)
    }
}

#[cfg(test)]
mod tests {
    use super::{Bus, IRQ_KEYPAD, KEY_A, KEY_B, KEY_MASK, KEY_START};
    use std::sync::atomic::Ordering;

    fn bus() -> Bus {
        let mut rom = vec![0u8; 0x1_0000];
        rom[..4].copy_from_slice(&0xEA00_007Fu32.to_le_bytes());
        Bus::new(rom)
    }

    #[test]
    fn rom_appears_in_all_three_mirrors() {
        let mut bus = bus();
        assert_eq!(bus.read32(0x0800_0000), 0xEA00_007F);
        assert_eq!(bus.read32(0x0A00_0000), 0xEA00_007F);
        assert_eq!(bus.read32(0x0C00_0000), 0xEA00_007F);
    }

    #[test]
    fn work_ram_round_trips_and_mirrors() {
        let mut bus = bus();
        bus.write32(0x0200_0010, 0xDEAD_BEEF);
        assert_eq!(bus.read32(0x0200_0010), 0xDEAD_BEEF);
        // EWRAM is 256 KiB, so the next 256 KiB window mirrors it.
        assert_eq!(bus.read32(0x0204_0010), 0xDEAD_BEEF);

        bus.write8(0x0300_0001, 0x42);
        assert_eq!(bus.read8(0x0300_0001), 0x42);
        assert_eq!(bus.read8(0x0300_8001), 0x42, "IWRAM mirrors every 32 KiB");
    }

    #[test]
    fn unaligned_loads_rotate_like_the_arm7tdmi() {
        let mut bus = bus();
        bus.write32(0x0200_0000, 0x1122_3344);
        assert_eq!(bus.read32(0x0200_0002), 0x3344_1122);
        assert_eq!(bus.read16(0x0200_0001), 0x4433);
    }

    #[test]
    fn interrupt_flags_are_write_one_to_clear() {
        let mut bus = bus();
        bus.request_interrupt(0);
        assert_eq!(bus.interrupt_flags(), 1);
        bus.write16(0x0400_0202, 0x0001);
        assert_eq!(bus.interrupt_flags(), 0);
    }

    #[test]
    fn vcount_advances_with_cycles() {
        let mut bus = bus();
        assert_eq!(bus.vcount(), 0);
        bus.advance(1232);
        assert_eq!(bus.vcount(), 1);
        bus.advance(1232 * 159);
        assert!(bus.in_vblank(), "line 160 starts vertical blank");
        assert_eq!(
            bus.interrupt_flags() & 1,
            0,
            "VBlank IRQ needs DISPSTAT bit 3"
        );
    }

    #[test]
    fn vblank_interrupt_honours_dispstat_enable() {
        let mut bus = bus();
        bus.write16(0x0400_0004, 0x0008);
        bus.advance(1232 * 160);
        assert_eq!(bus.vcount(), 160);
        assert_eq!(bus.interrupt_flags() & 1, 1, "VBlank request");
        // VCOUNT match and its interrupt.
        bus.write16(0x0400_0004, 0x0008 | 0x0020 | (200 << 8));
        bus.advance(1232 * 40);
        assert_eq!(bus.interrupt_flags() & 4, 4, "VCount request");
    }

    #[test]
    fn hblank_interrupt_fires_once_per_visible_line() {
        let mut bus = bus();
        bus.write16(0x0400_0004, 0x0010);
        bus.advance(1006);
        assert_eq!(bus.interrupt_flags() & 2, 2);
        bus.write16(0x0400_0202, 2);
        bus.advance(226);
        assert_eq!(bus.interrupt_flags() & 2, 0, "no second HBlank in one line");
        bus.advance(1232 - 226);
        assert_eq!(bus.interrupt_flags() & 2, 2, "next line's HBlank");
    }

    #[test]
    fn immediate_dma_copies_and_clears_enable() {
        let mut bus = bus();
        for index in 0..4u32 {
            bus.write32(0x0300_0000 + index * 4, 0x1111_0000 + index);
        }
        bus.write32(0x0400_00D4, 0x0300_0000); // DMA3 source
        bus.write32(0x0400_00D8, 0x0200_0000); // DMA3 destination
        bus.write16(0x0400_00DC, 4); // four units
        bus.write16(0x0400_00DE, 0x8000 | 0x0400); // enable, 32-bit
        assert_eq!(bus.read32(0x0200_0000), 0x1111_0000);
        assert_eq!(bus.read32(0x0200_000C), 0x1111_0003);
        assert_eq!(bus.read16(0x0400_00DE) & 0x8000, 0, "enable bit clears");
    }

    #[test]
    fn word_writes_to_paired_io_registers_start_dma() {
        let mut bus = bus();
        // The boot code writes SAD/DAD/CNT_L/CNT_H as one 32-bit store to DMA3's
        // count/control pair; the high half must be a real register write.
        bus.write32(0x0200_0000, 0xCAFE_BABE);
        bus.write32(0x0400_00D4, 0x0200_0000);
        bus.write32(0x0400_00D8, 0x0300_0000);
        bus.write32(0x0400_00DC, 0x8400_0001); // enable, 32-bit, one unit
        assert_eq!(bus.read32(0x0300_0000), 0xCAFE_BABE);
        assert_eq!(bus.read16(0x0400_00DE) & 0x8000, 0);
    }

    #[test]
    fn unaligned_word_writes_to_io_align_down() {
        let mut bus = bus();
        bus.write32(0x0200_0000, 0x1234_5678);
        bus.write32(0x0400_00D4, 0x0200_0000);
        bus.write32(0x0400_00D8, 0x0300_0000);
        // One byte past the register pair: ARMv4 aligns the store down to 0xDC.
        bus.write32(0x0400_00DD, 0x8400_0001);
        assert_eq!(bus.read32(0x0300_0000), 0x1234_5678);
        assert_eq!(bus.read16(0x0400_00DE) & 0x8000, 0);
    }

    #[test]
    fn vblank_timed_dma_runs_at_the_vblank_boundary_and_repeats() {
        let mut bus = bus();
        for index in 0..4u32 {
            bus.write16(0x0300_0000 + index * 2, 0x1000 + index as u16);
            bus.write16(0x0300_0010 + index * 2, 0x2000 + index as u16);
        }
        // Channel 0: 4 halfwords, VBlank timing, repeat.
        bus.write32(0x0400_00B0, 0x0300_0000);
        bus.write32(0x0400_00B4, 0x0200_0000);
        bus.write16(0x0400_00B8, 4);
        bus.write16(0x0400_00BA, 0x8000 | 0x0200 | 0x1000);
        assert_eq!(bus.read16(0x0200_0000), 0, "not copied before VBlank");
        bus.advance(1232 * 160);
        assert_eq!(bus.read16(0x0200_0000), 0x1000);
        assert_eq!(bus.read16(0x0200_0006), 0x1003);
        assert_eq!(
            bus.read16(0x0400_00BA) & 0x8000,
            0x8000,
            "repeat stays armed"
        );
        // The next frame copies again from the reloaded source.
        bus.advance(1232 * 228);
        assert_eq!(bus.read16(0x0200_0000), 0x1000);
    }

    #[test]
    fn flash_starts_erased_and_answers_the_id_command() {
        let mut bus = bus();
        assert_eq!(bus.read8(0x0E00_0000), 0xFF);
        bus.write8(0x0E00_5555, 0xAA);
        bus.write8(0x0E00_2AAA, 0x55);
        bus.write8(0x0E00_5555, 0x90);
        assert_eq!(bus.read8(0x0E00_0000), 0x62);
        assert_eq!(bus.read8(0x0E00_0001), 0x13);
        bus.write8(0x0E00_0000, 0xF0);
        assert_eq!(bus.read8(0x0E00_0000), 0xFF);
    }

    #[test]
    fn timers_count_with_their_prescaler() {
        let mut bus = bus();
        bus.write16(0x0400_0100, 0); // reload
        bus.write16(0x0400_0102, 0x0080); // enable, prescaler 1
        bus.advance(10);
        assert_eq!(bus.read16(0x0400_0100), 10);
    }

    #[test]
    fn cascaded_timers_increment_on_overflow() {
        let mut bus = bus();
        // Timer 0 overflows every 4 ticks (reload 0xFFFC), timer 1 cascades from it.
        bus.write16(0x0400_0100, 0xFFFC);
        bus.write16(0x0400_0102, 0x0080);
        bus.write16(0x0400_0104, 0);
        bus.write16(0x0400_0106, 0x0080 | 0x0004);
        bus.advance(4);
        assert_eq!(
            bus.read16(0x0400_0100),
            0xFFFC,
            "overflow reloads the timer"
        );
        assert_eq!(bus.read16(0x0400_0104), 1, "one cascade tick");
    }

    #[test]
    fn timer_overflow_requests_its_interrupt() {
        let mut bus = bus();
        bus.write16(0x0400_0100, 0xFFFF);
        bus.write16(0x0400_0102, 0x0080 | 0x0040);
        bus.advance(1);
        assert_eq!(bus.interrupt_flags() & (1 << 3), 1 << 3);
    }

    #[test]
    fn keypad_is_active_low_and_keycnt_raises_the_key_irq() {
        let mut bus = bus();
        assert_eq!(bus.read16(0x0400_0130), KEY_MASK);
        assert_eq!(bus.pressed_keys(), 0);
        bus.set_keypad(KEY_START);
        assert_eq!(bus.read16(0x0400_0130), KEY_MASK & !KEY_START);
        assert_eq!(bus.pressed_keys(), KEY_START);

        // OR mode, Start selected, IRQ enabled.
        bus.write16(0x0400_0132, 0x4000 | KEY_START);
        assert_eq!(bus.interrupt_flags() & (1 << IRQ_KEYPAD), 1 << IRQ_KEYPAD);
        bus.acknowledge_interrupts(1 << IRQ_KEYPAD);
        assert_eq!(bus.interrupt_flags() & (1 << IRQ_KEYPAD), 0);

        // Releasing Start and pressing a key outside the mask must not retrigger it.
        bus.set_keypad(KEY_A);
        assert_eq!(bus.interrupt_flags() & (1 << IRQ_KEYPAD), 0);
    }

    #[test]
    fn keycnt_and_mode_needs_every_selected_key() {
        let mut bus = bus();
        // AND mode, A+B selected, IRQ enabled.
        bus.write16(0x0400_0132, 0x8000 | 0x4000 | KEY_A | KEY_B);
        assert_eq!(bus.interrupt_flags() & (1 << IRQ_KEYPAD), 0);
        bus.set_keypad(KEY_A);
        assert_eq!(bus.interrupt_flags() & (1 << IRQ_KEYPAD), 0);
        bus.set_keypad(KEY_A | KEY_B);
        assert_eq!(bus.interrupt_flags() & (1 << IRQ_KEYPAD), 1 << IRQ_KEYPAD);
    }

    #[test]
    fn framebuffer_starts_black_and_a_frame_completes_at_vblank() {
        let mut bus = bus();
        assert_eq!(bus.frame_index(), 0);
        assert!(bus.framebuffer().iter().all(|&pixel| pixel == 0));
        bus.advance(1232 * 160);
        assert_eq!(bus.frame_index(), 1);
        assert_eq!(bus.take_frame(), Some(1));
        assert_eq!(bus.take_frame(), None);
    }

    #[test]
    fn forced_blank_paints_white() {
        let mut bus = bus();
        bus.write16(0x0400_0000, 0x0080);
        bus.advance(1232 * 161);
        assert!(
            bus.framebuffer()[..240 * 160]
                .iter()
                .all(|&pixel| pixel == 0x7FFF)
        );
    }

    #[test]
    fn text_mode_renders_a_tile() {
        let mut bus = bus();
        // Mode 0, BG0 enabled, 16 colours, char base block 1, map base block 0, 256x256.
        bus.write16(0x0400_0000, 0x0100);
        bus.write16(0x0400_0008, 0x0004);
        // Palette entry 1 red.
        bus.write16(0x0500_0002, 0x001F);
        // Tile 0, row 0, pixel 0: colour index 1; row 0 is four bytes, nibble order low first.
        bus.write8(0x0600_4000, 0x11);
        // Map entry 0: tile 0.
        bus.write16(0x0600_0000, 0x0000);
        bus.advance(1232 + 1006);
        let frame = bus.framebuffer();
        assert_eq!(frame[0], 0x001F);
    }

    const GPIO_DATA: u32 = 0x0800_00C4;
    const GPIO_DIR: u32 = 0x0800_00C6;
    const GPIO_CNT: u32 = 0x0800_00C8;

    fn rtc_start(bus: &mut Bus) {
        bus.write16(GPIO_CNT, 1);
        bus.write16(GPIO_DIR, 0x0007);
        bus.write16(GPIO_DATA, 0x0001);
        bus.write16(GPIO_DATA, 0x0005);
    }

    fn rtc_command(bus: &mut Bus, command: u8) {
        rtc_start(bus);
        for bit in (0..8).rev() {
            let sio = (command >> bit) & 1;
            bus.write16(GPIO_DATA, u16::from(sio) << 1 | 0x0004);
            bus.write16(GPIO_DATA, u16::from(sio) << 1 | 0x0005);
        }
    }

    fn rtc_write_byte(bus: &mut Bus, value: u8) {
        for bit in 0..8 {
            let sio = (value >> bit) & 1;
            bus.write16(GPIO_DATA, u16::from(sio) << 1 | 0x0004);
            bus.write16(GPIO_DATA, u16::from(sio) << 1 | 0x0005);
        }
    }

    fn rtc_read_byte(bus: &mut Bus) -> u8 {
        bus.write16(GPIO_DIR, 0x0005); // SCK/CS out, SIO in.
        let mut value = 0u8;
        for bit in 0..8 {
            bus.write16(GPIO_DATA, 0x0004);
            bus.write16(GPIO_DATA, 0x0005);
            let sio = ((bus.read16(GPIO_DATA) >> 1) & 1) as u8;
            value |= sio << bit;
        }
        value
    }

    #[test]
    fn gpio_rtc_reads_status_and_bcd_datetime() {
        let mut bus = bus();
        bus.set_rtc_unix(946_684_800); // 2000-01-01T00:00:00Z, a Saturday.
        rtc_command(&mut bus, 0x63);
        assert_eq!(rtc_read_byte(&mut bus), 0x40);

        rtc_command(&mut bus, 0x65);
        let mut datetime = [0u8; 7];
        for byte in &mut datetime {
            *byte = rtc_read_byte(&mut bus);
        }
        assert_eq!(datetime, [0x00, 0x01, 0x01, 0x06, 0x00, 0x00, 0x00]);
    }

    #[test]
    fn gpio_rtc_writes_datetime_and_time() {
        let mut bus = bus();
        rtc_command(&mut bus, 0x64);
        for byte in [0x26, 0x12, 0x02, 0x03, 0x03, 0x04, 0x05] {
            rtc_write_byte(&mut bus, byte);
        }
        assert_eq!(bus.rtc_unix(), 1_796_180_645); // 2026-12-02T03:04:05Z.

        rtc_command(&mut bus, 0x66);
        for byte in [0x04, 0x05, 0x06] {
            rtc_write_byte(&mut bus, byte);
        }
        rtc_command(&mut bus, 0x67);
        assert_eq!(rtc_read_byte(&mut bus), 0x04);
        assert_eq!(rtc_read_byte(&mut bus), 0x05);
        assert_eq!(rtc_read_byte(&mut bus), 0x06);
    }

    #[test]
    fn dma1_count_is_not_the_cartridge_gpio_register() {
        let mut bus = bus();
        bus.write16(0x0400_00C4, 0x1234);
        assert_eq!(bus.read16(0x0400_00C4), 0x1234);
        bus.write16(GPIO_CNT, 1);
        bus.write16(GPIO_DATA, 0x0005);
        assert_eq!(bus.read16(GPIO_DATA), 0x0005);
    }

    fn flash_unlock(bus: &mut Bus) {
        bus.write8(0x0E00_5555, 0xAA);
        bus.write8(0x0E00_2AAA, 0x55);
    }

    #[test]
    fn flash_reports_its_identifier_and_bank_switches() {
        let mut bus = bus();
        flash_unlock(&mut bus);
        bus.write8(0x0E00_5555, 0x90);
        assert_eq!(bus.read8(0x0E00_0000), 0x62);
        assert_eq!(bus.read8(0x0E00_0001), 0x13);
        bus.write8(0x0E00_0000, 0xF0);

        flash_unlock(&mut bus);
        bus.write8(0x0E00_5555, 0xB0);
        bus.write8(0x0E00_0000, 0x01);
        flash_unlock(&mut bus);
        bus.write8(0x0E00_5555, 0xA0);
        bus.write8(0x0E00_0010, 0x12);
        assert!(bus.flash_dirty());
        assert_eq!(bus.read8(0x0E00_0010), 0x12);
        assert_eq!(bus.flash()[0x0000_0010], 0xFF);
        assert_eq!(bus.flash()[0x0001_0010], 0x12);
    }

    #[test]
    fn flash_erases_sectors_and_loads_save_images() {
        let mut sector = bus();
        flash_unlock(&mut sector);
        sector.write8(0x0E00_5555, 0xA0);
        sector.write8(0x0E00_1234, 0x7F);
        assert_eq!(sector.read8(0x0E00_1234), 0x7F);

        // FLASH1M_V103 sends a second unlock sequence before the sector command.
        flash_unlock(&mut sector);
        sector.write8(0x0E00_5555, 0x80);
        flash_unlock(&mut sector);
        sector.write8(0x0E00_1000, 0x30);
        assert_eq!(sector.read8(0x0E00_1234), 0xFF);
        assert!(sector.flash_dirty());

        sector
            .load_flash(&vec![0x5A; 64 * 1024])
            .expect("64 KiB save");
        assert_eq!(sector.flash()[0x0000_1234], 0x5A);
        assert_eq!(sector.flash()[0x0001_1234], 0x5A);
        assert!(!sector.flash_dirty());
        assert!(sector.load_flash(&[0u8; 100]).is_err());

        // Chip erase uses the same double-unlock shape with command 0x10.
        let mut chip = bus();
        flash_unlock(&mut chip);
        chip.write8(0x0E00_5555, 0x80);
        flash_unlock(&mut chip);
        chip.write8(0x0E00_5555, 0x10);
        assert!(chip.flash().iter().all(|byte| *byte == 0xFF));
    }

    #[test]
    fn flash_write_watch_advances_on_program_and_erase() {
        let mut bus = bus();
        let watch = bus.flash_write_watch();
        let start = watch.load(Ordering::Relaxed);
        flash_unlock(&mut bus);
        bus.write8(0x0E00_5555, 0xA0);
        bus.write8(0x0E00_0000, 0x12);
        let programmed = watch.load(Ordering::Relaxed);
        assert!(programmed > start);
        flash_unlock(&mut bus);
        bus.write8(0x0E00_5555, 0x80);
        flash_unlock(&mut bus);
        bus.write8(0x0E00_1000, 0x30);
        assert!(watch.load(Ordering::Relaxed) > programmed);
    }
}
