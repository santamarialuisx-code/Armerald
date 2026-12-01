//! The GBA memory bus the recompiled code talks to.
//!
//! Scope for M4 is deliberately "enough machine to execute the cartridge's startup path":
//! ROM, both RAMs, palette/VRAM/OAM, the I/O window with the registers the boot code
//! touches, immediate DMA, simple timers, VCOUNT/DISPSTAT timing and interrupt request
//! flags. The PPU, APU and the full Flash state machine arrive with M5; nothing here
//! renders a frame yet.
//!
//! Every access goes through [`Bus::read8`]/[`Bus::write8`] and their wider cousins, which
//! enforce the map, mirroring and the ARM7TDMI's unaligned-load rotation. The CPU never
//! looks at raw pointers, and the crate contains no `unsafe`.

use armerald_hw::Region;

/// Cycles in one scanline.
const CYCLES_PER_LINE: u64 = 1232;
/// Scanlines in one frame (160 visible + 68 vertical blank).
const LINES_PER_FRAME: u64 = 228;
/// First scanline of vertical blank.
const VBLANK_LINE: u64 = 160;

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
}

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
    /// `IF`: interrupt request flags (write one to acknowledge).
    interrupt_flags: u16,
    /// Keypad state; all bits set means "nothing pressed".
    keyinput: u16,
    /// GPIO port bits (RTC bit-banging writes here).
    gpio: u16,
    /// CPU cycles executed since reset.
    cycles: u64,
    /// Last scanline whose events were raised.
    line: u64,
    /// Timer counters, kept as free-running values.
    timers: [TimerState; 4],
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

