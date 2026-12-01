//! The GBA memory map, as data.
//!
//! Everything here is a fact about the hardware taken from `docs/HARDWARE.md`; the runtime
//! and the analyzer both need to answer "what lives at this address?" without duplicating
//! magic numbers.
//!
//! The address space is **not** densely mapped: between EWRAM and IWRAM, between IWRAM and
//! the I/O registers, and above the save window there are holes where the bus returns
//! nothing meaningful. [`Region::of`] therefore returns an `Option`.

/// A mapped window of the GBA address space.
///
/// The addresses are described from the CPU's point of view: the cartridge ROM appears
/// three times (one mirror per wait-state area) and the save media sits at `0x0E000000`
/// regardless of whether the cartridge holds SRAM, flash or an EEPROM mapper.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Region {
    /// `0x00000000`, 16 KiB of BIOS.
    Bios,
    /// `0x02000000`, 256 KiB of work RAM.
    Ewram,
    /// `0x03000000`, 32 KiB of fast work RAM.
    Iwram,
    /// `0x04000000`, 1 KiB of memory-mapped registers.
    Io,
    /// `0x05000000`, 1 KiB of palette RAM.
    Palette,
    /// `0x06000000`, 96 KiB of video RAM.
    Vram,
    /// `0x07000000`, 1 KiB of object attribute memory.
    Oam,
    /// `0x08000000`, cartridge ROM through the wait-state 0 mirror.
    CartridgeRom0,
    /// `0x0A000000`, cartridge ROM through the wait-state 1 mirror.
    CartridgeRom1,
    /// `0x0C000000`, cartridge ROM through the wait-state 2 mirror.
    CartridgeRom2,
    /// `0x0E000000`, 64 KiB save media window (SRAM or flash).
    SaveMedia,
}

impl Region {
    /// Every mapped region, in ascending address order.
    pub const ALL: [Self; 11] = [
        Self::Bios,
        Self::Ewram,
        Self::Iwram,
        Self::Io,
        Self::Palette,
        Self::Vram,
        Self::Oam,
        Self::CartridgeRom0,
        Self::CartridgeRom1,
        Self::CartridgeRom2,
        Self::SaveMedia,
    ];

    /// First address of the region.
    #[must_use]
    pub const fn start(self) -> u32 {
        match self {
            Self::Bios => 0x0000_0000,
            Self::Ewram => 0x0200_0000,
            Self::Iwram => 0x0300_0000,
            Self::Io => 0x0400_0000,
            Self::Palette => 0x0500_0000,
            Self::Vram => 0x0600_0000,
            Self::Oam => 0x0700_0000,
            Self::CartridgeRom0 => 0x0800_0000,
            Self::CartridgeRom1 => 0x0A00_0000,
            Self::CartridgeRom2 => 0x0C00_0000,
            Self::SaveMedia => 0x0E00_0000,
        }
    }

    /// Size of the region in bytes.
    ///
    /// The three ROM mirrors are each 32 MiB: the largest cartridge the bus can decode.
    #[must_use]
    pub const fn size(self) -> u32 {
        match self {
            Self::Bios => 0x4000,
            Self::Ewram => 0x0004_0000,
            Self::Iwram => 0x0000_8000,
            Self::Io => 0x0000_0400,
            Self::Palette => 0x0000_0400,
            Self::Vram => 0x0001_8000,
            Self::Oam => 0x0000_0400,
            Self::CartridgeRom0 | Self::CartridgeRom1 | Self::CartridgeRom2 => 0x0200_0000,
            Self::SaveMedia => 0x0001_0000,
        }
    }

    /// One past the last address of the region.
    #[must_use]
    pub const fn end(self) -> u32 {
        self.start() + self.size()
    }

    /// The region containing `address`, or `None` when nothing is mapped there.
    #[must_use]
    pub const fn of(address: u32) -> Option<Self> {
        let mut index = 0;
        while index < Self::ALL.len() {
            let region = Self::ALL[index];
            if address >= region.start() && address < region.end() {
                return Some(region);
            }
            index += 1;
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::Region;

    #[test]
    fn maps_representative_addresses() {
        assert_eq!(Region::of(0x0000_0000), Some(Region::Bios));
        assert_eq!(Region::of(0x0000_3FFF), Some(Region::Bios));
        assert_eq!(Region::of(0x0200_0000), Some(Region::Ewram));
        assert_eq!(Region::of(0x0203_FFFF), Some(Region::Ewram));
        assert_eq!(Region::of(0x0300_7FFF), Some(Region::Iwram));
        assert_eq!(Region::of(0x0400_0000), Some(Region::Io));
        assert_eq!(Region::of(0x0500_0000), Some(Region::Palette));
        assert_eq!(Region::of(0x0600_0000), Some(Region::Vram));
        assert_eq!(Region::of(0x0700_0000), Some(Region::Oam));
        assert_eq!(Region::of(0x0800_0204), Some(Region::CartridgeRom0));
        assert_eq!(Region::of(0x0A00_0000), Some(Region::CartridgeRom1));
        assert_eq!(Region::of(0x0CFF_FFFF), Some(Region::CartridgeRom2));
        assert_eq!(Region::of(0x0E00_0000), Some(Region::SaveMedia));
    }

    #[test]
    fn holes_in_the_map_are_reported_as_unmapped() {
        assert_eq!(Region::of(0x0000_4000), None);
        assert_eq!(Region::of(0x01FF_FFFF), None);
        assert_eq!(Region::of(0x0204_0000), None);
        assert_eq!(Region::of(0x0340_0000), None);
        assert_eq!(Region::of(0x0601_8000), None);
        assert_eq!(Region::of(0x0700_0400), None);
        assert_eq!(Region::of(0x0E01_0000), None);
        assert_eq!(Region::of(0xFFFF_FFFF), None);
    }

    #[test]
    fn regions_are_sorted_and_do_not_overlap() {
        for pair in Region::ALL.windows(2) {
            assert!(
                pair[0].end() <= pair[1].start(),
                "{:?} overlaps {:?}",
                pair[0],
                pair[1]
            );
        }
    }

    #[test]
    fn region_sizes_match_the_hardware() {
        assert_eq!(Region::Bios.size(), 16 * 1024);
        assert_eq!(Region::Ewram.size(), 256 * 1024);
        assert_eq!(Region::Iwram.size(), 32 * 1024);
        assert_eq!(Region::Vram.size(), 96 * 1024);
        assert_eq!(Region::Oam.size(), 1024);
        assert_eq!(Region::SaveMedia.size(), 64 * 1024);
        assert_eq!(Region::CartridgeRom0.size(), 32 * 1024 * 1024);
    }
}
