//! The validated cartridge image.

use std::path::Path;

use crate::ROM_BASE;
use crate::digest;
use crate::error::RomError;
use crate::header::{HEADER_LEN, Header};
use crate::save::{self, SaveInfo};

/// A cartridge image that has been read, size-checked and header-validated.
///
/// Construct one with [`Rom::load`] for a file on disk or [`Rom::from_bytes`] for an
/// image already in memory. Both validate the same invariants, so a `Rom` value is
/// always safe to map addresses against.
#[derive(Debug)]
pub struct Rom {
    bytes: Vec<u8>,
    header: Header,
    sha1: [u8; 20],
}

impl Rom {
    /// Reads and validates the cartridge image stored at `path`.
    ///
    /// # Errors
    ///
    /// Returns [`RomError::Io`] if the file cannot be read, plus every error
    /// [`Rom::from_bytes`] can produce.
    pub fn load(path: impl AsRef<Path>) -> Result<Self, RomError> {
        let path = path.as_ref();
        let bytes = std::fs::read(path).map_err(|source| RomError::Io {
            path: path.to_path_buf(),
            source,
        })?;

        tracing::debug!(
            path = %path.display(),
            size = bytes.len(),
            "cartridge image read from disk"
        );

        Self::from_bytes(bytes)
    }

    /// Validates an in-memory cartridge image.
    ///
    /// The checks are, in order: the image holds at least a header, the size is one a
    /// GBA cartridge can have, the first word is an ARM branch, and the header
    /// complement check matches. A mismatching *Nintendo logo* is deliberately not
    /// fatal: it is reported through [`Header::nintendo_logo_valid`] instead, because a
    /// legally patched image may replace it.
    ///
    /// # Errors
    ///
    /// See [`RomError`].
    pub fn from_bytes(bytes: Vec<u8>) -> Result<Self, RomError> {
        let size = bytes.len();

        if size < HEADER_LEN {
            return Err(RomError::Truncated {
                size,
                min: HEADER_LEN,
            });
        }
        if !crate::is_valid_cartridge_size(size) {
            return Err(RomError::InvalidSize { size });
        }

        let header = Header::parse(&bytes)?;
        if !header.header_checksum_valid() {
            return Err(RomError::HeaderChecksum {
                stored: header.header_checksum,
                computed: header.header_checksum_computed,
            });
        }

        let sha1 = digest::sha1(&bytes);

        tracing::debug!(
            sha1 = %digest::hex(&sha1),
            title = %header.title,
            game_code = %header.game_code,
            entry_point = %format_args!("{:#010X}", header.entry_point),
            "cartridge image validated"
        );

        Ok(Self {
            bytes,
            header,
            sha1,
        })
    }

    /// The raw image bytes.
    #[must_use]
    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    /// The decoded header.
    #[must_use]
    pub fn header(&self) -> &Header {
        &self.header
    }

    /// SHA-1 of the whole image.
    #[must_use]
    pub fn sha1(&self) -> [u8; 20] {
        self.sha1
    }

    /// SHA-1 of the whole image, as lowercase hexadecimal.
    #[must_use]
    pub fn sha1_hex(&self) -> String {
        digest::hex(&self.sha1)
    }

    /// Image size in bytes.
    #[must_use]
    pub fn len(&self) -> usize {
        self.bytes.len()
    }

