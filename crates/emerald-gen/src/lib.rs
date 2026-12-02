//! The game crate: the recompiled cartridge, compiled like any other Rust code.
//!
//! `build.rs` runs the analyzer and the code generator in-process, writes the module into
//! `OUT_DIR`, and this crate `include!`s it inside [`generated`]. The recompiled functions
//! are therefore ordinary Rust functions with ordinary LLVM optimisation — the whole point
//! of the project: no interpreter in the hot path.
//!
//! The cartridge image is **not** embedded. The build script reads it to produce code, and
//! the runtime loads the same file at run time; a binary built from this crate contains
//! recompiled instructions and no game data.
//!
//! ```
//! use emerald_gen::IS_PLACEHOLDER;
//!
//! // A fresh clone without the dump builds the placeholder module.
//! let _: bool = IS_PLACEHOLDER;
//! ```

#![forbid(unsafe_code)]

use std::path::{Path, PathBuf};

use armerald_core::{Rom, RomError};
use armerald_rt::{Cpu, RuntimeConfig, Step};

/// The generated module. It contains `entry`, one `f_*` function per detected function and
/// the block dispatcher.
///
/// The generated code is machine-written, so warnings about its local style are allowed at
/// the module boundary; the code generator itself is warning-free.
#[allow(warnings, clippy::all)]
pub mod generated {
    include!(concat!(env!("OUT_DIR"), "/generated.rs"));
}

pub use generated::{
    ENTRY_ADDRESS, ENTRY_FUNCTION, FOLDED_LOADS, IS_PLACEHOLDER, RECOMPILED_BLOCKS,
    RECOMPILED_FUNCTIONS, RECOMPILED_INSTRUCTIONS, ROM_SHA1, dispatch, entry,
    is_recompiled_address,
};

/// Relative path of the expected cartridge image from the workspace root.
const DEFAULT_ROM: &str = "rom/Pokemon - Edicion Esmeralda (Spain).gba";

/// Ways booting the recompiled cartridge can fail.
#[derive(Debug, thiserror::Error)]
pub enum BootError {
    /// The image could not be loaded.
    #[error(transparent)]
    Rom(#[from] RomError),
    /// The module was generated from a different revision than the one being loaded.
    #[error(
        "this build was recompiled from SHA-1 {expected}, but '{path}' is {found}; \
         rebuild with ARMERALD_ROM pointing at the image you want to run"
    )]
    Revision {
        /// Image that was loaded.
        path: PathBuf,
        /// SHA-1 baked into the generated module.
        expected: String,
        /// SHA-1 of the image that was loaded.
        found: String,
    },
}

/// Where the cartridge image lives, if it can be found at all.
///
/// `ARMERALD_ROM` wins, then the documented `rom/` path next to the workspace root. The image
/// is only ever read; it is never copied into the build.
#[must_use]
pub fn cartridge_path() -> Option<PathBuf> {
    if let Some(path) = std::env::var_os("ARMERALD_ROM") {
        let path = PathBuf::from(path);
        if path.is_file() {
            return Some(path);
        }
    }
    let default = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .join(DEFAULT_ROM);
    default.is_file().then_some(default)
}

/// Loads the cartridge image the module was recompiled from, when it is available.
///
/// # Errors
///
/// Returns the loader error when the image exists but is not a valid cartridge.
pub fn load_cartridge() -> Result<Option<Rom>, BootError> {
    load_cartridge_from(cartridge_path())
}

/// Loads a cartridge from an explicit path (or reports absence), checking the revision the
/// module was recompiled from.
///
/// # Errors
///
/// Returns the loader error when the image exists but is not a valid cartridge, or
/// [`BootError::Revision`] when it is a different revision than the generated module.
pub fn load_cartridge_from(path: Option<PathBuf>) -> Result<Option<Rom>, BootError> {
    match path {
        Some(path) => {
            let rom = Rom::load(&path)?;
            if !IS_PLACEHOLDER && rom.sha1_hex() != ROM_SHA1 {
                return Err(BootError::Revision {
                    path,
                    expected: ROM_SHA1.to_owned(),
                    found: rom.sha1_hex().to_owned(),
                });
            }
            Ok(Some(rom))
        }
        None => Ok(None),
    }
}

