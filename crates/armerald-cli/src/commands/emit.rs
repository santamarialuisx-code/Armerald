//! `armerald emit`: turn the analysed cartridge into a Rust module.
//!
//! This is the same pipeline `emerald-gen/build.rs` runs in-process: load the image,
//! analyse it, optionally apply the symbol overlay, generate the module and write
//! `<out>/generated.rs`. Keeping it available from the CLI makes the generated source
//! inspectable without a full crate build.

use std::path::{Path, PathBuf};

use anyhow::{Context as _, bail};
use armerald_analyze::{AnalysisOptions, SymbolOverlay, analyze, report};
use armerald_codegen::{CodegenOptions, generate};
use armerald_core::Rom;

/// Inputs of the `emit` subcommand.
pub struct Options<'a> {
    /// Cartridge image to recompile.
    pub rom: &'a Path,
    /// Directory that receives `generated.rs`.
    pub out: &'a Path,
    /// Explicit overlay path; `None` means "use `symbols.toml` when it exists".
    pub symbols: Option<&'a Path>,
    /// Skip the overlay entirely.
    pub no_symbols: bool,
    /// Keep PC-relative loads as memory accesses.
    pub no_fold_pools: bool,
    /// Read jump tables at runtime instead of expanding them.
    pub no_jump_tables: bool,
    /// Make unresolved indirect destinations fatal.
    pub deny_interpreter_fallback: bool,
}

/// Runs the analysis and code generator and writes the module.
///
/// # Errors
///
/// Returns an error when the image cannot be loaded, the overlay is invalid, the output
/// cannot be written, or code generation rejects the analysis.
pub fn run(options: &Options<'_>) -> anyhow::Result<()> {
    let rom = Rom::load(options.rom)
        .with_context(|| format!("cannot load cartridge image '{}'", options.rom.display()))?;

    tracing::info!("starting static analysis");
    let started = std::time::Instant::now();
    let mut analysis = analyze(&rom, &AnalysisOptions::default());
    tracing::info!(
        elapsed_ms = started.elapsed().as_millis(),
        functions = analysis.functions().len(),
        "static analysis finished"
    );

    let overlay_display = apply_symbols(&mut analysis, options)?;

    let codegen_options = CodegenOptions {
        fold_static_pools: !options.no_fold_pools,
        emit_dispatch_tables: !options.no_jump_tables,
        deny_interpreter_fallback: options.deny_interpreter_fallback,
        ..CodegenOptions::default()
    };

    let generated =
        generate(&analysis, &rom, &codegen_options).context("code generation failed")?;

    std::fs::create_dir_all(options.out)
        .with_context(|| format!("cannot create output directory '{}'", options.out.display()))?;
    let path = options.out.join("generated.rs");
    std::fs::write(&path, &generated.source)
        .with_context(|| format!("cannot write '{}'", path.display()))?;

    print_summary(
        &rom,
        &analysis,
        &generated,
        &path,
        overlay_display.as_deref(),
    );
    Ok(())
}

fn apply_symbols(
    analysis: &mut armerald_analyze::Analysis,
    options: &Options<'_>,
) -> anyhow::Result<Option<String>> {
    if options.no_symbols {
        return Ok(None);
    }
    let path: PathBuf = match options.symbols {
        Some(path) => path.to_path_buf(),
        None => PathBuf::from("symbols.toml"),
    };
    if !path.exists() {
        if options.symbols.is_some() {
            bail!(
                "symbol overlay '{}' does not exist (omit --symbols to use the default)",
                path.display()
            );
        }
        eprintln!(
            "note: no symbol overlay at '{}'; generated names only",
            path.display()
        );
        return Ok(None);
    }
    let overlay = SymbolOverlay::load(&path)
        .with_context(|| format!("cannot parse symbol overlay '{}'", path.display()))?;
    analysis
        .apply_overlay(&overlay)
        .with_context(|| format!("cannot apply symbol overlay '{}'", path.display()))?;
    Ok(Some(path.display().to_string()))
}

fn print_summary(
    rom: &Rom,
    analysis: &armerald_analyze::Analysis,
    generated: &armerald_codegen::EmittedModule,
    path: &Path,
    overlay: Option<&str>,
) {
    println!(
        "rom          {} ({}, {}, sha1 {})",
        rom.title(),
        rom.game_code(),
        report::human_size(rom.len()),
        rom.sha1_hex()
    );
    println!(
        "functions    {} ({} basic blocks, {} instructions)",
        report::count(generated.function_count),
        report::count(generated.block_count),
        report::count(generated.instruction_count)
    );
    println!(
        "emission     {} ({} pc-relative loads folded)",
        report::human_size(generated.source.len()),
        report::count(generated.folded_loads)
    );
    if let Some(overlay) = overlay {
        println!("symbols      overlay '{overlay}' applied");
    }
    if !generated.warnings.is_empty() {
        println!(
            "warnings     {} (see the generated module header)",
            report::count(generated.warnings.len())
        );
    }
    println!(
        "analysis     {} unresolved destinations",
        report::count(analysis.unresolved().len())
    );
    println!("wrote        {}", path.display());
}
