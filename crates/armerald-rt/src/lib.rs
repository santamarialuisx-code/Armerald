//! Hardware runtime: the GBA that the recompiled code runs on.
//!
//! The crate models the parts of the machine the cartridge actually touches: the register
//! file and status registers ([`Cpu`]), the memory bus and its I/O window ([`Bus`]), the PPU
//! ([`ppu`]), the four timers, the four DMA channels, the interrupt controller and the BIOS
//! calls the game reaches through `swi` (high-level emulated).
//!
//! M5 adds the display: the PPU renders every visible scanline at its HBlank, the interrupt
//! controller raises VBlank/HBlank/VCount at the documented moments, DMA channels run on
//! their start timing, and [`Runtime::run_frames`] drives the recompiled game until a
//! requested number of frames has been produced. M6 adds the keypad, the Flash 1 Mbit save
//! media, the SII real-time clock on the cartridge GPIO port and raw `.sav` persistence.
//!
//! This crate is allowed to contain `unsafe`; it currently contains none. Every future block
//! must carry a `// SAFETY:` comment, and the safe API on top must stay sound for callers
//! that hold a `&mut Runtime`.
//!
//! ```
//! use armerald_rt::{Cpu, FrameControl, Runtime, RuntimeConfig, Stop};
//!
//! let runtime = Runtime::boot(vec![0u8; 0x10000], RuntimeConfig::default());
//! assert!(runtime.config().blank_save);
//! assert_eq!(runtime.cpu().bus.vcount(), 0);
//! let _ = (FrameControl::Continue, FrameControl::Stop);
//! assert!(!Stop::Fault { address: 0, reason: "x" }.is_halt());
//! ```

#![deny(unsafe_op_in_unsafe_fn)]

use std::sync::Arc;
use std::sync::atomic::AtomicU64;

mod bios;
mod bus;
mod cpu;
mod flags;
mod interpreter;
mod ppu;
mod rtc;
mod stop;

pub use bus::{
    Bus, IRQ_KEYPAD, KEY_A, KEY_B, KEY_DOWN, KEY_L, KEY_LEFT, KEY_MASK, KEY_R, KEY_RIGHT,
    KEY_SELECT, KEY_START, KEY_UP,
};
pub use cpu::{
    Cpu, IRQ_RETURN_SENTINEL, MODE_FIQ, MODE_IRQ, MODE_SVC, MODE_USER, Stats, Step, Trace,
};
pub use flags::{
    ASR, LSL, LSR, N, ROR, RRX, V, Z, add_with_carry, condition_holds, shift, sub_with_carry,
};
pub use interpreter::InterpretOutcome;
pub use ppu::{
    CYCLES_PER_LINE, Color, DisplayFrame, FRAME_PIXELS, Frame, FrameControl, HBLANK_START_CYCLE,
    LINES_PER_FRAME, Ppu, SCREEN_HEIGHT, SCREEN_WIDTH, VISIBLE_LINES,
};
pub use stop::Stop;

pub use armerald_hw::Region;

/// Which hardware region an address belongs to, if any.
///
/// The bus uses this to pick a handler; keeping it in one place means the runtime and the
/// analyzer can never disagree about what `0x0300_7FFC` is.
#[must_use]
pub fn classify(address: u32) -> Option<Region> {
    Region::of(address)
}

/// How the runtime should start.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuntimeConfig {
    /// Start with an empty save image instead of loading one from disk.
    pub blank_save: bool,
    /// Unix timestamp the emulated real-time clock starts at.
    ///
    /// The clock advances with emulated CPU cycles, so a given seed and input sequence always
    /// produce the same frames.
    pub rtc_seed_unix: i64,
    /// Abort on the first instruction that reaches the interpreter fallback.
    ///
    /// Useful while closing coverage gaps: a hole becomes a loud failure instead of a
    /// silent slow path.
    pub trap_on_interpreter_fallback: bool,
    /// Raw 128 KiB Flash image to load at boot when [`RuntimeConfig::blank_save`] is false,
    /// and the default destination for [`Runtime::flush_save`].
    pub save_path: Option<std::path::PathBuf>,
}

impl Default for RuntimeConfig {
    fn default() -> Self {
        Self {
            blank_save: true,
            rtc_seed_unix: 0,
            trap_on_interpreter_fallback: false,
            save_path: None,
        }
    }
}

/// The hardware model the recompiled game code talks to.
///
/// The runtime owns the [`Cpu`] (and therefore the bus, the PPU and every peripheral). The
/// generated game crate supplies its entry point as a function pointer, so the runtime never
/// depends on the recompiler.
#[derive(Debug)]
pub struct Runtime {
    config: RuntimeConfig,
    cpu: Cpu,
}

