//! Milestone M5 acceptance: the recompiled cartridge reaches its VBlank-synchronised main
//! loop and the PPU produces the first real frame — the copyright screen.
//!
//! The test skips when no dump is available, so CI never needs the copyrighted image.
//! Locally:
//!
//! ```powershell
//! $env:ARMERALD_ROM = "rom/Pokemon - Edicion Esmeralda (Spain).gba"
//! cargo test -p emerald-gen --test m5_frame -- --nocapture
//! ```
//!
//! What it proves:
//!
//! 1. The runtime boots the cartridge, dispatches VBlank/VCount interrupts through the game's
//!    own IWRAM handler, and the PPU renders scanlines while it does so.
//! 2. The first frame that stops being a uniform backdrop is the game's copyright screen:
//!    a dominant grey backdrop plus the light text glyphs.
//! 3. The same input produces the same frame index and pixel hash on a second, fresh run.
//! 4. The frame is dumped to `gen/frames/first_real_frame.ppm` for visual inspection; the
//!    file is generated output and stays git-ignored.

use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;

use armerald_rt::{Frame, FrameControl, Runtime, RuntimeConfig, SCREEN_HEIGHT, SCREEN_WIDTH, Stop};
use emerald_gen::{IS_PLACEHOLDER, entry, load_cartridge};

/// Safety budget: the first real frame uses a fraction of this.
const INSTRUCTION_BUDGET: u64 = 8_000_000;
/// A frame is "real" when at least this many pixels differ from the dominant colour.
const MIN_CONTENT_PIXELS: u64 = 200;

/// The measured result of the acceptance run; see `docs/ROADMAP.md`.
const EXPECTED_FRAME_INDEX: u64 = 16;
const EXPECTED_FRAME_HASH: u64 = 0x6b7a_f8a9_8338_1260;
const EXPECTED_DISTINCT_COLORS: usize = 5;

/// Frame index, pixel hash, distinct colours, dominant colour and pixels.
type Captured = (u64, u64, usize, u16, Vec<u16>);

fn output_path() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../gen/frames/first_real_frame.ppm")
}

fn frame_hash(pixels: &[u16]) -> u64 {
    let mut hash = 0xCBF2_9CE4_8422_2325u64;
    for pixel in pixels {
        for byte in pixel.to_le_bytes() {
            hash ^= u64::from(byte);
            hash = hash.wrapping_mul(0x0000_0100_0000_01B3);
        }
    }
    hash
}

fn write_ppm(path: &PathBuf, pixels: &[u16]) {
    let mut bytes = Vec::with_capacity(pixels.len() * 3 + 32);
    bytes.extend_from_slice(format!("P6\n{SCREEN_WIDTH} {SCREEN_HEIGHT}\n255\n").as_bytes());
    for pixel in pixels {
        let red = ((pixel & 0x1F) << 3) as u8;
        let green = (((pixel >> 5) & 0x1F) << 3) as u8;
        let blue = (((pixel >> 10) & 0x1F) << 3) as u8;
        bytes.extend_from_slice(&[red, green, blue]);
    }
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let _ = fs::write(path, bytes);
}

/// Runs the cartridge until a frame with actual content is produced.
///
/// Returns `(frame index, pixel hash, distinct colours, dominant colour, pixels)`.
fn run_until_real_frame() -> (u64, u64, usize, u16, Vec<u16>) {
    let rom = load_cartridge()
        .expect("the cartridge must load")
        .expect("the image was present at build time");
    let mut runtime = Runtime::boot(rom.bytes().to_vec(), RuntimeConfig::default());
    runtime.cpu_mut().set_budget(INSTRUCTION_BUDGET);
    let captured = std::sync::Arc::new(std::sync::Mutex::new(None::<Captured>));
    let sink = std::sync::Arc::clone(&captured);
    let result = runtime.run_with(entry, move |frame: Frame<'_>| {
        let mut histogram: BTreeMap<u16, u64> = BTreeMap::new();
        for pixel in frame.pixels {
            *histogram.entry(*pixel).or_default() += 1;
        }
        let dominant = histogram
            .iter()
            .max_by_key(|(colour, count)| (**count, **colour))
            .map(|(colour, _)| *colour)
            .unwrap_or(0);
        let content = frame
            .pixels
            .iter()
            .filter(|pixel| **pixel != dominant)
            .count() as u64;
        if histogram.len() >= 2 && content >= MIN_CONTENT_PIXELS {
            *sink.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = Some((
                frame.index,
                frame_hash(frame.pixels),
                histogram.len(),
                dominant,
                frame.pixels.to_vec(),
            ));
            FrameControl::Stop
        } else {
            FrameControl::Continue
        }
    });
    match result {
        Err(Stop::Frame { .. }) => {}
        other => panic!("the run did not stop at a real frame: {other:?}"),
    }
    captured
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .take()
        .expect("a frame with actual content must be produced")
}

#[test]
fn the_recompiled_cartridge_renders_its_first_real_frame() {
    if IS_PLACEHOLDER {
        eprintln!(
            "skipping: emerald-gen was built without a cartridge image \
             (set ARMERALD_ROM and rebuild)"
        );
        return;
    }
    let (index, hash, distinct, dominant, pixels) = run_until_real_frame();
    eprintln!(
        "first real frame: index {index}, hash {hash:016x}, {distinct} distinct colours, \
         dominant {dominant:#06X}, {} non-dominant pixels",
        pixels.iter().filter(|pixel| **pixel != dominant).count()
    );

    // The frame is not a uniform backdrop and it is the game's copyright screen: a large
    // grey field with light text glyphs.
    assert!(distinct >= 2, "a real frame must not be a single colour");
    let light_pixels = pixels.iter().filter(|pixel| **pixel > dominant).count();
    assert!(
        light_pixels >= MIN_CONTENT_PIXELS as usize,
        "the frame must contain the light text glyphs, found {light_pixels}"
    );
    assert_eq!(
        pixels.len(),
        SCREEN_WIDTH * SCREEN_HEIGHT,
        "framebuffer geometry"
    );
    assert!(
        pixels.iter().all(|pixel| *pixel & 0x8000 == 0),
        "colours must be 15-bit BGR555"
    );

    write_ppm(&output_path(), &pixels);

    // Measured acceptance values; a change here is a behavioural change that must be
    // reviewed, not a number to update on a whim.
    assert_eq!(index, EXPECTED_FRAME_INDEX, "frame index changed");
    assert_eq!(hash, EXPECTED_FRAME_HASH, "frame hash changed");
    assert_eq!(distinct, EXPECTED_DISTINCT_COLORS, "palette changed");

    // Determinism: the same image and the same runtime produce the same frame again.
    let (index_again, hash_again, distinct_again, _, _) = run_until_real_frame();
    assert_eq!(index_again, index, "frame index is not deterministic");
    assert_eq!(hash_again, hash, "frame hash is not deterministic");
    assert_eq!(distinct_again, distinct, "palette is not deterministic");
}
