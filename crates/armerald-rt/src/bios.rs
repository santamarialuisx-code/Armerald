//! High-level emulation of the BIOS calls the cartridge makes.
//!
//! The GBA BIOS is not part of the cartridge and is not redistributed here. Everything the
//! recompiled game reaches through `swi` is implemented by hand, following GBATEK's
//! documented ABI: arguments in `r0`–`r3`, results back in the same registers.
//!
//! `Halt`, `Stop`, `IntrWait` and `VBlankIntrWait` park the CPU exactly as the BIOS does:
//! they advance the machine's clock without executing game instructions until an enabled
//! interrupt is requested, run the game's interrupt handler through the normal exception
//! path, and then return to the instruction after the `swi`.

use crate::cpu::{Cpu, Step};
use crate::stop::Stop;

/// Address of `IME`.
const IME: u32 = 0x0400_0208;
/// Address of `IE`.
const IE: u32 = 0x0400_0200;

/// Upper bound on the emulated time a `Halt`-family call may wait before it is declared stuck.
///
/// The BIOS waits forever; a recompiler run should not. Ten emulated seconds is far beyond any
/// legitimate wait on this hardware.
const MAX_WAIT_CYCLES: u64 = 16_777_216 * 10;
/// How many cycles a parked CPU advances between interrupt checks.
const WAIT_SLICE_CYCLES: u64 = 64;

/// Dispatches one `swi`.
pub fn call(cpu: &mut Cpu, comment: u32, address: u32) -> Step {
    cpu.last_bios = Some((
        comment & 0xFF,
        cpu.regs[0],
        cpu.regs[1],
        cpu.regs[2],
        cpu.regs[3],
    ));
    match comment & 0xFF {
        0x00 => Err(soft_reset(cpu, address)),
        0x01 => {
            register_ram_reset(cpu);
            Ok(())
        }
        0x02 | 0x03 => {
            // Halt and Stop wait for any enabled interrupt. The wake condition is IE & IF;
            // IME and the CPSR I bit only decide whether the handler runs, not whether the
            // CPU wakes.
            let enabled = cpu.bus.read16(IE);
            wait_for_interrupt(cpu, enabled, false, address)
        }
        0x04 => {
            // IntrWait: r0 = 0 returns immediately if one of the masked flags is already
            // set; r0 != 0 discards the old flags first. The BIOS forces IME = 1 and leaves
            // it set.
            let flag = cpu.regs[0];
            let mask = cpu.regs[1] as u16;
            cpu.write16(IME, 1);
            if flag != 0 {
                cpu.bus.acknowledge_interrupts(mask);
                wait_for_interrupt(cpu, mask, false, address)
            } else if cpu.bus.interrupt_flags() & mask != 0 {
                Ok(())
            } else {
                wait_for_interrupt(cpu, mask, false, address)
            }
        }
        0x05 => {
            // VBlankIntrWait loads r0 = 1, r1 = VBlank and falls into IntrWait.
            cpu.write16(IME, 1);
            cpu.bus.acknowledge_interrupts(1);
            wait_for_interrupt(cpu, 1, false, address)
        }
        0x06 => {
            let (quotient, remainder, absolute) = divide(cpu.regs[0] as i32, cpu.regs[1] as i32);
            cpu.regs[0] = quotient as u32;
            cpu.regs[1] = remainder as u32;
            cpu.regs[3] = absolute;
            Ok(())
        }
        0x07 => {
            // DivArm swaps the roles: r0 is the denominator, r1 the numerator.
            let (quotient, remainder, absolute) = divide(cpu.regs[1] as i32, cpu.regs[0] as i32);
            cpu.regs[0] = quotient as u32;
            cpu.regs[1] = remainder as u32;
            cpu.regs[3] = absolute;
            Ok(())
        }
        0x08 => {
            cpu.regs[0] = isqrt(cpu.regs[0]);
            Ok(())
        }
        0x09 => {
            // ArcTan: angle of a tangent in 1.16 fixed point, in 0x0000..0xFFFF.
            cpu.regs[0] = arctan(cpu.regs[0]);
            Ok(())
        }
        0x0A => {
            cpu.regs[0] = arctan2(cpu.regs[0] as i32, cpu.regs[1] as i32);
            Ok(())
        }
        0x0B => {
            cpu_set(cpu);
            Ok(())
        }
        0x0C => {
            cpu_fast_set(cpu);
            Ok(())
        }
        0x0D => {
            // GetBiosChecksum: the published constant.
            cpu.regs[0] = 0xBAAE_187F;
            Ok(())
        }
        0x0E => {
            bg_affine_set(cpu);
            Ok(())
        }
        0x0F => {
            obj_affine_set(cpu);
            Ok(())
        }
        0x10 => match bit_unpack(cpu) {
            Ok(()) => Ok(()),
            Err(reason) => Err(cpu.fault(address, reason)),
        },
        0x11 | 0x12 => match lz77_uncompress(cpu) {
            Ok(()) => Ok(()),
            Err(reason) => Err(cpu.fault(address, reason)),
        },
        0x13 => match huffman_uncompress(cpu) {
            Ok(()) => Ok(()),
            Err(reason) => Err(cpu.fault(address, reason)),
        },
        0x14 | 0x15 => match rl_uncompress(cpu) {
            Ok(()) => Ok(()),
            Err(reason) => Err(cpu.fault(address, reason)),
        },
        0x16 | 0x17 => match diff8_unfilter(cpu) {
            Ok(()) => Ok(()),
            Err(reason) => Err(cpu.fault(address, reason)),
        },
        0x18 => match diff16_unfilter(cpu) {
            Ok(()) => Ok(()),
            Err(reason) => Err(cpu.fault(address, reason)),
        },
        0x19 => {
            // SoundBias: the value is written to SOUNDBIAS with the two status bits set.
            let value = (cpu.regs[0] & 0x3FF) | 0x8000;
            cpu.write16(0x0400_0088, value as u16);
            Ok(())
        }
        // The MP2K sound driver is game code; the BIOS sound helpers are stubs that report
        // success, which is what the game checks.
        0x1A..=0x2A => Ok(()),
        _ => Err(cpu.fault(address, "bios: unhandled SWI")),
    }
}

