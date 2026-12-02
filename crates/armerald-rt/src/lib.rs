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
//! requested number of frames has been produced. The Flash/RTC state machines are M6 work.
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

mod bios;
mod bus;
mod cpu;
mod flags;
mod interpreter;
mod ppu;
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
    CYCLES_PER_LINE, Color, FRAME_PIXELS, Frame, FrameControl, HBLANK_START_CYCLE, LINES_PER_FRAME,
    SCREEN_HEIGHT, SCREEN_WIDTH, VISIBLE_LINES,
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
    pub rtc_seed_unix: i64,
    /// Abort on the first instruction that reaches the interpreter fallback.
    ///
    /// Useful while closing coverage gaps: a hole becomes a loud failure instead of a
    /// silent slow path.
    pub trap_on_interpreter_fallback: bool,
}

impl Default for RuntimeConfig {
    fn default() -> Self {
        Self {
            blank_save: true,
            rtc_seed_unix: 0,
            trap_on_interpreter_fallback: false,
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
        if !config.blank_save {
            // The Flash contents are supplied by the save layer once it lands (M6); an
            // all-0xFF image is what an erased cartridge reads as.
            tracing::debug!("non-blank save requested before the save layer exists");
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
            },
        );
        assert!(!runtime.config().blank_save);
        assert_eq!(runtime.config().rtc_seed_unix, 1_767_225_600);
        assert!(runtime.config().trap_on_interpreter_fallback);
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
