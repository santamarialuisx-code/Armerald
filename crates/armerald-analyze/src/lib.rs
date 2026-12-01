//! Static analysis: which bytes of the cartridge are code, where functions start, and
//! where the control flow stops being statically knowable.
//!
//! Milestone M3 fills this in: recursive descent from known roots (entry point, IRQ
//! handler, vector tables), jump-table resolution, ARM/Thumb interworking through bit 0 of
//! `bx`/`blx` targets, and a coverage report that lists every unresolved destination
//! instead of pretending the graph is complete.
//!
//! Phase 1 scope: the option model and the vocabulary, so that M3 has a stable API to grow
//! into.

#![forbid(unsafe_code)]

/// Vocabulary the analyzer reports with.
///
/// Kept separate from the analysis itself so that `armerald-cli` and `armerald-codegen`
/// can share it without pulling in the analyzer's internals.
pub mod report {
    use serde::Serialize;

    /// How a byte range of the cartridge was classified.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
    #[serde(rename_all = "kebab-case")]
    #[non_exhaustive]
    pub enum Classification {
        /// Reached by recursive descent and decoded without ambiguity.
        Code,
        /// Bytes that look like instructions but are not reachable: probably data.
        Suspect,
        /// Known data: literal pools, graphics, compressed blobs, tables.
        Data,
        /// Not visited at all; the coverage report counts these as unclassified.
        Unknown,
        /// Copied out of the ROM at runtime and executed elsewhere.
        CopiedCode,
    }
}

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
    pub follow_literal_function_pointers: bool,
    /// Prefer classifying an ambiguous range as data instead of code.
    pub prefer_data_when_ambiguous: bool,
}

impl Default for AnalysisOptions {
    fn default() -> Self {
        Self {
            max_blocks_per_root: 50_000,
            resolve_jump_tables: true,
            follow_literal_function_pointers: false,
            prefer_data_when_ambiguous: true,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{AnalysisOptions, report::Classification};

    #[test]
    fn default_options_are_conservative() {
        let options = AnalysisOptions::default();
        assert_eq!(options.max_blocks_per_root, 50_000);
        assert!(options.resolve_jump_tables);
        assert!(!options.follow_literal_function_pointers);
        assert!(options.prefer_data_when_ambiguous);
    }

    #[test]
    fn classifications_serialise_to_kebab_case() {
        let json = serde_json::to_string(&Classification::CopiedCode).expect("serialises");
        assert_eq!(json, "\"copied-code\"");
    }
}