/// Creates a CPU around the cartridge image, ready for [`entry`].
///
/// # Errors
///
/// Returns the loader error when the image exists but is not a valid cartridge, and
/// [`BootError::Revision`] when it is a different dump than the one the module was
/// generated from.
pub fn boot_cpu(config: &RuntimeConfig) -> Result<Option<Cpu>, BootError> {
    let Some(rom) = load_cartridge()? else {
        return Ok(None);
    };
    let mut cpu = Cpu::new(rom.bytes().to_vec());
    cpu.pc = ENTRY_ADDRESS;
    // The runtime configuration is accepted here so callers can keep one call shape as the
    // machine grows; the save/RTC knobs are applied by `Runtime` in M5.
    let _ = config;
    Ok(Some(cpu))
}

/// Runs the recompiled cartridge from its entry point until it stops.
///
/// # Errors
///
/// Returns the loader error when the image exists but is not a valid cartridge. A machine
/// stop (halt, fault, unresolved destination) is returned as `Ok(Err(stop))`.
pub fn run_until_stop(cpu: &mut Cpu) -> Result<Step, armerald_core::RomError> {
    Ok(entry(cpu))
}

#[cfg(test)]
mod tests {
    use super::{
        BootError, IS_PLACEHOLDER, RECOMPILED_BLOCKS, RECOMPILED_FUNCTIONS,
        RECOMPILED_INSTRUCTIONS, cartridge_path, load_cartridge, load_cartridge_from,
    };

    #[test]
    // The point of this test is to assert on values baked in at build time, which are
    // constants to rustc but not to CI.
    #[allow(clippy::assertions_on_constants, clippy::absurd_extreme_comparisons)]
    fn the_build_script_provided_a_module() {
        if IS_PLACEHOLDER {
            assert_eq!(RECOMPILED_FUNCTIONS, 0);
            assert_eq!(RECOMPILED_BLOCKS, 0);
            assert_eq!(RECOMPILED_INSTRUCTIONS, 0);
        } else {
            assert!(
                RECOMPILED_FUNCTIONS > 3_000,
                "the generated module collapsed: {} functions",
                RECOMPILED_FUNCTIONS
            );
            assert!(RECOMPILED_BLOCKS > RECOMPILED_FUNCTIONS);
            assert!(RECOMPILED_INSTRUCTIONS > 100_000);
        }
    }

    #[test]
    fn the_cartridge_path_is_optional() {
        // Both cases are valid: CI has no dump, a developer machine has one.
        if let Some(path) = cartridge_path() {
            assert!(path.is_file());
            assert!(load_cartridge().expect("the dump must load").is_some());
        }
    }

    /// A valid but different cartridge image (same header shape, different bytes).
    fn synthetic_image() -> Vec<u8> {
        let mut image = vec![0u8; 0x10000];
        image[0..4].copy_from_slice(&0xEA00_007Fu32.to_le_bytes());
        image[0x04..0xA0].fill(0x5A);
        image[0xA0..0xAC].copy_from_slice(b"POKEMON EMER");
        image[0xAC..0xB0].copy_from_slice(b"BPES");
        image[0xB0..0xB2].copy_from_slice(b"01");
        image[0xB2] = 0x96;
        let mut sum: u8 = 0;
        for byte in &image[0xA0..=0xBC] {
            sum = sum.wrapping_sub(*byte);
        }
        image[0xBD] = sum.wrapping_sub(0x19);
        image
    }

    #[test]
    fn a_different_cartridge_is_rejected() {
        if IS_PLACEHOLDER {
            return;
        }
        // Keep the fixture inside the workspace: the OS temp directory is not writable
        // under the sandbox this project is developed in.
        let directory = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/tests");
        std::fs::create_dir_all(&directory).expect("create test directory");
        let path = directory.join(format!("revision-{}.gba", std::process::id()));
        std::fs::write(&path, synthetic_image()).expect("write synthetic image");
        let error = load_cartridge_from(Some(path.clone())).expect_err("must reject the revision");
        assert!(matches!(error, BootError::Revision { .. }));
        std::fs::remove_file(&path).expect("remove synthetic image");
    }
}
