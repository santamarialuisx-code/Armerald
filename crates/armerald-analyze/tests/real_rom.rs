//! Acceptance run of the whole analysis against the real cartridge.
//!
//! Like `armerald-arm/tests/real_images.rs`, this test **skips with a note** when no dump
//! is available, so CI never needs the copyrighted image. Locally it is the guard that the
//! M3 acceptance output (`docs/ROADMAP.md`) still holds while M4 starts touching the
//! pipeline:
//!
//! ```powershell
//! $env:ARMERALD_ROM = "rom/Pokemon - Edicion Esmeralda (Spain).gba"
//! cargo test -p armerald-analyze --test real_rom -- --nocapture
//! ```
//!
//! The thresholds are deliberately well below the measured values (8 083 functions,
//! 569 253 bytes of code): they catch a graph that collapsed or stopped early, not normal
//! variation in the heuristics.

use std::path::{Path, PathBuf};

use armerald_analyze::report::DiscoverySource;
use armerald_analyze::{AnalysisOptions, analyze};
use armerald_arm::Mode;
use armerald_core::Rom;

/// SHA-1 of the dump this project targets; see `docs/ROM.md`.
const EXPECTED_SHA1: &str = "fe1558a3dcb0360ab558969e09b690888b846dd9";

/// Where the user's own cartridge image lives, if it is available at all.
fn cartridge_image() -> Option<PathBuf> {
    if let Ok(path) = std::env::var("ARMERALD_ROM") {
        let path = PathBuf::from(path);
        if path.is_file() {
            return Some(path);
        }
    }

    let default = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../rom/Pokemon - Edicion Esmeralda (Spain).gba");
    default.is_file().then_some(default)
}

#[test]
fn the_real_cartridge_yields_a_deterministic_function_graph() {
    let Some(path) = cartridge_image() else {
        eprintln!("skipping: no cartridge image (set ARMERALD_ROM or use rom/…)");
        return;
    };

    let rom = Rom::load(&path).expect("the cartridge image must load");
    assert_eq!(
        rom.sha1_hex(),
        EXPECTED_SHA1,
        "this acceptance run expects the Spanish revision documented in docs/ROM.md"
    );

    let options = AnalysisOptions::default();
    let started = std::time::Instant::now();
    let analysis = analyze(&rom, &options);
    let elapsed = started.elapsed();

    let entry = analysis
        .function_at(rom.entry_point())
        .expect("the header entry point must become a function");
    assert_eq!(entry.mode, Mode::Arm);
    assert_eq!(entry.source, DiscoverySource::EntryPoint);
    assert!(entry.instruction_count > 0);

    // The startup code installs its dispatcher through 0x03007FFC; whatever the address,
    // the analysis must classify at least one function as an interrupt handler.
    assert!(
        analysis
            .functions()
            .iter()
            .any(|function| function.source == DiscoverySource::InterruptHandler),
        "the IRQ handler written to 0x03007FFC must be discovered"
    );

    // The startup path uses a split Thumb `mov pc, r0` table whose entries are even (and
    // sometimes halfword-aligned) Thumb addresses. Both the aligned and halfword entries
    // must become functions; otherwise the runtime would have to interpret them.
    let dispatcher = analysis
        .function_at(0x0800_150C)
        .expect("the split jump-table target must be discovered");
    assert_eq!(dispatcher.mode, Mode::Thumb);
    assert_eq!(dispatcher.source, DiscoverySource::PointerTable);
    assert!(
        analysis.function_at(0x0800_1516).is_some(),
        "the halfword-aligned entry of the split table must be discovered"
    );

    let functions = analysis.functions().len();
    let coverage = analysis.coverage();
    assert!(
        functions > 3_000,
        "the graph collapsed: only {functions} functions discovered"
    );
    assert!(
        coverage.code > 300_000,
        "the traversal stopped early: only {} bytes of code",
        coverage.code
    );
    assert!(
        coverage.suspect < 100_000,
        "too many reachable bytes do not decode: {} suspect bytes",
        coverage.suspect
    );
    assert!(
        !analysis.unresolved().is_empty(),
        "the cartridge is known to have unresolved indirect jumps"
    );
    assert_eq!(
        coverage.classified() + coverage.suspect + coverage.unknown,
        rom.len(),
        "every byte belongs to exactly one bucket"
    );

    // Same image plus same options must produce the exact same document, otherwise the
    // report cannot be diffed or cached by SHA-1 in M4.
    let first_json = analysis
        .to_json_pretty("rom.gba", None)
        .expect("the report serialises");
    let second = analyze(&rom, &options);
    let second_json = second
        .to_json_pretty("rom.gba", None)
        .expect("the report serialises");
    assert_eq!(
        first_json, second_json,
        "same image and options must produce the same symbols.json"
    );

    let arm = analysis
        .functions()
        .iter()
        .filter(|function| function.mode == Mode::Arm)
        .count();
    let instructions: usize = analysis
        .functions()
        .iter()
        .map(|function| function.instruction_count)
        .sum();
    eprintln!(
        "analyzed {}: {} functions ({} ARM, {} Thumb), {} instructions, \
         code {} B, data {} B, suspect {} B, unresolved {}, {:?}",
        path.display(),
        functions,
        arm,
        functions - arm,
        instructions,
        coverage.code,
        coverage.data,
        coverage.suspect,
        analysis.unresolved().len(),
        elapsed
    );
}
