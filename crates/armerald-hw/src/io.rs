//! Addresses of the memory-mapped registers the runtime models.
//!
//! Only the registers the game demonstrably touches are listed; the full table lives in
//! `docs/HARDWARE.md`. Names follow GBATEK so that code and documentation can be compared
//! line by line.

/// Display control (`DISPCNT`).
pub const DISPCNT: u32 = 0x0400_0000;
/// Display status (`DISPSTAT`): VBlank/HBlank/VCount interrupts.
pub const DISPSTAT: u32 = 0x0400_0004;
/// Current scanline (`VCOUNT`).
pub const VCOUNT: u32 = 0x0400_0006;
/// Background 0 control (`BG0CNT`); `BG1CNT`–`BG3CNT` follow every two bytes.
pub const BG0CNT: u32 = 0x0400_0008;
/// Window 0 horizontal range (`WIN0H`).
pub const WIN0H: u32 = 0x0400_0040;
/// Blend control (`BLDCNT`).
pub const BLDCNT: u32 = 0x0400_0050;
/// Blend coefficients (`BLDALPHA`).
pub const BLDALPHA: u32 = 0x0400_0052;
/// Blend brightness (`BLDY`).
pub const BLDY: u32 = 0x0400_0054;
/// Sound control (`SOUNDCNT_L`).
pub const SOUNDCNT_L: u32 = 0x0400_0080;
/// Sound bias, which determines the real sample rate and DC offset.
pub const SOUNDBIAS: u32 = 0x0400_0088;
/// DMA0 source address (`DMA0SAD`); each channel's block starts here.
pub const DMA0SAD: u32 = 0x0400_00B0;
/// Timer 0 reload/value (`TM0CNT_L`); each timer's block starts here.
pub const TM0CNT_L: u32 = 0x0400_0100;
/// Keypad input (`KEYINPUT`).
pub const KEYINPUT: u32 = 0x0400_0130;
/// Serial control (`SIOCNT`).
pub const SIOCNT: u32 = 0x0400_0128;
/// Interrupt enable (`IE`).
pub const IE: u32 = 0x0400_0200;
/// Interrupt request flags (`IF`).
pub const IF: u32 = 0x0400_0202;
/// Wait-state control (`WAITCNT`).
pub const WAITCNT: u32 = 0x0400_0204;
/// Master interrupt enable (`IME`).
pub const IME: u32 = 0x0400_0208;
/// General-purpose I/O data, used to bit-bang the RTC (`GPIO_DATA`).
///
/// The cartridge GPIO port lives in the Game Pak window, not the CPU I/O block:
/// `0x040000C4` is DMA1's word count.
pub const GPIO_DATA: u32 = 0x0800_00C4;
/// General-purpose I/O direction (`GPIO_DIR`).
pub const GPIO_DIR: u32 = 0x0800_00C6;
/// General-purpose I/O control (`GPIO_CNT`).
pub const GPIO_CNT: u32 = 0x0800_00C8;

/// Base of the interrupt vectors the BIOS dispatches through, in EWRAM.
pub const IRQ_HANDLER_POINTER: u32 = 0x0300_7FFC;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Region;

    #[test]
    fn registers_live_in_the_io_region() {
        for address in [
            DISPCNT, DISPSTAT, VCOUNT, BG0CNT, WIN0H, BLDCNT, SOUNDCNT_L, SOUNDBIAS, DMA0SAD,
            TM0CNT_L, KEYINPUT, SIOCNT, IE, IF, WAITCNT, IME,
        ] {
            assert_eq!(
                Region::of(address),
                Some(Region::Io),
                "{address:#010X} is not in the IO area"
            );
        }
        assert_eq!(Region::of(GPIO_DATA), Some(Region::CartridgeRom0));
        assert_eq!(Region::of(GPIO_DIR), Some(Region::CartridgeRom0));
        assert_eq!(Region::of(GPIO_CNT), Some(Region::CartridgeRom0));
    }

    #[test]
    fn interrupt_registers_are_adjacent_as_documented() {
        assert_eq!(IF - IE, 2);
        assert_eq!(IME - WAITCNT, 4);
    }
}