impl Runtime {
    /// Creates a runtime around a validated cartridge image.
    #[must_use]
    pub fn boot(rom: Vec<u8>, config: RuntimeConfig) -> Self {
        tracing::debug!(?config, "runtime created");
        let mut cpu = Cpu::new(rom);
        cpu.bus.set_rtc_unix(config.rtc_seed_unix);
        if !config.blank_save {
            if let Some(path) = &config.save_path {
                match std::fs::read(path)
                    .map_err(|error| error.to_string())
                    .and_then(|image| {
                        cpu.bus
                            .load_flash(&image)
                            .map_err(|error| error.to_string())
                    }) {
                    Ok(()) => tracing::debug!(path = %path.display(), "save image loaded"),
                    Err(error) => {
                        tracing::warn!(path = %path.display(), %error, "could not load save image")
                    }
                }
            } else {
                tracing::debug!("blank_save is false but no save_path was configured");
            }
        }
        cpu.pc = 0;
        Self { config, cpu }
    }

    /// The configuration this runtime was created with.
    #[must_use]
    pub fn config(&self) -> &RuntimeConfig {
        &self.config
    }

    /// The emulated CPU, the bus and its peripherals.
    #[must_use]
    pub const fn cpu(&self) -> &Cpu {
        &self.cpu
    }

    /// The emulated CPU, mutably, for tests and front ends.
    pub const fn cpu_mut(&mut self) -> &mut Cpu {
        &mut self.cpu
    }

    /// Sets the pressed keys (active-high, see [`KEY_A`] and friends).
    pub fn set_keypad(&mut self, pressed: u16) {
        self.cpu.set_keypad(pressed);
    }

    /// Installs a host keypad source, sampled once per completed frame.
    pub fn set_keypad_source(&mut self, source: std::sync::Arc<std::sync::atomic::AtomicU16>) {
        self.cpu.set_keypad_source(source);
    }

    /// Keys currently pressed, in the active-high input form.
    #[must_use]
    pub const fn pressed_keys(&self) -> u16 {
        self.cpu.pressed_keys()
    }

    /// The 128 KiB Flash save image, both 64 KiB banks concatenated.
    #[must_use]
    pub fn flash(&self) -> &[u8] {
        self.cpu.bus.flash()
    }

    /// Loads a Flash save image: 128 KiB (both banks) or 64 KiB (mirrored into both).
    ///
    /// # Errors
    ///
    /// Returns [`std::io::ErrorKind::InvalidData`] for any other length.
    pub fn load_flash(&mut self, image: &[u8]) -> std::io::Result<()> {
        self.cpu.bus.load_flash(image)
    }

    /// Whether the game programmed or erased Flash since the last load.
    #[must_use]
    pub const fn flash_dirty(&self) -> bool {
        self.cpu.bus.flash_dirty()
    }

    /// Shared counter that advances on every Flash program or erase.
    ///
    /// A frontend that is about to persist the image can poll this counter and wait until it
    /// has been quiet for a while, so an in-game save is not cut in half.
    #[must_use]
    pub fn flash_write_watch(&self) -> Arc<AtomicU64> {
        self.cpu.bus.flash_write_watch()
    }

    /// Loads a raw `.sav` from disk.
    ///
    /// # Errors
    ///
    /// Propagates I/O errors and rejects images that are not 64 or 128 KiB.
    pub fn load_save_from_path(
        &mut self,
        path: impl AsRef<std::path::Path>,
    ) -> std::io::Result<()> {
        let image = std::fs::read(path)?;
        self.load_flash(&image)
    }

    /// Writes the Flash image as a raw, emulator-compatible 128 KiB `.sav`.
    ///
    /// # Errors
    ///
    /// Propagates I/O errors.
    pub fn save_to_path(&self, path: impl AsRef<std::path::Path>) -> std::io::Result<()> {
        std::fs::write(path, self.flash())
    }

    /// Writes the Flash image to the configured [`RuntimeConfig::save_path`], if any.
    ///
    /// # Errors
    ///
    /// Propagates I/O errors.
    pub fn flush_save(&self) -> std::io::Result<()> {
        match &self.config.save_path {
            Some(path) => self.save_to_path(path),
            None => Ok(()),
        }
    }

    /// Current emulated RTC time as a Unix timestamp.
    #[must_use]
    pub fn rtc_unix(&self) -> i64 {
        self.cpu.bus.rtc_unix()
    }

    /// Replaces the emulated RTC time base with a Unix timestamp.
    pub fn set_rtc_unix(&mut self, unix: i64) {
        self.cpu.bus.set_rtc_unix(unix);
    }

