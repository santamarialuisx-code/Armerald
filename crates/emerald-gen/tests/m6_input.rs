//! M6 input acceptance: a scripted Start press moves the cartridge past the boot/copyright
//! screen into the title/intro sequence.
//!
//! The real image runs in chunks on one runtime, so the test can change the keypad state
//! between chunks. It skips when no dump is available, so CI stays image-free.

use armerald_rt::{KEY_START, Runtime, RuntimeConfig};
use emerald_gen::{IS_PLACEHOLDER, entry, load_cartridge};

fn boot() -> Runtime {
    let rom = load_cartridge()
        .expect("the cartridge must load")
        .expect("the image was present at build time");
    Runtime::boot(rom.bytes().to_vec(), RuntimeConfig::default())
}

fn describe(frames: &[armerald_rt::OwnedFrame], label: &str) {
    let Some(last) = frames.last() else {
        return;
    };
    eprintln!(
        "{label}: {} frames, last index {}, hash {:016x}, colours {}",
        frames.len(),
        last.index,
        last.hash(),
        last.distinct_colors()
    );
}

#[test]
fn input_advances_past_the_copyright_screen() {
    if IS_PLACEHOLDER {
        eprintln!("skipping: emerald-gen was built without a cartridge image");
        return;
    }
    let mut runtime = boot();
    runtime.cpu_mut().set_budget(200_000_000);

    let idle = runtime.run_frames(entry, 200).expect("idle run");
    describe(&idle, "idle");
    let idle_last = idle.last().expect("idle frames");
    assert!(
        idle_last.distinct_colors() > 1,
        "the game must render something after boot"
    );
    let idle_hash = idle_last.hash();

    runtime.set_keypad(KEY_START);
    let pressed = runtime.run_frames(entry, 8).expect("start pressed");
    describe(&pressed, "start pressed");
    runtime.set_keypad(0);

    let after = runtime.run_frames(entry, 180).expect("after start");
    describe(&after, "after start");
    assert!(
        after.iter().any(|frame| frame.hash() != idle_hash),
        "pressing Start did not change the rendered frame"
    );
    assert!(
        after.iter().any(|frame| frame.distinct_colors() >= 20),
        "the title/intro screen must be richer than the boot screen"
    );
}
