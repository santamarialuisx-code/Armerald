//! `armerald rom-info`: everything the loader can tell us about a cartridge image.

use std::path::Path;

use anyhow::Context as _;
use armerald_core::{Rom, SignatureHit};
use serde::Serialize;

/// The report `rom-info` prints, shared by the table and the JSON form.
#[derive(Debug, Serialize)]
pub struct Report {
    /// Path the image was read from.
    pub file: String,
    /// Size in bytes.
    pub size_bytes: usize,
    /// Size rendered for humans (`16 MiB`).
    pub size: String,
    /// SHA-1 of the whole image, lowercase hex.
    pub sha1: String,
    /// Game title from the header.
    pub title: String,
    /// Four-character game code (`BPES`).
    pub game_code: String,
    /// Two-character maker code (`01`).
    pub maker_code: String,
    /// Software revision.
    pub version: u8,
    /// Complement check as stored.
    pub header_checksum: u8,
    /// Complement check recomputed from the header.
    pub header_checksum_computed: u8,
    /// Whether the two agree.
    pub header_checksum_valid: bool,
    /// Absolute GBA address of the first instruction.
    pub entry_point: u32,
    /// SHA-1 of the logo region.
    pub nintendo_logo_sha1: String,
    /// Whether the logo region matches the canonical digest.
    pub nintendo_logo_valid: bool,
    /// Human-readable save media label.
    pub save_type: String,
    /// Save driver signature, when one was found.
    pub save_signature: Option<String>,
    /// Real-time clock driver signature, when one was found.
    pub rtc_signature: Option<String>,
}

impl Report {
    fn from_rom(path: &Path, rom: &Rom) -> Self {
        let header = rom.header();
        let save = rom.detect_save_info();

        Self {
            file: path.display().to_string(),
            size_bytes: rom.len(),
            size: human_size(rom.len()),
            sha1: rom.sha1_hex(),
            title: header.title.clone(),
            game_code: header.game_code.clone(),
            maker_code: header.maker_code.clone(),
            version: header.software_version,
            header_checksum: header.header_checksum,
            header_checksum_computed: header.header_checksum_computed,
            header_checksum_valid: header.header_checksum_valid(),
            entry_point: header.entry_point,
            nintendo_logo_sha1: header.nintendo_logo_sha1.clone(),
            nintendo_logo_valid: header.nintendo_logo_valid,
            save_type: save.save_type.label().to_owned(),
            save_signature: save.save_signature.as_ref().map(describe_signature),
            rtc_signature: save.rtc_signature.as_ref().map(describe_signature),
        }
    }

    fn rows(&self) -> Vec<(&'static str, String)> {
        let checksum = if self.header_checksum_valid {
            format!("0x{:02x} (valid)", self.header_checksum)
        } else {
            format!(
                "0x{:02x} (MISMATCH, computed 0x{:02x})",
                self.header_checksum, self.header_checksum_computed
            )
        };

        let logo = if self.nintendo_logo_valid {
            format!("present (sha1 {})", self.nintendo_logo_sha1)
        } else {
            format!(
                "does not match the canonical digest ({})",
                self.nintendo_logo_sha1
            )
        };

        let save = match &self.save_signature {
            Some(signature) => format!("{} — {signature}", self.save_type),
            None => format!("{} (no driver signature found)", self.save_type),
        };

        let clock = self
            .rtc_signature
            .clone()
            .unwrap_or_else(|| "no driver signature found".to_owned());

        vec![
            ("File", self.file.clone()),
            ("Size", format!("{} bytes ({})", self.size_bytes, self.size)),
            ("SHA-1", self.sha1.clone()),
            ("Title", format!("{:?}", self.title)),
            ("Game code", format!("{:?}", self.game_code)),
            ("Maker code", format!("{:?}", self.maker_code)),
            ("Version", format!("0x{:02x}", self.version)),
            ("Header checksum", checksum),
            ("Entry point", format!("0x{:08X}", self.entry_point)),
            ("Nintendo logo", logo),
            ("Save media", save),
            ("Real-time clock", clock),
        ]
    }

    fn print_table(&self) {
        let rows = self.rows();
        let width = rows
            .iter()
            .map(|(label, _)| label.len())
            .max()
            .unwrap_or_default();

        for (label, value) in &rows {
            println!("{label:<width$}  {value}");
        }
    }
}

/// `FLASH1M_V103 at 0x089A5674`.
fn describe_signature(hit: &SignatureHit) -> String {
    format!("{} at {:#010X}", hit.text, hit.address)
}

/// Renders a byte count as the largest exact binary unit (`16 MiB`, `64 KiB`, `512 B`).
fn human_size(bytes: usize) -> String {
    const KIB: usize = 1024;
    const MIB: usize = 1024 * 1024;

    if bytes >= MIB && bytes % MIB == 0 {
        format!("{} MiB", bytes / MIB)
    } else if bytes >= KIB && bytes % KIB == 0 {
        format!("{} KiB", bytes / KIB)
    } else {
        format!("{bytes} B")
    }
}

/// Reads, validates and reports on the image at `path`.
///
/// # Errors
///
/// Propagates [`armerald_core::RomError`] (invalid size, bad checksum, missing header) and
/// any JSON serialisation failure.
pub fn run(path: &Path, json: bool) -> anyhow::Result<()> {
    let rom = Rom::load(path)
        .with_context(|| format!("cannot load cartridge image '{}'", path.display()))?;
    let report = Report::from_rom(path, &rom);

    if json {
        let encoded =
            serde_json::to_string_pretty(&report).context("cannot serialise the ROM report")?;
        println!("{encoded}");
    } else {
        report.print_table();
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{describe_signature, human_size};
    use armerald_core::SignatureHit;

    #[test]
    fn sizes_render_in_the_largest_exact_unit() {
        assert_eq!(human_size(16 * 1024 * 1024), "16 MiB");
        assert_eq!(human_size(64 * 1024), "64 KiB");
        assert_eq!(human_size(512), "512 B");
        assert_eq!(human_size(1_500_000), "1500000 B");
    }

    #[test]
    fn signatures_show_their_cartridge_address() {
        let hit = SignatureHit {
            text: "FLASH1M_V103".to_owned(),
            offset: 0x009A_5674,
            address: 0x089A_5674,
        };
        assert_eq!(describe_signature(&hit), "FLASH1M_V103 at 0x089A5674");
    }
}
