//! Native Rust emission from the analyzed function graph.
//!
//! Milestone M4 turns each detected function into a Rust function, restores basic blocks,
//! emits direct calls where the target is known and table dispatch where it is not, and
//! folds PC-relative loads that point into static literal pools. `emerald-gen`'s
//! `build.rs` drives this crate and `include!`s the result from `OUT_DIR`.
//!
//! Phase 1 scope: the emission policy, so M4 has a documented contract to implement.

#![forbid(unsafe_code)]

/// How the generated code should be shaped.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CodegenOptions {
    /// Emit one `fn` per detected function instead of one huge dispatcher.
    pub one_function_per_function: bool,
    /// Replace PC-relative loads of static literal pools with constants.
    pub fold_static_pools: bool,
    /// Emit a dispatch table for indirect branch targets that resolve statically.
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

#[cfg(test)]
mod tests {
    use super::{CodegenOptions, EmittedModule};

    #[test]
    fn default_options_keep_the_fallback_available() {
        let options = CodegenOptions::default();
        assert!(options.one_function_per_function);
        assert!(options.fold_static_pools);
        assert!(!options.deny_interpreter_fallback);
    }

    #[test]
    fn emitted_module_reports_its_size() {
        let module = EmittedModule {
            source: "// generated\n".to_owned(),
            function_count: 0,
        };
        assert_eq!(module.len(), 13);
        assert!(!module.is_empty());
    }
}
