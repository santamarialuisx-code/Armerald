//! Hardware runtime: the GBA that the recompiled code runs on.
//!
//! The crate models the parts of the machine the cartridge actually touches: the register
//! file and status registers ([`Cpu`]), the memory bus and its I/O window ([`Bus`]), and the
//! BIOS calls the game reaches through `swi` (high-level emulated).
//!
//! M4 scope is the startup path — enough machine to run the cartridge from its entry point
//! through boot and the first VBlank-synchronised main-loop iteration. The PPU, APU,
//! per-scanline interrupt dispatch and the Flash/RTC state machines are M5/M6 work; what
//! exists here is honest about that split.
//!
//! This crate is allowed to contain `unsafe`, like `armerald-hw`; it currently contains
//! none. Every future block must carry a `// SAFETY:` comment, and the safe API on top must
//! stay sound for callers that hold a `&mut Runtime`.
//!
//! ```
//! use armerald_rt::{Cpu, Stop};
//!
//! let mut cpu = Cpu::new(vec![0u8; 0x10000]);
//! cpu.pc = 0x0800_0000;
//! assert!(cpu.advance(1).is_ok());
//! assert!(!Stop::Fault { address: 0, reason: "x" }.is_halt());
//! ```

#![deny(unsafe_op_in_unsafe_fn)]

mod bios;
mod bus;
mod cpu;
mod flags;
mod interpreter;
mod stop;

pub use bus::Bus;
pub use cpu::{
    Cpu, IRQ_RETURN_SENTINEL, MODE_FIQ, MODE_IRQ, MODE_SVC, MODE_USER, Stats, Step, Trace,
};
pub use flags::{
    ASR, LSL, LSR, N, ROR, RRX, V, Z, add_with_carry, condition_holds, shift, sub_with_carry,
};
pub use interpreter::InterpretOutcome;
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
/// M4 exposes the CPU and the bus directly; the frame loop, PPU and audio arrive with M5.
#[derive(Debug)]
pub struct Runtime {
    config: RuntimeConfig,
}

impl Runtime {
    /// Creates a runtime with the given configuration.
    #[must_use]
    pub fn boot(config: RuntimeConfig) -> Self {
        tracing::debug!(?config, "runtime created");
        Self { config }
    }

    /// The configuration this runtime was created with.
    #[must_use]
    pub fn config(&self) -> &RuntimeConfig {
        &self.config
    }

    /// Runs one emulated frame and returns the number of cycles it consumed.
    ///
    /// # Panics
    ///
    /// Not implemented yet: the PPU and the cycle-driven event loop land in milestone M5.
    pub fn run_frame(&mut self) -> u64 {
        todo!("frame execution lands with the PPU in milestone M5")
    }
}

#[cfg(test)]
mod tests {
    use super::{Cpu, Runtime, RuntimeConfig, classify};
    use armerald_hw::Region;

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
        let runtime = Runtime::boot(RuntimeConfig {
            blank_save: false,
            rtc_seed_unix: 1_767_225_600,
            trap_on_interpreter_fallback: true,
        });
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
}
