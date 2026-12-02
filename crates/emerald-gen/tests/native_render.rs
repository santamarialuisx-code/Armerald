//! Temporary parity check: the native wgpu renderer against the software PPU.

use std::sync::{Arc, Mutex};

use armerald_gfx::{FrameState, Renderer, WgpuRenderer};
use armerald_rt::{FrameControl, Runtime, RuntimeConfig};
use emerald_gen::{IS_PLACEHOLDER, entry, load_cartridge};

fn write_ppm(path: &std::path::Path, width: u32, height: u32, pixels: &[u32]) {
    let mut out = format!("P6\n{width} {height}\n255\n").into_bytes();
    for pixel in pixels {
        out.extend_from_slice(&[
            ((pixel >> 16) & 0xFF) as u8,
            ((pixel >> 8) & 0xFF) as u8,
            (pixel & 0xFF) as u8,
        ]);
    }
    std::fs::write(path, out).expect("write ppm");
}

#[test]
#[ignore = "requires a Vulkan adapter and a 6000-frame run"]
fn native_title_parity() {
    if IS_PLACEHOLDER {
        return;
    }
    let rom = load_cartridge().expect("load").expect("present");
    let mut runtime = Runtime::boot(rom.bytes().to_vec(), RuntimeConfig::default());
    let captured = Arc::new(Mutex::new(None::<(FrameState, Vec<u32>)>));
    let capture_slot = Arc::clone(&captured);
    let _ = runtime.run_with(entry, move |frame| {
        if frame.index == 6000 {
            *capture_slot.lock().expect("capture lock") = Some((
                FrameState::capture(&frame.display),
                frame
                    .pixels
                    .iter()
                    .map(|pixel| {
                        (u32::from((pixel & 0x1F) << 3) << 16)
                            | (u32::from(((pixel >> 5) & 0x1F) << 3) << 8)
                            | u32::from(((pixel >> 10) & 0x1F) << 3)
                    })
                    .collect(),
            ));
            FrameControl::Stop
        } else {
            FrameControl::Continue
        }
    });
    let (state, reference) = captured
        .lock()
        .expect("capture lock")
        .take()
        .expect("frame 6000");
    let mut renderer = match WgpuRenderer::new() {
        Ok(renderer) => renderer,
        Err(error) => {
            eprintln!("skipping native parity: {error}");
            return;
        }
    };
    let Some(image) = renderer.draw(&state).expect("native draw") else {
        eprintln!("native renderer declined the title frame");
        return;
    };
    let mut mismatches = 0usize;
    let mut max_difference = 0u32;
    for (native, software) in image.pixels.iter().zip(&reference) {
        if native != software {
            mismatches += 1;
            let difference = (native ^ software).count_ones();
            max_difference = max_difference.max(difference);
        }
    }
    let ratio = mismatches as f64 / reference.len() as f64 * 100.0;
    eprintln!(
        "native parity: {mismatches}/{} pixels differ ({ratio:.2}%), max channel diff {max_difference}",
        reference.len()
    );
    let directory = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("target")
        .join("test-saves");
    std::fs::create_dir_all(&directory).expect("output dir");
    write_ppm(
        &directory.join("native-title.ppm"),
        image.width,
        image.height,
        &image.pixels,
    );
    write_ppm(
        &directory.join("native-title-reference.ppm"),
        240,
        160,
        &reference,
    );
}