/// SoftReset: signals that the machine should restart from the cartridge entry point.
///
/// A recompiler cannot jump out of a native Rust call chain, so the runtime unwinds with
/// [`Stop::SoftReset`] and the caller starts a fresh machine.
fn soft_reset(cpu: &mut Cpu, address: u32) -> Stop {
    let _ = cpu;
    Stop::SoftReset { address }
}

/// Parks the CPU until one of the interrupts in `mask` is requested, then runs the handler.
///
/// This is the shared implementation of `Halt`, `Stop`, `IntrWait` and `VBlankIntrWait`. The
/// CPU executes no game instructions while parked, but the bus keeps advancing, so timers,
/// DMA and the PPU behave exactly as they do while the game runs.
fn wait_for_interrupt(cpu: &mut Cpu, mask: u16, clear_old: bool, address: u32) -> Step {
    if clear_old {
        cpu.bus.acknowledge_interrupts(mask);
    }
    let mut waited = 0u64;
    loop {
        let flags = cpu.bus.interrupt_flags();
        if flags & mask != 0 {
            break;
        }
        if waited >= MAX_WAIT_CYCLES {
            return Err(cpu.fault(address, "bios: interrupt wait timed out"));
        }
        cpu.bus.advance_cycles(WAIT_SLICE_CYCLES);
        waited += WAIT_SLICE_CYCLES;
    }
    cpu.service_interrupts()?;
    Ok(())
}

/// Signed division as the BIOS performs it, including the absolute-quotient register.
fn divide(numerator: i32, denominator: i32) -> (i32, i32, u32) {
    if denominator == 0 {
        return (0, 0, 0);
    }
    // The BIOS does not panic on INT_MIN / -1; use wrapping arithmetic like the hardware.
    let quotient = numerator.wrapping_div(denominator);
    let remainder = numerator.wrapping_rem(denominator);
    (quotient, remainder, quotient.unsigned_abs())
}

/// Integer square root of an unsigned 32-bit value.
fn isqrt(value: u32) -> u32 {
    let mut root = 0u32;
    let mut bit = 1u32 << 30;
    let mut remainder = value;
    while bit > 0 {
        if remainder >= root + bit {
            remainder -= root + bit;
            root = (root >> 1) + bit;
        } else {
            root >>= 1;
        }
        bit >>= 2;
    }
    root
}

/// Approximate `atan` for a 1.16 fixed-point tangent, scaled to a full circle.
fn arctan(tangent: u32) -> u32 {
    let value = (tangent as i32) as f64 / 65536.0;
    angle_of(value.atan())
}

/// Approximate `atan2`, scaled to a full circle with the BIOS's quadrant convention.
fn arctan2(y: i32, x: i32) -> u32 {
    angle_of((y as f64).atan2(x as f64))
}

/// Converts radians to the BIOS's 16-bit angle unit.
fn angle_of(radians: f64) -> u32 {
    let turns = radians / (2.0 * core::f64::consts::PI);
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let angle = (turns * 65536.0).round() as i64;
    (angle.rem_euclid(65536)) as u32
}

/// `RegisterRamReset`: clears the regions selected by `r0`.
fn register_ram_reset(cpu: &mut Cpu) {
    let flags = cpu.regs[0];
    if flags & 1 != 0 {
        fill(cpu, 0x0200_0000, 0x0004_0000, 0);
    }
    if flags & 2 != 0 {
        fill(cpu, 0x0300_0000, 0x0000_7E00, 0);
    }
    if flags & 4 != 0 {
        fill(cpu, 0x0500_0000, 0x0400, 0);
    }
    if flags & 8 != 0 {
        fill(cpu, 0x0600_0000, 0x0001_8000, 0);
    }
    if flags & 0x10 != 0 {
        fill(cpu, 0x0700_0000, 0x0400, 0);
    }
    if flags & 0x20 != 0 {
        // Reset the I/O registers except the interrupt controller the BIOS leaves alone.
        for offset in (0..0x0400u32).step_by(2) {
            if (0x0200..0x020A).contains(&offset) {
                continue;
            }
            cpu.write16(0x0400_0000 + offset, 0);
        }
    }
}