impl TimerState {
    /// A fresh disabled timer.
    const fn new() -> Self {
        Self {
            pending: 0,
            counter: 0,
            enabled: false,
        }
    }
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
            interrupt_flags: 0,
            keyinput: 0x03FF,
            gpio: 0,
            cycles: 0,
            line: 0,
            timers: [TimerState::new(); 4],
        }
    }

    /// The cartridge image bytes.
    #[must_use]
    pub fn rom(&self) -> &[u8] {
        &self.rom
    }

    /// Whether the CPU is on a scanline inside vertical blank.
    #[must_use]
    pub fn in_vblank(&self) -> bool {
        self.vcount() >= VBLANK_LINE as u32
    }

    /// The current scanline (`VCOUNT`).
    #[must_use]
    pub fn vcount(&self) -> u32 {
        self.line as u32
    }

    /// Interrupt request flags (`IF`) as they would be read.
    #[must_use]
    pub fn interrupt_flags(&self) -> u16 {
        self.interrupt_flags
    }

    /// Acknowledges the interrupt request bits in `mask` (write-one-to-clear).
    pub fn acknowledge_interrupts(&mut self, mask: u16) {
        self.interrupt_flags &= !mask;
    }

    /// Advances time by `instructions` and raises the display/timer events that elapsed.
    pub fn advance(&mut self, instructions: u32) {
        // One cycle per instruction is a simplification that keeps polling loops on
        // VCOUNT making progress; wait states are an M5 concern.
        self.cycles += u64::from(instructions);
        self.advance_timers(u64::from(instructions));
        let line = (self.cycles / CYCLES_PER_LINE) % LINES_PER_FRAME;
        while self.line != line {
            self.line = (self.line + 1) % LINES_PER_FRAME;
            self.raise_line_events(self.line);
        }
    }

    /// Raises the interrupt requests tied to entering a scanline.
    fn raise_line_events(&mut self, line: u64) {
        // HBlank starts after the visible pixel run of every line.
        self.request_interrupt(1);
        if line == VBLANK_LINE {
            self.request_interrupt(0);
        }
        if u64::from(self.vcount_setting()) == line {
            self.request_interrupt(2);
        }
    }

    /// Sets one bit of `IF` when the corresponding event fires.
    ///
    /// `IF` records the request even when `IE` does not enable it; the interrupt controller
    /// checks `IE & IF & IME` when the CPU is ready to take an exception (M5).
    pub fn request_interrupt(&mut self, bit: u16) {
        self.interrupt_flags |= 1 << bit;
    }

    /// `DISPSTAT` bits 8–15: the scanline compared against `VCOUNT`.
    fn vcount_setting(&self) -> u8 {
        self.io[0x05]
    }

    /// `DISPSTAT` as read back: enable/select bits plus the live status bits.
    fn dispstat(&self) -> u16 {
        let stored = u16::from_le_bytes([self.io[0x04], self.io[0x05]]) & 0xFFF8;
        let mut status = 0;
        if self.vcount() >= VBLANK_LINE as u32 {
            status |= 1;
        }
        // HBlank is not modelled per pixel; report it as inactive.
        if u32::from((stored >> 8) as u8) == self.vcount() {
            status |= 4;
        }
        stored | status
    }

    fn advance_timers(&mut self, delta_cycles: u64) {
        for index in 0..4 {
            let low = u16::from_le_bytes([self.io[0x100 + index * 4], self.io[0x101 + index * 4]]);
            let high = u16::from_le_bytes([self.io[0x102 + index * 4], self.io[0x103 + index * 4]]);
            let enabled = high & 0x0080 != 0 && high & 0x0004 == 0;
            if !enabled {
                self.timers[index].enabled = false;
                self.timers[index].pending = 0;
                continue;
            }
            let prescaler = match high & 0x0003 {
                0 => 1,
                1 => 64,
                2 => 256,
                _ => 1024,
            };
            let reload = u32::from(low);
            let irq_enabled = high & 0x0040 != 0;
            let overflowed = {
                let timer = &mut self.timers[index];
                if !timer.enabled {
                    timer.enabled = true;
                    timer.counter = reload;
                    timer.pending = 0;
                }
                timer.pending += delta_cycles;
                let ticks = timer.pending / prescaler;
                timer.pending %= prescaler;
                if ticks == 0 {
                    false
                } else {
                    timer.counter = timer.counter.wrapping_add(ticks as u32);
                    let mut overflowed = false;
                    while timer.counter > 0xFFFF {
                        timer.counter = reload + (timer.counter - 0x1_0000);
                        overflowed = true;
                    }
                    overflowed
                }
            };
            if overflowed && irq_enabled {
                self.request_interrupt(3 + index as u16);
            }
        }
    }

    /// Reads one byte from the address space.
    pub fn read8(&mut self, address: u32) -> u8 {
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

    /// Reads a little-endian halfword. Unaligned halfword loads return the rotated value,
    /// as the ARM7TDMI does.
    pub fn read16(&mut self, address: u32) -> u16 {
        if matches!(Region::of(address), Some(Region::Io)) {
            return self.read_io16(address - 0x0400_0000);
        }
        let aligned = address & !1;
        let value = u16::from_le_bytes([self.read8(aligned), self.read8(aligned.wrapping_add(1))]);
        if address & 1 != 0 {
            value.rotate_right(8)
        } else {
            value
        }
    }

    /// Reads a little-endian word. Unaligned word loads return the rotated word, as the
    /// ARM7TDMI does. Word reads from the I/O window go through the 16-bit handlers so
    /// generated registers such as `VCOUNT` and the paired DMA registers read correctly.
    pub fn read32(&mut self, address: u32) -> u32 {
        if matches!(Region::of(address), Some(Region::Io)) && address & 3 == 0 {
            let low = u32::from(self.read_io16(address - 0x0400_0000));
            let high = u32::from(self.read_io16(address - 0x0400_0000 + 2));
            return low | (high << 16);
        }
        let aligned = address & !3;
        let mut bytes = [0u8; 4];
        for (index, byte) in bytes.iter_mut().enumerate() {
            *byte = self.read8(aligned.wrapping_add(index as u32));
        }
        let value = u32::from_le_bytes(bytes);
        if address & 3 != 0 {
            value.rotate_right((address & 3) * 8)
        } else {
            value
        }
    }

    /// Writes one byte to the address space.
    pub fn write8(&mut self, address: u32, value: u8) {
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

    /// Writes a little-endian halfword. Unaligned stores are aligned down, as on ARMv4.
    pub fn write16(&mut self, address: u32, value: u16) {
        if matches!(Region::of(address), Some(Region::Io)) {
            self.write_io16(address - 0x0400_0000, value);
            return;
        }
        let aligned = address & !1;
        let bytes = value.to_le_bytes();
        self.write8(aligned, bytes[0]);
        self.write8(aligned.wrapping_add(1), bytes[1]);
    }

    /// Writes a little-endian word. Unaligned stores are aligned down, as on ARMv4.
    ///
    /// Word writes into the I/O window are split into the two 16-bit register writes they
    /// are on the hardware; games rely on that for paired registers such as the DMA
    /// control/count pair, where the second half starts the transfer.
    pub fn write32(&mut self, address: u32, value: u32) {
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
            self.write8(aligned.wrapping_add(index as u32), *byte);
        }
    }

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
            // GPIO data: bits the CPU drove are read back.
            0x00C4 => self.gpio,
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
                self.flash_command = FlashCommand::Idle;
            }
            FlashCommand::Erase => {
                if value == 0x30 {
                    let index =
                        self.flash_bank * FLASH_BANK_SIZE + (offset & (FLASH_BANK_SIZE - 1));
                    let sector = index & !0xFFF;
                    let end = (sector + 0x1000).min(self.flash.len());
                    self.flash[sector..end].fill(0xFF);
                } else if value == 0x10 {
                    self.flash.fill(0xFF);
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
                } else {
                    let index =
                        self.flash_bank * FLASH_BANK_SIZE + (offset & (FLASH_BANK_SIZE - 1));
                    // The window is read-only in command mode; plain writes are ignored.
                    let _ = index;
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
            // DISPSTAT keeps its status bits read-only.
            0x0004 => {
                let stored = value & 0xFFF8;
                self.io[0x04..0x06].copy_from_slice(&stored.to_le_bytes());
            }
            // KEYINPUT is read-only; KEYCNT next to it is storage.
            0x0130 => {}
            // Writing one to an IF bit acknowledges it.
            0x0202 => self.interrupt_flags &= !value,
            // GPIO data: only the bits marked as outputs are driven; keep it simple and
            // read back exactly what was written.
            0x00C4 => self.gpio = value,
            // DMA control: an enabled channel runs immediately.
            0x00BA => self.write_dma_control(0, value),
            0x00C6 => self.write_dma_control(1, value),
            0x00D2 => self.write_dma_control(2, value),
            0x00DE => self.write_dma_control(3, value),
            // Timer low words load the counter.
            0x0100 | 0x0104 | 0x0108 | 0x010C => {
                let index = ((offset - 0x0100) / 4) as usize;
                self.io[offset as usize..offset as usize + 2].copy_from_slice(&value.to_le_bytes());
                self.timers[index].counter = u32::from(value);
                self.timers[index].pending = 0;
            }
            // Timer control: enabling restarts from the reload value.
            0x0102 | 0x0106 | 0x010A | 0x010E => {
                let index = ((offset - 0x0102) / 4) as usize;
                self.io[offset as usize..offset as usize + 2].copy_from_slice(&value.to_le_bytes());
                let enable = value & 0x0080 != 0 && value & 0x0004 == 0;
                let low =
                    u16::from_le_bytes([self.io[0x100 + index * 4], self.io[0x101 + index * 4]]);
                self.timers[index].counter = u32::from(low);
                self.timers[index].pending = 0;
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

    /// Runs a DMA channel immediately when its enable bit is written.
    ///
    /// Start timing (immediate/VBlank/HBlank/special) is not distinguished in M4: the copy
    /// happens at the write. The game treats that as a completed transfer, which is enough
    /// for the startup path; per-scanline triggering is part of the M5 PPU work.
    fn write_dma_control(&mut self, channel: usize, value: u16) {
        let base = 0x00B0 + channel * 12;
        if value & 0x8000 == 0 {
            let stored = value & 0x7FFF;
            self.io[base + 10..base + 12].copy_from_slice(&stored.to_le_bytes());
            return;
        }

        let source = u32::from_le_bytes(self.io[base..base + 4].try_into().unwrap_or([0; 4]));
        let destination =
            u32::from_le_bytes(self.io[base + 4..base + 8].try_into().unwrap_or([0; 4]));
        let raw_count = u16::from_le_bytes([self.io[base + 8], self.io[base + 9]]);
        let count = if raw_count == 0 {
            0x1_0000usize
        } else {
            usize::from(raw_count)
        };
        let unit = if value & 0x0400 != 0 { 4 } else { 2 };
        let word = unit == 4;

        // Source and destination address control: 0 increment, 1 decrement, 2 fixed.
        let destination_step = step_for((value >> 5) & 0x3, unit);
        let source_step = step_for((value >> 7) & 0x3, unit);

        let address_mask = if channel == 3 {
            0x0FFF_FFFF
        } else {
            0x07FF_FFFF
        };
        let mut source = source & address_mask & !(unit as u32 - 1);
        let mut destination = destination & address_mask & !(unit as u32 - 1);

        for _ in 0..count {
            if word {
                let data = self.read32_bus(source);
                self.write32_bus(destination, data);
            } else {
                let data = self.read16_bus(source);
                self.write16_bus(destination, data);
            }
            source = apply_step(source, source_step);
            destination = apply_step(destination, destination_step);
        }

        // Persist the reloaded/current registers the way the hardware leaves them.
        let destination_control = (value >> 5) & 0x3;
        let source_control = (value >> 7) & 0x3;
        if destination_control == 0x3 {
            // Increment-and-reload: restore the original destination.
            let original =
                u32::from_le_bytes(self.io[base + 4..base + 8].try_into().unwrap_or([0; 4]));
            self.io[base + 4..base + 8].copy_from_slice(&original.to_le_bytes());
        } else {
            self.io[base + 4..base + 8].copy_from_slice(&destination.to_le_bytes());
        }
        if source_control == 0x3 {
            let original = u32::from_le_bytes(self.io[base..base + 4].try_into().unwrap_or([0; 4]));
            self.io[base..base + 4].copy_from_slice(&original.to_le_bytes());
        } else {
            self.io[base..base + 4].copy_from_slice(&source.to_le_bytes());
        }
        self.io[base + 8..base + 10].copy_from_slice(&0u16.to_le_bytes());
        // Clear the enable bit, keep every other control bit.
        let stored = value & 0x7FFF;
        self.io[base + 10..base + 12].copy_from_slice(&stored.to_le_bytes());
        if value & 0x4000 != 0 {
            self.request_interrupt(8 + channel as u16);
        }
    }

    /// Reads without the I/O special cases; used by DMA engines.
    fn read16_bus(&mut self, address: u32) -> u16 {
        u16::from_le_bytes([self.read8(address), self.read8(address.wrapping_add(1))])
    }

    /// Writes without the I/O special cases; used by DMA engines.
    fn write16_bus(&mut self, address: u32, value: u16) {
        let bytes = value.to_le_bytes();
        self.write8(address, bytes[0]);
        self.write8(address.wrapping_add(1), bytes[1]);
    }

    /// Reads a word for a 32-bit DMA transfer.
    fn read32_bus(&mut self, address: u32) -> u32 {
        u32::from_le_bytes([
            self.read8(address),
            self.read8(address.wrapping_add(1)),
            self.read8(address.wrapping_add(2)),
            self.read8(address.wrapping_add(3)),
        ])
    }

    /// Writes a word for a 32-bit DMA transfer.
    fn write32_bus(&mut self, address: u32, value: u32) {
        let bytes = value.to_le_bytes();
        for (index, byte) in bytes.iter().enumerate() {
            self.write8(address.wrapping_add(index as u32), *byte);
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
    use super::Bus;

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
        bus.advance(1232 * 160);
        assert!(bus.in_vblank(), "line 160 starts vertical blank");
        assert_eq!(bus.interrupt_flags() & 1, 1, "VBlank request");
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
}
