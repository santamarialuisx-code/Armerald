//! Minimal interactive player: opens the GBA framebuffer in a window and maps the keyboard
//! and an optional Xbox-compatible controller to the emulated keypad. It is the manual-review
//! frontend for M6; audio arrives in M7.
//!
//! ```powershell
//! cargo run -p armerald-player -- "rom/Pokemon - Edicion Esmeralda (Spain).gba"
//! ```
//!
//! A second argument selects the save file; by default the image's `.sav` next to the ROM is
//! used. The RTC seed is stored in a `.rtc` sidecar next to it, so save/reload sessions keep
//! the clock. Keys: arrows = d-pad, Z = A, X = B, Enter = Start, Backspace = Select, A = L,
//! S = R. An Xbox-style gamepad is optional: left stick/d-pad, A/B, Start/Back and LB/RB map
//! to the same buttons.

use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU16, AtomicU64, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

mod gamepad;

use armerald_gfx::Renderer;
use armerald_rt::{
    KEY_A, KEY_B, KEY_DOWN, KEY_L, KEY_LEFT, KEY_R, KEY_RIGHT, KEY_SELECT, KEY_START, KEY_UP,
    OwnedFrame, Runtime, RuntimeConfig, SCREEN_HEIGHT, SCREEN_WIDTH, Stop,
};
use emerald_gen::{entry, load_cartridge_from};
use gamepad::Gamepad;
use minifb::{Key, Window, WindowOptions};

