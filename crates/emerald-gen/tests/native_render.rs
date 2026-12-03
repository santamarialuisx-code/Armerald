//! Temporary parity check: the native wgpu renderer against the software PPU.

use std::sync::{Arc, Mutex};

use armerald_gfx::{FrameState, Renderer, WgpuRenderer};
use armerald_rt::{FrameControl, Ppu, Runtime, RuntimeConfig};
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

fn software_layer(state: &FrameState, dispcnt: u16) -> Vec<u32> {
    let mut io = state.io.clone();
    io[0..2].copy_from_slice(&dispcnt.to_le_bytes());
    io[0x50..0x52].fill(0);
    let mut palette = vec![0u8; 0x400];
    for (index, color) in state.palette.iter().take(512).enumerate() {
        palette[index * 2..index * 2 + 2].copy_from_slice(&color.to_le_bytes());
    }
    let mut ppu = Ppu::new();
    for background in 0..2 {
        for axis in 0..2 {
            let reference = state.bg_reference[background][axis];
            ppu.write_affine_reference(background, axis, false, reference as u16);
            ppu.write_affine_reference(background, axis, true, ((reference as u32) >> 16) as u16);
        }
    }
    for line in 0..160 {
        ppu.render_scanline(line, &io, &palette, &state.vram, &state.oam);
    }
    ppu.framebuffer()
        .iter()
        .map(|pixel| {
            (u32::from((pixel & 0x1F) << 3) << 16)
                | (u32::from(((pixel >> 5) & 0x1F) << 3) << 8)
                | u32::from(((pixel >> 10) & 0x1F) << 3)
        })
        .collect()
}

#[test]
#[ignore = "requires a Vulkan adapter and a 4800-frame run"]
fn native_boot_parity() {
    if IS_PLACEHOLDER {
        return;
    }
    let rom = load_cartridge().expect("load").expect("present");
    let mut runtime = Runtime::boot(rom.bytes().to_vec(), RuntimeConfig::default());
    let targets = [
        180u64, 300, 600, 900, 1200, 1800, 2400, 3000, 3600, 4200, 4800,
    ];
    let captured = Arc::new(Mutex::new(Vec::<(u64, FrameState, Vec<u32>)>::new()));
    let capture_slot = Arc::clone(&captured);
    let stop_at = *targets.last().expect("targets");
    let _ = runtime.run_with(entry, move |frame| {
        if targets.contains(&frame.index) {
            capture_slot.lock().expect("capture lock").push((
                frame.index,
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
        }
        if frame.index >= stop_at {
            FrameControl::Stop
        } else {
            FrameControl::Continue
        }
    });
    let mut renderer = match WgpuRenderer::new() {
        Ok(renderer) => renderer,
        Err(error) => {
            eprintln!("skipping native boot parity: {error}");
            return;
        }
    };
    let directory = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("target")
        .join("test-saves");
    std::fs::create_dir_all(&directory).expect("output dir");
    let frames = captured.lock().expect("capture lock");
    let mut unsupported = 0usize;
    for (index, state, reference) in frames.iter() {
        let Some(image) = renderer.draw(state).expect("native draw") else {
            eprintln!(
                "frame {index}: unsupported (mode {}, dispcnt {:#06X}, mosaic {:#06X})",
                state.dispcnt & 7,
                state.dispcnt,
                state.effects.mosaic
            );
            unsupported += 1;
            continue;
        };
        let mismatches = image
            .pixels
            .iter()
            .zip(reference)
            .filter(|(native, software)| native != software)
            .count();
        eprintln!(
            "frame {index}: mode {}, {mismatches}/38400 pixels differ, bgcnt {:04X?}",
            state.dispcnt & 7,
            state.bgcnt
        );
        for sprite in 0..128 {
            let base = sprite * 8;
            let a0 = u16::from_le_bytes([state.oam[base], state.oam[base + 1]]);
            if a0 & 0x0100 != 0 {
                let a1 = u16::from_le_bytes([state.oam[base + 2], state.oam[base + 3]]);
                let a2 = u16::from_le_bytes([state.oam[base + 4], state.oam[base + 5]]);
                eprintln!("  affine sprite {sprite}: {a0:04X} {a1:04X} {a2:04X}");
            }
        }
        if mismatches > 0 {
            write_ppm(
                &directory.join(format!("native-boot-{index}.ppm")),
                image.width,
                image.height,
                &image.pixels,
            );
            write_ppm(
                &directory.join(format!("native-boot-{index}-reference.ppm")),
                240,
                160,
                reference,
            );
        }
        assert_eq!(mismatches, 0, "frame {index} must match the software PPU");
    }
    assert_eq!(unsupported, 0, "the boot path should not need the fallback");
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
    eprintln!(
        "ppu affine ref {:?}",
        runtime.cpu().bus.ppu().affine_reference(0)
    );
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
    assert_eq!(
        mismatches, 0,
        "the reconstructed title frame must match the software PPU pixel for pixel"
    );
    let directory = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("target")
        .join("test-saves");
    std::fs::create_dir_all(&directory).expect("output dir");
    eprintln!(
        "dispcnt {:#06X} bgcnt {:04X?} bldcnt {:#06X} bldalpha {:#06X} bldy {:#06X}",
        state.dispcnt,
        state.bgcnt,
        state.effects.bldcnt,
        state.effects.bldalpha,
        state.effects.bldy
    );
    eprintln!(
        "raw io dispcnt {:02X?} bldcnt {:02X?} bldalpha {:02X?}",
        &state.io[0..2],
        &state.io[0x50..0x52],
        &state.io[0x52..0x54]
    );
    for (name, dispcnt) in [
        ("bg0", 0x0101u16),
        ("bg1", 0x0201),
        ("bg2", 0x0401),
        ("obj", 0x1001),
    ] {
        let mut variant = state.clone();
        variant.dispcnt = dispcnt;
        variant.io[0] = (dispcnt & 0xFF) as u8;
        variant.io[1] = (dispcnt >> 8) as u8;
        if let Some(image) = renderer.draw(&variant).expect("variant draw") {
            write_ppm(
                &directory.join(format!("native-{name}.ppm")),
                image.width,
                image.height,
                &image.pixels,
            );
        }
        let software = software_layer(&state, dispcnt);
        write_ppm(
            &directory.join(format!("software-{name}.ppm")),
            240,
            160,
            &software,
        );
    }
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
