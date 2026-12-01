//! `armerald disasm`: decode a range of the cartridge image into readable text.

use std::path::Path;

use anyhow::Context as _;
use armerald_arm::{Mode, decode};
use armerald_core::Rom;

/// Longest instruction the decoder can consume (an ARM word, or a Thumb `bl` pair).
const MAX_INSTRUCTION_LEN: usize = 4;

/// Decodes `count` instructions starting at `address`.
///
/// Output is one line per instruction with a fixed layout so that it can be diffed:
///
/// ```text
/// 08000204  e3a00012  mov r0, #0x12
/// ```
///
/// # Errors
///
/// Propagates [`armerald_core::RomError`] when the image cannot be loaded.
pub fn run(path: &Path, mode: Mode, address: u32, count: usize) -> anyhow::Result<()> {
    let rom = Rom::load(path)
        .with_context(|| format!("cannot load cartridge image '{}'", path.display()))?;

    let mut cursor = address;
    if mode == Mode::Thumb && cursor % 2 != 0 {
        // `bx`/`blx` encode the state in bit 0, so an odd address is a legitimate input
        // that must be normalised before reading.
        eprintln!(
            "note: Thumb address {cursor:#010X} is odd; clearing the interworking bit gives {:#010X}",
            cursor & !1
        );
        cursor &= !1;
    }

    for _ in 0..count {
        let Some(offset) = rom.offset_of(cursor) else {
            eprintln!("note: address {cursor:#010X} is outside the cartridge image; stopping");
            break;
        };

        let available = rom.bytes().get(offset..).unwrap_or_default();
        let available = &available[..available.len().min(MAX_INSTRUCTION_LEN)];

        match decode(mode, available, cursor) {
            Ok(decoded) => {
                let raw = machine_code(mode, available, usize::from(decoded.size));
                println!("{cursor:08X}  {raw:<8}  {}", decoded.instruction);
                cursor = cursor.wrapping_add(u32::from(decoded.size));
            }
            Err(error) => {
                eprintln!("error: cannot decode at {cursor:#010X}: {error}");
                break;
            }
        }
    }

    Ok(())
}

/// Renders the instruction word the way `objdump` does: little-endian ARM words as eight
/// hex digits, Thumb halfwords as four digits each (a `bl` pair prints as eight).
fn machine_code(mode: Mode, bytes: &[u8], size: usize) -> String {
    match mode {
        Mode::Arm => match bytes.get(..4) {
            Some(word) => format!(
                "{:08x}",
                u32::from_le_bytes([word[0], word[1], word[2], word[3]])
            ),
            None => "????????".to_owned(),
        },
        Mode::Thumb if size == 4 => match bytes.get(..4) {
            Some(halfwords) => format!(
                "{:04x}{:04x}",
                u16::from_le_bytes([halfwords[0], halfwords[1]]),
                u16::from_le_bytes([halfwords[2], halfwords[3]])
            ),
            None => "????????".to_owned(),
        },
        Mode::Thumb => match bytes.get(..2) {
            Some(halfword) => format!("{:04x}", u16::from_le_bytes([halfword[0], halfword[1]])),
            None => "????".to_owned(),
        },
    }
}