    /// Runs the recompiled game from its entry point until it stops.
    ///
    /// The stop is the interesting part: a [`Stop::Frame`] means the observer asked to stop,
    /// [`Stop::Budget`] is the instruction/time guard, [`Stop::SoftReset`] asks the caller for
    /// a fresh machine, and [`Stop::Fault`] is a bug in the runtime or in the generated code.
    ///
    /// # Errors
    ///
    /// Returns the first machine stop (`Unresolved`, `Budget`, `Frame`, `SoftReset`, `Fault`).
    pub fn run(&mut self, entry: fn(&mut Cpu) -> Step) -> Result<(), Stop> {
        entry(&mut self.cpu)
    }

    /// Runs the recompiled game and calls `observer` once per completed frame.
    ///
    /// Returning [`FrameControl::Stop`] from the observer ends the run with [`Stop::Frame`];
    /// the framebuffer of that last frame stays in [`Runtime::cpu`] for the caller to copy.
    ///
    /// # Errors
    ///
    /// Returns the first machine stop.
    pub fn run_with<F>(&mut self, entry: fn(&mut Cpu) -> Step, observer: F) -> Result<(), Stop>
    where
        F: FnMut(Frame<'_>) -> FrameControl + Send + 'static,
    {
        self.cpu.set_frame_observer(Box::new(observer));
        let result = entry(&mut self.cpu);
        self.cpu.clear_frame_observer();
        result
    }

    /// Runs the recompiled game until `count` frames have been completed.
    ///
    /// Returns copies of the frames in completion order, so a test can assert on pixels
    /// without re-running the machine.
    ///
    /// Each call resumes through `entry` at the current PC. Generated code is native Rust, so
    /// suspending it at a frame boundary loses the native call chain; use this for chunked
    /// acceptance runs, not as a per-frame stepping API. Interactive frontends keep the game
    /// on a worker thread and use [`Runtime::run_with`] instead.
    ///
    /// # Errors
    ///
    /// Returns the first machine stop that is not the frame limit.
    pub fn run_frames(
        &mut self,
        entry: fn(&mut Cpu) -> Step,
        count: u64,
    ) -> Result<Vec<OwnedFrame>, Stop> {
        let frames = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = std::sync::Arc::clone(&frames);
        let result = self.run_with(entry, move |frame| {
            let mut frames = sink.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            frames.push(OwnedFrame {
                index: frame.index,
                width: frame.width,
                height: frame.height,
                pixels: frame.pixels.to_vec(),
            });
            if frames.len() as u64 >= count {
                FrameControl::Stop
            } else {
                FrameControl::Continue
            }
        });
        match result {
            Ok(()) | Err(Stop::Frame { .. }) => {}
            Err(stop) => return Err(stop),
        }
        let mut frames = frames
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        Ok(std::mem::take(&mut *frames))
    }
}

/// A completed frame owned by the caller.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OwnedFrame {
    /// Frame index, starting at 1 for the first frame the PPU finishes.
    pub index: u64,
    /// Always [`SCREEN_WIDTH`].
    pub width: usize,
    /// Always [`SCREEN_HEIGHT`].
    pub height: usize,
    /// One BGR555 colour per pixel, top-left first.
    pub pixels: Vec<Color>,
}

impl OwnedFrame {
    /// A stable FNV-1a hash of the pixels, for determinism checks and regression tests.
    #[must_use]
    pub fn hash(&self) -> u64 {
        let mut hash = 0xCBF2_9CE4_8422_2325u64;
        for pixel in &self.pixels {
            for byte in pixel.to_le_bytes() {
                hash ^= u64::from(byte);
                hash = hash.wrapping_mul(0x0000_0100_0000_01B3);
            }
        }
        hash
    }

    /// How many distinct colours the frame uses.
    #[must_use]
    pub fn distinct_colors(&self) -> usize {
        let mut seen = std::collections::BTreeSet::new();
        for pixel in &self.pixels {
            seen.insert(*pixel);
            if seen.len() > 256 {
                break;
            }
        }
        seen.len()
    }
}

#[cfg(test)]
mod tests {
    use super::{
        Cpu, FrameControl, OwnedFrame, Runtime, RuntimeConfig, SCREEN_HEIGHT, SCREEN_WIDTH, Stop,
        classify,
    };
    use armerald_hw::Region;

    fn runtime() -> Runtime {
        Runtime::boot(vec![0u8; 0x10000], RuntimeConfig::default())
    }

