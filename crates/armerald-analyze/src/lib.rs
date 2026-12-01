//! Static analysis: which bytes of the cartridge are code, where functions start, and
//! where the control flow stops being statically knowable.
//!
//! The analyzer answers three questions that code generation needs before it can emit a
//! single line of Rust:
//!
//! * **What is code?** Recursive descent from the reachable roots (the branch at
//!   `0x08000000`, the header entry point, every direct `bl`, IRQ handler pointers, resolved
//!   constant jumps) decodes instructions and builds basic blocks. Bytes the traversal
//!   never reaches stay unclassified; they are never guessed.
//! * **Where are the functions?** Every proven call target, interrupt handler and resolved
//!   indirect jump becomes a function entry with a stable address-derived name
//!   (`sub_08000204`). A versioned `symbols.toml` overlay replaces those names with human
//!   ones without changing the graph.
//! * **What is missing?** Every destination the traversal could not resolve is recorded
//!   with its reason and a disassembly, and the coverage report lists all of them next to
//!   the percentage of cartridge bytes it classified.
//!
//! ARM and Thumb state is taken from bit 0 of `bx` targets, as the ARM7TDMI does; jump
//! tables are resolved from the `add pc, pc, rN, lsl #2` and `ldr pc, [pc, rN, lsl #2]`
//! idioms, and literal pools are classified as data instead of being disassembled.
//!
//! ```
//! use armerald_analyze::{AnalysisOptions, analyze, report::Classification};
//!
//! # fn run(rom: &armerald_core::Rom) {
//! let analysis = analyze(rom, &AnalysisOptions::default());
//! let coverage = analysis.coverage();
//! println!(
//!     "{} functions, {} bytes of code ({} % of the image)",
//!     analysis.functions().len(),
//!     coverage.code,
//!     coverage.classified()
//! );
//! let _ = Classification::Code;
//! # }
//! ```
//!
//! The output is deterministic: the same image and options produce the same graph, the
//! same report and the same JSON, so `symbols.json` can be diffed across runs.

#![forbid(unsafe_code)]

mod analysis;

pub mod report;
pub mod symbols;

pub use analysis::{
    Analysis, AnalyzedBlock, AnalyzedFunction, CallSite, CopiedRegion, Coverage, DataSymbol,
    EdgeKind, InstructionAt, Successor, Terminator, Unresolved, Warning, analyze,
};
pub use report::Classification;
pub use symbols::{OverlayMeta, SymbolError, SymbolOverlay};

/// Knobs for the analysis pass.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AnalysisOptions {
    /// Maximum basic blocks explored from a single root before giving up.
    ///
    /// Recursive descent can run away on adversarial input; this bounds the work.
    pub max_blocks_per_root: usize,
    /// Resolve `add pc, pc, rn, lsl #2` jump tables into their targets.
    pub resolve_jump_tables: bool,
    /// Follow literal-pool pointers that land inside the cartridge and treat the target as
    /// a function entry when it decodes cleanly.
    ///
    /// This is how call sites such as `ldr r0, =CB2_InitTitleScreen; bl _call_via_r0` are
    /// discovered. A candidate that does not look like a function is rejected and reported
    /// as unresolved, so the pass stays evidence-driven.
    pub follow_literal_function_pointers: bool,
    /// Prefer classifying an ambiguous range as data instead of code.
    pub prefer_data_when_ambiguous: bool,
    /// Expand function-pointer tables found in data the code references.
    ///
    /// A table must be a run of at least two words that decode as cartridge code pointers;
    /// each entry is validated before it becomes a function. This finds dispatchers and
    /// callback tables that no direct call reaches.
    pub scan_pointer_tables: bool,
}

impl Default for AnalysisOptions {
    fn default() -> Self {
        Self {
            max_blocks_per_root: 50_000,
            resolve_jump_tables: true,
            follow_literal_function_pointers: true,
            prefer_data_when_ambiguous: true,
            scan_pointer_tables: true,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{AnalysisOptions, report::Classification};

    #[test]
    fn default_options_resolve_tables_and_follow_code_pointers() {
        let options = AnalysisOptions::default();
        assert_eq!(options.max_blocks_per_root, 50_000);
        assert!(options.resolve_jump_tables);
        assert!(options.follow_literal_function_pointers);
        assert!(options.prefer_data_when_ambiguous);
        assert!(options.scan_pointer_tables);
    }

    #[test]
    fn classifications_serialise_to_kebab_case() {
        let json = serde_json::to_string(&Classification::CopiedCode).expect("serialises");
        assert_eq!(json, "\"copied-code\"");
    }
}
