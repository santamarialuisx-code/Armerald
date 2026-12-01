//! Decoding of the 192-byte GBA cartridge header.

use serde::Serialize;

use crate::ROM_BASE;
use crate::digest;
use crate::error::RomError;

/// Length of the cartridge header, in bytes.
pub const HEADER_LEN: usize = 0x00C0;
/// Offset of the entry-point branch instruction.
pub const ENTRY_OFFSET: usize = 0x0000;
/// Offset of the Nintendo logo region.
pub const LOGO_OFFSET: usize = 0x0004;
/// Length of the Nintendo logo region, in bytes.
pub const LOGO_LEN: usize = 0x009C;
/// Offset of the game title.
pub const TITLE_OFFSET: usize = 0x00A0;
/// Length of the game title field, in bytes.
pub const TITLE_LEN: usize = 12;
/// Offset of the four-character game code.
pub const GAME_CODE_OFFSET: usize = 0x00AC;
/// Length of the game code field.
pub const GAME_CODE_LEN: usize = 4;
/// Offset of the two-character maker code.
pub const MAKER_CODE_OFFSET: usize = 0x00B0;
/// Length of the maker code field.
pub const MAKER_CODE_LEN: usize = 2;
/// Offset of the fixed `0x96` byte.
pub const FIXED_VALUE_OFFSET: usize = 0x00B2;
/// Offset of the main unit code byte.
pub const MAIN_UNIT_CODE_OFFSET: usize = 0x00B3;
/// Offset of the device type byte.
pub const DEVICE_TYPE_OFFSET: usize = 0x00B4;
/// Offset of the software version byte.
pub const VERSION_OFFSET: usize = 0x00BC;
/// Offset of the header complement check.
pub const HEADER_CHECKSUM_OFFSET: usize = 0x00BD;

/// SHA-1 of the canonical Nintendo boot logo region (`0x04..0xA0`).
///
/// The artwork itself is intentionally *not* reproduced in this repository: the digest
/// is enough to tell a genuine header from a modified one without redistributing the
/// trademark. See `docs/ROM.md`.
pub const NINTENDO_LOGO_SHA1: &str = "17daa0fec02fc33c0f6abb549a8b80b6613b48ee";

/// The decoded cartridge header.
///
/// Text fields are rendered as printable ASCII; a field ends at the first `0x00` byte,
/// which is how Nintendo pads them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Header {
    /// Game title, without trailing padding (`POKEMON EMER`).
    pub title: String,
    /// Four-character game code (`BPES`). The last character is the region.
    pub game_code: String,
    /// Two-character maker code (`01`).
    pub maker_code: String,
    /// Byte at `0xB2`, fixed to `0x96` on every cartridge.
    pub fixed_value: u8,
    /// Byte at `0xB3`; `0x00` on a retail GBA.
    pub main_unit_code: u8,
    /// Byte at `0xB4`; `0x00` when the header claims no extra hardware.
    pub device_type: u8,
    /// Software revision at `0xBC`.
    pub software_version: u8,
    /// Complement check as stored at `0xBD`.
    pub header_checksum: u8,
    /// Complement check recomputed from the header contents.
    pub header_checksum_computed: u8,
    /// SHA-1 of the logo region, as lowercase hex.
    pub nintendo_logo_sha1: String,
    /// Whether the logo region matches the canonical GBA boot logo.
    pub nintendo_logo_valid: bool,
    /// Raw 32-bit word at offset `0x0000`.
    pub entry_opcode: u32,
    /// Absolute GBA address the entry-point branch jumps to (`0x08000204`).
    pub entry_point: u32,
}

impl Header {
    /// Decodes the header out of the first [`HEADER_LEN`] bytes of `image`.
    ///
    /// # Errors
    ///
    /// Returns [`RomError::Truncated`] if `image` is shorter than the header and
    /// [`RomError::InvalidEntryPoint`] if the first word is not an ARM branch.
    pub fn parse(image: &[u8]) -> Result<Self, RomError> {
        if image.len() < HEADER_LEN {
            return Err(RomError::Truncated {
                size: image.len(),
                min: HEADER_LEN,
            });
        }

        let entry_opcode = u32::from_le_bytes([
            image[ENTRY_OFFSET],
            image[ENTRY_OFFSET + 1],
            image[ENTRY_OFFSET + 2],
            image[ENTRY_OFFSET + 3],
        ]);

        let logo_sha1_bytes = digest::sha1(&image[LOGO_OFFSET..LOGO_OFFSET + LOGO_LEN]);
        let nintendo_logo_sha1 = digest::hex(&logo_sha1_bytes);

        let header = Self {
            title: ascii_field(&image[TITLE_OFFSET..TITLE_OFFSET + TITLE_LEN]),
            game_code: ascii_field(&image[GAME_CODE_OFFSET..GAME_CODE_OFFSET + GAME_CODE_LEN]),
            maker_code: ascii_field(&image[MAKER_CODE_OFFSET..MAKER_CODE_OFFSET + MAKER_CODE_LEN]),
            fixed_value: image[FIXED_VALUE_OFFSET],
            main_unit_code: image[MAIN_UNIT_CODE_OFFSET],
            device_type: image[DEVICE_TYPE_OFFSET],
            software_version: image[VERSION_OFFSET],
            header_checksum: image[HEADER_CHECKSUM_OFFSET],
            header_checksum_computed: complement_check(image),
            nintendo_logo_valid: nintendo_logo_sha1 == NINTENDO_LOGO_SHA1,
            nintendo_logo_sha1,
            entry_opcode,
            entry_point: decode_entry_point(entry_opcode)?,
        };

        Ok(header)
    }