    #[test]
    fn addresses_are_classified_by_region() {
        assert_eq!(classify(0x0800_0204), Some(Region::CartridgeRom0));
        assert_eq!(classify(0x0300_7FFC), Some(Region::Iwram));
        assert_eq!(classify(0x0E00_0000), Some(Region::SaveMedia));
        assert_eq!(classify(0x0204_0000), None);
    }

    #[test]
    fn default_configuration_starts_from_a_blank_save() {
        let config = RuntimeConfig::default();
        assert!(config.blank_save);
        assert_eq!(config.rtc_seed_unix, 0);
        assert!(!config.trap_on_interpreter_fallback);
    }

    #[test]
    fn runtime_keeps_its_configuration() {
        let runtime = Runtime::boot(
            vec![0u8; 0x10000],
            RuntimeConfig {
                blank_save: false,
                rtc_seed_unix: 1_767_225_600,
                trap_on_interpreter_fallback: true,
                save_path: None,
            },
        );
        assert!(!runtime.config().blank_save);
        assert_eq!(runtime.config().rtc_seed_unix, 1_767_225_600);
        assert!(runtime.config().trap_on_interpreter_fallback);
    }

    #[test]
    fn save_images_round_trip_through_a_raw_sav() {
        let directory = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("..")
            .join("target")
            .join("test-saves");
        std::fs::create_dir_all(&directory).expect("create test save directory");
        let path = directory.join(format!(
            "armerald-save-{}-{}.sav",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock after the epoch")
                .as_nanos()
        ));
        let mut first = runtime();
        first
            .load_flash(&[0x5A; 64 * 1024])
            .expect("64 KiB image is mirrored");
        first.save_to_path(&path).expect("write save");
        assert_eq!(
            std::fs::metadata(&path).expect("save exists").len(),
            128 * 1024
        );

        let mut loaded = runtime();
        loaded.load_save_from_path(&path).expect("load save");
        assert_eq!(loaded.flash(), first.flash());

        let booted = Runtime::boot(
            vec![0u8; 0x10000],
            RuntimeConfig {
                blank_save: false,
                rtc_seed_unix: 0,
                trap_on_interpreter_fallback: false,
                save_path: Some(path.clone()),
            },
        );
        assert_eq!(booted.flash()[0], 0x5A);
        std::fs::remove_file(path).expect("remove save");
    }

    #[test]
    fn a_cpu_can_be_created_around_an_image() {
        let cpu = Cpu::new(vec![0u8; 0x10000]);
        assert_eq!(cpu.pc, 0);
        assert_eq!(cpu.stats.blocks, 0);
        assert!(cpu.trace().is_none());
    }

    #[test]
    fn run_frames_collects_complete_frames() {
        let mut runtime = runtime();
        // A tiny hand-written entry that just advances one instruction forever.
        fn spin(cpu: &mut Cpu) -> super::Step {
            loop {
                cpu.advance(369_600)?; // 300 lines
            }
        }
        let frames = runtime
            .run_frames(spin, 2)
            .expect("the frame limit ends the run cleanly");
        assert_eq!(frames.len(), 2);
        assert_eq!(frames[0].index, 1);
        assert_eq!(frames[0].width, SCREEN_WIDTH);
        assert_eq!(frames[0].height, SCREEN_HEIGHT);
        assert_eq!(frames[0].pixels.len(), SCREEN_WIDTH * SCREEN_HEIGHT);
        assert_eq!(frames[0].hash(), frames[0].hash());
    }

    #[test]
    fn a_stop_requested_by_the_observer_is_reported() {
        fn step(cpu: &mut Cpu) -> super::Step {
            cpu.advance(1_000_000)
        }
        let mut runtime = runtime();
        let error = runtime
            .run_with(step, |_frame| FrameControl::Stop)
            .expect_err("the observer stops the run");
        assert!(matches!(error, Stop::Frame { .. }));
    }

    #[test]
    fn frames_are_delivered_while_the_cpu_is_parked() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let mut cpu = Cpu::new(vec![0u8; 0x10000]);
        let count = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&count);
        cpu.set_frame_observer(Box::new(move |_frame| {
            counter.fetch_add(1, Ordering::Relaxed);
            FrameControl::Continue
        }));
        // A BIOS wait advances the clock without executing instructions; the frame that
        // completes during it must still reach the observer.
        cpu.wait_cycles(280_896).expect("no observer stop");
        assert_eq!(count.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn owned_frame_reports_its_colours_and_hash() {
        let frame = OwnedFrame {
            index: 1,
            width: SCREEN_WIDTH,
            height: SCREEN_HEIGHT,
            pixels: vec![0x001F; SCREEN_WIDTH * SCREEN_HEIGHT],
        };
        assert_eq!(frame.distinct_colors(), 1);
        assert_ne!(frame.hash(), 0);
    }
}