/// Fills `length` bytes with `value` through the bus.
fn fill(cpu: &mut Cpu, address: u32, length: u32, value: u8) {
    for offset in 0..length {
        cpu.write8(address.wrapping_add(offset), value);
    }
}

/// `CpuSet`: copy or fill with optional 32-bit units.
///
/// GBATEK control bits: 0–20 length, **24 = source address fixed (fill)**, **26 = 32-bit
/// units**, all other bits ignored. Getting those two bits backwards silently turns the
/// sound driver's IWRAM copy into a fill, which is exactly the kind of bug this milestone's
/// frame run exposes.
fn cpu_set(cpu: &mut Cpu) {
    let source = cpu.regs[0];
    let destination = cpu.regs[1];
    let control = cpu.regs[2];
    let word = control & (1 << 26) != 0;
    let fixed = control & (1 << 24) != 0;
    let count = (control & 0x001F_FFFF) as usize;
    let unit = if word { 4 } else { 2 };
    if word {
        let fixed_value = cpu.read32(source);
        for index in 0..count {
            let target = destination.wrapping_add((index as u32) * 4);
            let value = if fixed {
                fixed_value
            } else {
                cpu.read32(source.wrapping_add((index as u32) * 4))
            };
            cpu.write32(target, value);
        }
    } else {
        let fixed_value = cpu.read16(source);
        for index in 0..count {
            let target = destination.wrapping_add((index as u32) * 2);
            let value = if fixed {
                fixed_value
            } else {
                cpu.read16(source.wrapping_add((index as u32) * 2))
            };
            cpu.write16(target, value);
        }
    }
    cpu.regs[0] = source.wrapping_add((count * unit) as u32);
    cpu.regs[1] = destination.wrapping_add((count * unit) as u32);
}

/// `CpuFastSet`: copy or fill in 32-bit units.
///
/// The unit size is fixed at 32 bits; bit 24 selects a fixed source (fill).
fn cpu_fast_set(cpu: &mut Cpu) {
    let source = cpu.regs[0];
    let destination = cpu.regs[1];
    let control = cpu.regs[2];
    let count = (control & 0x001F_FFFF) as usize;
    let fixed = control & (1 << 24) != 0;
    let value = cpu.read32(source);
    for index in 0..count {
        let target = destination.wrapping_add((index as u32) * 4);
        let unit = if fixed {
            value
        } else {
            cpu.read32(source.wrapping_add((index as u32) * 4))
        };
        cpu.write32(target, unit);
    }
    cpu.regs[0] = source.wrapping_add((count * 4) as u32);
    cpu.regs[1] = destination.wrapping_add((count * 4) as u32);
}

/// `LZ77UnCompWram`/`LZ77UnCompVram`.
///
/// GBATEK: header low byte is `0x10`, bits 8–31 are the decompressed size. Each flag byte
/// covers eight blocks, **most significant bit first**; a zero flag bit copies one literal
/// byte, a one flag bit copies `(first >> 4) + 3` bytes from `output - (raw displacement + 1)`.
fn lz77_uncompress(cpu: &mut Cpu) -> Result<(), &'static str> {
    let source = cpu.regs[0];
    let destination = cpu.regs[1];
    let header = cpu.read32(source);
    if header & 0xFF != 0x10 {
        return Err("bios: LZ77 data has the wrong type byte");
    }
    let size = (header >> 8) as usize;
    if size > 32 * 1024 * 1024 {
        return Err("bios: LZ77 header declares an implausible size");
    }
    let mut input = source.wrapping_add(4);
    let mut output: Vec<u8> = Vec::with_capacity(size);
    let mut flags = 0u8;
    let mut bits_left = 0u8;
    while output.len() < size {
        if bits_left == 0 {
            flags = cpu.read8(input);
            input = input.wrapping_add(1);
            bits_left = 8;
        }
        let compressed = flags & 0x80 != 0;
        flags <<= 1;
        bits_left -= 1;
        if compressed {
            let first = cpu.read8(input);
            let second = cpu.read8(input.wrapping_add(1));
            input = input.wrapping_add(2);
            let length = usize::from(first >> 4) + 3;
            let displacement = (((usize::from(first & 0xF)) << 8) | usize::from(second)) + 1;
            if displacement > output.len() {
                return Err("bios: LZ77 displacement runs before the output");
            }
            for _ in 0..length {
                if output.len() >= size {
                    break;
                }
                let byte = output[output.len() - displacement];
                output.push(byte);
            }
        } else {
            output.push(cpu.read8(input));
            input = input.wrapping_add(1);
        }
    }
    for (offset, byte) in output.iter().enumerate() {
        cpu.write8(destination.wrapping_add(offset as u32), *byte);
    }
    Ok(())
}

