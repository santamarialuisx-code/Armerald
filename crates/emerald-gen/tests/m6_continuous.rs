//! M6 regression: the cartridge keeps running after the boot/first-frame milestones.
//!
//! The Flash save library's interpreted path tail-jumps into the game's main loop. That loop
//! never returns, so the interpreter call stack must not leak a frame per call and the
//! fallback must not cap a legitimate game loop. This test runs the real image for hundreds
//! of frames and, behind `--ignored`, for ten thousand frames.
//!
//! After the ARM/Thumb interworking fix the boot sequence advances into the title/intro
//! screens on its own, with no input: the old "copyright hash stays frozen" assertion is no
//! longer valid. The test asserts continuous progress (non-blank frames) and leaves exact
//! frame hashes to the M5 first-frame acceptance.
//!
//! It skips when no dump is available, so CI never needs the copyrighted image.

use std::collections::BTreeSet;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use armerald_rt::{FrameControl, Runtime, RuntimeConfig, Stop};
use emerald_gen::{IS_PLACEHOLDER, entry, load_cartridge};

/// Frames for the default (fast) regression.
const DEFAULT_FRAMES: u64 = 600;
/// Frames for the stress run: ten thousand frames, about 2.8 emulated minutes at 60 Hz.
const STRESS_FRAMES: u64 = 10_000;
/// Instruction budgets that leave a wide margin over the measured runs.
const DEFAULT_BUDGET: u64 = 100_000_000;
const STRESS_BUDGET: u64 = 800_000_000;

/// Last observed frame: index, pixel hash and distinct colours.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Observed {
    index: u64,
    hash: u64,
    colours: usize,
}

fn hash(pixels: &[u16]) -> u64 {
    let mut hash = 0xCBF2_9CE4_8422_2325u64;
    for pixel in pixels {
        for byte in pixel.to_le_bytes() {
            hash ^= u64::from(byte);
            hash = hash.wrapping_mul(0x0000_0100_0000_01B3);
        }
    }
    hash
}

fn distinct(pixels: &[u16]) -> usize {
    let mut seen = BTreeSet::new();
    for pixel in pixels {
        seen.insert(*pixel);
    }
    seen.len()
}

/// Runs until `target` frames were observed or the machine stops.
fn run_until(target: u64, budget: u64) -> Observed {
    let rom = load_cartridge()
        .expect("the cartridge must load")
        .expect("the image was present at build time");
    let mut runtime = Runtime::boot(rom.bytes().to_vec(), RuntimeConfig::default());
    runtime.cpu_mut().set_budget(budget);

    let seen = Arc::new(AtomicU64::new(0));
    let last = Arc::new(Mutex::new(None::<Observed>));
    let counter = Arc::clone(&seen);
    let sink = Arc::clone(&last);
    let result = runtime.run_with(entry, move |frame| {
        let count = counter.fetch_add(1, Ordering::Relaxed) + 1;
        if count >= target {
            *sink.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(Observed {
                index: frame.index,
                hash: hash(frame.pixels),
                colours: distinct(frame.pixels),
            });
            FrameControl::Stop
        } else {
            FrameControl::Continue
        }
    });
    assert!(
        matches!(result, Err(Stop::Frame { .. })),
        "the run ended before the frame target: {result:?}"
    );
    assert_eq!(
        seen.load(Ordering::Relaxed),
        target,
        "the observer did not see every frame"
    );
    last.lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .expect("a frame was observed")
}

#[test]
fn the_game_runs_continuously() {
    if IS_PLACEHOLDER {
        eprintln!(
            "skipping: emerald-gen was built without a cartridge image \
             (set ARMERALD_ROM and rebuild)"
        );
        return;
    }
    let last = run_until(DEFAULT_FRAMES, DEFAULT_BUDGET);
    eprintln!(
        "{DEFAULT_FRAMES} frames without a fault; last index {}, hash {:016x}, {} colours",
        last.index, last.hash, last.colours
    );
    assert!(last.index > DEFAULT_FRAMES);
    assert!(
        last.colours > 1,
        "the game rendered a blank screen instead of its boot/title sequence"
    );
}

#[test]
#[ignore = "stress: ten thousand emulated frames"]
fn ten_thousand_frames() {
    if IS_PLACEHOLDER {
        return;
    }
    let last = run_until(STRESS_FRAMES, STRESS_BUDGET);
    eprintln!(
        "{STRESS_FRAMES} frames without a fault; last index {}, hash {:016x}, {} colours",
        last.index, last.hash, last.colours
    );
    assert!(last.index > STRESS_FRAMES);
    assert!(
        last.colours > 1,
        "the game rendered a blank screen instead of its boot/title sequence"
    );
}
