//! `armerald analyze`: discover functions, classify bytes and write the coverage report.
//!
//! The command is a thin wrapper over [`armerald_analyze`]: it loads and validates the
//! image exactly like `rom-info`/`disasm` do, runs the analysis, optionally applies the
//! versioned `symbols.toml` overlay, and writes `symbols.json` plus `coverage.md` into the
//! output directory.

use std::path::{Path, PathBuf};

use anyhow::{Context as _, bail};
use armerald_analyze::{AnalysisOptions, SymbolOverlay, analyze, report};
use armerald_core::Rom;

/// Inputs of the `analyze` subcommand.
pub struct Options<'a> {
    /// Cartridge image to analyse.
    pub rom: &'a Path,
    /// Directory that receives `symbols.json` and `coverage.md`.
    pub out: &'a Path,
    /// Explicit overlay path; `None` means "use `symbols.toml` when it exists".
    pub symbols: Option<&'a Path>,
    /// Skip the overlay entirely.
    pub no_symbols: bool,
    /// Do not expand function-pointer tables found in referenced data.
    pub no_pointer_tables: bool,
    /// Do not seed functions from literal code pointers.
    pub no_literal_pointers: bool,
    /// Disable ARM jump-table resolution.
    pub no_jump_tables: bool,
    /// Replacement for the block bound, when given.
    pub max_blocks_per_root: Option<usize>,
}

/// Runs the analysis and writes the report files.
///
/// # Errors
///
/// Returns an error when the image cannot be loaded, the overlay cannot be read or parsed,
/// the output directory cannot be created, or the report cannot be written.
pub fn run(options: &Options<'_>) -> anyhow::Result<()> {
    let rom = Rom::load(options.rom)
        .with_context(|| format!("cannot load cartridge image '{}'", options.rom.display()))?;

    let mut analysis_options = AnalysisOptions {
        scan_pointer_tables: !options.no_pointer_tables,
        follow_literal_function_pointers: !options.no_literal_pointers,
        resolve_jump_tables: !options.no_jump_tables,
        ..AnalysisOptions::default()
    };
    if let Some(limit) = options.max_blocks_per_root {
        analysis_options.max_blocks_per_root = limit;
    }

    tracing::info!("starting static analysis");
    let started = std::time::Instant::now();
    let mut analysis = analyze(&rom, &analysis_options);
    tracing::info!(
        elapsed_ms = started.elapsed().as_millis(),
        functions = analysis.functions().len(),
        "static analysis finished"
    );

    let overlay_display = apply_symbols(&mut analysis, options)?;

    std::fs::create_dir_all(options.out)
        .with_context(|| format!("cannot create output directory '{}'", options.out.display()))?;

    let rom_path = options.rom.display().to_string();
    let json = analysis
        .to_json_pretty(&rom_path, overlay_display.as_deref())
        .context("cannot serialise the analysis report")?;
    let symbols_path = options.out.join("symbols.json");
    std::fs::write(&symbols_path, json)
        .with_context(|| format!("cannot write '{}'", symbols_path.display()))?;

    let markdown = report::coverage_markdown(&analysis, &rom_path, overlay_display.as_deref());
    let coverage_path = options.out.join("coverage.md");
    std::fs::write(&coverage_path, markdown)
        .with_context(|| format!("cannot write '{}'", coverage_path.display()))?;

    print_summary(
        &analysis,
        &rom,
        &symbols_path,
        &coverage_path,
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
    analysis: &armerald_analyze::Analysis,
    rom: &Rom,
    symbols_path: &Path,
    coverage_path: &Path,
    overlay: Option<&str>,
) {
    let coverage = analysis.coverage();
    let functions = analysis.functions();
    let arm = functions
        .iter()
        .filter(|function| function.mode == armerald_arm::Mode::Arm)
        .count();
    let thumb = functions.len() - arm;
    let instructions: usize = functions
        .iter()
        .map(|function| function.instruction_count)
        .sum();
    let unresolved = analysis.unresolved().len();

    println!(
        "rom          {} ({}, {}, sha1 {})",
        rom.title(),
        rom.game_code(),
        report::human_size(rom.len()),
        rom.sha1_hex()
    );
    println!(
        "functions    {} ({} ARM, {} Thumb)",
        report::count(functions.len()),
        report::count(arm),
        report::count(thumb)
    );
    println!("instructions {}", report::count(instructions));
    println!(
        "coverage     code {} B ({} %) · data {} B ({} %) · copied {} B · suspect {} B · unknown {} B",
        report::count(coverage.code),
        report::percent(coverage.code, coverage.total),
        report::count(coverage.data),
        report::percent(coverage.data, coverage.total),
        report::count(coverage.copied_code),
        report::count(coverage.suspect),
        report::count(coverage.unknown)
    );
    println!("unresolved   {} destinations", report::count(unresolved));
    if let Some(overlay) = overlay {
        println!("symbols      overlay '{overlay}' applied");
    }
    println!("wrote        {}", symbols_path.display());
    println!("             {}", coverage_path.display());
}