/// `RLUnCompWram`/`RLUnCompVram`.
///
/// GBATEK: header low byte is `0x30`. Every flag byte carries the run length in bits 0–6
/// and the kind in bit 7: zero means `N = length + 1` literal bytes follow, one means
/// `N = length + 3` repetitions of the single byte that follows.
fn rl_uncompress(cpu: &mut Cpu) -> Result<(), &'static str> {
    let source = cpu.regs[0];
    let destination = cpu.regs[1];
    let header = cpu.read32(source);
    if header & 0xFF != 0x30 {
        return Err("bios: RL data has the wrong type byte");
    }
    let size = (header >> 8) as usize;
    if size > 32 * 1024 * 1024 {
        return Err("bios: RL header declares an implausible size");
    }
    let mut input = source.wrapping_add(4);
    let mut output: Vec<u8> = Vec::with_capacity(size);
    while output.len() < size {
        let flag = cpu.read8(input);
        input = input.wrapping_add(1);
        if flag & 0x80 != 0 {
            let length = usize::from(flag & 0x7F) + 3;
            let value = cpu.read8(input);
            input = input.wrapping_add(1);
            for _ in 0..length {
                if output.len() >= size {
                    break;
                }
                output.push(value);
            }
        } else {
            let length = usize::from(flag & 0x7F) + 1;
            for _ in 0..length {
                if output.len() >= size {
                    break;
                }
                output.push(cpu.read8(input));
                input = input.wrapping_add(1);
            }
        }
    }
    for (offset, byte) in output.iter().enumerate() {
        cpu.write8(destination.wrapping_add(offset as u32), *byte);
    }
    // The BIOS pads an RL block with zeroes up to a four-byte boundary.
    let padding = (4 - (size & 3)) & 3;
    for index in 0..padding {
        cpu.write8(
            destination
                .wrapping_add(size as u32)
                .wrapping_add(index as u32),
            0,
        );
    }
    Ok(())
}

/// `HuffUnComp`: expands the BIOS's bit-tree Huffman format.
///
/// Layout (mGBA/GBATEK): 32-bit header (`size << 8 | 0x2_ | unit_bits`), one byte holding
/// `(tree table bytes - 1) / 2`, the tree table itself, then the bitstream. Each tree node
/// has a 6-bit forward offset, a left-terminal flag in bit 7 and a right-terminal flag in
/// bit 6; children are `(node & !1) + offset * 2 + 2` and `+1`. Terminal data lives in the
/// child byte. Bits are consumed MSB first. Units are packed little-endian into 32-bit
/// words, so four-bit data fills the low nibble first.
fn huffman_uncompress(cpu: &mut Cpu) -> Result<(), &'static str> {
    let source = cpu.regs[0] & !3;
    let destination = cpu.regs[1];
    let header = cpu.read32(source);
    let unit_bits = header & 0xF;
    if (header & 0xF0) != 0x20 || (unit_bits != 4 && unit_bits != 8) {
        return Err("bios: Huffman data has the wrong type or unit size");
    }
    let size = (header >> 8) as usize;
    if size > 32 * 1024 * 1024 {
        return Err("bios: Huffman header declares an implausible size");
    }

    let tree_size = u32::from(cpu.read8(source.wrapping_add(4)));
    let tree_bytes = (tree_size << 1).wrapping_add(1);
    let tree_base = source.wrapping_add(5);
    let tree_end = tree_base.wrapping_add(tree_bytes);
    let mut bitstream = tree_end;

    let mut node_address = tree_base;
    let mut node = cpu.read8(node_address);
    let mut word = 0u32;
    let mut bits_left = 0u32;
    let mut block = 0u32;
    let mut filled = 0u32;
    let mut output: Vec<u8> = Vec::with_capacity(size);
    let unit_mask = (1u32 << unit_bits) - 1;

    while output.len() < size {
        if bits_left == 0 {
            word = cpu.read32(bitstream);
            bitstream = bitstream.wrapping_add(4);
            bits_left = 32;
        }
        let right = word & 0x8000_0000 != 0;
        word <<= 1;
        bits_left -= 1;

        let next = (node_address & !1)
            .wrapping_add(u32::from(node & 0x3F) * 2)
            .wrapping_add(2);
        let (terminal, child) = if right {
            (node & 0x40 != 0, next.wrapping_add(1))
        } else {
            (node & 0x80 != 0, next)
        };
        if child < tree_base || child >= tree_end {
            return Err("bios: Huffman tree points outside its table");
        }
        if !terminal {
            node_address = child;
            node = cpu.read8(node_address);
            continue;
        }

        let unit = u32::from(cpu.read8(child)) & unit_mask;
        block |= unit << filled;
        filled += unit_bits;
        if filled == 32 {
            for byte in 0..4 {
                output.push((block >> (byte * 8)) as u8);
            }
            block = 0;
            filled = 0;
        }
        node_address = tree_base;
        node = cpu.read8(node_address);
    }

    for (index, byte) in output.iter().take(size).enumerate() {
        cpu.write8(destination.wrapping_add(index as u32), *byte);
    }
    Ok(())
}

