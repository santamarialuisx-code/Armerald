//! The game crate: the recompiled cartridge, compiled like any other Rust code.
//!
//! `build.rs` produces the module and `include!` drops it into this crate's root, so the
//! recompiled functions are ordinary Rust functions with ordinary LLVM optimisation. That
//! is the whole point of the project: no interpreter in the hot path.
//!
//! Phase 1 ships a placeholder module (see `build.rs`); milestone M4 replaces it with the
//! real output of `armerald-codegen`.

#![forbid(unsafe_code)]

include!(concat!(env!("OUT_DIR"), "/generated.rs"));

#[cfg(test)]
mod tests {
    use super::{IS_PLACEHOLDER, RECOMPILED_FUNCTIONS};

    #[test]
    fn build_script_provided_a_generated_module() {
        let module_is_placeholder = IS_PLACEHOLDER;
        assert!(
            module_is_placeholder,
            "Phase 1 must still be the placeholder module"
        );
        assert_eq!(RECOMPILED_FUNCTIONS, 0);
    }
}
