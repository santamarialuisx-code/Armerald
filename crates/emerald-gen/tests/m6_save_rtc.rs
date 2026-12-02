//! M6 save/RTC integration: boot the real image with a configured `.sav`, let the SII RTC
//! advance with emulated cycles, flush the Flash image and load it into a fresh runtime.
//!
//! This is the priority-3 acceptance. It skips when no dump is available.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use armerald_rt::{FrameControl, Runtime, RuntimeConfig, Stop};
use emerald_gen::{IS_PLACEHOLDER, entry, load_cartridge};

const SEED_UNIX: i64 = 946_684_800; // 2000-01-01T00:00:00Z.
const FRAMES: u64 = 200;

fn save_path() -> PathBuf {
    let directory = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("target")
        .join("test-saves");
    std::fs::create_dir_all(&directory).expect("create save directory");
    directory.join(format!("m6-save-{}.sav", std::process::id()))
}

#[test]
fn save_image_and_rtc_survive_a_run_and_reload() {
    if IS_PLACEHOLDER {
        eprintln!("skipping: emerald-gen was built without a cartridge image");
        return;
    }
    let path = save_path();
    std::fs::write(&path, vec![0xFF; 128 * 1024]).expect("write blank save");

    let rom = load_cartridge()
        .expect("the cartridge must load")
        .expect("the image was present at build time");
    let bytes = rom.bytes().to_vec();
    let mut runtime = Runtime::boot(
        bytes.clone(),
        RuntimeConfig {
            blank_save: false,
            rtc_seed_unix: SEED_UNIX,
            trap_on_interpreter_fallback: false,
            save_path: Some(path.clone()),
        },
    );
    assert_eq!(runtime.flash().len(), 128 * 1024);
    assert_eq!(runtime.flash()[0], 0xFF);

    let seen = Arc::new(AtomicU64::new(0));
    let counter = Arc::clone(&seen);
    let result = runtime.run_with(entry, move |_frame| {
        if counter.fetch_add(1, Ordering::Relaxed) + 1 >= FRAMES {
            FrameControl::Stop
        } else {
            FrameControl::Continue
        }
    });
    assert!(
        matches!(result, Err(Stop::Frame { .. })),
        "the run ended before the frame target: {result:?}"
    );
    assert_eq!(seen.load(Ordering::Relaxed), FRAMES);
    assert!(
        runtime.rtc_unix() > SEED_UNIX,
        "the RTC must advance with emulated cycles, got {}",
        runtime.rtc_unix()
    );

    runtime.flush_save().expect("flush the save");
    let image = std::fs::read(&path).expect("read back the save");
    assert_eq!(image.len(), 128 * 1024);

    let reloaded = Runtime::boot(
        bytes,
        RuntimeConfig {
            blank_save: false,
            rtc_seed_unix: SEED_UNIX,
            trap_on_interpreter_fallback: false,
            save_path: Some(path.clone()),
        },
    );
    assert_eq!(reloaded.flash(), &image);
    assert_eq!(reloaded.flash().len(), 128 * 1024);
    std::fs::remove_file(&path).expect("remove save");
}