/// `Diff8bitUnFilterWram`/`Diff8bitUnFilterVram`.
fn diff8_unfilter(cpu: &mut Cpu) -> Result<(), &'static str> {
    let source = cpu.regs[0] & !3;
    let destination = cpu.regs[1];
    let header = cpu.read32(source);
    if (header & 0xF0) != 0x80 || (header & 0x0F) != 1 {
        return Err("bios: Diff8 data has the wrong type byte");
    }
    let size = (header >> 8) as usize;
    let mut value = cpu.read8(source.wrapping_add(4));
    cpu.write8(destination, value);
    for index in 1..size {
        value = value.wrapping_add(cpu.read8(source.wrapping_add(4 + index as u32)));
        cpu.write8(destination.wrapping_add(index as u32), value);
    }
    Ok(())
}

/// `Diff16bitUnFilter`.
fn diff16_unfilter(cpu: &mut Cpu) -> Result<(), &'static str> {
    let source = cpu.regs[0] & !3;
    let destination = cpu.regs[1];
    let header = cpu.read32(source);
    if (header & 0xF0) != 0x80 || (header & 0x0F) != 2 {
        return Err("bios: Diff16 data has the wrong type byte");
    }
    let size = (header >> 8) as usize;
    let mut value = cpu.read16(source.wrapping_add(4));
    cpu.write16(destination, value);
    for index in (2..size).step_by(2) {
        value = value.wrapping_add(cpu.read16(source.wrapping_add(4 + index as u32)));
        cpu.write16(destination.wrapping_add(index as u32), value);
    }
    Ok(())
}

/// `BitUnPack`: expands each source unit to a wider destination unit.
fn bit_unpack(cpu: &mut Cpu) -> Result<(), &'static str> {
    let source = cpu.regs[0];
    let destination = cpu.regs[1];
    let info = cpu.regs[2];
    let source_length = cpu.read16(info) as usize;
    let source_width = cpu.read8(info.wrapping_add(2));
    let destination_width = cpu.read8(info.wrapping_add(3));
    let offset_field = cpu.read32(info.wrapping_add(4));
    let offset_value = offset_field & 0x7FFF_FFFF;
    let offset_zeroes = offset_field & 0x8000_0000 != 0;
    if source_width == 0 || source_width > 8 || destination_width == 0 || destination_width > 32 {
        return Err("bios: BitUnPack has an invalid bit width");
    }
    let mask = (1u32 << source_width) - 1;
    let destination_mask = if destination_width == 32 {
        u32::MAX
    } else {
        (1u32 << destination_width) - 1
    };
    let mut output_unit = 0u32;
    let mut output_bits = 0u32;
    let mut destination_address = destination;
    for byte_index in 0..source_length {
        let byte = cpu.read8(source.wrapping_add(byte_index as u32));
        // Source units are packed least-significant unit first (mGBA/BIOS behaviour).
        let mut bits_remaining = 8u32;
        let mut value = u32::from(byte);
        while bits_remaining >= u32::from(source_width) {
            let unit = value & mask;
            value >>= source_width;
            // The offset is added to non-zero units; the zero flag extends it to zeroes too.
            let unit = if unit != 0 || offset_zeroes {
                unit.wrapping_add(offset_value)
            } else {
                0
            };
            output_unit |= (unit & destination_mask) << output_bits;
            output_bits += u32::from(destination_width);
            if output_bits >= 32 {
                cpu.write32(destination_address, output_unit);
                destination_address = destination_address.wrapping_add(4);
                output_unit = 0;
                output_bits = 0;
            }
            bits_remaining -= u32::from(source_width);
        }
    }
    if output_bits > 0 {
        cpu.write32(destination_address, output_unit);
    }
    Ok(())
}

/// `BgAffineSet`: computes the affine parameter pairs for background rotation/scaling.
///
/// The output is in 8.8 fixed point like the hardware registers; M5's PPU will exercise
/// whether the rounding matches the BIOS exactly.
fn bg_affine_set(cpu: &mut Cpu) {
    let source = cpu.regs[0];
    let destination = cpu.regs[1];
    let count = cpu.regs[2];
    for index in 0..count {
        let input = source.wrapping_add(index * 20);
        let output = destination.wrapping_add(index * 16);
        let texture_x = cpu.read32(input) as i32;
        let texture_y = cpu.read32(input.wrapping_add(4)) as i32;
        let screen_x = cpu.read16(input.wrapping_add(8)) as i16 as i32;
        let screen_y = cpu.read16(input.wrapping_add(10)) as i16 as i32;
        let scale_x = cpu.read16(input.wrapping_add(12)) as i16 as i32;
        let scale_y = cpu.read16(input.wrapping_add(14)) as i16 as i32;
        let alpha = cpu.read16(input.wrapping_add(16));
        let (pa, pb, pc, pd) = affine_parameters(scale_x, scale_y, alpha);
        let pa = i32::from(pa);
        let pb = i32::from(pb);
        let pc = i32::from(pc);
        let pd = i32::from(pd);
        let dx = texture_x - ((pa * screen_x + pb * screen_y) >> 8);
        let dy = texture_y - ((pc * screen_x + pd * screen_y) >> 8);
        cpu.write16(output, pa as u16);
        cpu.write16(output.wrapping_add(2), pb as u16);
        cpu.write16(output.wrapping_add(4), pc as u16);
        cpu.write16(output.wrapping_add(6), pd as u16);
        cpu.write32(output.wrapping_add(8), dx as u32);
        cpu.write32(output.wrapping_add(12), dy as u32);
    }
}

