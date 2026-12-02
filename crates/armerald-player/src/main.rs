//! Minimal interactive player: opens the GBA framebuffer in a window and maps the keyboard
//! to the emulated keypad. It is the manual-review frontend for M6; audio and gamepad support
//! arrive in M7.
//!
//! ```powershell
//! cargo run -p armerald-player -- "rom/Pokemon - Edicion Esmeralda (Spain).gba"
//! ```
//!
//! Keys: arrows = d-pad, Z = A, X = B, Enter = Start, Backspace = Select, A = L, S = R.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU16, Ordering};
use std::sync::mpsc;
use std::thread;

use armerald_rt::{
    KEY_A, KEY_B, KEY_DOWN, KEY_L, KEY_LEFT, KEY_R, KEY_RIGHT, KEY_SELECT, KEY_START, KEY_UP,
    OwnedFrame, Runtime, RuntimeConfig, SCREEN_HEIGHT, SCREEN_WIDTH,
};
use emerald_gen::{entry, load_cartridge_from};
use minifb::{Key, Window, WindowOptions};

/// Native window size: three times the GBA resolution.
const WINDOW_WIDTH: usize = SCREEN_WIDTH * 3;
const WINDOW_HEIGHT: usize = SCREEN_HEIGHT * 3;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let path = std::env::args().nth(1).map(PathBuf::from);
    let rom = load_cartridge_from(path)?
        .ok_or("no cartridge: pass the image path as the first argument or set ARMERALD_ROM")?;
    let rom = rom.bytes().to_vec();
    let input = Arc::new(AtomicU16::new(0));
    let worker_input = Arc::clone(&input);
    let (frame_sender, frame_receiver) = mpsc::sync_channel::<OwnedFrame>(1);
    let (error_sender, error_receiver) = mpsc::channel::<String>();

    thread::spawn(move || {
        let mut runtime = Runtime::boot(rom, RuntimeConfig::default());
        runtime.set_keypad_source(worker_input);
        let result = runtime.run_with(entry, move |frame| {
            let owned = OwnedFrame {
                index: frame.index,
                width: frame.width,
                height: frame.height,
                pixels: frame.pixels.to_vec(),
            };
            let _ = frame_sender.try_send(owned);
            armerald_rt::FrameControl::Continue
        });
        if let Err(stop) = result {
            let _ = error_sender.send(stop.to_string());
        }
    });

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
    let mut buffer = vec![0u32; SCREEN_WIDTH * SCREEN_HEIGHT];

    while window.is_open() && !window.is_key_down(Key::Escape) {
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
        input.store(keys, Ordering::Relaxed);

        if let Ok(frame) = frame_receiver.try_recv() {
            for (target, pixel) in buffer.iter_mut().zip(&frame.pixels) {
                let red = u32::from(pixel & 0x1F) << 3;
                let green = u32::from((pixel >> 5) & 0x1F) << 3;
                let blue = u32::from((pixel >> 10) & 0x1F) << 3;
                *target = (red << 16) | (green << 8) | blue;
            }
        }
        if let Ok(error) = error_receiver.try_recv() {
            eprintln!("the game stopped: {error}");
            break;
        }
        window.update_with_buffer(&buffer, SCREEN_WIDTH, SCREEN_HEIGHT)?;
    }
    Ok(())
}