    /// Always `false`: the loader rejects empty (and truncated) images.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.bytes.is_empty()
    }

    /// Game title, without padding (`POKEMON EMER`).
    #[must_use]
    pub fn title(&self) -> &str {
        &self.header.title
    }

    /// Four-character game code (`BPES`).
    #[must_use]
    pub fn game_code(&self) -> &str {
        &self.header.game_code
    }

    /// Two-character maker code (`01`).
    #[must_use]
    pub fn maker_code(&self) -> &str {
        &self.header.maker_code
    }

    /// Software revision from the header (`0xBC`).
    #[must_use]
    pub fn version(&self) -> u8 {
        self.header.software_version
    }

    /// Absolute GBA address of the first instruction executed.
    #[must_use]
    pub fn entry_point(&self) -> u32 {
        self.header.entry_point
    }

    /// Converts an absolute cartridge address into an image offset.
    ///
    /// Returns `None` for any address outside `0x08000000..0x08000000 + len`.
    #[must_use]
    pub fn offset_of(&self, address: u32) -> Option<usize> {
        let offset = address.checked_sub(ROM_BASE)? as usize;
        (offset < self.bytes.len()).then_some(offset)
    }

    /// Converts an image offset into an absolute cartridge address.
    #[must_use]
    pub fn address_of(offset: usize) -> u32 {
        ROM_BASE.wrapping_add(offset as u32)
    }

    /// Reads a little-endian 16-bit word at `offset`.
    #[must_use]
    pub fn read_u16(&self, offset: usize) -> Option<u16> {
        let end = offset.checked_add(2)?;
        let bytes = self.bytes.get(offset..end)?;
        Some(u16::from_le_bytes([bytes[0], bytes[1]]))
    }

    /// Reads a little-endian 32-bit word at `offset`.
    #[must_use]
    pub fn read_u32(&self, offset: usize) -> Option<u32> {
        let end = offset.checked_add(4)?;
        let bytes = self.bytes.get(offset..end)?;
        Some(u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
    }

    /// Borrows `len` bytes starting at `offset`, if they exist.
    #[must_use]
    pub fn slice(&self, offset: usize, len: usize) -> Option<&[u8]> {
        let end = offset.checked_add(len)?;
        self.bytes.get(offset..end)
    }

    /// Detects the save media and real-time clock driver by scanning for the
    /// library signatures embedded in the image.
    ///
    /// This is a full pass over the image, so it is exposed as an explicit call
    /// rather than being part of [`Rom::load`].
    #[must_use]
    pub fn detect_save_info(&self) -> SaveInfo {
        save::detect(&self.bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::Rom;
    use crate::ROM_SIZE_16MIB;
    use crate::error::RomError;
    use crate::header::complement_check;
    use crate::save::SaveType;

    /// Builds a 16 MiB synthetic image with a valid header and no game data.
    ///
    /// The logo region is filled with a recognisable pattern instead of the real
    /// artwork, so this fixture must never verify as a Nintendo-logo match.
    pub(crate) fn synthetic_image() -> Vec<u8> {
        let mut image = vec![0u8; ROM_SIZE_16MIB];

        // Entry point: `b 0x08000204`.
        image[0..4].copy_from_slice(&0xEA00_007Fu32.to_le_bytes());

        for (index, byte) in image[0x04..0xA0].iter_mut().enumerate() {
            *byte = (index as u8).wrapping_mul(7).wrapping_add(3);
        }

        image[0xA0..0xAC].copy_from_slice(b"POKEMON EMER");
        image[0xAC..0xB0].copy_from_slice(b"BPES");
        image[0xB0..0xB2].copy_from_slice(b"01");
        image[0xB2] = 0x96;
        image[0xBD] = complement_check(&image);

        image
    }

    #[test]
    fn loads_a_synthetic_image_and_exposes_the_header() {
        let rom = Rom::from_bytes(synthetic_image()).expect("synthetic image must load");

        assert_eq!(rom.len(), ROM_SIZE_16MIB);
        assert!(!rom.is_empty());
        assert_eq!(rom.title(), "POKEMON EMER");
        assert_eq!(rom.game_code(), "BPES");
        assert_eq!(rom.maker_code(), "01");
        assert_eq!(rom.version(), 0);
        assert_eq!(rom.entry_point(), 0x0800_0204);
        assert_eq!(rom.sha1_hex().len(), 40);
        assert!(rom.header().header_checksum_valid());
        assert!(!rom.header().nintendo_logo_valid);
    }

    #[test]
    fn rejects_a_truncated_image() {
        let error = Rom::from_bytes(vec![0u8; 64]).expect_err("must be rejected");
        assert!(matches!(error, RomError::Truncated { size: 64, .. }));
    }

    #[test]
    fn rejects_a_size_no_cartridge_can_have() {
        let error = Rom::from_bytes(vec![0u8; 1_000]).expect_err("must be rejected");
        assert!(matches!(error, RomError::InvalidSize { size: 1_000 }));
    }

    #[test]
    fn rejects_a_corrupted_header_checksum() {
        let mut image = synthetic_image();
        image[0xBD] = image[0xBD].wrapping_add(1);

        let error = Rom::from_bytes(image).expect_err("must be rejected");
        assert!(matches!(
            error,
            RomError::HeaderChecksum {
                stored,
                computed
            } if stored == computed.wrapping_add(1)
        ));
    }

    #[test]
    fn rejects_an_entry_point_that_is_not_a_branch() {
        let mut image = synthetic_image();
        image[0..4].copy_from_slice(&0xE3A0_0000u32.to_le_bytes());

        let error = Rom::from_bytes(image).expect_err("must be rejected");
        assert!(matches!(
            error,
            RomError::InvalidEntryPoint {
                opcode: 0xE3A0_0000
            }
        ));
    }

    #[test]
    fn rejects_a_conditional_branch_as_the_entry_point() {
        // `bne 0x08000204`: opcode 101, but not the unconditional reset branch.
        let mut image = synthetic_image();
        image[0..4].copy_from_slice(&0x1A00_007Fu32.to_le_bytes());

        let error = Rom::from_bytes(image).expect_err("must be rejected");
        assert!(matches!(
            error,
            RomError::InvalidEntryPoint {
                opcode: 0x1A00_007F
            }
        ));
    }

    #[test]
    fn maps_addresses_to_offsets_and_back() {
        let rom = Rom::from_bytes(synthetic_image()).expect("synthetic image must load");

        assert_eq!(rom.offset_of(0x0800_0000), Some(0));
        assert_eq!(rom.offset_of(0x0800_0204), Some(0x0204));
        assert_eq!(rom.offset_of(0x08FF_FFFF), Some(ROM_SIZE_16MIB - 1));
        assert_eq!(rom.offset_of(0x0900_0000), None);
        assert_eq!(rom.offset_of(0x0700_0000), None);

        assert_eq!(Rom::address_of(0), 0x0800_0000);
        assert_eq!(Rom::address_of(0x0204), 0x0800_0204);
    }

    #[test]
    fn reads_words_and_slices_within_bounds() {
        let mut image = synthetic_image();
        image[0x0300..0x0304].copy_from_slice(&0xDEAD_BEEFu32.to_le_bytes());
        let rom = Rom::from_bytes(image).expect("synthetic image must load");

        assert_eq!(rom.read_u32(0x0300), Some(0xDEAD_BEEF));
        assert_eq!(rom.read_u16(0x0300), Some(0xBEEF));
        assert_eq!(rom.read_u32(ROM_SIZE_16MIB - 2), None);
        assert_eq!(rom.read_u16(ROM_SIZE_16MIB - 1), None);
        assert_eq!(rom.slice(0x0300, 2), Some(&[0xEF, 0xBE][..]));
        assert_eq!(rom.slice(ROM_SIZE_16MIB - 1, 2), None);
        assert_eq!(rom.slice(0, 0), Some(&[][..]));
    }

    #[test]
    fn detects_flash1m_and_sii_rtc_signatures() {
        let mut image = synthetic_image();
        image[0x1000..0x100C].copy_from_slice(b"FLASH1M_V103");
        image[0x2000..0x200B].copy_from_slice(b"SIIRTC_V001");

        let rom = Rom::from_bytes(image).expect("synthetic image must load");
        let info = rom.detect_save_info();

        assert_eq!(info.save_type, SaveType::Flash1M);
        let signature = info.save_signature.as_ref().expect("flash signature");
        assert_eq!(signature.text, "FLASH1M_V103");
        assert_eq!(signature.offset, 0x1000);
        assert_eq!(signature.address, 0x0800_1000);

        let rtc = info.rtc_signature.as_ref().expect("RTC signature");
        assert_eq!(rtc.text, "SIIRTC_V001");
        assert_eq!(rtc.address, 0x0800_2000);
    }

    #[test]
    fn detects_eeprom_signatures_when_that_is_all_there_is() {
        let mut image = synthetic_image();
        image[0x3000..0x3009].copy_from_slice(b"EEPROM_V1");

        let rom = Rom::from_bytes(image).expect("synthetic image must load");
        let info = rom.detect_save_info();

        assert_eq!(info.save_type, SaveType::Eeprom);
        assert!(info.rtc_signature.is_none());
    }

    #[test]
    fn reports_unknown_save_media_when_no_signature_matches() {
        let rom = Rom::from_bytes(synthetic_image()).expect("synthetic image must load");
        let info = rom.detect_save_info();

        assert_eq!(info.save_type, SaveType::Unknown);
        assert!(info.save_signature.is_none());
        assert!(info.rtc_signature.is_none());
        assert!(info.hits.is_empty());
    }

    #[test]
    fn sha1_reflects_image_contents() {
        let first = Rom::from_bytes(synthetic_image())
            .expect("image")
            .sha1_hex();

        let mut altered = synthetic_image();
        altered[0x8000] ^= 0xFF;
        let second = Rom::from_bytes(altered).expect("image").sha1_hex();

        assert_ne!(first, second);
    }
}