/// Native window size: three times the GBA resolution.
const WINDOW_WIDTH: usize = SCREEN_WIDTH * 3;
const WINDOW_HEIGHT: usize = SCREEN_HEIGHT * 3;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args().skip(1);
    let rom_path = args.next().map(PathBuf::from);
    let save_path = args
        .next()
        .map(PathBuf::from)
        .or_else(|| rom_path.as_ref().map(|path| path.with_extension("sav")));
    let rtc_path = save_path.as_ref().map(|path| path.with_extension("rtc"));
    let crash_path = save_path.as_ref().map_or_else(
        || PathBuf::from("armerald-crash.log"),
        |path| path.with_extension("crash.log"),
    );
    install_crash_hook(crash_path.clone());
    let rtc_seed = rtc_path
        .as_ref()
        .and_then(|path| read_rtc(path))
        .unwrap_or_else(now_unix);
    let save_exists = save_path.as_ref().is_some_and(|path| path.exists());
    let config = RuntimeConfig {
        blank_save: !save_exists,
        rtc_seed_unix: rtc_seed,
        save_path: save_path.clone(),
        ..RuntimeConfig::default()
    };

    let rom = load_cartridge_from(rom_path)?
        .ok_or("no cartridge: pass the image path as the first argument or set ARMERALD_ROM")?;
    let rom = rom.bytes().to_vec();
    let input = Arc::new(AtomicU16::new(0));
    let running = Arc::new(AtomicBool::new(true));
    let last_frame = Arc::new(AtomicU64::new(0));
    let worker_input = Arc::clone(&input);
    let worker_running = Arc::clone(&running);
    let worker_last_frame = Arc::clone(&last_frame);
    let (frame_sender, frame_receiver) = mpsc::sync_channel::<OwnedFrame>(1);
    let (error_sender, error_receiver) = mpsc::channel::<String>();
    let (done_sender, done_receiver) = mpsc::channel::<()>();

    let worker = thread::Builder::new()
        .name("armerald-emulator".to_owned())
        // Generated native calls can nest more deeply than the game's main-loop tests do; the
        // battle transition was the first scene to exhaust the default 2 MiB worker stack.
        .stack_size(32 * 1024 * 1024)
        .spawn(move || {
        let mut runtime = Runtime::boot(rom, config);
        runtime.set_keypad_source(worker_input);
        let exit_after = std::env::var("ARMERALD_EXIT_AFTER_FRAMES")
            .ok()
            .and_then(|value| value.parse::<u64>().ok())
            .filter(|frames| *frames > 0);
        let mut observed = 0u64;
        // The reconstructed renderer is the default; `ARMERALD_BACKEND=software` keeps the
        // original PPU path. Frames the shader cannot model fall back per frame, so a scene
        // that is not covered yet still runs.
        let force_software = std::env::var("ARMERALD_BACKEND")
            .is_ok_and(|value| value.eq_ignore_ascii_case("software"));
        let mut native = if force_software {
            None
        } else {
            match armerald_gfx::WgpuRenderer::new() {
                Ok(renderer) => {
                    eprintln!("native renderer: {}", renderer.name());
                    Some(renderer)
                }
                Err(error) => {
                    eprintln!("native renderer unavailable, using software PPU: {error}");
                    None
                }
            }
        };
        let native_frames_shared = Arc::new(AtomicU64::new(0));
        let software_frames_shared = Arc::new(AtomicU64::new(0));
        let observer_native_frames = Arc::clone(&native_frames_shared);
        let observer_software_frames = Arc::clone(&software_frames_shared);
        let mut native_failed = false;
        // The game writes its save over many frames. When the window closes we keep the
        // emulator running until the Flash has been quiet for a couple of seconds, then flush
        // the image; cutting the write in half leaves a save the game rejects on boot.
        let flash_writes = runtime.flash_write_watch();
        let mut quitting = false;
        let mut last_flash_epoch = flash_writes.load(Ordering::Relaxed);
        let mut last_flash_frame = 0u64;
        let quit_after_quiet_frames = 600;
        // The GBA frame is 280896 cycles at 16777216 Hz, i.e. 59.7275 Hz. Pacing to a round
        // 60 Hz would run the game slightly fast. The deadline is advanced by exactly one
        // emulated frame per delivered frame: when a frame is late the next one runs
        // immediately, so a slow host loses rendering smoothness before it loses game speed.
        let frame_time = Duration::from_nanos(16_742_706);
        let mut deadline = Instant::now();
        let observer_running = Arc::clone(&worker_running);
        let result = runtime.run_with(entry, move |frame| {
            if exit_after.is_some_and(|limit| observed >= limit) {
                return armerald_rt::FrameControl::Stop;
            }
            if !observer_running.load(Ordering::Relaxed) {
                quitting = true;
            }
            let epoch = flash_writes.load(Ordering::Relaxed);
            if epoch != last_flash_epoch {
                last_flash_epoch = epoch;
                last_flash_frame = observed;
            }
            if quitting && observed.saturating_sub(last_flash_frame) >= quit_after_quiet_frames {
                return armerald_rt::FrameControl::Stop;
            }
            observed += 1;
            worker_last_frame.store(frame.index, Ordering::Relaxed);
            let pixels = if let (Some(renderer), false) = (native.as_mut(), native_failed) {
                match renderer.draw(&armerald_gfx::FrameState::capture(&frame.display)) {
                    Ok(Some(image)) => {
                        observer_native_frames.fetch_add(1, Ordering::Relaxed);
                        to_bgr555(&image.pixels)
                    }
                    Ok(None) => {
                        observer_software_frames.fetch_add(1, Ordering::Relaxed);
                        frame.pixels.to_vec()
                    }
                    Err(error) => {
                        eprintln!("native renderer failed, using software PPU: {error}");
                        native_failed = true;
                        observer_software_frames.fetch_add(1, Ordering::Relaxed);
                        frame.pixels.to_vec()
                    }
                }
            } else {
                observer_software_frames.fetch_add(1, Ordering::Relaxed);
                frame.pixels.to_vec()
            };
            let owned = OwnedFrame {
                index: frame.index,
                width: frame.width,
                height: frame.height,
                pixels,
            };
            let _ = frame_sender.try_send(owned);

            deadline += frame_time;
            let now = Instant::now();
            if now < deadline {
                // Windows' sleep granularity is coarser than a frame, but sleeping the
                // remaining time keeps the average rate close to the GBA's 59.7275 Hz.
                // Spinning the last millisecond was measured slower (timer granularity plus
                // scheduler overhead), so the pacer stays a plain sleep.
                thread::sleep(deadline - now);
            } else if now.duration_since(deadline) > Duration::from_millis(250) {
                // Do not spiral trying to catch up after the host stalled (window drag,
                // debugger, sleep); resume from real time.
                deadline = now;
            }
            armerald_rt::FrameControl::Continue
        });
        let flash_changed = runtime.flash_dirty();
        eprintln!(
            "renderer frames: {} native, {} software fallback",
            native_frames_shared.load(Ordering::Relaxed),
            software_frames_shared.load(Ordering::Relaxed)
        );
        if let Err(error) = runtime.flush_save() {
            eprintln!("could not write save: {error}");
        } else if let Some(path) = &save_path {
            eprintln!(
                "save {}: {} bytes, flash changed: {}, rtc {}",
                path.display(),
                runtime.flash().len(),
                flash_changed,
                runtime.rtc_unix()
            );
        }
        if let Some(path) = &rtc_path {
            if let Err(error) = write_rtc(path, runtime.rtc_unix()) {
                eprintln!("could not write RTC sidecar: {error}");
            }
        }
        if let Err(stop) = result {
            if !matches!(stop, Stop::Frame { .. }) {
                let last_frame = last_frame.load(Ordering::Relaxed);
                let pc = runtime.cpu().regs[15];
                let message = format!(
                    "game stopped after frame {last_frame} at pc {pc:#010X}: {stop}\n\
                     registers: {:#010X?}\n",
                    runtime.cpu().regs
                );
                eprintln!("{message}");
                append_log(&crash_path, &message);
                let _ = error_sender.send(stop.to_string());
            }
        }
        let _ = done_sender.send(());
    })?;

    let mut window = Window::new(
        "Armerald",
        WINDOW_WIDTH,
        WINDOW_HEIGHT,
        WindowOptions {
            resize: true,
            ..WindowOptions::default()
        },
    )?;
    window.set_target_fps(60);
    let gamepad = Gamepad::new();
    let mut buffer = vec![0u32; SCREEN_WIDTH * SCREEN_HEIGHT];
    let mut title_at = Instant::now();
    let mut title_frames = 0u64;
    let mut title_first_index = None;
    let mut last_index = 0u64;

    while window.is_open() && !window.is_key_down(Key::Escape) {
        if done_receiver.try_recv().is_ok() {
            break;
        }
        let mut keys = 0u16;
        if window.is_key_down(Key::Up) {
            keys |= KEY_UP;
        }
        if window.is_key_down(Key::Down) {
            keys |= KEY_DOWN;
        }
        if window.is_key_down(Key::Left) {
            keys |= KEY_LEFT;
        }
        if window.is_key_down(Key::Right) {
            keys |= KEY_RIGHT;
        }
        if window.is_key_down(Key::Z) {
            keys |= KEY_A;
        }
        if window.is_key_down(Key::X) {
            keys |= KEY_B;
        }
        if window.is_key_down(Key::Enter) {
            keys |= KEY_START;
        }
        if window.is_key_down(Key::Backspace) {
            keys |= KEY_SELECT;
        }
        if window.is_key_down(Key::A) {
            keys |= KEY_L;
        }
        if window.is_key_down(Key::S) {
            keys |= KEY_R;
        }
        keys |= gamepad.keys();
        input.store(keys, Ordering::Relaxed);

        if let Ok(frame) = frame_receiver.try_recv() {
            title_frames += 1;
            last_index = frame.index;
            title_first_index.get_or_insert(frame.index);
            for (target, pixel) in buffer.iter_mut().zip(&frame.pixels) {
                let red = u32::from(pixel & 0x1F) << 3;
                let green = u32::from((pixel >> 5) & 0x1F) << 3;
                let blue = u32::from((pixel >> 10) & 0x1F) << 3;
                *target = (red << 16) | (green << 8) | blue;
            }
        }
        if let Ok(error) = error_receiver.try_recv() {
            eprintln!("the game stopped: {error}");
            running.store(false, Ordering::Relaxed);
            break;
        }
        let title_elapsed = title_at.elapsed();
        if title_elapsed >= Duration::from_secs(1) {
            let display_fps = title_frames as f64 / title_elapsed.as_secs_f64();
            // Emulated frames per second, from the PPU frame indices: this is the game clock
            // and stays at ~59.7 Hz even if the window presents fewer frames.
            let game_hz = title_first_index.map_or(0.0, |first| {
                last_index.saturating_sub(first) as f64 / title_elapsed.as_secs_f64()
            });
            window.set_title(&format!(
                "Armerald - {game_hz:.1} Hz game | {display_fps:.1} fps display | frame {last_index}"
            ));
            title_frames = 0;
            title_first_index = None;
            title_at = Instant::now();
        }
        window.update_with_buffer(&buffer, SCREEN_WIDTH, SCREEN_HEIGHT)?;
    }

    running.store(false, Ordering::Relaxed);
    worker.join().expect("the emulator worker panicked");
    Ok(())
}