/// `ObjAffineSet`: one affine parameter pair per sprite.
fn obj_affine_set(cpu: &mut Cpu) {
    let source = cpu.regs[0];
    let destination = cpu.regs[1];
    let count = cpu.regs[2];
    let stride = cpu.regs[3];
    for index in 0..count {
        let input = source.wrapping_add(index * 8);
        let output = destination.wrapping_add(index * stride);
        let scale_x = cpu.read16(input) as i16 as i32;
        let scale_y = cpu.read16(input.wrapping_add(2)) as i16 as i32;
        let alpha = cpu.read16(input.wrapping_add(4));
        let (pa, pb, pc, pd) = affine_parameters(scale_x, scale_y, alpha);
        cpu.write16(output, pa as u16);
        cpu.write16(output.wrapping_add(2), pb as u16);
        cpu.write16(output.wrapping_add(4), pc as u16);
        cpu.write16(output.wrapping_add(6), pd as u16);
    }
}

/// Turns scale and angle into the four 8.8 fixed-point affine parameters.
fn affine_parameters(scale_x: i32, scale_y: i32, alpha: u16) -> (i16, i16, i16, i16) {
    // The BIOS indexes a 256-entry sine/cosine table with the high byte of the angle.
    let angle = (f64::from(alpha) / 65536.0) * 2.0 * core::f64::consts::PI;
    let (sin, cos) = angle.sin_cos();
    let sin_fixed = (sin * 256.0).round() as i32;
    let cos_fixed = (cos * 256.0).round() as i32;
    let pa = (scale_x * cos_fixed) >> 8;
    let pb = (scale_x * sin_fixed) >> 8;
    let pc = (scale_y * sin_fixed) >> 8;
    let pd = (scale_y * cos_fixed) >> 8;
    (pa as i16, -pb as i16, pc as i16, pd as i16)
}

#[cfg(test)]
mod tests {
    use super::{affine_parameters, arctan2, divide, isqrt};
    use crate::cpu::Cpu;

    #[test]
    fn division_matches_the_bios_register_contract() {
        assert_eq!(divide(7, 2), (3, 1, 3));
        assert_eq!(divide(-7, 2), (-3, -1, 3));
        assert_eq!(divide(1, 0), (0, 0, 0));
    }

    #[test]
    fn square_root_rounds_down() {
        assert_eq!(isqrt(0), 0);
        assert_eq!(isqrt(1), 1);
        assert_eq!(isqrt(15), 3);
        assert_eq!(isqrt(16), 4);
        assert_eq!(isqrt(u32::MAX), 65535);
    }

    #[test]
    fn atan2_covers_the_four_quadrants() {
        assert_eq!(arctan2(0, 1), 0);
        assert_eq!(arctan2(1, 0), 0x4000);
        assert_eq!(arctan2(0, u32::MAX as i32), 0x8000);
        assert_eq!(arctan2(u32::MAX as i32, 0), 0xC000);
    }

    #[test]
    fn cpu_set_copies_16_bit_units() {
        let mut cpu = Cpu::new(vec![0; 0x10000]);
        cpu.write16(0x0300_0000, 0x1234);
        cpu.write16(0x0300_0002, 0x5678);
        cpu.regs[0] = 0x0300_0000;
        cpu.regs[1] = 0x0200_0000;
        cpu.regs[2] = 2;
        assert!(super::call(&mut cpu, 0x0B, 0x0800_0000).is_ok());
        assert_eq!(cpu.read16(0x0200_0000), 0x1234);
        assert_eq!(cpu.read16(0x0200_0002), 0x5678);
        assert_eq!(cpu.regs[0], 0x0300_0004, "CpuSet advances the source");
        assert_eq!(cpu.regs[1], 0x0200_0004, "CpuSet advances the destination");
    }

    #[test]
    fn cpu_set_bit_26_selects_32_bit_units() {
        let mut cpu = Cpu::new(vec![0; 0x10000]);
        // The sound driver copies SoundMainRAM with control 0x04000200: 512 words.
        cpu.write32(0x0300_1000, 0xDEAD_BEEF);
        cpu.write32(0x0300_1004, 0xCAFE_1234);
        cpu.regs[0] = 0x0300_1000;
        cpu.regs[1] = 0x0300_1AA8;
        cpu.regs[2] = 0x0400_0002;
        assert!(super::call(&mut cpu, 0x0B, 0x0800_0000).is_ok());
        assert_eq!(cpu.read32(0x0300_1AA8), 0xDEAD_BEEF);
        assert_eq!(cpu.read32(0x0300_1AAC), 0xCAFE_1234);
    }

