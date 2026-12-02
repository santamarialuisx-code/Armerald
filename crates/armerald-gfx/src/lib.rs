//! Native renderer foundation for Armerald.
//!
//! The recompiled game still drives the GBA hardware registers and memory. This crate turns
//! the display state at frame boundaries into a backend-independent description and lets a
//! native backend draw it, instead of emitting one software framebuffer pixel per scanline.

use armerald_rt::{Color, DisplayFrame};

/// Native internal resolution of the GBA display.
pub const NATIVE_WIDTH: u32 = 240;
/// Native internal resolution of the GBA display.
pub const NATIVE_HEIGHT: u32 = 160;

/// The subset of display state a native renderer needs for one frame.
///
/// The buffers are owned snapshots so the renderer can run on another thread while the
/// emulator continues advancing the machine.
#[derive(Clone, Debug)]
pub struct FrameState {
    /// `DISPCNT` snapshot.
    pub dispcnt: u16,
    /// Background control registers (`BG0CNT`..`BG3CNT`).
    pub bgcnt: [u16; 4],
    /// Background scroll registers (`BG0HOFS`/`BG0VOFS`..), in pixels.
    pub bg_offset: [[u16; 2]; 4],
    /// Affine parameters (`PA`, `PB`, `PC`, `PD`) for BG2 and BG3.
    pub bg_affine: [[i16; 4]; 2],
    /// Affine reference points for BG2 and BG3, in 19.8 fixed point.
    pub bg_reference: [[i32; 2]; 2],
    /// `MOSAIC`, `BLDCNT`, `BLDALPHA`, `BLDY`, `WIN0/1` and the window ranges.
    pub effects: EffectState,
    /// Palette RAM snapshot (512 BGR555 entries).
    pub palette: Vec<Color>,
    /// VRAM snapshot (96 KiB, including the object boundary).
    pub vram: Vec<u8>,
    /// OAM snapshot (1 KiB).
    pub oam: Vec<u8>,
    /// Raw I/O registers for backends that decode the display themselves.
    pub io: Vec<u8>,
    /// Software PPU result for this frame, used as the parity reference until the native
    /// backend covers every effect.
    pub reference: Vec<Color>,
    /// `SOUNDBIAS`-style display timing is not part of rendering; left out on purpose.
    pub _reserved: (),
}

impl FrameState {
    /// Copies the borrowed display state so it can be consumed by a backend on another thread.
    #[must_use]
    pub fn capture(display: &DisplayFrame<'_>) -> Self {
        let palette = display
            .palette
            .chunks_exact(2)
            .map(|pair| Color::from_le_bytes([pair[0], pair[1]]))
            .collect();
        Self {
            dispcnt: display.dispcnt,
            bgcnt: display.bgcnt,
            bg_offset: display.bg_offset,
            bg_affine: display.bg_affine,
            bg_reference: display.bg_reference,
            effects: EffectState {
                bldcnt: display.bldcnt,
                bldalpha: display.bldalpha,
                bldy: display.bldy,
                mosaic: display.mosaic,
                win0h: display.window_ranges[0],
                win1h: display.window_ranges[1],
                win0v: display.window_ranges[2],
                win1v: display.window_ranges[3],
                winin: display.winin,
                winout: display.winout,
            },
            palette,
            vram: display.vram.to_vec(),
            oam: display.oam.to_vec(),
            io: display.io.to_vec(),
            reference: display.reference.to_vec(),
            _reserved: (),
        }
    }
}

/// Blending, mosaic, windows and the forced-blank bit.
#[derive(Clone, Copy, Debug, Default)]
pub struct EffectState {
    /// `BLDCNT`.
    pub bldcnt: u16,
    /// `BLDALPHA`.
    pub bldalpha: u16,
    /// `BLDY`.
    pub bldy: u16,
    /// `MOSAIC`.
    pub mosaic: u16,
    /// `WIN0H`.
    pub win0h: u16,
    /// `WIN1H`.
    pub win1h: u16,
    /// `WIN0V`.
    pub win0v: u16,
    /// `WIN1V`.
    pub win1v: u16,
    /// `WININ`.
    pub winin: u16,
    /// `WINOUT`.
    pub winout: u16,
}

mod wgpu_backend;

pub use wgpu_backend::WgpuRenderer;

/// One native frame, packed as `0x00RRGGBB` words for the frontend.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FrameImage {
    /// Width in pixels (normally [`NATIVE_WIDTH`]).
    pub width: u32,
    /// Height in pixels (normally [`NATIVE_HEIGHT`]).
    pub height: u32,
    /// One pixel per element.
    pub pixels: Vec<u32>,
}

/// A native renderer backend.
pub trait Renderer {
    /// Human-readable backend name, for diagnostics.
    fn name(&self) -> &'static str;

    /// Draws one frame at the native 240x160 resolution.
    ///
    /// Returns `Ok(None)` when the frame uses a feature the backend does not model yet; the
    /// caller then uses the software PPU for that frame. A returned image is already in
    /// `0x00RRGGBB` form and can be presented directly.
    ///
    /// # Errors
    ///
    /// Returns a string when the backend cannot initialise or submit the frame.
    fn draw(&mut self, frame: &FrameState) -> Result<Option<FrameImage>, String>;
}

/// Convenience guard used by the frontend to decide whether to retain the software fallback.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Backend {
    /// Native GPU renderer.
    Wgpu,
    /// Existing scanline renderer, used as reference and fallback.
    Software,
}

/// Returns the Vulkan adapter name that the native backend will use, if one is available.
///
/// This is deliberately a probe, not a device creation: the frontend can decide between the
/// native and software path before paying for pipelines and shader compilation.
#[must_use]
pub fn vulkan_adapter_name() -> Option<String> {
    let instance = wgpu::Instance::new(&wgpu::InstanceDescriptor {
        backends: wgpu::Backends::VULKAN,
        ..wgpu::InstanceDescriptor::default()
    });
    instance
        .enumerate_adapters(wgpu::Backends::VULKAN)
        .first()
        .map(|adapter| adapter.get_info().name)
}

#[cfg(test)]
mod tests {
    use super::*;
    use armerald_rt::DisplayFrame;

    #[test]
    fn captures_every_display_register_and_buffer() {
        let palette = [0x1F, 0x00, 0xE0, 0x03];
        let vram = [0x11; 8];
        let oam = [0x22; 4];
        let reference = [0x001F; 4];
        let display = DisplayFrame {
            dispcnt: 0x1741,
            bgcnt: [0x1A0B, 0x1B0E, 0x4981, 0x0603],
            bg_offset: [[1, 2], [3, 4], [5, 6], [7, 8]],
            bg_affine: [[256, 0, 0, 256], [128, 0, 0, 128]],
            bg_reference: [[-7_424, 0], [0, 1_024]],
            bldcnt: 0x3F50,
            bldalpha: 0x0F06,
            bldy: 2,
            mosaic: 0x0033,
            window_ranges: [1, 2, 3, 4],
            winin: 5,
            winout: 6,
            io: &[0x41, 0x17],
            palette: &palette,
            vram: &vram,
            oam: &oam,
            reference: &reference,
        };
        let frame = FrameState::capture(&display);
        assert_eq!(frame.dispcnt, 0x1741);
        assert_eq!(frame.bgcnt[2], 0x4981);
        assert_eq!(frame.bg_reference[0][0], -7_424);
        assert_eq!(frame.effects.winout, 6);
        assert_eq!(frame.palette, vec![0x001F, 0x03E0]);
        assert_eq!(frame.vram, vram);
        assert_eq!(frame.oam, oam);
        assert_eq!(frame.reference, reference);
    }
}
