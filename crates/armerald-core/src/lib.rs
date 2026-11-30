//! Core layer of Armerald: cartridge image loading, header decoding and the
//! address-space helpers every other crate builds on.
//!
//! The crate is deliberately free of hardware knowledge; it only knows what a GBA
//! cartridge *file* looks like. Anything about how the hardware behaves lives in
//! `armerald-hw` and `armerald-rt`.
//!
//! ```no_run
//! use armerald_core::Rom;
//!
//! let rom = Rom::load("rom/Pokemon - Edicion Esmeralda (Spain).gba")?;
//! println!("{} ({})", rom.title(), rom.sha1_hex());
//! # Ok::<(), armerald_core::RomError>(())
//! ```

#![forbid(unsafe_code)]

mod digest;
mod error;
mod header;
mod rom;
mod save;

pub use error::RomError;
pub use header::{
    DEVICE_TYPE_OFFSET, ENTRY_OFFSET, FIXED_VALUE_OFFSET, GAME_CODE_LEN, GAME_CODE_OFFSET,
    HEADER_CHECKSUM_OFFSET, HEADER_LEN, LOGO_LEN, LOGO_OFFSET, MAIN_UNIT_CODE_OFFSET,
    MAKER_CODE_LEN, MAKER_CODE_OFFSET, NINTENDO_LOGO_SHA1, TITLE_LEN, TITLE_OFFSET, VERSION_OFFSET,
    Header,
};
pub use rom::Rom;
pub use save::{SaveInfo, SaveType, SignatureHit, detect as detect_save_info};

/// Base address of the cartridge ROM in the GBA address space.
pub const ROM_BASE: u32 = 0x0800_0000;

/// Size of the cartridge image this project targets (16 MiB).
pub const ROM_SIZE_16MIB: usize = 16 * 1024 * 1024;

/// Smallest size accepted as a cartridge image (32 KiB).
pub const ROM_MIN_SIZE: usize = 32 * 1024;

/// Largest addressable cartridge image (32 MiB).
pub const ROM_MAX_SIZE: usize = 32 * 1024 * 1024;

/// Relative path, from the repository root, where the cartridge image is expected.
pub const DEFAULT_ROM_PATH: &str = "rom/Pokemon - Edicion Esmeralda (Spain).gba";

/// Returns `true` if `size` is a size the GBA cartridge bus can address.
///
/// GBA cartridges come in power-of-two sizes (32 KiB up to 32 MiB). Anything else
/// is a truncated dump, a header-less file or not a cartridge image at all.
#[must_use]
pub const fn is_valid_cartridge_size(size: usize) -> bool {
    size >= ROM_MIN_SIZE && size <= ROM_MAX_SIZE && size.is_power_of_two()
}

#[cfg(test)]
mod size_tests {
    use super::{is_valid_cartridge_size, ROM_SIZE_16MIB};

    #[test]
    fn accepts_power_of_two_sizes_within_range() {
        assert!(is_valid_cartridge_size(ROM_SIZE_16MIB));
        assert!(is_valid_cartridge_size(32 * 1024));
        assert!(is_valid_cartridge_size(32 * 1024 * 1024));
    }

    #[test]
    fn rejects_non_power_of_two_and_out_of_range_sizes() {
        assert!(!is_valid_cartridge_size(0));
        assert!(!is_valid_cartridge_size(1_000));
        assert!(!is_valid_cartridge_size(ROM_SIZE_16MIB - 4));
        assert!(!is_valid_cartridge_size(64 * 1024 * 1024));
    }
}