    #[test]
    fn cpu_set_bit_24_selects_fill() {
        let mut cpu = Cpu::new(vec![0; 0x10000]);
        cpu.write16(0x0300_0000, 0xABCD);
        cpu.regs[0] = 0x0300_0000;
        cpu.regs[1] = 0x0200_0000;
        cpu.regs[2] = (1 << 24) | 3;
        assert!(super::call(&mut cpu, 0x0B, 0x0800_0000).is_ok());
        assert_eq!(cpu.read16(0x0200_0000), 0xABCD);
        assert_eq!(cpu.read16(0x0200_0002), 0xABCD);
        assert_eq!(cpu.read16(0x0200_0004), 0xABCD);
    }

    #[test]
    fn cpu_fast_set_fills_from_bit_24() {
        let mut cpu = Cpu::new(vec![0; 0x10000]);
        cpu.write32(0x0300_0000, 0x1122_3344);
        cpu.regs[0] = 0x0300_0000;
        cpu.regs[1] = 0x0200_0000;
        cpu.regs[2] = (1 << 24) | 2;
        assert!(super::call(&mut cpu, 0x0C, 0x0800_0000).is_ok());
        assert_eq!(cpu.read32(0x0200_0000), 0x1122_3344);
        assert_eq!(cpu.read32(0x0200_0004), 0x1122_3344);
    }

    #[test]
    fn lz77_decompresses_a_literal_and_a_copy() {
        let mut cpu = Cpu::new(vec![0; 0x10000]);
        // Size 4, type 0x10. GBATEK: flag bits are MSB first and a zero bit means a
        // literal, so 0b0100_0000 copies 'A' and then a 3-byte run from distance 1.
        let data: [u8; 8] = [
            0x10,
            0x04,
            0x00,
            0x00,        // size 4, LZ77 type
            0b0100_0000, // literal, then one compressed run
            b'A',
            0x00,
            0x00,
        ];
        let source = 0x0300_0000u32;
        for (index, byte) in data.iter().enumerate() {
            cpu.write8(source + index as u32, *byte);
        }
        cpu.regs[0] = source;
        cpu.regs[1] = 0x0200_0000;
        assert!(super::call(&mut cpu, 0x11, 0x0800_0000).is_ok());
        assert_eq!(cpu.read8(0x0200_0000), b'A');
        assert_eq!(cpu.read8(0x0200_0003), b'A');
    }

    /// Writes `bytes` into the CPU's address space.
    fn write_bytes(cpu: &mut Cpu, address: u32, bytes: &[u8]) {
        for (index, byte) in bytes.iter().enumerate() {
            cpu.write8(address + index as u32, *byte);
        }
    }

    /// A two-leaf Huffman tree: `0` emits the first byte, `1` emits the second.
    fn huffman_fixture(header_unit: u8, left: u8, right: u8, bitstream: u32) -> Vec<u8> {
        let size = 4u32;
        let header = (size << 8) | 0x20 | u32::from(header_unit);
        let mut data = header.to_le_bytes().to_vec();
        data.push(1); // tree bytes = 2 * 1 + 1 = 3
        data.push(0xC0); // root: both children are terminal, offset 0
        data.push(left);
        data.push(right);
        data.extend_from_slice(&bitstream.to_le_bytes());
        data
    }

    #[test]
    fn huffman_decompresses_eight_bit_units() {
        let mut cpu = Cpu::new(vec![0; 0x10000]);
        // Bits 0,1,1,0 select A, B, B, A.
        let data = huffman_fixture(8, b'A', b'B', 0x6000_0000);
        write_bytes(&mut cpu, 0x0300_0000, &data);
        cpu.regs[0] = 0x0300_0000;
        cpu.regs[1] = 0x0200_0000;
        assert!(super::call(&mut cpu, 0x13, 0x0800_0000).is_ok());
        assert_eq!(
            [
                cpu.read8(0x0200_0000),
                cpu.read8(0x0200_0001),
                cpu.read8(0x0200_0002),
                cpu.read8(0x0200_0003),
            ],
            *b"ABBA"
        );
    }

    #[test]
    fn huffman_packs_four_bit_units_low_nibble_first() {
        let mut cpu = Cpu::new(vec![0; 0x10000]);
        // Same symbol sequence A,B,B,A,A,B,B,A; each byte packs the first unit low.
        let data = huffman_fixture(4, 0x0A, 0x0B, 0x6600_0000);
        write_bytes(&mut cpu, 0x0300_0000, &data);
        cpu.regs[0] = 0x0300_0000;
        cpu.regs[1] = 0x0200_0000;
        assert!(super::call(&mut cpu, 0x13, 0x0800_0000).is_ok());
        let bytes: Vec<u8> = (0..4).map(|index| cpu.read8(0x0200_0000 + index)).collect();
        assert_eq!(bytes, [0xBA, 0xAB, 0xBA, 0xAB]);
    }

