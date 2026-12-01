//! Native frontend: a window, audio output, input handling and the frame loop that drives
//! `armerald-rt`.
//!
//! Milestone M5/M6 brings this crate to life with `winit` + `pixels` for video and `cpal`
//! for audio. The dependencies are already pinned in the workspace manifest so that the
//! versions are decided once, not per crate.
//!
//! Phase 1 scope: the presentation policy, documented and testable.

#![forbid(unsafe_code)]

/// Native GBA screen width, in pixels.
pub const SCREEN_WIDTH: u32 = 240;

/// Native GBA screen height, in pixels.
pub const SCREEN_HEIGHT: u32 = 160;

/// Native GBA refresh rate, in frames per second.
pub const SCREEN_HZ: u32 = 60;

/// How the emulated console should be presented on the host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlayerConfig {
    /// Integer upscaling factor applied to the 240x160 framebuffer.
    pub scale: u32,
    /// Output sample rate in Hz.
    ///
    /// The GBA has no fixed rate: it depends on `SOUNDBIAS`, so the frontend resamples from
    /// whatever the runtime produces into this rate.
    pub sample_rate: u32,
    /// Present frames in time with the display refresh.
    pub vsync: bool,
    /// Keep audio and video locked to the emulated frame rate instead of wall-clock time.
    pub authoritative_timing: bool,
}

impl Default for PlayerConfig {
    fn default() -> Self {
        Self {
            scale: 3,
            sample_rate: 32_768,
            vsync: true,
            authoritative_timing: true,
        }
    }
}

impl PlayerConfig {
    /// Window size in pixels for the configured scale.
    #[must_use]
    pub const fn window_size(&self) -> (u32, u32) {
        (SCREEN_WIDTH * self.scale, SCREEN_HEIGHT * self.scale)
    }
}

#[cfg(test)]
mod tests {
    use super::{PlayerConfig, SCREEN_HEIGHT, SCREEN_WIDTH};

    #[test]
    fn default_scale_triples_the_native_resolution() {
        let config = PlayerConfig::default();
        assert_eq!(config.scale, 3);
        assert_eq!(config.window_size(), (SCREEN_WIDTH * 3, SCREEN_HEIGHT * 3));
        assert_eq!(config.window_size(), (720, 480));
    }

    #[test]
    fn sample_rate_defaults_to_the_gba_native_rate() {
        assert_eq!(PlayerConfig::default().sample_rate, 32_768);
        assert!(PlayerConfig::default().vsync);
    }
}