    /// Whether the stored complement check matches the recomputed one.
    #[must_use]
    pub fn header_checksum_valid(&self) -> bool {
        self.header_checksum == self.header_checksum_computed
    }
}

/// Recomputes the header complement check of `image` (`GBATEK`: `0xA0..=0xBC`).
#[must_use]
pub fn complement_check(image: &[u8]) -> u8 {
    let mut sum: u8 = 0;
    let mut offset = TITLE_OFFSET;
    while offset <= VERSION_OFFSET {
        sum = sum.wrapping_sub(image[offset]);
        offset += 1;
    }
    sum.wrapping_sub(0x19)
}

/// Turns the word at offset `0x0000` into the absolute branch target.
///
/// The cartridge entry is always an unconditional ARM `B` placed at `0x08000000`, so the
/// target is `0x08000000 + 8 + sign_extend(imm24) << 2`.
fn decode_entry_point(opcode: u32) -> Result<u32, RomError> {
    // `cond = 0b1110` (always), `101` (branch), `L = 0` (no link): bits 31:24 are `0xEA`.
    // A conditional branch or `bl` at offset 0 is not a reset vector the CPU can run.
    if (opcode & 0xFF00_0000) != 0xEA00_0000 {
        return Err(RomError::InvalidEntryPoint { opcode });
    }

    let immediate = (opcode & 0x00FF_FFFF) as i32;
    // Sign-extend the 24-bit field into 32 bits, then turn it into a byte offset (`<< 2`).
    let offset = (immediate << 8) >> 6;
    Ok(ROM_BASE.wrapping_add(8).wrapping_add_signed(offset))
}

/// Renders a fixed-width ASCII header field, stopping at the first NUL.
fn ascii_field(bytes: &[u8]) -> String {
    bytes
        .iter()
        .copied()
        .take_while(|&byte| byte != 0)
        .map(|byte| {
            if byte.is_ascii_graphic() || byte == b' ' {
                char::from(byte)
            } else {
                '.'
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::{HEADER_LEN, Header, NINTENDO_LOGO_SHA1, complement_check, decode_entry_point};

    /// Minimal header-only image: branch to `0x08000204`, titled `POKEMON EMER`, `BPES`.
    fn header_image() -> Vec<u8> {
        let mut image = vec![0u8; HEADER_LEN];
        image[0..4].copy_from_slice(&0xEA00_007Fu32.to_le_bytes());
        image[0x04..0xA0].fill(0x5A);
        image[0xA0..0xAC].copy_from_slice(b"POKEMON EMER");
        image[0xAC..0xB0].copy_from_slice(b"BPES");
        image[0xB0..0xB2].copy_from_slice(b"01");
        image[0xB2] = 0x96;
        image[0xBD] = complement_check(&image);
        image
    }

    #[test]
    fn parses_every_documented_field() {
        let header = Header::parse(&header_image()).expect("synthetic header must parse");

        assert_eq!(header.title, "POKEMON EMER");
        assert_eq!(header.game_code, "BPES");
        assert_eq!(header.maker_code, "01");
        assert_eq!(header.fixed_value, 0x96);
        assert_eq!(header.main_unit_code, 0x00);
        assert_eq!(header.device_type, 0x00);
        assert_eq!(header.software_version, 0x00);
        assert_eq!(header.entry_point, 0x0800_0204);
        assert_eq!(header.entry_opcode, 0xEA00_007F);
        assert!(header.header_checksum_valid());
        assert_eq!(header.header_checksum, 0x64);
    }

    #[test]
    fn synthetic_logo_does_not_match_the_canonical_digest() {
        let header = Header::parse(&header_image()).expect("synthetic header must parse");
        assert!(!header.nintendo_logo_valid);
        assert_ne!(header.nintendo_logo_sha1, NINTENDO_LOGO_SHA1);
        assert_eq!(header.nintendo_logo_sha1.len(), 40);
    }

    #[test]
    fn entry_point_is_a_signed_pc_relative_branch() {
        // Backwards branch: 0xEAFFFFFE -> 0x08000000 + 8 + (-2 << 2) = 0x08000000.
        assert_eq!(
            decode_entry_point(0xEAFF_FFFE).expect("branch"),
            0x0800_0000
        );
        // Forwards branch: 0xEA00007F -> 0x08000204.
        assert_eq!(
            decode_entry_point(0xEA00_007F).expect("branch"),
            0x0800_0204
        );
        // Not a branch at all (`mov r0, #0`).
        assert!(decode_entry_point(0xE3A0_0000).is_err());
        // A link branch is not a valid entry point either.
        assert!(decode_entry_point(0xEB00_0000).is_err());
        // Conditional branches share opcode `101` but cannot be the reset vector: the
        // condition flags are not under the cartridge's control at reset.
        assert!(decode_entry_point(0x0A00_007F).is_err(), "b<eq>");
        assert!(decode_entry_point(0x1A00_007F).is_err(), "b<ne>");
    }

    #[test]
    fn title_stops_at_the_first_nul_and_sanitises_non_ascii() {
        let mut image = header_image();
        image[0xA0..0xAC].copy_from_slice(b"AB\0CDEFGHI\xFF\x02");
        let header = Header::parse(&image).expect("header must parse");
        assert_eq!(header.title, "AB");
    }
}
