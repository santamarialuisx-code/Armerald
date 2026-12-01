//! Detection of the save media and real-time clock driver.
//!
//! GBA link libraries embed an ASCII signature in the cartridge image, and those strings
//! are the only reliable way to learn what the game expects *without* running it. The
//! detection here is a pure scan: it never guesses from the header bytes.

use serde::Serialize;

use crate::ROM_BASE;

/// Signatures of the save drivers, in priority order.
///
/// The first entry that matches wins. `FLASH1M_V` is checked before `FLASH_V` because the
/// former is the 1 Mbit driver and would otherwise be reported as a 512 Kbit one.
const SAVE_SIGNATURES: &[(&[u8], SaveType)] = &[
    (b"FLASH1M_V", SaveType::Flash1M),
    (b"FLASH512_V", SaveType::Flash512),
    (b"FLASH_V", SaveType::Flash512),
    (b"EEPROM_V", SaveType::Eeprom),
    (b"SRAM_V", SaveType::Sram),
];

/// Signatures of the real-time clock drivers (SII protocol over the GPIO port).
const RTC_SIGNATURES: &[&[u8]] = &[b"SIIRTC_V"];

/// Maximum number of occurrences recorded per signature.
const MAX_HITS_PER_SIGNATURE: usize = 8;

/// Longest signature text rendered from the image.
const MAX_SIGNATURE_TEXT: usize = 24;

/// Save media the game expects.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
#[non_exhaustive]
pub enum SaveType {
    /// No known save driver signature was found.
    Unknown,
    /// 32 KiB SRAM.
    Sram,
    /// 512 Kbit (64 KiB) flash, the `FLASH_V`/`FLASH512_V` family.
    Flash512,
    /// 1 Mbit (128 KiB) flash, the `FLASH1M_V` family.
    Flash1M,
    /// EEPROM of any size.
    Eeprom,
}

impl SaveType {
    /// Human-readable label used by the CLI.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Unknown => "unknown",
            Self::Sram => "SRAM (32 KiB)",
            Self::Flash512 => "Flash 512 Kbit (64 KiB)",
            Self::Flash1M => "Flash 1 Mbit (128 KiB)",
            Self::Eeprom => "EEPROM",
        }
    }
}

/// One library signature found in the image.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SignatureHit {
    /// The signature as ASCII text (`FLASH1M_V103`).
    pub text: String,
    /// Offset inside the cartridge image.
    pub offset: usize,
    /// The same location as an absolute cartridge address.
    pub address: u32,
}

/// What the image says about save media and the real-time clock.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SaveInfo {
    /// Detected save media, [`SaveType::Unknown`] when nothing matched.
    pub save_type: SaveType,
    /// Canonical occurrence of the selected save driver.
    pub save_signature: Option<SignatureHit>,
    /// Canonical occurrence of the RTC driver, if the game has one.
    pub rtc_signature: Option<SignatureHit>,
    /// Every occurrence found, ordered by offset.
    ///
    /// Later entries are usually the compressed copies of the same library, which is why
    /// the field is informational and the canonical hits above are the ones to use.
    pub hits: Vec<SignatureHit>,
}

/// Scans `image` for save and RTC library signatures.
#[must_use]
pub fn detect(image: &[u8]) -> SaveInfo {
    struct Found {
        save_type: Option<SaveType>,
        hit: SignatureHit,
    }

    let mut found: Vec<Found> = Vec::new();

    for (needle, save_type) in SAVE_SIGNATURES {
        for offset in find_all(image, needle, MAX_HITS_PER_SIGNATURE) {
            found.push(Found {
                save_type: Some(*save_type),
                hit: hit_at(image, offset),
            });
        }
    }
    for needle in RTC_SIGNATURES {
        for offset in find_all(image, needle, MAX_HITS_PER_SIGNATURE) {
            found.push(Found {
                save_type: None,
                hit: hit_at(image, offset),
            });
        }
    }

    found.sort_by_key(|entry| entry.hit.offset);

    let save_type = SAVE_SIGNATURES
        .iter()
        .map(|(_, kind)| *kind)
        .find(|kind| found.iter().any(|entry| entry.save_type == Some(*kind)))
        .unwrap_or(SaveType::Unknown);

    let save_signature = found
        .iter()
        .find(|entry| entry.save_type == Some(save_type))
        .map(|entry| entry.hit.clone());
    let rtc_signature = found
        .iter()
        .find(|entry| entry.save_type.is_none())
        .map(|entry| entry.hit.clone());
    let hits = found.into_iter().map(|entry| entry.hit).collect();

    SaveInfo {
        save_type,
        save_signature,
        rtc_signature,
        hits,
    }
}

/// Builds a [`SignatureHit`] for the signature starting at `offset`.
fn hit_at(image: &[u8], offset: usize) -> SignatureHit {
    SignatureHit {
        text: printable_run(image, offset),
        offset,
        address: ROM_BASE.wrapping_add(offset as u32),
    }
}

/// Collects the printable ASCII run that starts at `offset`.
fn printable_run(image: &[u8], offset: usize) -> String {
    image
        .get(offset..)
        .unwrap_or_default()
        .iter()
        .copied()
        .take_while(|byte| byte.is_ascii_graphic() || *byte == b' ')
        .take(MAX_SIGNATURE_TEXT)
        .map(char::from)
        .collect()
}

/// Finds up to `limit` occurrences of `needle` in `haystack`.
fn find_all(haystack: &[u8], needle: &[u8], limit: usize) -> Vec<usize> {
    let mut out = Vec::new();
    if needle.is_empty() {
        return out;
    }
    let Some(last_start) = haystack.len().checked_sub(needle.len()) else {
        return out;
    };

    let first = needle[0];
    let mut index = 0;
    while index <= last_start {
        if haystack[index] != first {
            index += 1;
            continue;
        }
        if &haystack[index..index + needle.len()] == needle {
            out.push(index);
            if out.len() >= limit {
                break;
            }
            index += needle.len();
        } else {
            index += 1;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::{SaveType, detect, find_all};

    #[test]
    fn find_all_reports_every_occurrence() {
        assert_eq!(find_all(b"abcabcabc", b"abc", 8), vec![0, 3, 6]);
        assert_eq!(find_all(b"abcabcabc", b"abc", 2), vec![0, 3]);
        assert!(find_all(b"abc", b"xyz", 8).is_empty());
        assert!(find_all(b"ab", b"abc", 8).is_empty());
        assert!(find_all(b"abc", b"", 8).is_empty());
    }

    #[test]
    fn detect_picks_the_highest_priority_save_driver() {
        let mut image = vec![0u8; 0x1000];
        image[0x0100..0x0106].copy_from_slice(b"SRAM_V");
        image[0x0200..0x020C].copy_from_slice(b"FLASH1M_V103");

        let info = detect(&image);
        assert_eq!(info.save_type, SaveType::Flash1M);
        assert_eq!(
            info.save_signature.as_ref().map(|hit| hit.text.as_str()),
            Some("FLASH1M_V103")
        );
        assert_eq!(info.hits.len(), 2);
    }

    #[test]
    fn detect_reports_unknown_for_an_image_without_signatures() {
        let info = detect(&[0u8; 0x100]);
        assert_eq!(info.save_type, SaveType::Unknown);
        assert!(info.hits.is_empty());
    }

    #[test]
    fn save_type_labels_are_stable() {
        assert_eq!(SaveType::Flash1M.label(), "Flash 1 Mbit (128 KiB)");
        assert_eq!(SaveType::Unknown.label(), "unknown");
    }
}