/// Appends a diagnostic line to the crash log next to the save.
/// Packs native 8-bit RGB into the 15-bit framebuffer the window already consumes.
fn to_bgr555(pixels: &[u32]) -> Vec<u16> {
    pixels
        .iter()
        .map(|pixel| {
            let red = ((pixel >> 16) & 0xFF) as u16 >> 3;
            let green = ((pixel >> 8) & 0xFF) as u16 >> 3;
            let blue = (pixel & 0xFF) as u16 >> 3;
            red | (green << 5) | (blue << 10)
        })
        .collect()
}

fn append_log(path: &Path, message: &str) {
    if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(path) {
        let _ = writeln!(file, "{message}");
    }
}

/// Records panics (including a worker-thread panic) in the crash log.
fn install_crash_hook(path: PathBuf) {
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let message = format!("panic: {info}");
        append_log(&path, &message);
        default_hook(info);
    }));
}

/// Reads the 8-byte little-endian Unix timestamp stored next to a save.
///
/// The cartridge RTC keeps running on its battery while the console is off, so the sidecar
/// records the timestamp at the last exit and the time elapsed since the file was written is
/// added back on load.
fn read_rtc(path: &Path) -> Option<i64> {
    let bytes = std::fs::read(path).ok()?;
    let bytes: [u8; 8] = bytes.try_into().ok()?;
    let saved = i64::from_le_bytes(bytes);
    let modified = std::fs::metadata(path).ok()?.modified().ok()?;
    let elapsed = SystemTime::now().duration_since(modified).ok()?.as_secs();
    Some(saved.saturating_add(elapsed as i64))
}

/// Writes the current emulated RTC time as an 8-byte little-endian sidecar.
fn write_rtc(path: &Path, unix: i64) -> std::io::Result<()> {
    std::fs::write(path, unix.to_le_bytes())
}

/// Current wall-clock time, used to seed the RTC on a fresh playthrough.
fn now_unix() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs() as i64)
        .unwrap_or(0)
}
