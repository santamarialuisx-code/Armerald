//! Typed errors for cartridge loading and validation.

use std::path::PathBuf;

/// Every way loading or validating a cartridge image can fail.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum RomError {
    /// The image could not be read from disk.
    #[error("failed to read cartridge image at {path}: {source}")]
    Io {
        /// Path that was handed to [`crate::Rom::load`].
        path: PathBuf,
        /// Underlying I/O failure.
        #[source]
        source: std::io::Error,
    },

    /// The file is smaller than a cartridge header.
    #[error("cartridge image is truncated: {size} bytes, at least {min} bytes required")]
    Truncated {
        /// Size of the image in bytes.
        size: usize,
        /// Minimum acceptable size.
        min: usize,
    },

    /// The file size is not a size a GBA cartridge can have.
    #[error("invalid cartridge image size: {size} bytes (expected a power of two up to 32 MiB)")]
    InvalidSize {
        /// Size of the image in bytes.
        size: usize,
    },

    /// The header complement check does not match its contents.
    #[error("header checksum mismatch: stored 0x{stored:02X}, computed 0x{computed:02X}")]
    HeaderChecksum {
        /// Value stored at offset `0xBD`.
        stored: u8,
        /// Value computed from the bytes at `0xA0..=0xBC`.
        computed: u8,
    },

    /// The first word is not the unconditional ARM branch every cartridge starts with.
    #[error(
        "entry point at offset 0x0000 is not an ARM branch instruction (opcode {opcode:#010X})"
    )]
    InvalidEntryPoint {
        /// The 32-bit word stored at offset `0x0000`.
        opcode: u32,
    },
}
