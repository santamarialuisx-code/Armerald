//! Native Rust emission from the analyzed function graph.
//!
//! Milestone M4 turns each detected function into a Rust function. The emitted module is a
//! drop-in for `emerald-gen`: `build.rs` runs the analyzer and this crate in-process and
//! writes the result to `OUT_DIR`, where `include!` picks it up as ordinary Rust.
//!
//! The contract with the runtime is small and stable ([`armerald_rt::Cpu`],
//! [`armerald_rt::Stop`]): generated functions take `&mut Cpu` and return `Result<(), Stop>`,
//! so a `Halt`, an unresolved indirect destination or a fault unwinds the static call chain
//! with `?` and without a per-instruction check.
//!
//! What the emitter produces:
//!
//! * one `fn` per detected function, with a `match` over the function's basic blocks as the
//!   labelled loop the roadmap asks for;
//! * direct calls (`bl`) as native Rust calls, direct branches inside a function as a `pc`
//!   update plus `continue`, and tail calls as `return f_target(cpu)`;
//! * one dispatcher over **every analysed basic block**, so an indirect branch to a code
//!   address inside a function (including a computed return address) resumes at the right
//!   block instead of failing at the function entry;
//! * PC-relative literal-pool loads folded to constants when the pool is static cartridge
//!   data, and jump tables expanded to a static target array;
//! * an explicit, counted route to the interpreter for indirect destinations that are not
//!   recompiled code; `deny_interpreter_fallback` turns that route into a hard failure for
//!   CI instead of a recoverable stop.
//!
//! The output is a pure function of the analysis and the image, so it is byte-identical
//! across runs and cacheable by cartridge SHA-1.

#![forbid(unsafe_code)]

mod emit;

use armerald_analyze::Analysis;
use armerald_core::Rom;
use thiserror::Error;

/// How the generated code should be shaped.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CodegenOptions {
    /// Emit one `fn` per detected function instead of one huge dispatcher.
    pub one_function_per_function: bool,
    /// Replace PC-relative loads of static literal pools with constants.
    pub fold_static_pools: bool,
    /// Emit a static target array for resolved jump tables.
    pub emit_dispatch_tables: bool,
    /// Abort instead of falling back to the interpreter for unresolved destinations.
    pub deny_interpreter_fallback: bool,
}

impl Default for CodegenOptions {
    fn default() -> Self {
        Self {
            one_function_per_function: true,
            fold_static_pools: true,
            emit_dispatch_tables: true,
            deny_interpreter_fallback: false,
        }
    }
}

/// A generated Rust module, ready to be written into `OUT_DIR`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EmittedModule {
    /// Module source, including a header comment and use declarations.
    pub source: String,
    /// Number of functions the module defines.
    pub function_count: usize,
    /// Number of basic blocks the dispatcher knows.
    pub block_count: usize,
    /// Number of instructions lowered.
    pub instruction_count: usize,
    /// PC-relative loads replaced by constants.
    pub folded_loads: usize,
    /// Non-fatal problems found while lowering (kept deterministic, sorted).
    pub warnings: Vec<String>,
}

impl EmittedModule {
    /// Number of bytes of Rust source produced.
    #[must_use]
    pub fn len(&self) -> usize {
        self.source.len()
    }

    /// Whether the module is empty.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.source.is_empty()
    }
}

/// Why a module could not be emitted.
#[derive(Debug, Error)]
pub enum CodegenError {
    /// The image the analysis ran on is not the image handed to the emitter.
    #[error("cartridge mismatch: analysis is for sha1 {analysis}, image is {rom}")]
    RomMismatch {
        /// SHA-1 recorded by the analysis.
        analysis: String,
        /// SHA-1 of the image passed in.
        rom: String,
    },
    /// No function starts at the header entry point, so there is nothing to start with.
    #[error("the analysis has no function at the entry point {address:#010X}")]
    MissingEntry {
        /// The address that was looked up.
        address: u32,
    },
    /// The one-dispatcher-per-crate layout has no defined call semantics yet.
    #[error("one_function_per_function = false is not supported by the M4 emitter")]
    UnsupportedLayout,
}

/// Emits the Rust module for an analysed cartridge.
///
/// # Errors
///
/// Returns [`CodegenError`] when the image does not match the analysis, when no function
/// starts at the entry point, or when the requested layout is not implemented.
pub fn generate(
    analysis: &Analysis,
    rom: &Rom,
    options: &CodegenOptions,
) -> Result<EmittedModule, CodegenError> {
    if !options.one_function_per_function {
        return Err(CodegenError::UnsupportedLayout);
    }
    let rom_sha1 = rom.sha1_hex();
    if analysis.rom_sha1() != rom_sha1 {
        return Err(CodegenError::RomMismatch {
            analysis: analysis.rom_sha1().to_owned(),
            rom: rom_sha1,
        });
    }
    emit::emit(analysis, rom, options)
}

#[cfg(test)]
mod tests {
    use super::{CodegenOptions, EmittedModule};

    #[test]
    fn default_options_keep_the_fallback_available() {
        let options = CodegenOptions::default();
        assert!(options.one_function_per_function);
        assert!(options.fold_static_pools);
        assert!(options.emit_dispatch_tables);
        assert!(!options.deny_interpreter_fallback);
    }

    #[test]
    fn emitted_module_reports_its_size() {
        let module = EmittedModule {
            source: "// generated\n".to_owned(),
            function_count: 0,
            block_count: 0,
            instruction_count: 0,
            folded_loads: 0,
            warnings: Vec::new(),
        };
        assert_eq!(module.len(), 13);
        assert!(!module.is_empty());
    }
}
