//! Checks that need a real cartridge image or public test ROMs.
//!
//! The repository never contains either, so every test here **skips** (with a note on
//! stderr) when the file is absent; on CI they are no-ops. Locally they are the M2
//! acceptance check.
//!
//! * Your own dump: point `ARMERALD_ROM` at it, or place it at
//!   `rom/Pokemon - Edicion Esmeralda (Spain).gba`.
//! * Public test ROMs: drop them into `test-roms/` (git-ignored). See `docs/TESTING.md`.

use std::path::{Path, PathBuf};

use armerald_arm::{Mode, decode};

/// Largest slice of an image the scan walks, to keep debug-build run times sane.
const SCAN_LIMIT: usize = 1024 * 1024;

/// Where the user's own cartridge image lives, if it is available at all.
fn cartridge_image() -> Option<PathBuf> {
    if let Ok(path) = std::env::var("ARMERALD_ROM") {
        let path = PathBuf::from(path);
        if path.is_file() {
            return Some(path);
        }
    }

    let default = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../rom/Pokemon - Edicion Esmeralda (Spain).gba");
    default.is_file().then_some(default)
}

/// Decodes `bytes` from `base` in `mode`, returning how many instructions were seen and how
/// many of them were undefined encodings.
fn scan(mode: Mode, bytes: &[u8], base: u32) -> (usize, usize) {
    let step = usize::from(mode.instruction_size());
    let mut offset = 0usize;
    let mut decoded = 0usize;
    let mut undefined = 0usize;

    while offset + step <= bytes.len() {
        let address = base.wrapping_add(offset as u32);
        let rest = &bytes[offset..];

        let instruction = decode(mode, rest, address)
            .unwrap_or_else(|error| panic!("decoder failed at {address:#010X} in {mode}: {error}"));

        decoded += 1;
        if instruction.instruction.is_undefined() {
            undefined += 1;
        }
        offset += usize::from(instruction.size);
    }

    (decoded, undefined)
}

/// Renders the instruction text of `count` instructions starting at `origin`.
fn render(mode: Mode, bytes: &[u8], origin: usize, count: usize) -> Vec<String> {
    let mut out = Vec::with_capacity(count);
    let mut offset = origin;

    for _ in 0..count {
        let address = 0x0800_0000u32.wrapping_add(offset as u32);
        let rest = bytes.get(offset..).expect("range is inside the image");
        let instruction = decode(mode, rest, address).expect("decodes");
        out.push(instruction.instruction.to_string());
        offset += usize::from(instruction.size);
    }

    out
}

#[test]
fn first_64_kib_of_the_cartridge_decodes_without_panicking() {
    let Some(path) = cartridge_image() else {
        eprintln!("skipping: no cartridge image (set ARMERALD_ROM or use rom/…)");
        return;
    };

    let bytes = std::fs::read(&path).expect("cartridge image is readable");
    let window = &bytes[..bytes.len().min(64 * 1024)];

    for mode in [Mode::Arm, Mode::Thumb] {
        let (decoded, undefined) = scan(mode, window, 0x0800_0000);
        eprintln!(
            "{mode}: {decoded} instructions decoded over the first 64 KiB, {undefined} undefined ({:.1}%)",
            100.0 * undefined as f64 / decoded as f64
        );
        assert!(decoded > 0, "{mode} decoded nothing");
    }
}

#[test]
fn entry_point_matches_the_documented_dump() {
    let Some(path) = cartridge_image() else {
        eprintln!("skipping: no cartridge image (set ARMERALD_ROM or use rom/…)");
        return;
    };

    let bytes = std::fs::read(&path).expect("cartridge image is readable");

    // Only the Spanish retail dump documented in `docs/ROM.md` has a known entry sequence.
    if bytes.get(0x0AC..0x0B0) != Some(&b"BPES"[..]) {
        eprintln!("skipping: image is not the documented BPES dump");
        return;
    }

    let entry = render(Mode::Arm, &bytes, 0x0204, 8);
    assert_eq!(
        entry,
        [
            "mov r0, #0x12",
            "msr cpsr_fc, r0",
            "ldr sp, [pc, #0x28]",
            "mov r0, #0x1f",
            "msr cpsr_fc, r0",
            "ldr sp, [pc, #0x18]",
            "ldr r1, [pc, #0x1c]",
            "add r0, pc, #0x20",
        ]
    );

    // The documented entry point must also be where the header branch lands.
    let header_branch = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
    assert_eq!(header_branch, 0xEA00_007F);
}

#[test]
fn public_test_roms_decode_without_panicking() {
    let directory = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../test-roms");
    let Ok(entries) = std::fs::read_dir(&directory) else {
        eprintln!("skipping: no test-roms/ directory (see docs/TESTING.md)");
        return;
    };

    let mut scanned = 0usize;
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|extension| extension.to_str()) != Some("gba") {
            continue;
        }

        let bytes = std::fs::read(&path).expect("test ROM is readable");
        let window = &bytes[..bytes.len().min(SCAN_LIMIT)];
        for mode in [Mode::Arm, Mode::Thumb] {
            let (decoded, undefined) = scan(mode, window, 0x0800_0000);
            eprintln!(
                "{} [{mode}]: {decoded} instructions, {undefined} undefined",
                path.display()
            );
        }
        scanned += 1;
    }

    if scanned == 0 {
        eprintln!("skipping: test-roms/ holds no .gba files");
    }
}