    #[test]
    fn bit_unpack_reads_source_units_least_significant_first() {
        let mut cpu = Cpu::new(vec![0; 0x10000]);
        // 0b00011011 with 2-bit source units is 3, 2, 1, 0 from the low end.
        cpu.write8(0x0300_0000, 0b0001_1011);
        cpu.write16(0x0300_0010, 1); // source length in bytes
        cpu.write8(0x0300_0012, 2); // source unit width
        cpu.write8(0x0300_0013, 8); // destination unit width
        cpu.write32(0x0300_0014, 0); // no offset
        cpu.regs[0] = 0x0300_0000;
        cpu.regs[1] = 0x0200_0000;
        cpu.regs[2] = 0x0300_0010;
        assert!(super::call(&mut cpu, 0x10, 0x0800_0000).is_ok());
        let bytes: Vec<u8> = (0..4).map(|index| cpu.read8(0x0200_0000 + index)).collect();
        assert_eq!(bytes, [3, 2, 1, 0]);

        // Zero-data flag set: the offset applies to zero units too.
        cpu.write32(0x0300_0014, 0x8000_0001);
        assert!(super::call(&mut cpu, 0x10, 0x0800_0000).is_ok());
        let bytes: Vec<u8> = (0..4).map(|index| cpu.read8(0x0200_0000 + index)).collect();
        assert_eq!(bytes, [4, 3, 2, 1]);
    }

    #[test]
    fn rl_uncompress_pads_the_destination_to_a_word_boundary() {
        let mut cpu = Cpu::new(vec![0; 0x10000]);
        let data = [0x30, 0x03, 0x00, 0x00, 0x02, b'X', b'Y', b'Z'];
        write_bytes(&mut cpu, 0x0300_0000, &data);
        for offset in 0..4 {
            cpu.write8(0x0200_0000 + offset, 0xEE);
        }
        cpu.regs[0] = 0x0300_0000;
        cpu.regs[1] = 0x0200_0000;
        assert!(super::call(&mut cpu, 0x14, 0x0800_0000).is_ok());
        assert_eq!(cpu.read8(0x0200_0000), b'X');
        assert_eq!(cpu.read8(0x0200_0001), b'Y');
        assert_eq!(cpu.read8(0x0200_0002), b'Z');
        assert_eq!(cpu.read8(0x0200_0003), 0, "padding byte");
    }

    #[test]
    fn vblank_intr_wait_parks_until_vblank_then_returns() {
        let mut cpu = Cpu::new(vec![0; 0x10000]);
        // The VBlank interrupt source is enabled in DISPSTAT.
        cpu.write16(0x0400_0004, 0x0008);
        // A stale VBlank request must be discarded before waiting, or the call would return
        // without waiting at all.
        cpu.bus.request_interrupt(0);
        assert!(super::call(&mut cpu, 0x05, 0x0800_1234).is_ok());
        assert!(
            cpu.bus.cycles() >= 160 * 1232,
            "the wait crossed into VBlank"
        );
        assert_eq!(
            cpu.bus.read16(0x0400_0208) & 1,
            1,
            "IntrWait leaves IME set"
        );
    }

    #[test]
    fn intr_wait_honours_its_mask() {
        let mut cpu = Cpu::new(vec![0; 0x10000]);
        cpu.write16(0x0400_0004, 0x0008 | 0x0010);
        // Wait for HBlank only; VBlank fires first and must not satisfy the wait.
        cpu.regs[0] = 0;
        cpu.regs[1] = 2;
        assert!(super::call(&mut cpu, 0x04, 0x0800_1234).is_ok());
        assert!(cpu.bus.cycles() >= 1006, "HBlank was reached");
        assert!(
            cpu.bus.cycles() < 1232,
            "the wait stopped on the first HBlank"
        );
        assert_eq!(cpu.regs[0], 0, "IntrWait does not write r0");
    }

    #[test]
    fn halt_returns_after_an_enabled_interrupt() {
        let mut cpu = Cpu::new(vec![0; 0x10000]);
        cpu.write16(0x0400_0200, 1); // IE: VBlank
        cpu.write16(0x0400_0004, 0x0008);
        assert!(super::call(&mut cpu, 0x02, 0x0800_1234).is_ok());
        assert!(cpu.bus.in_vblank(), "halt woke on VBlank");
    }

    #[test]
    fn soft_reset_asks_the_caller_to_restart() {
        let mut cpu = Cpu::new(vec![0; 0x10000]);
        let stop = super::call(&mut cpu, 0x00, 0x0800_1234).expect_err("soft reset");
        assert!(matches!(
            stop,
            super::Stop::SoftReset {
                address: 0x0800_1234
            }
        ));
    }

    #[test]
    fn affine_parameters_of_an_unrotated_scale() {
        let (pa, pb, pc, pd) = affine_parameters(0x100, 0x100, 0);
        assert_eq!((pa, pb, pc, pd), (0x100, 0, 0, 0x100));
    }
}
